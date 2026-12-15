import { describe, expect, it } from 'vitest'
import { sanitizeNewsText, sentimentBreakdown, sentimentClass, sentimentLabel } from './news'

describe('sanitizeNewsText', () => {
  it('去掉上游 U+FFFD 乱码与控制字符', () => {
    expect(sanitizeNewsText('铜、\uFFFD\uFFFD\uFFFD特币')).toBe('铜、特币')
    expect(sanitizeNewsText('a\u0000b\u001fc')).toBe('abc')
  })

  it('空值与正常文本', () => {
    expect(sanitizeNewsText(undefined)).toBe('')
    expect(sanitizeNewsText('正常文本')).toBe('正常文本')
  })
})

describe('sentiment helpers', () => {
  it('标签与样式', () => {
    expect(sentimentLabel('up')).toBe('利好')
    expect(sentimentLabel('down')).toBe('利空')
    expect(sentimentLabel('neutral')).toBe('中性')
    expect(sentimentClass('up')).toBe('tag tag-long')
    expect(sentimentClass('down')).toBe('tag tag-short')
    expect(sentimentClass('neutral')).toBe('tag tag-dim')
  })

  it('多来源情绪分布只在超过一类时展示', () => {
    expect(sentimentBreakdown({ up: 1, down: 0, neutral: 1 })).toBe('利好 1 · 中性 1')
    expect(sentimentBreakdown({ up: 2, down: 0, neutral: 0 })).toBe('')
    expect(sentimentBreakdown(undefined)).toBe('')
  })
})
