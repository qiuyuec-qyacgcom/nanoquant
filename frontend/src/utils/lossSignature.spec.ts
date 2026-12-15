import { describe, expect, it } from 'vitest'
import {
  activeEvidenceWarning,
  agreementText,
  evidenceOf,
  hitRankItems,
  scopeText,
} from './lossSignature'

describe('evidenceOf', () => {
  it('优先读取后端嵌套的 evidence.shadow', () => {
    const ev = evidenceOf({
      evidence: {
        n: 86,
        loss_rate: 67.4,
        lift_pp: 22.9,
        stale: false,
        shadow: {
          n: 31,
          loss_rate: 61.29,
          control_loss_rate: 57.38,
          lift_pp: 3.91,
          valid: true,
          stale: false,
        },
      },
    })
    expect(ev).toMatchObject({
      n: 31,
      loss_rate: 61.29,
      control_loss_rate: 57.38,
      lift_pp: 3.91,
      valid: true,
      stale: false,
      hasShadow: true,
    })
  })

  it('没有 shadow 时兼容旧字段并标记未影子验证', () => {
    const ev = evidenceOf({ evidence: { n: 72, loss_rate: 83.3, lift_pp: 38.8 } })
    expect(ev.n).toBe(72)
    expect(ev.valid).toBe(false)
    expect(ev.hasShadow).toBe(false)
  })

  it('空证据返回 n=null', () => {
    expect(evidenceOf({ evidence: {} }).n).toBeNull()
    expect(evidenceOf({}).n).toBeNull()
  })

  it('保留 stale 标记与 valid=false', () => {
    const ev = evidenceOf({
      evidence: {
        stale: true,
        shadow: {
          n: 18,
          loss_rate: 77.78,
          control_loss_rate: 57.4,
          lift_pp: 20.38,
          valid: false,
          stale: false,
        },
      },
    })
    expect(ev.valid).toBe(false)
    expect(ev.stale).toBe(true)
  })
})

describe('scopeText', () => {
  it('仅空/仅多与组合范围', () => {
    expect(scopeText({ scope_side: 'short' })).toBe('仅空')
    expect(scopeText({ scope_side: 'long' })).toBe('仅多')
    expect(
      scopeText({
        scope_side: 'short',
        scope_regime: 'trend',
        scope_symbol: 'btcusdt',
        scope_timeframe: '1h',
      }),
    ).toBe('仅空 · trend · btcusdt · 1h')
    expect(scopeText({})).toBe('全部')
    expect(scopeText({ scope_side: ' SHORT ' })).toBe('仅空')
  })
})

describe('agreementText', () => {
  it('没有可比样本时不把双方空命中算成 100%', () => {
    expect(
      agreementText({ total: 6, comparable: 0, agreed: 0, ai_agreement_pct: 0, both_empty: 6 }),
    ).toBe('—（无可比样本）')
    expect(agreementText(null)).toBe('—')
  })

  it('只按至少一方命中的样本计算一致率并展示分母', () => {
    expect(
      agreementText({ total: 27, comparable: 2, agreed: 2, ai_agreement_pct: 100, both_empty: 22 }),
    ).toBe('100%（2/2 条有命中）')
    expect(
      agreementText({ total: 10, comparable: 3, agreed: 2, ai_agreement_pct: 66.67 }),
    ).toBe('66.7%（2/3 条有命中）')
  })
})

describe('hitRankItems', () => {
  it('已停用条目标记为历史命中', () => {
    const items = hitRankItems([
      { code: 'S10', hits: 45, status: 'active', enabled: true, active: true },
      { code: 'S2', hits: 2, status: 'paused', enabled: false, active: false },
      { code: 'S9', hits: 1, status: 'stale', enabled: false, active: false },
    ])
    expect(items[0]).toMatchObject({ code: 'S10', active: true, statusLabel: '' })
    expect(items[1]).toMatchObject({ code: 'S2', active: false, statusLabel: '已停用' })
    expect(items[2]).toMatchObject({ code: 'S9', active: false, statusLabel: '失效提示' })
  })
})

describe('activeEvidenceWarning', () => {
  it('列出生效但证据不足的条目', () => {
    const rows = [
      { code: 'S10', status: 'active', enabled: true, evidence: { shadow: { n: 31, valid: true } } },
      { code: 'S11', status: 'active', enabled: true, evidence: { shadow: { n: 18, valid: false } } },
      { code: 'S2', status: 'paused', enabled: false, evidence: { shadow: { n: 67, valid: true } } },
      { code: 'S12', status: 'active', enabled: true, evidence: {} },
    ]
    expect(activeEvidenceWarning(rows)).toEqual(['S11', 'S12'])
  })
})
