import { describe, expect, it } from 'vitest'
import { displayDirection, displayScore, flatReasonText, isPreview } from './signalAudit'

describe('signal audit row rendering', () => {
  it('shows a preview direction and score when quant missed the entry threshold', () => {
    const row = {
      direction: 'long',
      score: 0.397,
      ai_action: 'hold',

      features: { stage: 'evaluate' },
    }
    expect(isPreview(row)).toBe(true)
    expect(displayDirection(row)).toEqual({ text: '多(预)', cls: 'up' })
    expect(displayScore(row)).toEqual({ text: '0.40', cls: 'up' })
  })

  it('shows AI hold as watch when no direction was computed', () => {
    const row = {
      direction: 'flat',
      score: 0,
      ai_action: 'hold',

      features: { stage: 'evaluate' },
    }
    expect(displayDirection(row)).toEqual({ text: '观望', cls: 'flat' })
    expect(displayScore(row)).toEqual({ text: '0.00', cls: 'flat' })
  })

  it('keeps the gate placeholder when no preview score exists', () => {
    const row = {
      direction: 'flat',
      score: 0,
      ai_action: 'none',
      features: { stage: 'gate' },
    }
    expect(displayScore(row)).toEqual({ text: '—', cls: 'flat' })
    expect(displayDirection(row)).toEqual({ text: '—', cls: 'flat' })
  })
})
describe('flatReasonText', () => {
  it('展示后端返回的平盘真实原因', () => {
    expect(
      flatReasonText({
        flat_reasons: [
          { reason: '多策略无入场信号，按 fail-closed 不开仓', count: 900 },
          { reason: '模型不可用，fail-closed 不开仓', count: 12 },
        ],
      }),
    ).toBe('多策略无入场信号，按 fail-closed 不开仓 900 · 模型不可用，fail-closed 不开仓 12')
  })

  it('没有原因分布时给出通用说明', () => {
    expect(flatReasonText(null)).toBe('无入场信号')
    expect(flatReasonText({ flat_reasons: [] })).toBe('无入场信号')
  })
})
