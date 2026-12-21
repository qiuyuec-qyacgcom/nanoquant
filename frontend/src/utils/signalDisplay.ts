import { numClass } from './format'

export interface SignalDisplayRow {
  direction?: string | null
  score?: number | null
  ai_action?: string | null
  features?: Record<string, unknown> | null
}

const DIRECTION_LABELS: Record<string, string> = { long: '多', short: '空', flat: '—' }

function isPreview(row: SignalDisplayRow): boolean {
  const stage = row.features?.stage
  return stage === 'gate' || stage === 'evaluate'
}

export function displayDirection(row: SignalDisplayRow): { text: string; cls: string } {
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

export function displayScore(row: SignalDisplayRow): { text: string; cls: string } {
  if (row.score) {
    return { text: row.score.toFixed(2), cls: numClass(row.score) }
  }
  if (row.features?.stage === 'gate') {
    return { text: '—', cls: 'flat' }
  }
  return { text: '0.00', cls: 'flat' }
}
