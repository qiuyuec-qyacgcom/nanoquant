import { describe, expect, it } from 'vitest'
import {
  canManuallyActivate,
  canRollback,
  normalizeNumericPayload,
  regimeLabel,
  statusTag,
} from './paramSets'

describe('paramSets formatting', () => {
  it('maps status tags', () => {
    expect(statusTag('active').text).toBe('生效中')
    expect(statusTag('candidate').text).toBe('候选')
    expect(statusTag('rejected').text).toBe('已拒绝')
    expect(statusTag('bootstrap').text).toBe('基线')
    expect(statusTag('unknown').text).toBe('unknown')
  })

  it('only allows manual activation in the current regime', () => {
    expect(canManuallyActivate('approved', 'range', 'range')).toBe(true)
    expect(canManuallyActivate('manual', 'range', 'range')).toBe(true)
    expect(canManuallyActivate('approved', 'trend', 'range')).toBe(false)
    expect(canManuallyActivate('manual', 'chaos', 'trend')).toBe(false)
    expect(canManuallyActivate('candidate', 'range', 'range')).toBe(false)
    expect(canManuallyActivate('active', 'range', 'range')).toBe(false)
    expect(canManuallyActivate('approved', 'range', null)).toBe(true)
    expect(canManuallyActivate('approved', 'range', '')).toBe(true)
  })

  it('only allows rollback for active sets in the current regime', () => {
    expect(canRollback('active', 'range', 'range')).toBe(true)
    expect(canRollback('active', 'range', null)).toBe(true)
    expect(canRollback('active', 'range', '')).toBe(true)
    expect(canRollback('active', 'chaos', 'range')).toBe(false)
    expect(canRollback('active', 'trend', 'range')).toBe(false)
    expect(canRollback('manual', 'range', 'range')).toBe(false)
    expect(canRollback('approved', 'range', 'range')).toBe(false)
    expect(canRollback('retired', 'range', 'range')).toBe(false)
  })

  it('maps regime labels', () => {
    expect(regimeLabel('trend')).toBe('趋势')
    expect(regimeLabel('range')).toBe('震荡')
    expect(regimeLabel('chaos')).toBe('混乱')
    expect(regimeLabel(null)).toBe('--')
    expect(regimeLabel('custom')).toBe('custom')
  })


  it('coerces numeric strings and rejects empty numeric fields', () => {
    const kinds = (group: string, key: string) =>
      group === 'risk' && key === 'min_leverage' ? 'number' : undefined
    const ok = normalizeNumericPayload(
      'risk',
      { min_leverage: '6', max_leverage: 20, note: 'x' },
      { min_leverage: 5, max_leverage: 10, note: '' },
      kinds,
    )
    expect(ok.ok).toBe(true)
    if (ok.ok) {
      expect(ok.value.min_leverage).toBe(6)
      expect(ok.value.max_leverage).toBe(20)
      expect(ok.value.note).toBe('x')
    }

    expect(
      normalizeNumericPayload('risk', { min_leverage: '' }, { min_leverage: 5 }, kinds),
    ).toEqual({ ok: false, key: 'min_leverage' })
    expect(
      normalizeNumericPayload('risk', { min_leverage: 'abc' }, { min_leverage: 5 }, kinds),
    ).toEqual({ ok: false, key: 'min_leverage' })
  })

  it('falls back to baseline type when catalog is unavailable', () => {
    const ok = normalizeNumericPayload(
      'risk',
      { max_leverage: '25' },
      { max_leverage: 20 },
      () => undefined,
    )
    expect(ok.ok).toBe(true)
    if (ok.ok) expect(ok.value.max_leverage).toBe(25)

    expect(
      normalizeNumericPayload('risk', { max_leverage: null }, { max_leverage: 20 }, () => undefined),
    ).toEqual({ ok: false, key: 'max_leverage' })
  })
})