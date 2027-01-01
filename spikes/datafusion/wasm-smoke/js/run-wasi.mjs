// Run the wasm32-wasip1 reactor module under Node's WASI.
import { readFileSync } from "node:fs";
import { WASI } from "node:wasi";
const wasi = new WASI({ version: "preview1", args: [], env: {} });
const mod = await WebAssembly.compile(readFileSync(process.argv[2]));
const inst = await WebAssembly.instantiate(mod, wasi.getImportObject());
wasi.initialize(inst);
const t = performance.now();
const r = inst.exports.smoke();
console.log(`smoke() = ${r} (expected ${4n * 1000000n + 80n}) in ${(performance.now() - t).toFixed(1)} ms`);
