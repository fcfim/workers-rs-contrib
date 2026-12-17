//! `#[worker::pre_init]`: a function the module exports to run before its
//! first event.

use std::{fs, path::Path};

use anyhow::{bail, Context, Result};
use wasmparser::{Parser, Payload};

/// The export `#[worker::pre_init]` gives the module.
pub const PRE_INIT_EXPORT: &str = "__worker_pre_init";

/// Returns whether `index_bg.wasm` in `out_dir` has a pre-init function, so
/// the caller knows to call it from JavaScript.
pub fn run(out_dir: &Path) -> Result<bool> {
    let wasm_path = out_dir.join("index_bg.wasm");
    let bytes =
        fs::read(&wasm_path).with_context(|| format!("Failed to read {}", wasm_path.display()))?;
    for payload in Parser::new(0).parse_all(&bytes) {
        if let Payload::ExportSection(reader) = payload? {
            for export in reader {
                if export?.name == PRE_INIT_EXPORT {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Calls the pre-init function after each instantiation in wasm-bindgen's
/// JavaScript, when the module exports it. wasm-bindgen instantiates the
/// module once at load and again in `__wbg_reset_state`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_pre_init_after_start() {
        let js = "wasm = i.exports;\nwasm.__wbindgen_start();\n";
        let out = call_from_js(js).unwrap();
        assert!(out.contains(
            "__wbindgen_start();\n    if (wasm.__worker_pre_init) wasm.__worker_pre_init();"
        ));
        assert!(call_from_js("nothing").is_err());
    }
}
