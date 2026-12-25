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

/** 真实的状态模块（状态机和占用状态都是纯逻辑，不需要替身）；每次调用得到一份互不影响的新状态。 */
export function realState() {
  const taskState = loadModule("src/app/taskState.ts", {});
  return loadModule("src/app/state.ts", { "./taskState": taskState });
}

/**
 * 「什么都能调、什么都不做」的替身：读任何属性、调用它都得到另一个同样的替身。
 * 用来顶替与被测行为无关的界面模块（进度条、地图、导航），免得每个测试列出几十个空函数。
 * `then` 必须是 undefined，否则 await 会把它当成一个永远不完成的 Promise。
 */
export function inert() {
  return new Proxy(function () {}, {
    get: (_, key) => (key === "then" ? undefined : key === Symbol.toPrimitive ? () => "" : inert()),
    apply: () => inert(),
    set: () => true,
  });
}

/** 模块替身：只写出测试关心的导出，其余都是 inert()。 */
export function loose(overrides = {}) {
  return new Proxy(overrides, { get: (target, key) => (key in target ? target[key] : key === "then" ? undefined : inert()) });
}

/** 输入框替身：有真实的 value / checked，其余属性是 inert()。 */
export function input(value = "", checked = false) {
  return loose({ value, checked, textContent: "", disabled: false });
}
