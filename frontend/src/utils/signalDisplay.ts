import { numClass } from './format'

export interface SignalDisplayRow {
  direction?: string | null
  score?: number | null
  features?: Record<string, unknown> | null
}

const DIRECTION_LABELS: Record<string, string> = { long: '多', short: '空', flat: '—' }

function stageOf(row: SignalDisplayRow): string {
  const direct = row.features?.stage
  if (typeof direct === 'string') return direct
  const trace = row.features?.filter_trace
  if (trace && typeof trace === 'object') {
    const stage = (trace as Record<string, unknown>).stage
    if (typeof stage === 'string') return stage
  }
  return ''
}

function isPreview(row: SignalDisplayRow): boolean {
  const stage = stageOf(row)
  return stage === 'gate' || stage === 'evaluate'
}

export function displayDirection(row: SignalDisplayRow): { text: string; cls: string } {
  if (row.direction && row.direction !== 'flat') {
    return {
      text: (DIRECTION_LABELS[row.direction] || row.direction) + (isPreview(row) ? '(预)' : ''),
      cls: row.direction === 'long' ? 'up' : 'down',
    }
  }
  return { text: '—', cls: 'flat' }
}

export function displayScore(row: SignalDisplayRow): { text: string; cls: string } {
  if (row.score) {
    return { text: row.score.toFixed(2), cls: numClass(row.score) }
  }
  if (stageOf(row) === 'gate') {
    return { text: '—', cls: 'flat' }
  }
  return { text: '0.00', cls: 'flat' }
}
