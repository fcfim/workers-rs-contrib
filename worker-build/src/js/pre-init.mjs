// Runs a module's #[worker::pre_init] function in V8 and saves the state it
// leaves: node pre-init.mjs <module.wasm> <memory.bin> <globals.json>
//
// Every import throws and is recorded: the function may only run Rust code,
// so a call to one fails the build even when the module catches the error.
import fs from "node:fs";

const [wasmPath, memoryPath, globalsPath] = process.argv.slice(2);
const PRE_INIT = "__worker_pre_init";
const GLOBAL_PREFIX = "__worker_pre_init_global_";

const module = new WebAssembly.Module(fs.readFileSync(wasmPath));
const called = new Set();
const imports = {};
for (const imp of WebAssembly.Module.imports(module)) {
  const ns = (imports[imp.module] ??= {});
  if (imp.kind === "function") {
    ns[imp.name] = () => {
      called.add(imp.name);
      throw new Error(`#[worker::pre_init] called the import ${imp.name}`);
    };
  } else if (imp.kind === "tag") {
    // wasm-bindgen's only tag import is the JS tag.
    ns[imp.name] = WebAssembly.JSTag ?? new WebAssembly.Tag({ parameters: ["externref"] });
  } else {
    console.error(`the module imports a ${imp.kind} (${imp.module} ${imp.name}), which pre-initialization doesn't support`);
    process.exit(1);
  }
}

const { exports } = new WebAssembly.Instance(module, imports);
const tables = Object.entries(exports).filter(([, v]) => v instanceof WebAssembly.Table);
const before = tables.map(([, t]) => t.length);
let error;
try {
  exports[PRE_INIT]();
} catch (e) {
  error = e;
}
// The first import called is the one the function made; the module's own
// error handling may call more after it.
if (called.size) {
  console.error(`#[worker::pre_init] called JavaScript: ${[...called].join(", ")}`);
  process.exit(1);
}
if (error) {
  console.error(error instanceof WebAssembly.RuntimeError ? `trap: ${error.message} (a panic aborts)` : String(error?.stack ?? error));
  process.exit(1);
}
if (tables.some(([, t], i) => t.length !== before[i])) {
  console.error("#[worker::pre_init] grew a table, which a snapshot can't keep");
  process.exit(1);
}
const globals = {};
for (const [name, value] of Object.entries(exports)) {
  if (name.startsWith(GLOBAL_PREFIX)) globals[name.slice(GLOBAL_PREFIX.length)] = String(value.value);
}
fs.writeFileSync(memoryPath, new Uint8Array(exports.memory.buffer));
fs.writeFileSync(globalsPath, JSON.stringify(globals));
