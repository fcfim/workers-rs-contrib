//! Pre-initialization: run the module's `#[worker::pre_init]` function at
//! build time and keep the memory it leaves behind, in the spirit of Wizer.
//!
//! The module exports the function as [`PRE_INIT_EXPORT`]. A Node script
//! instantiates the module in V8, calls the function and saves the memory and
//! the mutable globals. The module is then written again with that memory as
//! its data segments and those values as its globals' initial values, so every
//! instance starts from that state and the work no longer runs at
//! instantiation or on the first request.
//!
//! Wizer itself refuses wasm-bindgen's output: it can't snapshot a module that
//! changes a table (wasm-bindgen's externref table) or imports a tag (the JS
//! tag wasm-bindgen catches exceptions with). V8 runs the module as it is, with
//! the same semantics workerd gives it.
//!
//! The function may only run Rust code. Each import throws and is recorded, and
//! a call to one fails the build. That also means the function can't draw
//! entropy: on `wasm32-unknown-unknown` randomness comes from
//! `crypto.getRandomValues`, an import, so no seed can end up in the snapshot
//! and there is nothing to reseed after it.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, Context, Result};
use wasmparser::{ExternalKind, GlobalType, Operator, Parser, Payload, ValType};

use crate::build::PBAR;
use crate::wasm_util::{append_u32_leb128, append_wasm_name, ensure_wasm_header, read_u32_leb128};

const SNAPSHOT_SCRIPT: &str = include_str!("./js/pre-init.mjs");

/// The export `#[worker::pre_init]` gives the module.
pub const PRE_INIT_EXPORT: &str = "__worker_pre_init";

/// The snapshot script reads a mutable global through an export with this
/// prefix and the global's index.
const GLOBAL_PREFIX: &str = "__worker_pre_init_global_";

/// A segment for each run of non-zero bytes can pass V8's limit of 100,000
/// segments, so runs separated by a few zero bytes are joined until at most
/// this many are left.
const MAX_DATA_SEGMENTS: usize = 10_000;

/// Runs closer than this are always joined: a segment's header costs about as
/// many bytes as the zeros between them.
const MIN_GAP: u32 = 8;

const PAGE: usize = 65536;

/// The memory the pre-init function left, and each mutable global's value
/// by global index.
type Snapshot = (Vec<u8>, Vec<(u32, i64)>);

/// How `WORKER_BUILD_PRE_INIT` asks for pre-initialization.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Skip it.
    Off,
    /// Run it when Node is found, warn otherwise.
    Auto,
    /// Fail the build when it can't run.
    Required,
}

fn mode() -> Mode {
    match env::var("WORKER_BUILD_PRE_INIT").as_deref() {
        Ok("0") | Ok("false") => Mode::Off,
        Ok("1") | Ok("true") => Mode::Required,
        _ => Mode::Auto,
    }
}

/// The oldest Node whose V8 runs wasm-bindgen's output (with
/// `--experimental-wasm-exnref` on 22).
pub const MIN_NODE_MAJOR: u32 = 22;

fn node() -> Option<PathBuf> {
    which::which(env::var_os("NODE_BIN").unwrap_or_else(|| "node".into())).ok()
}

/// The major version of the Node at `node`.
fn node_major(node: &Path) -> Result<u32> {
    let output = Command::new(node)
        .arg("--version")
        .output()
        .with_context(|| format!("failed to run {} --version", node.display()))?;
    let version = String::from_utf8_lossy(&output.stdout);
    parse_node_major(&version)
        .with_context(|| format!("unexpected `node --version` output {:?}", version.trim()))
}

