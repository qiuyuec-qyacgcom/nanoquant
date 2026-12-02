/**
 * 参数配置里的时间类字段：交易时段、静默时段与复盘开始时间。
 *
 * 后端契约不变：
 * - 交易时段是字符串数组 "HH:MM-HH:MM"，"00:00-24:00" 表示全天；
 * - 静默时段是单个 "HH:MM-HH:MM"，空字符串表示不静默，支持跨夜；
 * - 复盘开始时间是 "YYYY-MM-DD HH:MM:SS"，空字符串表示不限制。
 *
 * 这里只做编辑态转换，避免组件里散落字符串拆装逻辑。
 */

export interface EditableTimeWindow {
  start: string
  /** 24:00 仅在 allDay 时使用 */
  end: string
  allDay: boolean
}

export interface EditableTimeRange {
  start: string
  end: string
}

const CLOCK_RE = /^([01]\d|2[0-3]):([0-5]\d)$/
const END_CLOCK_RE = /^(?:(?:[01]\d|2[0-3]):[0-5]\d|24:00)$/

export function isValidClock(value: string): boolean {
  return CLOCK_RE.test(value.trim())
}

export function isValidEndClock(value: string): boolean {
  return END_CLOCK_RE.test(value.trim())
}

/** "HH:MM" -> 分钟；24:00 记为 1440，非法返回 null */
export function clockMinutes(value: string): number | null {
  const text = value.trim()
  if (!isValidEndClock(text)) return null
  const [hour, minute] = text.split(':').map(Number)
  return hour * 60 + minute
}

/** 分钟 -> "HH:MM"，1440 -> "24:00" */
export function minutesClock(minutes: number): string {
  const safe = Math.min(1440, Math.max(0, Math.round(minutes)))
  const hour = Math.floor(safe / 60)
  const minute = safe % 60
  return `${String(hour).padStart(2, '0')}:${String(minute).padStart(2, '0')}`
}

/** 解析 "HH:MM-HH:MM"；格式不合法返回 null */
export function parseClockWindow(value: unknown): EditableTimeRange | null {
  if (typeof value !== 'string') return null
  const [start, end, extra] = value.split('-')
  if (extra !== undefined) return null
  if (!isValidClock(start || '') || !isValidEndClock(end || '')) return null
  return { start: start.trim(), end: end.trim() }
}

export function isAllDayWindow(value: unknown): boolean {
  const parsed = parseClockWindow(value)
  if (!parsed) return false
  return parsed.start === '00:00' && parsed.end === '24:00'
}

/** 交易时段数组 -> 编辑态；空数组按“全天开放”回显 */
export function parseTradingWindows(value: unknown): EditableTimeWindow[] {
  if (!Array.isArray(value) || !value.length) {
    return [{ start: '00:00', end: '24:00', allDay: true }]
  }
  const out: EditableTimeWindow[] = []
  for (const item of value) {
    const parsed = parseClockWindow(item)
    if (!parsed) continue
    const allDay = parsed.start === '00:00' && parsed.end === '24:00'
    out.push({
      start: parsed.start,
      // 非全天时 24:00 与 00:00 语义等价（到午夜），转成原生 time 控件可显示的值。
      end: allDay ? '24:00' : parsed.end === '24:00' ? '00:00' : parsed.end,
      allDay,
    })
  }
  return out.length ? out : [{ start: '00:00', end: '24:00', allDay: true }]
}

/** 编辑态 -> 交易时段数组；全天写回后端约定的 "00:00-24:00" */
export function serializeTradingWindows(windows: EditableTimeWindow[]): string[] {
  return windows.map((window) =>
    window.allDay ? '00:00-24:00' : `${window.start}-${window.end}`,
  )
}

/** 静默时段：空字符串返回 null，非法格式也返回 null */
export function parseQuietHours(value: unknown): EditableTimeRange | null {
  if (typeof value !== 'string' || !value.trim()) return null
  const parsed = parseClockWindow(value)
  if (!parsed) return null
  if (!isValidClock(parsed.start) || !isValidClock(parsed.end)) return null
  return { start: parsed.start, end: parsed.end }
}

/** 静默时段编辑态 -> 后端字符串；起止相同视为未设置 */
export function serializeQuietHours(range: EditableTimeRange | null): string {
  if (!range) return ''
  if (!isValidClock(range.start) || !isValidClock(range.end)) return ''
  if (range.start === range.end) return ''
  return `${range.start}-${range.end}`
}

/** 静默时段是否跨夜（如 23:00-07:00） */
export function isOvernightRange(range: EditableTimeRange | null): boolean {
  return Boolean(range && clockMinutes(range.start)! > clockMinutes(range.end)!)
}

/**
 * "YYYY-MM-DD HH:MM:SS" -> datetime-local 的 "YYYY-MM-DDTHH:MM:SS"。
 * 空值返回空串，交给浏览器显示占位。
 */
export function toDateTimeLocal(value: unknown): string {
  if (typeof value !== 'string') return ''
  const text = value.trim()
  if (!text) return ''
  let normalized = text.replace(' ', 'T')
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(normalized)) normalized += ':00'
  return normalized.slice(0, 19)
}

/** datetime-local -> 后端要求的 "YYYY-MM-DD HH:MM:SS" */
export function fromDateTimeLocal(value: unknown): string {
  if (typeof value !== 'string') return ''
  const text = value.trim()
  if (!text) return ''
  let normalized = text.replace('T', ' ')
  if (/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}$/.test(normalized)) normalized += ':00'
  return normalized.slice(0, 19)
}

/** 判断静默时段是否已配置且有效 */
export function quietHoursConfigured(value: unknown): boolean {
  const range = parseQuietHours(value)
  return Boolean(range && range.start !== range.end)
}

/** 字段值的简短展示，用于「默认值」与搜索预览 */
export function shortFieldValue(value: unknown): string {
  if (value === null || value === undefined || value === '') return '空'
  if (typeof value === 'boolean') return value ? '开' : '关'
  if (Array.isArray(value)) {
    if (!value.length) return '空'
    if (value.every((item) => typeof item !== 'object')) {
      const text = value.map(String).join(', ')
      return text.length > 36 ? `${text.slice(0, 36)}…` : text
    }
    return `${value.length} 项`
  }
  if (typeof value === 'object') return '…'
  const text = String(value)
  return text.length > 36 ? `${text.slice(0, 36)}…` : text
}