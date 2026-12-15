import { describe, expect, it } from 'vitest'
import { gateHitText } from './shadow'

describe('gateHitText', () => {
  it('把门禁命中对象渲染成可读标签', () => {
    expect(
      gateHitText({
        code: 'S10',
        name: '模型过度自信',
        feature_key: 'model_score',
        operator: 'gt',
        op: '>',
        value: 0.61,
        threshold: 0.5099,
      }),
    ).toBe('S10 模型过度自信 0.61 > 0.5099')
  })

  it('缺少名称时退回特征键', () => {
    expect(
      gateHitText({
        code: 'S11',
        feature_key: 'quant_score',
        operator: 'lt',
        value: -0.6,
        threshold: -0.5111,
      }),
    ).toBe('S11 quant_score -0.6 < -0.5111')
  })

  it('兼容字符串与空值', () => {
    expect(gateHitText('S10')).toBe('S10')
    expect(gateHitText(null)).toBe('')
    expect(gateHitText({ code: 'S10', name: '模型过度自信' })).toBe('S10 模型过度自信')
  })
})
