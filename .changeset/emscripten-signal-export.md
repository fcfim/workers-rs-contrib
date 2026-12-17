---
"workers-rs": patch
---

`--emscripten` builds now export `__instance_signal` and `__instance_terminated`, so the runtime's CPU-limit signal reaches the Worker and `signal::is_registered()` returns true.
