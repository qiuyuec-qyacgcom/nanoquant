import { describe, expect, it } from 'vitest'
import {
  directionModeLabel,
  factorCellClass,
  factorScores,
  familyLabel,
  featureGroups,
  featureLabel,
  formatFactorScore,
  latestPerSymbol,
  latestRoundRows,
  latestRoundTime,
  regimeLabel,
} from './strategyFactors'

describe('strategy factor utilities', () => {
  it('解析策略因子票的元组数组与对象形态', () => {
    expect(
      factorScores({
        journal_snapshot: {
          factor_scores: [
            ['BBRSI', 0.62],
            ['SOR', -0.4],
            ['BAD'],
          ],
        },
      }),
    ).toEqual({ BBRSI: 0.62, SOR: -0.4 })
    expect(factorScores({ factor_scores: { XSR: 0.2, LQ: '-0.3' } })).toEqual({ XSR: 0.2, LQ: -0.3 })
    expect(factorScores(null)).toEqual({})
  })

  it('只取最新一轮的同 ts 信号', () => {
    const rows = [
      { id: 1, ts: 100, symbol: 'BTCUSDT' },
      { id: 2, ts: 200, symbol: 'ETHUSDT' },
      { id: 3, ts: 200, symbol: 'BTCUSDT' },
    ]
    expect(latestRoundRows(rows).map((row) => row.id)).toEqual([2, 3])
    expect(latestRoundTime(rows)).toBe(200)
    expect(latestRoundRows([])).toEqual([])
    expect(latestRoundTime([])).toBe(0)
  })

  it('每个标的只保留最新一条信号', () => {
    const rows = [
      { id: 1, ts: 100, symbol: 'BTCUSDT' },
      { id: 2, ts: 90, symbol: 'ETHUSDT' },
      { id: 3, ts: 120, symbol: 'BTCUSDT' },
      { id: 4, ts: 110, symbol: 'ETHUSDT' },
    ]
    expect(latestPerSymbol(rows).map((row) => row.id)).toEqual([3, 4])
    expect(latestPerSymbol([])).toEqual([])
  })

  it('因子单元格按方向与强度给出样式', () => {
    expect(factorCellClass(0)).toBe('factor-cell flat')
    expect(factorCellClass(null)).toBe('factor-cell flat')
    expect(factorCellClass(0.3)).toBe('factor-cell long strength-2')
    expect(factorCellClass(-0.9)).toBe('factor-cell short strength-4')
    expect(formatFactorScore(0)).toBe('—')
    expect(formatFactorScore(0.62)).toBe('+0.62')
    expect(formatFactorScore(-0.4)).toBe('-0.40')
  })

  it('中文标签覆盖策略方向、族与 regime', () => {
    expect(familyLabel('mean_reversion')).toBe('均值回归')
    expect(familyLabel('custom')).toBe('custom')
    expect(directionModeLabel('long_only')).toBe('只多')
    expect(directionModeLabel(undefined)).toBe('双向')
    expect(regimeLabel(['all'])).toBe('全部行情')
    expect(regimeLabel(['range', 'trend_up'])).toBe('range / trend_up')
  })

  it('神经特征按周期分组并翻译常见特征名', () => {
    expect(featureLabel('1h_rsi')).toBe('RSI')
    expect(featureLabel('funding_rate')).toBe('资金费率')
    const groups = featureGroups(['1h_rsi', '4h_atr', 'funding_rate'])
    expect(groups).toEqual([
      { name: '1h', features: ['1h_rsi'] },
      { name: '4h', features: ['4h_atr'] },
      { name: '基差 / 资金费', features: ['funding_rate'] },
    ])
  })
})