fn parse_node_major(version: &str) -> Option<u32> {
    version
        .trim()
        .strip_prefix('v')?
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// Pre-initializes `index_bg.wasm` in `out_dir` when it exports
/// [`PRE_INIT_EXPORT`]. Returns whether the module has a pre-init function, so
/// the caller knows to call it from JavaScript when the module still exports
/// it.
pub fn run(out_dir: &Path) -> Result<bool> {
    let wasm_path = out_dir.join("index_bg.wasm");
    let original =
        fs::read(&wasm_path).with_context(|| format!("Failed to read {}", wasm_path.display()))?;
    let module = Module::read(&original)?;
    if !module.exports.iter().any(|e| e.name == PRE_INIT_EXPORT) {
        return Ok(false);
    }
    let mode = mode();
    if mode == Mode::Off {
        PBAR.info("WORKER_BUILD_PRE_INIT=0: not pre-initializing the module");
        return Ok(true);
    }
    let Some(node) = node() else {
        let msg = "node was not found (set NODE_BIN or put node on PATH): \
                   #[worker::pre_init] will run when the module is instantiated";
        if mode == Mode::Required {
            bail!("WORKER_BUILD_PRE_INIT=1 and {msg}");
        }
        PBAR.warn(msg);
        return Ok(true);
    };
    if module.names_segment {
        bail!(
            "#[worker::pre_init]: the module uses memory.init or data.drop, which \
             pre-initialization doesn't support; set WORKER_BUILD_PRE_INIT=0"
        );
    }

    let major = node_major(&node)?;
    if major < MIN_NODE_MAJOR {
        bail!(
            "#[worker::pre_init] needs Node {MIN_NODE_MAJOR} or later to run at build time, \
             and {} is Node {major}. Upgrade Node, point NODE_BIN at a newer one, or set \
             WORKER_BUILD_PRE_INIT=0 to run the function when the module is instantiated.",
            node.display()
        );
    }

    PBAR.info("Pre-initializing the module...");
    let dir = out_dir.join(".pre-init");
    fs::create_dir_all(&dir)?;
    let result = snapshot(&node, major, &dir, &original, &module);
    let _ = fs::remove_dir_all(&dir);
    let (memory, globals) = result?;
    let (out, segments) = rewrite(&original, &module, &memory, &globals)?;
    PBAR.info(&format!(
        "Pre-initialized: {} -> {} bytes, {segments} data segments",
        original.len(),
        out.len()
    ));
    shift_source_map(out_dir, &original, &out)?;
    fs::write(&wasm_path, out)?;
    Ok(true)
}

/// A Wasm source map gives byte offsets in the module, and pre-initializing
/// rewrites sections that come before the code section, so the code moves.
/// Moves the map's offsets with it, when the build wrote one.
fn shift_source_map(out_dir: &Path, original: &[u8], out: &[u8]) -> Result<()> {
    let map_path = out_dir.join("index_bg.wasm.map");
    if !map_path.exists() {
        return Ok(());
    }
    let delta = code_start(out)? as i64 - code_start(original)? as i64;
    if delta == 0 {
        return Ok(());
    }
    let mut map: serde_json::Value = serde_json::from_str(&fs::read_to_string(&map_path)?)?;
    if let Some(mappings) = map.get_mut("mappings") {
        let shifted = shift_mappings(mappings.as_str().unwrap_or_default(), delta)?;
        *mappings = serde_json::Value::String(shifted);
    }
    fs::write(&map_path, serde_json::to_string(&map)?)?;
    Ok(())
}

/// The offset of the code section's payload, or the module's length without one.
fn code_start(bytes: &[u8]) -> Result<usize> {
    let mut pos = 0;
    ensure_wasm_header(bytes, &mut pos)?;
    while pos < bytes.len() {
        let id = bytes[pos];
        pos += 1;
        let len = read_u32_leb128(bytes, &mut pos)? as usize;
        if id == CODE {
            return Ok(pos);
        }
        pos += len;
    }
    Ok(bytes.len())
}

/// `mappings` with every generated column moved by `delta`. A Wasm map has
/// one line, and only its first segment's column is absolute: the others are
/// relative to the one before, so only that one changes.
fn shift_mappings(mappings: &str, delta: i64) -> Result<String> {
    if mappings.is_empty() || mappings.starts_with([',', ';']) {
        return Ok(mappings.to_string());
    }
    let (column, len) = decode_vlq(mappings.as_bytes())?;
    let mut out = String::with_capacity(mappings.len() + 4);
    encode_vlq(column + delta, &mut out);
    out.push_str(&mappings[len..]);
    Ok(out)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn decode_vlq(bytes: &[u8]) -> Result<(i64, usize)> {
    let (mut value, mut shift) = (0i64, 0);
    for (i, &b) in bytes.iter().enumerate() {
        let digit = BASE64
            .iter()
            .position(|&c| c == b)
            .ok_or_else(|| anyhow::anyhow!("invalid base64 VLQ in source map"))?
            as i64;
        value |= (digit & 31) << shift;
        shift += 5;
        if digit & 32 == 0 {
            let magnitude = value >> 1;
            return Ok((
                if value & 1 == 1 {
                    -magnitude
                } else {
                    magnitude
                },
                i + 1,
            ));
        }
    }
    bail!("truncated VLQ in source map")
}

fn encode_vlq(value: i64, out: &mut String) {
    let mut v = if value < 0 {
        (-value << 1) | 1
    } else {
        value << 1
    };
    loop {
        let mut digit = v & 31;
        v >>= 5;
        if v > 0 {
            digit |= 32;
        }
        out.push(BASE64[digit as usize] as char);
        if v == 0 {
            break;
        }
    }
}

/// Runs the pre-init function in V8 on a copy of the module that also
/// exports its mutable globals. Returns the memory and each mutable global's
/// value, by global index.
fn snapshot(
    node: &Path,
    node_major: u32,
    dir: &Path,
    original: &[u8],
    module: &Module,
) -> Result<Snapshot> {
    let mut exports = module.exports.clone();
    for g in &module.globals {
        if g.ty.mutable {
            if !matches!(g.ty.content_type, ValType::I32 | ValType::I64) {
                bail!(
                    "#[worker::pre_init]: the module has a mutable {:?} global",
                    g.ty.content_type
                );
            }
            exports.push(Export {
                name: format!("{GLOBAL_PREFIX}{}", g.index),
                kind: 3,
                index: g.index,
            });
        }
    }
    let instrumented = replace_sections(original, |id| {
        (id == EXPORT).then(|| Some(encode_exports(&exports)))
    })?;
    let wasm = dir.join("module.wasm");
    let script = dir.join("pre-init.mjs");
    let memory = dir.join("memory.bin");
    let globals = dir.join("globals.json");
    fs::write(&wasm, instrumented)?;
    fs::write(&script, SNAPSHOT_SCRIPT)?;
    let mut cmd = Command::new(node);
    // Node 22's V8 (12.4) compiles wasm-bindgen's exception handling only with
    // this flag; later versions have it on and may not know the flag.
    if node_major == 22 {
        cmd.arg("--experimental-wasm-exnref");
    }
    let output = cmd
        .arg(&script)
        .arg(&wasm)
        .arg(&memory)
        .arg(&globals)
        .output()
        .context("failed to run node")?;
    if !output.status.success() {
        bail!(
            "#[worker::pre_init] failed. It may only run Rust code: no JavaScript (console, \
             Date, randomness, any binding) and no panics.\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let values: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&fs::read(&globals)?)?;
    let mut out = Vec::new();
    for (index, value) in values {
        out.push((index.parse()?, value.parse()?));
    }
    Ok((fs::read(&memory)?, out))
}

/// Calls the pre-init function after each instantiation in wasm-bindgen's
/// JavaScript, for a module that wasn't pre-initialized (and so still exports
/// it). wasm-bindgen instantiates the module once at load and again in
/// `__wbg_reset_state`.
pub fn call_from_js(js: &str) -> Result<String> {
    const START: &str = "wasm.__wbindgen_start();";
    if !js.contains(START) {
        bail!("#[worker::pre_init]: no `{START}` in wasm-bindgen's output to call it after");
    }
    Ok(js.replace(
        START,
        &format!("{START}\n    if (wasm.{PRE_INIT_EXPORT}) wasm.{PRE_INIT_EXPORT}();"),
    ))
}

#[derive(Clone)]
struct Export {
    name: String,
    kind: u8,
    index: u32,
}

struct Global {
    index: u32,
    ty: GlobalType,
    /// The bytes of its initializer, `end` included.
    init: Vec<u8>,
}

struct Module {
    exports: Vec<Export>,
    /// The globals the module defines (not imported ones).
    globals: Vec<Global>,
    /// The memory section's limits: flags and maximum, if any.
    memory: Option<(u8, Option<u64>)>,
    /// Whether some code names a data segment by its index.
    names_segment: bool,
}

impl Module {
    fn read(bytes: &[u8]) -> Result<Module> {
        let mut m = Module {
            exports: Vec::new(),
            globals: Vec::new(),
            memory: None,
            names_segment: false,
        };
        let mut imported_globals = 0;
        for payload in Parser::new(0).parse_all(bytes) {
            match payload? {
                Payload::ImportSection(reader) => {
                    for imp in reader.into_imports() {
                        let imp = imp?;
                        match imp.ty {
                            wasmparser::TypeRef::Global(_) => imported_globals += 1,
                            wasmparser::TypeRef::Memory(_) => {
                                bail!("#[worker::pre_init]: the module imports its memory")
                            }
                            _ => {}
                        }
                    }
                }
                Payload::MemorySection(reader) => {
                    let mems: Vec<_> = reader.into_iter().collect::<Result<_, _>>()?;
                    if mems.len() != 1 || mems[0].memory64 || mems[0].shared {
                        bail!("#[worker::pre_init]: the module needs exactly one 32-bit memory");
                    }
                    let flags = if mems[0].maximum.is_some() { 1 } else { 0 };
                    m.memory = Some((flags, mems[0].maximum));
                }
                Payload::GlobalSection(reader) => {
                    for (i, g) in reader.into_iter().enumerate() {
                        let g = g?;
                        let start = g.init_expr.get_binary_reader().original_position();
                        let mut r = g.init_expr.get_operators_reader();
                        while !matches!(r.read()?, Operator::End) {}
                        let end = r.original_position();
                        m.globals.push(Global {
                            index: imported_globals + i as u32,
                            ty: g.ty,
                            init: bytes[start..end].to_vec(),
                        });
                    }
                }
                Payload::ExportSection(reader) => {
                    for e in reader {
                        let e = e?;
                        let kind = match e.kind {
                            ExternalKind::Func | ExternalKind::FuncExact => 0,
                            ExternalKind::Table => 1,
                            ExternalKind::Memory => 2,
                            ExternalKind::Global => 3,
                            ExternalKind::Tag => 4,
                        };
                        m.exports.push(Export {
                            name: e.name.to_string(),
                            kind,
                            index: e.index,
                        });
                    }
                }
                Payload::CodeSectionEntry(body) => {
                    let mut ops = body.get_operators_reader()?;
                    while !ops.eof() {
                        if let Operator::MemoryInit { .. } | Operator::DataDrop { .. } =
                            ops.read()?
                        {
                            m.names_segment = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if m.memory.is_none() {
            bail!("#[worker::pre_init]: the module defines no memory");
        }
        Ok(m)
    }
}

fn encode_exports(exports: &[Export]) -> Vec<u8> {
    let mut p = Vec::new();
    append_u32_leb128(&mut p, exports.len() as u32);
    for e in exports {
        append_wasm_name(&mut p, &e.name).expect("export name");
        p.push(e.kind);
        append_u32_leb128(&mut p, e.index);
    }
    p
}

/// The module with the memory and globals the pre-init function left, and
/// without its export. Returns it with the number of data segments.
fn rewrite(
    original: &[u8],
    module: &Module,
    memory: &[u8],
    values: &[(u32, i64)],
) -> Result<(Vec<u8>, usize)> {
    let segments = join_segments(runs(memory));
    let count = segments.len();

    let mut data = Vec::new();
    append_u32_leb128(&mut data, count.try_into()?);
    for (offset, bytes) in &segments {
        data.extend_from_slice(&[0x00, 0x41]);
        append_i32_sleb128(&mut data, *offset as i32);
        data.push(0x0b);
        append_u32_leb128(&mut data, bytes.len().try_into()?);
        data.extend_from_slice(bytes);
    }

    let (flags, maximum) = module.memory.expect("checked in Module::read");
    let mut mem = vec![1, flags];
    append_u32_leb128(&mut mem, (memory.len() / PAGE).try_into()?);
    if let Some(max) = maximum {
        append_u32_leb128(&mut mem, max.try_into()?);
    }

    let mut globals = Vec::new();
    append_u32_leb128(&mut globals, module.globals.len().try_into()?);
    for g in &module.globals {
        globals.push(match g.ty.content_type {
            ValType::I32 => 0x7f,
            ValType::I64 => 0x7e,
            ValType::F32 => 0x7d,
            ValType::F64 => 0x7c,
            ValType::V128 => 0x7b,
            ValType::Ref(_) => {
                bail!("#[worker::pre_init]: the module has a reference-typed global")
            }
        });
        globals.push(g.ty.mutable as u8);
        match values.iter().find(|(i, _)| *i == g.index) {
            Some(&(_, v)) if g.ty.content_type == ValType::I32 => {
                globals.push(0x41);
                append_i32_sleb128(&mut globals, v as i32);
                globals.push(0x0b);
            }
            Some(&(_, v)) => {
                globals.push(0x42);
                append_i64_sleb128(&mut globals, v);
                globals.push(0x0b);
            }
            None => globals.extend_from_slice(&g.init),
        }
    }

    let exports: Vec<_> = module
        .exports
        .iter()
        .filter(|e| e.name != PRE_INIT_EXPORT)
        .cloned()
        .collect();
    let exports = encode_exports(&exports);

    if !sections(original)?.iter().any(|s| s.id == DATA) {
        bail!("#[worker::pre_init]: the module has no data section");
    }
    let out = replace_sections(original, |id| match id {
        MEMORY => Some(Some(mem.clone())),
        GLOBAL => Some(Some(globals.clone())),
        EXPORT => Some(Some(exports.clone())),
        // Nothing names a segment by index (checked in `Module::read`), so the
        // count may go.
        DATA_COUNT => Some(None),
        DATA => Some(Some(data.clone())),
        _ => None,
    })?;
    Ok((out, count))
}

/// The runs of non-zero bytes in `memory`, as (offset, bytes).
fn runs(memory: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < memory.len() {
        if memory[i] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < memory.len() && memory[i] != 0 {
            i += 1;
        }
        out.push((start as u32, memory[start..i].to_vec()));
    }
    out
}

/// Copies the module's sections, replacing a section's payload where `f`
/// returns `Some(Some(_))` and dropping it where `f` returns `Some(None)`.
fn replace_sections(
    bytes: &[u8],
    mut f: impl FnMut(u8) -> Option<Option<Vec<u8>>>,
) -> Result<Vec<u8>> {
    let mut out = bytes[..8].to_vec();
    for s in sections(bytes)? {
        let payload = match f(s.id) {
            None => s.payload.to_vec(),
            Some(Some(p)) => p,
            Some(None) => continue,
        };
        out.push(s.id);
        append_u32_leb128(&mut out, payload.len().try_into()?);
        out.extend_from_slice(&payload);
    }
    Ok(out)
}

struct Section<'a> {
    id: u8,
    payload: &'a [u8],
}

fn sections(bytes: &[u8]) -> Result<Vec<Section<'_>>> {
    let mut pos = 0;
    ensure_wasm_header(bytes, &mut pos)?;
    let mut out = Vec::new();
    while pos < bytes.len() {
        let id = bytes[pos];
        pos += 1;
        let len = read_u32_leb128(bytes, &mut pos)? as usize;
        let payload = bytes
            .get(pos..pos + len)
            .ok_or_else(|| anyhow::anyhow!("truncated wasm section"))?;
        out.push(Section { id, payload });
        pos += len;
    }
    Ok(out)
}

const MEMORY: u8 = 5;
const GLOBAL: u8 = 6;
const EXPORT: u8 = 7;
const CODE: u8 = 10;
const DATA: u8 = 11;
const DATA_COUNT: u8 = 12;

/// Joins each segment to the one before when at most `gap` zero bytes lie
/// between them, doubling `gap` until at most [`MAX_DATA_SEGMENTS`] are left.
fn join_segments(segs: Vec<(u32, Vec<u8>)>) -> Vec<(u32, Vec<u8>)> {
    let mut gap = MIN_GAP;
    let mut merged = join(&segs, gap);
    while merged.len() > MAX_DATA_SEGMENTS {
        gap *= 2;
        merged = join(&segs, gap);
    }
    merged
}

fn join(segs: &[(u32, Vec<u8>)], gap: u32) -> Vec<(u32, Vec<u8>)> {
    let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
    for (offset, bytes) in segs {
        if let Some((last_offset, last)) = out.last_mut() {
            let end = *last_offset + last.len() as u32;
            if *offset >= end && *offset - end <= gap {
                last.resize((*offset - *last_offset) as usize, 0);
                last.extend_from_slice(bytes);
                continue;
            }
        }
        out.push((*offset, bytes.clone()));
    }
    out
}

fn append_i32_sleb128(bytes: &mut Vec<u8>, value: i32) {
    append_i64_sleb128(bytes, value.into())
}

fn append_i64_sleb128(bytes: &mut Vec<u8>, mut value: i64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0);
        bytes.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_i32_sleb128(bytes: &[u8], pos: &mut usize) -> Result<i32> {
        let mut result: i64 = 0;
        let mut shift = 0;
        loop {
            let byte = *bytes
                .get(*pos)
                .ok_or_else(|| anyhow::anyhow!("invalid LEB128 value"))?;
            *pos += 1;
            result |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 64 && byte & 0x40 != 0 {
                    result |= -1 << shift;
                }
                return Ok(result as i32);
            }
            if shift >= 35 {
                bail!("LEB128 value overflow");
            }
        }
    }

    #[test]
    fn sleb_round_trip() {
        for v in [0, 1, -1, 63, 64, -64, -65, 1 << 20, i32::MAX, i32::MIN] {
            let mut b = Vec::new();
            append_i32_sleb128(&mut b, v);
            let mut pos = 0;
            assert_eq!(read_i32_sleb128(&b, &mut pos).unwrap(), v);
            assert_eq!(pos, b.len());
        }
    }

    #[test]
    fn joins_close_segments() {
        let segs = vec![(0, vec![1, 2]), (4, vec![3]), (100, vec![4])];
        assert_eq!(
            join(&segs, 8),
            vec![(0, vec![1, 2, 0, 0, 3]), (100, vec![4])]
        );
        assert_eq!(join(&segs, 1).len(), 3);
    }

    #[test]
    fn joins_down_to_the_limit() {
        let segs: Vec<_> = (0..30_000u32).map(|i| (i * 20, vec![1])).collect();
        let merged = join_segments(segs);
        assert!(merged.len() <= MAX_DATA_SEGMENTS);
        assert_eq!(merged[0].1[20], 1);
    }

    #[test]
    fn parses_node_major() {
        assert_eq!(parse_node_major("v22.12.0\n"), Some(22));
        assert_eq!(parse_node_major("v26.12.1"), Some(26));
        assert_eq!(parse_node_major("22.1.0"), None);
        assert_eq!(parse_node_major(""), None);
    }

    #[test]
    fn finds_non_zero_runs() {
        assert_eq!(
            runs(&[0, 1, 2, 0, 0, 3]),
            vec![(1, vec![1, 2]), (5, vec![3])]
        );
    }

    #[test]
    fn calls_pre_init_after_start() {
        let js = "wasm = i.exports;\nwasm.__wbindgen_start();\n";
        let out = call_from_js(js).unwrap();
        assert!(out.contains(
            "__wbindgen_start();\n    if (wasm.__worker_pre_init) wasm.__worker_pre_init();"
        ));
        assert!(call_from_js("nothing").is_err());
    }
    #[test]
    fn shifts_only_the_first_column() {
        // "gB" is column 16; moving by -3 gives column 13 ("a").
        assert_eq!(shift_mappings("gBAAA,CAAC", -3).unwrap(), "aAAA,CAAC");
        assert_eq!(shift_mappings("AAAA", 40).unwrap(), "wCAAA");
        assert_eq!(shift_mappings("", 5).unwrap(), "");
        for v in [-1000i64, -1, 0, 1, 15, 16, 1_000_000] {
            let mut s = String::new();
            encode_vlq(v, &mut s);
            assert_eq!(decode_vlq(s.as_bytes()).unwrap(), (v, s.len()));
        }
    }
}
