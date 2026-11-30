/** 参数集页的纯格式化：状态标签与 regime 中文。 */

const REGIME_LABELS: Record<string, string> = {
  trend: '趋势',
  range: '震荡',
  chaos: '混乱',
}

export function regimeLabel(regime: string | null | undefined): string {
  if (!regime) return '--'
  return REGIME_LABELS[regime] || regime
}


export function statusTag(status: string): { text: string; cls: string } {
  const map: Record<string, { text: string; cls: string }> = {
    active: { text: '生效中', cls: 'tag-long' },
    approved: { text: '已通过', cls: 'tag-blue' },
    candidate: { text: '候选', cls: 'tag-dim' },
    rejected: { text: '已拒绝', cls: 'tag-short' },
    retired: { text: '已退役', cls: 'tag-dim' },
    bootstrap: { text: '基线', cls: 'tag-blue' },
  }
  return map[status] || { text: status, cls: 'tag-dim' }
}

/** 手动启用只允许当前 regime；缺失 regime 时与后端一致回退 range。 */
export function canManuallyActivate(
  status: string,
  regime: string,
  currentRegime: string | null | undefined
): boolean {
  if (status !== 'approved' && status !== 'manual') return false
  return regime === (currentRegime || 'range')
}

/** 手动回滚只允许当前 regime 的 active 集；缺失 regime 时与后端一致回退 range。 */
export function canRollback(
  status: string,
  regime: string,
  currentRegime: string | null | undefined
): boolean {
  if (status !== 'active') return false
  return regime === (currentRegime || 'range')
}


export type KindLookup = (group: string, key: string) => string | undefined

/**
 * 保存前规范化数字字段：输入框清空、旧库脏值或手输字符串都可能残留 string，
 * 后端对 number 类型是严格校验的。这里能转就转成数字，转不了就返回具体字段，
 * 由页面提示中文名，而不是把「min_leverage 应为 number」直接甩给用户。
 */
export function normalizeNumericPayload(
  group: string,
  payload: Record<string, any>,
  baseline: Record<string, any>,
  kindOf: KindLookup,
): { ok: true; value: Record<string, any> } | { ok: false; key: string } {
  const value = { ...payload }
  for (const [key, current] of Object.entries(value)) {
    const numeric = kindOf(group, key) === 'number' || typeof baseline?.[key] === 'number'
    if (!numeric || typeof current === 'number') continue
    if (typeof current === 'string' && current.trim() !== '') {
      const parsed = Number(current)
      if (Number.isFinite(parsed)) {
        value[key] = parsed
        continue
      }
    }
    return { ok: false, key }
  }
  return { ok: true, value }
}