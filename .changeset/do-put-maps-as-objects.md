---
"workers-rs": patch
---

Durable Object `Storage::put` and `Transaction::put` now store maps (`HashMap`, `BTreeMap`, `serde_json::Value` objects, structs with `#[serde(flatten)]`) as plain objects, as JavaScript's `storage.put(key, { n: 1 })` does. Before, they were stored as a JavaScript `Map`, so JavaScript code reading the same storage got a `Map` where it expected an object. A value holding a map whose keys are not strings (`HashMap<u32, T>`) is stored as before, with every map as a `Map`. Values already in storage read back unchanged.
