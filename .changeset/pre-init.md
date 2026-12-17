---
"workers-rs": minor
---

Add `#[worker::pre_init]` to mark a function that builds state before the first event, such as compiled regexes, a parsed configuration or a lookup table in statics. `worker-build` runs it at build time in V8 with Node 22 or later, and writes the memory it leaves into the Wasm module, so each instance starts with that work done instead of doing it on its first request. The function may only run Rust code: a call into JavaScript or a panic fails the build. Without Node, or with `WORKER_BUILD_PRE_INIT=0`, it runs when the module is instantiated. The module grows by the memory the function leaves in use.
