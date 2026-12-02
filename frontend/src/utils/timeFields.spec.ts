import { describe, expect, it } from 'vitest'
import {
  clockMinutes,
  fromDateTimeLocal,
  isAllDayWindow,
  isOvernightRange,
  minutesClock,
  parseQuietHours,
  parseTradingWindows,
  serializeQuietHours,
  serializeTradingWindows,
  shortFieldValue,
  toDateTimeLocal,
} from './timeFields'

describe('timeFields', () => {
  it('识别全天交易时段并保持后端写回格式', () => {
    expect(isAllDayWindow('00:00-24:00')).toBe(true)
    expect(isAllDayWindow('00:00-00:00')).toBe(false)
    expect(isAllDayWindow('09:00-18:00')).toBe(false)
    const parsed = parseTradingWindows(['00:00-24:00', '21:00-02:00'])
    expect(parsed[0]).toEqual({ start: '00:00', end: '24:00', allDay: true })
    expect(parsed[1]).toEqual({ start: '21:00', end: '02:00', allDay: false })
    expect(serializeTradingWindows(parsed)).toEqual(['00:00-24:00', '21:00-02:00'])
  })

  it('非全天的 24:00 结束时间按午夜回显且不丢失语义', () => {
    const parsed = parseTradingWindows(['09:00-24:00'])
    expect(parsed[0]).toEqual({ start: '09:00', end: '00:00', allDay: false })
    expect(serializeTradingWindows(parsed)).toEqual(['09:00-00:00'])
  })

  it('空交易时段按全天回显', () => {
    expect(parseTradingWindows([])).toEqual([{ start: '00:00', end: '24:00', allDay: true }])
    expect(parseTradingWindows(undefined)).toEqual([
      { start: '00:00', end: '24:00', allDay: true },
    ])
  })

  it('时钟分钟换算支持 24:00', () => {
    expect(clockMinutes('00:00')).toBe(0)
    expect(clockMinutes('23:59')).toBe(1439)
    expect(clockMinutes('24:00')).toBe(1440)
    expect(clockMinutes('25:00')).toBeNull()
    expect(minutesClock(1440)).toBe('24:00')
    expect(minutesClock(90)).toBe('01:30')
  })

  it('静默时段支持跨夜与清空', () => {
    expect(parseQuietHours('23:00-07:00')).toEqual({ start: '23:00', end: '07:00' })
    expect(parseQuietHours('')).toBeNull()
    expect(parseQuietHours('24:00-07:00')).toBeNull()
    expect(isOvernightRange({ start: '23:00', end: '07:00' })).toBe(true)
    expect(serializeQuietHours({ start: '23:00', end: '07:00' })).toBe('23:00-07:00')
    expect(serializeQuietHours({ start: '23:00', end: '23:00' })).toBe('')
    expect(serializeQuietHours(null)).toBe('')
  })

  it('复盘开始时间在本地输入格式与后端格式间转换', () => {
    expect(toDateTimeLocal('2026-09-01 00:00:00')).toBe('2026-09-01T00:00:00')
    expect(toDateTimeLocal('2026-09-01T08:30')).toBe('2026-09-01T08:30:00')
    expect(toDateTimeLocal('')).toBe('')
    expect(fromDateTimeLocal('2026-09-01T08:30')).toBe('2026-09-01 08:30:00')
    expect(fromDateTimeLocal('2026-09-01T08:30:45')).toBe('2026-09-01 08:30:45')
    expect(fromDateTimeLocal('')).toBe('')
  })

  it('字段值预览不会把长数组整个铺开', () => {
    expect(shortFieldValue(true)).toBe('开')
    expect(shortFieldValue('00:00-24:00')).toBe('00:00-24:00')
    expect(shortFieldValue([])).toBe('空')
    expect(shortFieldValue([{ a: 1 }])).toBe('1 项')
  })
})