export interface SignatureEvidenceView {
  n: number | null
  loss_rate: number | null
  control_loss_rate: number | null
  lift_pp: number | null
  valid: boolean
  stale: boolean
  hasShadow: boolean
}

function finiteNumber(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

/** 影子证据在 API 里挂在 evidence.shadow 下；没有 shadow 时兼容旧的顶层字段。 */
export function evidenceOf(row: { evidence?: any }): SignatureEvidenceView {
  const evidence = row?.evidence && typeof row.evidence === 'object' ? row.evidence : {}
  const shadow = evidence.shadow && typeof evidence.shadow === 'object' ? evidence.shadow : null
  const source = shadow ?? evidence
  return {
    n: finiteNumber(source.n),
    loss_rate: finiteNumber(source.loss_rate),
    control_loss_rate: finiteNumber(source.control_loss_rate),
    lift_pp: finiteNumber(source.lift_pp),
    valid: source.valid === true,
    stale: Boolean(evidence.stale ?? source.stale ?? false),
    hasShadow: Boolean(shadow),
  }
}

export function scopeText(row: {
  scope_side?: string | null
  scope_regime?: string | null
  scope_symbol?: string | null
  scope_timeframe?: string | null
}): string {
  const parts: string[] = []
  const side = String(row?.scope_side || '').trim().toLowerCase()
  if (side) parts.push(side === 'long' ? '仅多' : side === 'short' ? '仅空' : side)
  const regime = String(row?.scope_regime || '').trim()
  if (regime) parts.push(regime)
  const symbol = String(row?.scope_symbol || '').trim()
  if (symbol) parts.push(symbol)
  const timeframe = String(row?.scope_timeframe || '').trim()
  if (timeframe) parts.push(timeframe)
  return parts.length ? parts.join(' · ') : '全部'
}

/** 一致率只统计至少一方命中的观察；双方都未命中不计入分母。 */
export function agreementText(stats: any): string {
  if (!stats) return '—'
  const total = Number(stats.total ?? 0)
  const comparable = Number(stats.comparable ?? 0)
  if (total <= 0) return '—'
  if (comparable <= 0) return '—（无可比样本）'
  const pct = stats.ai_agreement_pct
  const pctText =
    typeof pct === 'number' && Number.isFinite(pct)
      ? `${Number.isInteger(pct) ? pct.toFixed(0) : pct.toFixed(1)}%`
      : '—'
  return `${pctText}（${Number(stats.agreed ?? 0)}/${comparable} 条有命中）`
}

const STATUS_LABEL: Record<string, string> = {
  active: '生效',
  candidate: '候选',
  stale: '失效提示',
  paused: '已停用',
  retired: '已删除',
}

export interface HitRankItem {
  code: string
  hits: number
  name: string
  active: boolean
  statusLabel: string
}

export function hitRankItems(stats: any[] | null | undefined): HitRankItem[] {
  if (!Array.isArray(stats)) return []
  return stats.map((item) => {
    const status = String(item?.status || '')
    const active = item?.active !== undefined ? Boolean(item.active) : true
    return {
      code: String(item?.code || ''),
      hits: Number(item?.hits ?? 0),
      name: String(item?.name || ''),
      active,
      statusLabel: active ? '' : STATUS_LABEL[status] || status || '已停用',
    }
  })
}

/** 正在拦截实盘开仓、但影子证据未达有效性门槛的条目。 */
export function activeEvidenceWarning(
  rows: Array<{ code: string; status: string; enabled: boolean; evidence?: any }>,
): string[] {
  return rows
    .filter((row) => row.enabled && row.status === 'active' && !evidenceOf(row).valid)
    .map((row) => row.code)
}
