import { describe, expect, it } from 'vitest'
import { formatLatency, usageWarning } from './ai'

describe('formatLatency', () => {
  it('毫秒与秒切换', () => {
    expect(formatLatency(850)).toBe('850ms')
    expect(formatLatency(28939)).toBe('28.9s')
    expect(formatLatency(null)).toBe('—')
    expect(formatLatency(undefined)).toBe('—')
  })
})

describe('usageWarning', () => {
  it('失败率或复核延迟异常时给出告警', () => {
    const warning = usageWarning({
      total_30d: { calls: 5302, failed: 189, failure_rate_pct: 3.6 },
      latency_ms: { p50_ms: 12000, p95_ms: 28939, max_ms: 43999 },
      by_purpose: [{ purpose: 'engine_review', calls: 478, errors: 0, latency_ms: { p95_ms: 38011 } }],
    })
    expect(warning.warn).toBe(true)
    expect(warning.text).toContain('189')
    expect(warning.text).toContain('28.9s')
  })

  it('数据健康时不告警', () => {
    const warning = usageWarning({
      total_30d: { calls: 100, failed: 0, failure_rate_pct: 0 },
      latency_ms: { p50_ms: 800, p95_ms: 1500, max_ms: 2000 },
    })
    expect(warning.warn).toBe(false)
  })

  it('空数据不告警', () => {
    expect(usageWarning(null).warn).toBe(false)
  })
})
