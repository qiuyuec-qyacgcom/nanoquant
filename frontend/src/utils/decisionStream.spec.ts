import { describe, expect, it } from 'vitest'
import {
  aiActionLabel,
  decisionChainFor,
  decisionIdOf,
  decisionLabel,
  isNoiseSignal,
  modelFeatureSummary,
  signalReason,
} from './decisionStream'

describe('decision stream utilities', () => {
  it('按 decision_id 找到执行链，缺少时返回 null', () => {
    const row = { features: { decision_id: 'demo:BTCUSDT:1:long' } }
    const decisions = [
      { decision_id: 'demo:BTCUSDT:1:long', symbol: 'BTCUSDT' },
      { decision_id: 'demo:ETHUSDT:1:short', symbol: 'ETHUSDT' },
    ]
    expect(decisionIdOf(row)).toBe('demo:BTCUSDT:1:long')
    expect(decisionChainFor(row, decisions)?.symbol).toBe('BTCUSDT')
    expect(decisionChainFor({ features: {} }, decisions)).toBeNull()
    expect(decisionChainFor({ features: { decision_id: 'missing' } }, decisions)).toBeNull()
  })

  it('决策与 AI 动作有稳定标签', () => {
    expect(decisionLabel('opened')).toEqual({ text: '已开仓', cls: 'tag-long' })
    expect(decisionLabel('rejected')).toEqual({ text: '被拒', cls: 'tag-warn' })
    expect(decisionLabel('unknown')).toEqual({ text: 'unknown', cls: 'tag-dim' })
    expect(aiActionLabel('open_long')).toBe('AI 同意做多')
    expect(aiActionLabel('')).toBe('未进入 AI')
  })

  it('识别默认隐藏的 0 分平盘噪音', () => {
    expect(
      isNoiseSignal({
        decision: 'flat',
        score: 0,
        reject_reason: '多策略无入场信号，按 fail-closed 不开仓',
      }),
    ).toBe(true)
    expect(isNoiseSignal({ decision: 'flat', score: 0, reject_reason: '模型不可用' })).toBe(false)
    expect(isNoiseSignal({ decision: 'rejected', score: 0.2, reject_reason: '多策略无入场信号' })).toBe(false)
  })

  it('拒绝/开仓原因按优先级给出可读说明', () => {
    expect(signalReason({ decision: 'rejected', reject_reason: 'AI 否决', ai_reason: 'x' })).toBe('AI 否决')
    expect(signalReason({ decision: 'rejected', reject_reason: '', ai_reason: 'AI 观望' })).toBe('AI 观望')
    expect(signalReason({ decision: 'opened', reject_reason: '', ai_reason: '' })).toBe('通过全部闸门并已开仓')
    expect(signalReason({ decision: 'flat', reject_reason: '', ai_reason: '' })).toBe('无入场信号')
  })

  it('从 features 中提取模型摘要与因子票', () => {
    const summary = modelFeatureSummary({
      signal_reason: 'nq_godkiller:1.0.0',
      journal_snapshot: {
        model_score: 0.42,
        consensus_confidence_x50: 15.5,
        direction_strength: 2,
        horizon_bars: 24,
        suggested_stop_atr_band: [1.8, 2.2],
        factor_scores: [
          ['BBRSI', 0.3],
          ['SOR', -0.8],
        ],
      },
    })
    expect(summary.modelScore).toBe(0.42)
    expect(summary.consensusX50).toBe(15.5)
    expect(summary.directionStrength).toBe(2)
    expect(summary.horizonBars).toBe(24)
    expect(summary.stopBand).toEqual([1.8, 2.2])
    expect(summary.factorVotes.map(([code]) => code)).toEqual(['SOR', 'BBRSI'])
    expect(modelFeatureSummary(null).modelScore).toBeNull()
  })
})
