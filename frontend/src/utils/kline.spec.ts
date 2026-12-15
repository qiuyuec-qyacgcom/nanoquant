import { describe, expect, it } from 'vitest'
import { countdownRemaining, formatCountdown } from './kline'

describe('countdownRemaining', () => {
  it('按交易所绝对时间计算剩余秒数', () => {
    const close = 1_800_000_000_000
    expect(countdownRemaining(close, close - 3_240_000)).toBe(3240)
    expect(countdownRemaining(close, close - 500)).toBe(1)
    expect(countdownRemaining(close, close + 1000)).toBe(0)
  })

  it('只有交易所事件时间才能作为时钟偏移', () => {
    const close = 1_800_000_000_000
    expect(countdownRemaining(close, close - 10_000, 4_000)).toBe(6)
  })

  it('缺失时间返回 0', () => {
    expect(countdownRemaining(0, 1000)).toBe(0)
    expect(countdownRemaining(Number.NaN, 1000)).toBe(0)
  })
})

describe('formatCountdown', () => {
  it('分钟与秒格式', () => {
    expect(formatCountdown(3240)).toBe('54:00')
    expect(formatCountdown(65)).toBe('1:05')
    expect(formatCountdown(9)).toBe('9s')
    expect(formatCountdown(0)).toBe('0s')
  })
})
