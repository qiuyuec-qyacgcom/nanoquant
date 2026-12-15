import { numClass } from './format'

export interface SignalAuditRow {
  direction?: string | null
  score?: number | null
  ai_action?: string | null

  features?: Record<string, unknown> | null
}

const DIRECTION_LABELS: Record<string, string> = { long: '多', short: '空', flat: '—' }

export function isGate(row: SignalAuditRow): boolean {
  return row.features?.stage === 'gate'
}

export function isPreview(row: SignalAuditRow): boolean {
  return isGate(row) || row.features?.stage === 'evaluate'
}

export function displayDirection(row: SignalAuditRow): { text: string; cls: string } {
  if (row.direction && row.direction !== 'flat') {
    return {
      text: (DIRECTION_LABELS[row.direction] || row.direction) + (isPreview(row) ? '(预)' : ''),
      cls: row.direction === 'long' ? 'up' : 'down',
    }
  }
  if (row.ai_action === 'open_long') return { text: '多(AI)', cls: 'up' }
  if (row.ai_action === 'open_short') return { text: '空(AI)', cls: 'down' }
  if (row.ai_action === 'hold') return { text: '观望', cls: 'flat' }
  return { text: '—', cls: 'flat' }
}

export function displayScore(row: SignalAuditRow): { text: string; cls: string } {
  if (row.score) {
    return { text: row.score.toFixed(2), cls: numClass(row.score) }
  }
  if (isGate(row)) {
    return { text: '—', cls: 'flat' }
  }
  return { text: '0.00', cls: 'flat' }
}
/** 平盘/待定的真实原因摘要，取代写死的「分数不足或结构不符」。 */
export function flatReasonText(summary: any): string {
  const reasons = summary?.flat_reasons
  if (Array.isArray(reasons) && reasons.length) {
    return reasons
      .slice(0, 2)
      .map((item: any) => `${item.reason} ${item.count}`)
      .join(' · ')
  }
  return '无入场信号'
}
