import { describe, expect, it } from 'vitest'
import { buildPositionRows } from './positions'

describe('buildPositionRows', () => {
  it('puts rescue and hedge legs under their parent in open order', () => {
    const rows = buildPositionRows([
      { id: 1, symbol: 'BTCUSDT', opened_at: 10 },
      { id: 3, symbol: 'BTCUSDT', leg_type: 'hedge', parent_id: 1, opened_at: 30 },
      { id: 2, symbol: 'BTCUSDT', leg_type: 'rescue', parent_id: 1, opened_at: 20 },
      { id: 4, symbol: 'ETHUSDT', opened_at: 15 },
    ])

    expect(rows.map((row) => row.id)).toEqual([1, 2, 3, 4])
    expect(rows.map((row) => row.is_leg)).toEqual([false, true, true, false])
    expect(rows.map((row) => row.leg_label)).toEqual(['', '救援', '对冲', ''])
  })

  it('keeps orphan legs visible at the end', () => {
    const rows = buildPositionRows([
      { id: 1, symbol: 'BTCUSDT', opened_at: 10 },
      { id: 9, symbol: 'SOLUSDT', leg_type: 'rescue', parent_id: 99, opened_at: 20 },
    ])

    expect(rows.map((row) => row.id)).toEqual([1, 9])
    expect(rows[1].is_leg).toBe(true)
    expect(rows[1].leg_label).toBe('救援')
  })

  it('treats legacy rows without leg metadata as main positions', () => {
    const rows = buildPositionRows([
      { id: 1, symbol: 'BTCUSDT', leg_type: 'main' },
      { id: 2, symbol: 'ETHUSDT' },
    ])

    expect(rows.every((row) => !row.is_leg)).toBe(true)
    expect(rows.map((row) => row.id)).toEqual([1, 2])
  })
})
