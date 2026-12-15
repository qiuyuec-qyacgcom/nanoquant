/** 清洗上游资讯文本：去掉 U+FFFD 替换符与不可见控制字符。 */
export function sanitizeNewsText(value: unknown): string {
  if (typeof value !== 'string') return ''
  return value
    .replace(/\uFFFD/g, '')
    .replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/g, '')
}

export function sentimentLabel(value: string): string {
  if (value === 'up') return '利好'
  if (value === 'down') return '利空'
  return '中性'
}

export function sentimentClass(value: string): string {
  if (value === 'up') return 'tag tag-long'
  if (value === 'down') return 'tag tag-short'
  return 'tag tag-dim'
}

export interface SentimentCounts {
  up: number
  down: number
  neutral: number
}

/** 同一事件多来源情绪分布：只有超过一类时才展示，避免单一标签被重复说明。 */
export function sentimentBreakdown(counts?: SentimentCounts | null): string {
  if (!counts) return ''
  const parts: string[] = []
  if (counts.up > 0) parts.push(`利好 ${counts.up}`)
  if (counts.down > 0) parts.push(`利空 ${counts.down}`)
  if (counts.neutral > 0) parts.push(`中性 ${counts.neutral}`)
  return parts.length > 1 ? parts.join(' · ') : ''
}
