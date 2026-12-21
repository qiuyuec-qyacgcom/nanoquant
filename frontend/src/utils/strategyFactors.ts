export interface StrategySource {
  title?: string
  url?: string
  kind?: string
}

export interface StrategyCatalogItem {
  id: string
  code: string
  name: string
  family: string
  version?: number
  enabled?: boolean
  weight?: number
  dynamic_weight?: number
  effective_weight?: number
  regimes?: string[]
  timeframes?: string[]
  direction?: string
  long_when?: string
  short_when?: string
  score?: string | null
  filters?: string[]
  tags?: string[]
  notes?: string
  compact?: string
  source?: StrategySource
  risk?: Record<string, number>
  news?: Record<string, unknown>
  stats?: Record<string, number>
}

export interface StrategyCatalogPayload {
  available: boolean
  error?: string | null
  mode?: string
  model_version?: string
  model_dir?: string | null
  strategy_root?: string | null
  counts?: { total?: number; enabled?: number; archived?: number }
  thresholds?: Record<string, number | string[]>
  unvalidated?: string[]
  neural?: {
    available?: boolean
    path?: string
    name?: string
    version?: string
    feature_count?: number
    features?: string[]
    labels?: string[]
    error?: string
    min_confidence?: number
    allowed_directions?: string[]
  }
  state?: {
    inference_scale?: number
    neural_scale?: number
    neural_paused_until?: number
    dynamic_weights?: Record<string, number>
    stats?: Record<string, Record<string, number>>
  }
  strategies?: StrategyCatalogItem[]
  archived?: StrategyCatalogItem[]
}

export interface FactorSignalRow {
  id?: number
  ts: number
  symbol: string
  direction?: string
  score?: number
  features?: Record<string, any> | null
  decision?: string
  reject_reason?: string
  ai_action?: string
  ai_reason?: string
  repeats?: number
  regime?: string
  strategy_type?: string
}

/** 从信号审计 features 中读取策略因子票（兼容元组数组与对象两种形态）。 */
export function factorScores(features: Record<string, any> | null | undefined): Record<string, number> {
  const source = features?.journal_snapshot?.factor_scores ?? features?.factor_scores
  const out: Record<string, number> = {}
  if (Array.isArray(source)) {
    for (const item of source) {
      if (!Array.isArray(item) || item.length < 2) continue
      const code = String(item[0] || '')
      const value = Number(item[1])
      if (code && Number.isFinite(value)) out[code] = value
    }
    return out
  }
  if (source && typeof source === 'object') {
    for (const [code, raw] of Object.entries(source)) {
      const value = Number(raw)
      if (code && Number.isFinite(value)) out[code] = value
    }
  }
  return out
}

/** 最新一轮（同一 ts）的信号行；空输入返回空数组。 */
export function latestRoundRows<T extends { ts: number }>(rows: T[]): T[] {
  if (!rows.length) return []
  const latest = Math.max(...rows.map((row) => Number(row.ts) || 0))
  return rows.filter((row) => (Number(row.ts) || 0) === latest)
}

export function latestRoundTime(rows: { ts: number }[]): number {
  return rows.length ? Math.max(...rows.map((row) => Number(row.ts) || 0)) : 0
}

/** 每个标的只保留最新一条信号，避免同一轮多阶段写入的 ts 秒差把同轮信号拆开。 */
export function latestPerSymbol<T extends { ts: number; symbol: string }>(rows: T[]): T[] {
  const latest = new Map<string, T>()
  for (const row of rows) {
    const symbol = String(row.symbol || '')
    if (!symbol) continue
    const previous = latest.get(symbol)
    if (!previous || (Number(row.ts) || 0) >= (Number(previous.ts) || 0)) {
      latest.set(symbol, row)
    }
  }
  return Array.from(latest.values()).sort((left, right) =>
    String(left.symbol).localeCompare(String(right.symbol)),
  )
}

export function formatFactorScore(score: number | null | undefined): string {
  if (score === null || score === undefined || !Number.isFinite(score)) return '—'
  if (Math.abs(score) < 1e-9) return '—'
  return `${score > 0 ? '+' : ''}${score.toFixed(2)}`
}

export function factorCellClass(score: number | null | undefined): string {
  if (score === null || score === undefined || !Number.isFinite(score) || Math.abs(score) < 1e-9) {
    return 'factor-cell flat'
  }
  const strength = Math.min(1, Math.abs(score))
  return `factor-cell ${score > 0 ? 'long' : 'short'} strength-${Math.max(1, Math.ceil(strength * 4))}`
}

const FAMILY_LABELS: Record<string, string> = {
  mean_reversion: '均值回归',
  flow: '订单流',
  news: '新闻情绪',
  stat_arb: '统计套利',
  cross_section: '截面',
  trend: '趋势',
  breakout: '突破',
  volatility: '波动率',
  carry: '资金费',
  reversal: '反转',
  composite: '综合',
}

export function familyLabel(family: string | null | undefined): string {
  if (!family) return '未分类'
  return FAMILY_LABELS[family] || family
}

const DIRECTION_LABELS: Record<string, string> = {
  both: '双向',
  long_only: '只多',
  short_only: '只空',
  flat_only: '观望',
}

export function directionModeLabel(mode: string | null | undefined): string {
  if (!mode) return '双向'
  return DIRECTION_LABELS[mode] || mode
}

export function regimeLabel(regimes: string[] | null | undefined): string {
  if (!regimes || !regimes.length || regimes.includes('all')) return '全部行情'
  return regimes.join(' / ')
}

const FEATURE_LABELS: Record<string, string> = {
  ret1: '1根收益',
  ret2: '2根收益',
  ret4: '4根收益',
  ret8: '8根收益',
  ret16: '16根收益',
  ret32: '32根收益',
  vol8: '8根波动',
  vol32: '32根波动',
  ema_gap: 'EMA 偏离',
  rsi: 'RSI',
  vol_ratio: '量比',
  range_pos: '区间位置',
  atr: 'ATR',
  taker_buy: '主动买占比',
  basis_bps: '基差(bp)',
  premium_bps: '溢价(bp)',
  funding_rate: '资金费率',
}

export function featureLabel(name: string): string {
  const prefix = name.match(/^(1h|4h|15m|30m)_(.+)$/)
  if (prefix) return FEATURE_LABELS[prefix[2]] || prefix[2]
  return FEATURE_LABELS[name] || name
}

export function featureGroups(names: string[] | null | undefined): { name: string; features: string[] }[] {
  const order = ['1h', '15m', '30m', '4h', 'macro']
  const groups: Record<string, string[]> = {}
  for (const raw of names || []) {
    const name = String(raw)
    const match = name.match(/^(1h|4h|15m|30m)_/)
    const key = match ? match[1] : 'macro'
    ;(groups[key] ||= []).push(name)
  }
  return order
    .filter((key) => groups[key]?.length)
    .map((key) => ({
      name: key === 'macro' ? '基差 / 资金费' : key,
      features: groups[key],
    }))
}

export function formatFeatureName(name: string): string {
  const prefix = name.match(/^(1h|4h|15m|30m)_(.+)$/)
  return prefix ? `${prefix[1]} · ${featureLabel(name)}` : featureLabel(name)
}
