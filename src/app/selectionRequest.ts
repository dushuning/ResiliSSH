// 异步目录展开只允许最后一次选择生效；开始传输或手动改路径会撤销旧请求。
let generation = 0;

/** 同时用于新选择和显式失效，让请求完成顺序不能决定最终选择。 */
export function invalidateSelectionRequest(): number { return ++generation; }

/** 返回校验函数而非共享 Promise：旧扫描可以结束，但不得更新 UI。 */
export function beginSelectionRequest(): () => boolean {
  const current = invalidateSelectionRequest();
  return () => current === generation;
}
