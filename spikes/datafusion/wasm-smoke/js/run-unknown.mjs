// Run the raw (not wasm-bindgen-processed) module with stub imports that throw.
// If the query path never needs JS (randomness, clock), smoke() returns normally.
import { readFileSync } from "node:fs";
const bytes = readFileSync(process.argv[2]);
const mod = await WebAssembly.compile(bytes);
const imports = {};
for (const imp of WebAssembly.Module.imports(mod)) {
  imports[imp.module] ??= {};
  imports[imp.module][imp.name] = (...a) => { throw new Error(`import called: ${imp.module}.${imp.name}`); };
}
let inst;
imports.host = { host_log: (p, l) => console.log("wasm panic:", new TextDecoder().decode(new Uint8Array(inst.exports.memory.buffer, p, l))) };
inst = await WebAssembly.instantiate(mod, imports);
const t = performance.now();
const r = inst.exports.smoke();
console.log(`smoke() = ${r} (expected ${4n * 1000000n + 80n}) in ${(performance.now() - t).toFixed(1)} ms`);
