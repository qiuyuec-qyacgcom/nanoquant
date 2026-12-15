/** 收盘倒计时：nextCloseAt 是交易所绝对时间戳（UTC 整点边界），只应按交易所/本地时钟对齐。 */
export function countdownRemaining(nextCloseAtMs: number, nowMs: number, skewMs = 0): number {
  if (!nextCloseAtMs || !Number.isFinite(nextCloseAtMs)) return 0
  return Math.max(0, Math.ceil((nextCloseAtMs - (nowMs + skewMs)) / 1000))
}

export function formatCountdown(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '0s'
  const value = Math.floor(seconds)
  const m = Math.floor(value / 60)
  const s = value % 60
  return m > 0 ? `${m}:${String(s).padStart(2, '0')}` : `${s}s`
}
