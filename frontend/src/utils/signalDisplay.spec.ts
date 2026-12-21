import { describe, expect, it } from 'vitest'
import { displayDirection, displayScore } from './signalDisplay'

describe('signal display', () => {
  it('识别当前 features.filter_trace.stage 的预览信号', () => {
    const row = {
      direction: 'long',
      score: 0.397,
      ai_action: 'hold',
      features: { filter_trace: { stage: 'evaluate' } },
    }
    expect(displayDirection(row)).toEqual({ text: '多(预)', cls: 'up' })
    expect(displayScore(row)).toEqual({ text: '0.40', cls: 'up' })
  })

  it('初筛阶段保留无分数占位', () => {
    const row = {
      direction: 'flat',
      score: 0,
      ai_action: 'none',
      features: { filter_trace: { stage: 'gate' } },
    }
    expect(displayDirection(row)).toEqual({ text: '—', cls: 'flat' })
    expect(displayScore(row)).toEqual({ text: '—', cls: 'flat' })
  })

  it('兼容旧 features.stage 字段', () => {
    const row = {
      direction: 'short',
      score: 0.5,
      features: { stage: 'evaluate' },
    }
    expect(displayDirection(row)).toEqual({ text: '空(预)', cls: 'down' })
  })
})
