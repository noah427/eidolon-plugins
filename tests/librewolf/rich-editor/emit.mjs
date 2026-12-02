import fs from "node:fs";
import vm from "node:vm";

const src = fs.readFileSync(process.argv[2], "utf8");
const noop = () => {};
const deep = () => new Proxy(function () {}, {
  get(t, p) { if (p === "then") return undefined; if (p === Symbol.toPrimitive) return () => ""; return deep(); },
  apply() { return deep(); },
  construct() { return deep(); },
});
const browser = deep();
const sandbox = {
  browser,
  console: { debug: noop, log: noop, warn: noop, error: noop },
  setTimeout: () => 0,
  clearTimeout: noop,
  setInterval: () => 0,
  clearInterval: noop,
  URL,
  TextEncoder,
  TextDecoder,
  performance: { timeOrigin: 1 },
};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);
vm.runInContext(src, sandbox, { filename: "background.js" });
const req = JSON.parse(fs.readFileSync(0, "utf8").trim() || "{}");
const entry = { tab_id: 1, nonce: "nTEST0001", time_origin: 1, href: "file:///fixture.html" };
const ref = req.ref || null;
let code;
if (req.kind === "structure") code = sandbox.structureCode(req.max_nodes || 400);
else if (req.kind === "type") code = sandbox.typeCode(entry, ref, req.text);
else if (req.kind === "field_value") code = sandbox.fieldValueCode(entry, ref);
else if (req.kind === "key") {
  const mods = sandbox.normalizeMods(req.mods || []);
  if (mods === null) throw new Error("bad mods");
  if (req.key.length === 1 && /[A-Z]/.test(req.key) && !mods.includes("shift")) mods.push("shift");
  const spec = sandbox.keySpec(req.key, mods);
  if (!spec) throw new Error("bad key");
  code = sandbox.keyCode(entry, ref, {
    key: spec.key, code: spec.code, keyCode: spec.keyCode, charCode: spec.charCode,
    keypress: spec.keypress, mods, repeat: req.repeat || 1, focus_first: req.focus_first === true,
  });
} else throw new Error("unknown kind");
process.stdout.write(JSON.stringify({ code }));
