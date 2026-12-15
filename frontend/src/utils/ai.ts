export function formatLatency(ms: number | null | undefined): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms)) return '—'
  if (ms < 1000) return `${Math.round(ms)}ms`
  return `${(ms / 1000).toFixed(1)}s`
}

export interface UsageWarning {
  warn: boolean
  text: string
}

/** AI 调用健康告警：失败率或复核延迟过高时，在页面上明确提示同步阻塞风险。 */
export function usageWarning(usage: any): UsageWarning {
  if (!usage) return { warn: false, text: '' }
  const calls = Number(usage.total_30d?.calls ?? 0)
  const failed = Number(usage.total_30d?.failed ?? 0)
  const rate = Number(usage.total_30d?.failure_rate_pct ?? 0)
  const p95 = Number(usage.latency_ms?.p95_ms ?? 0)
  const max = Number(usage.latency_ms?.max_ms ?? 0)
  if (calls <= 0) return { warn: false, text: '' }
  const failureBad = failed > 0 && (rate >= 1 || failed >= 5)
  const latencyBad = p95 > 10_000
  if (!failureBad && !latencyBad) return { warn: false, text: '' }
  const parts: string[] = []
  if (failureBad) parts.push(`30 天失败 ${failed} 次（${rate.toFixed(1)}%）`)
  if (latencyBad) parts.push(`P95 ${formatLatency(p95)} / 最大 ${formatLatency(max)}`)
  return {
    warn: true,
    text: `AI 复核在开仓链路上同步等待：${parts.join('，')}；超时或失败会按 fail-closed 拒绝开仓，且目前不会主动推送告警。`,
  }
}
