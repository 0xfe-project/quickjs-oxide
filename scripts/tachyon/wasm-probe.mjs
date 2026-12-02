import fs from "node:fs";

const wasm = new URL(
    "../../target/wasm32-unknown-unknown/release/tachyon_frontend.wasm",
    import.meta.url,
);
const module = await WebAssembly.compile(fs.readFileSync(wasm.pathname));
const result = await WebAssembly.instantiate(module, {});
const instance = result.instance ?? result;
const nodes = instance.exports.tachyon_frontend_wasm_probe();
if (nodes <= 0) {
    throw new Error("OXC probe returned no nodes");
}
console.log(`WNJR OXC Parser + Semantic + TS lowering nodes=${nodes}`);
