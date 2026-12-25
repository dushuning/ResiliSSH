import type { UploadHistoryEntry } from './types';
/** 搜索与状态过滤组合使用，不改变原始历史顺序或恢复数据。 */
export function filterHistory(entries: UploadHistoryEntry[], query: string, status: string) {
  const words = query.trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
  return entries.filter((entry) => {
    const effectiveStatus = entry.status === 'failed' && entry.batch && entry.batch.done_count > 0 ? 'partial' : entry.status;
    return (!status || effectiveStatus === status) && words.every((word) =>
      `${entry.host} ${entry.username} ${entry.local_path} ${entry.remote_path} ${entry.batch?.label ?? ''}`.toLocaleLowerCase().includes(word));
  });
}

/** 仅生成已知绝对路径的祖先，不解释 shell、不发请求。 */
export function remoteBreadcrumbs(path: string): { label: string; path: string }[] {
  if (!path.startsWith('/')) return [{ label: path, path }];
  const parts = path.split('/').filter(Boolean);
  return [{ label: '/', path: '/' }, ...parts.map((label, i) => ({ label, path: '/' + parts.slice(0, i + 1).join('/') }))];
}
