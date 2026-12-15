function fmtHitNumber(value: unknown): string {
  const num = typeof value === 'number' ? value : Number(value)
  if (!Number.isFinite(num)) return String(value ?? '')
  return String(Number(num.toFixed(4)))
}

/** 门禁命中：后端给的是 JSON 数组，这里渲染成可读标签。 */
export function gateHitText(hit: any): string {
  if (!hit) return ''
  if (typeof hit === 'string') return hit
  const code = String(hit.code || '').trim()
  const name = String(hit.name || hit.feature_key || '').trim()
  const hasValue = hit.value !== undefined && hit.value !== null
  const hasThreshold = hit.threshold !== undefined && hit.threshold !== null
  let relation = ''
  if (hasValue && hasThreshold) {
    const op =
      hit.operator === 'lt'
        ? '<'
        : hit.operator === 'gt'
          ? '>'
          : String(hit.op || hit.operator || '')
    relation = ` ${fmtHitNumber(hit.value)} ${op} ${fmtHitNumber(hit.threshold)}`.replace(/\s+/g, ' ')
  }
  const label = [code, name].filter(Boolean).join(' ')
  return `${label}${relation}`.trim()
}
