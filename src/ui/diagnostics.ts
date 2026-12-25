/** 导出默认隐藏自由文本命令输出，以及已知连接身份、路径和常见秘密参数；界面原日志保持可诊断。 */
export function redactDiagnostic(message: string, category: string, sensitive: string[]): string {
  if (category === 'command') return '[command/output omitted]';
  let text = message;
  for (const value of [...new Set(sensitive)].filter(Boolean).sort((a, b) => b.length - a.length)) text = text.split(value).join('[redacted]');
  return text
    .replace(/\b(password|passwd|passphrase|token|secret|authorization|api[_-]?key)\s*[:=]\s*\S+/gi, '$1=[redacted]')
    .replace(/(?:[A-Za-z]:\\|\/|~\/)[^\s"'<>\uFF0C\uFF1B]+/g, '[path]')
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}\b/g, '[host]');
}
