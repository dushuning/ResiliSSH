import { readFileSync } from "node:fs";
import vm from "node:vm";
import ts from "typescript";

/** 仅替换模块边界（IPC/DOM），实际业务代码由 TypeScript 编译器编译后执行。 */
export function loadModule(path, mocks, globals = {}) {
  const source = readFileSync(new URL(`../../${path}`, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 } });
  const exports = {};
  const context = vm.createContext({ exports, console: { info() {}, warn() {}, error() {} }, ...globals,
    require: (name) => { if (!(name in mocks)) throw new Error(`Unexpected import: ${name}`); return mocks[name]; },
  });
  vm.runInContext(outputText, context, { filename: path });
  return exports;
}

export function memoryStorage(initial = {}) {
  const values = new Map(Object.entries(initial));
  return { getItem: (key) => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: (key) => values.delete(key) };
}

export function banner() {
  const classes = new Set(["hidden"]);
  return { textContent: "", classList: { add: (...names) => names.forEach((n) => classes.add(n)), remove: (...names) => names.forEach((n) => classes.delete(n)), toggle: (name, on) => on ? classes.add(name) : classes.delete(name), contains: (name) => classes.has(name) } };
}
