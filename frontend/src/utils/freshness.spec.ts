import { describe, expect, it } from 'vitest'
import { freshnessInfo, spanText } from './freshness'

describe('freshnessInfo', () => {
  const now = 1_800_000_000

  it('无数据时不告警', () => {
    const info = freshnessInfo(0, now)
    expect(info.text).toBe('暂无数据')
    expect(info.stale).toBe(false)
    expect(info.ageText).toBe('')
  })

  it('24 小时内不告警并显示小时', () => {
    const info = freshnessInfo(now - 3 * 3600, now)
    expect(info.ageText).toBe('3 小时前')
    expect(info.stale).toBe(false)
    expect(info.text).toContain('数据截止')
  })

  it('超过 24 小时标记过期并显示天', () => {
    const info = freshnessInfo(now - 5 * 86400, now)
    expect(info.ageText).toBe('5 天前')
    expect(info.stale).toBe(true)
  })

  it('不足 1 小时显示分钟', () => {
    expect(freshnessInfo(now - 120, now).ageText).toBe('2 分钟前')
  })
})

describe('spanText', () => {
  it('空数据返回破折号', () => {
    expect(spanText(0, 0)).toBe('—')
  })

  it('按天/小时展示实际跨度', () => {
    expect(spanText(1000, 1000 + 5 * 86400)).toBe('5 天')
    expect(spanText(1000, 1000 + 6 * 3600)).toBe('6 小时')
    expect(spanText(1000, 1000)).toBe('1 天以内')
  })
})
