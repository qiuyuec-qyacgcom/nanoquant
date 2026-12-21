import { factorScores } from './strategyFactors'

export interface StreamSignal {
  id: number
  ts: number
  symbol: string
  direction: string
  score: number
  features?: Record<string, any> | null
  ai_action?: string
  ai_reason?: string
  decision: string
  reject_reason?: string
  repeats?: number
  regime?: string
  sub_regime?: string
  strategy_type?: string
  regime_metrics?: Record<string, any> | null
}

export interface StreamDecision {
  decision_id: string
  symbol?: string
  side?: string
  order?: Record<string, any> | null
  position?: Record<string, any> | null
  trade?: Record<string, any> | null
}

export function decisionIdOf(row: Pick<StreamSignal, 'features'>): string {
  const value = row.features?.decision_id
  return typeof value === 'string' ? value : ''
}

export function decisionChainFor(
  row: Pick<StreamSignal, 'features'>,
  decisions: StreamDecision[],
): StreamDecision | null {
  const id = decisionIdOf(row)
  if (!id) return null
  return decisions.find((item) => item.decision_id === id) || null
}

const DECISION_LABELS: Record<string, { text: string; cls: string }> = {
  opened: { text: '已开仓', cls: 'tag-long' },
  rejected: { text: '被拒', cls: 'tag-warn' },
  flat: { text: '平盘', cls: 'tag-dim' },
  pending: { text: '挂单中', cls: 'tag-blue' },
}

export function decisionLabel(decision: string | null | undefined): { text: string; cls: string } {
  if (!decision) return { text: '未知', cls: 'tag-dim' }
  return DECISION_LABELS[decision] || { text: decision, cls: 'tag-dim' }
}

const AI_ACTION_LABELS: Record<string, string> = {
  open_long: 'AI 同意做多',
  open_short: 'AI 同意做空',
  hold: 'AI 观望',
  reject: 'AI 否决',
  none: '未进入 AI',
  '': '未进入 AI',
}

export function aiActionLabel(action: string | null | undefined): string {
  if (!action) return '未进入 AI'
  return AI_ACTION_LABELS[action] || action
}

export function isNoiseSignal(row: Pick<StreamSignal, 'decision' | 'score' | 'reject_reason'>): boolean {
  return (
    row.decision === 'flat' &&
    Number(row.score) === 0 &&
    String(row.reject_reason || '').includes('多策略无入场信号')
  )
}

export function signalReason(row: Pick<StreamSignal, 'decision' | 'reject_reason' | 'ai_reason'>): string {
  if (row.reject_reason) return row.reject_reason
  if (row.ai_reason) return row.ai_reason
  if (row.decision === 'opened') return '通过全部闸门并已开仓'
  if (row.decision === 'flat') return '无入场信号'
  return '—'
}

export interface ModelFeatureSummary {
  modelScore: number | null
  consensusX50: number | null
  directionStrength: number | null
  horizonBars: number | null
  stopBand: number[] | null
  signalReason: string
  factorVotes: [string, number][]
}

/** 从信号审计 features 中提取当前 NQ-Godkiller 模型摘要，缺失时返回 null 字段。 */
export function modelFeatureSummary(features: Record<string, any> | null | undefined): ModelFeatureSummary {
  const snapshot = features?.journal_snapshot || {}
  const score = snapshot.model_score ?? features?.quant_score ?? features?.model_score
  const consensus = snapshot.consensus_confidence_x50 ?? snapshot.expected_edge_bps
  const strength = snapshot.direction_strength ?? features?.model_direction_strength
  const horizon = snapshot.horizon_bars ?? features?.model_horizon_bars
  const stopBand = Array.isArray(snapshot.suggested_stop_atr_band)
    ? snapshot.suggested_stop_atr_band.map(Number).filter(Number.isFinite)
    : null
  const factorVotes = Object.entries(factorScores(features))
    .filter(([, value]) => Number.isFinite(value))
    .sort((left, right) => Math.abs(right[1]) - Math.abs(left[1])) as [string, number][]
  return {
    modelScore: Number.isFinite(Number(score)) ? Number(score) : null,
    consensusX50: Number.isFinite(Number(consensus)) ? Number(consensus) : null,
    directionStrength: Number.isFinite(Number(strength)) ? Number(strength) : null,
    horizonBars: Number.isFinite(Number(horizon)) ? Number(horizon) : null,
    stopBand: stopBand && stopBand.length ? stopBand : null,
    signalReason: String(features?.signal_reason || ''),
    factorVotes,
  }
}
