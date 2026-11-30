const BASE = '/api/v1'
const TOKEN_KEY = 'nq_token'
const MUST_CHANGE_KEY = 'nq_must_change_pwd'

export function getToken(): string {
  return localStorage.getItem(TOKEN_KEY) || ''
}

export function setToken(token: string) {
  if (token) localStorage.setItem(TOKEN_KEY, token)
  else localStorage.removeItem(TOKEN_KEY)
}

/** 是否仍在使用出厂密码：为真时后台只放行改密，其余接口都会 403。 */
export function getMustChangePassword(): boolean {
  return localStorage.getItem(MUST_CHANGE_KEY) === '1'
}

export function setMustChangePassword(flag: boolean) {
  if (flag) localStorage.setItem(MUST_CHANGE_KEY, '1')
  else localStorage.removeItem(MUST_CHANGE_KEY)
}

export class ApiError extends Error {
  status: number
  payload: any
  constructor(status: number, message: string, payload: any = null) {
    super(message)
    this.status = status
    this.payload = payload
  }
}

function detailOf(payload: any): string {
  const detail = payload?.detail
  if (!detail) return '请求失败'
  if (typeof detail === 'string') return detail
  if (Array.isArray(detail)) {
    return detail
      .map((d: any) => {
        const loc = Array.isArray(d.loc) ? d.loc.slice(1).join('.') : ''
        return `${loc ? loc + ': ' : ''}${d.msg || ''}`
      })
      .join('; ')
  }
  return JSON.stringify(detail)
}

export async function api<T = any>(path: string, init: RequestInit = {}, timeoutMs = 0): Promise<T> {
  const headers: Record<string, string> = { 'Content-Type': 'application/json', ...(init.headers as any) }
  const token = getToken()
  if (token) headers.Authorization = `Bearer ${token}`
  // 交易所相关操作可能卡在网络超时上：调用方可显式给一个上限，避免按钮一直转圈
  const ctrl = timeoutMs > 0 ? new AbortController() : null
  const timer = ctrl ? window.setTimeout(() => ctrl!.abort(), timeoutMs) : null
  let res: Response
  try {
    res = await fetch(`${BASE}${path}`, {
      ...init,
      headers,
      ...(ctrl ? { signal: ctrl.signal } : {}),
    })
  } catch (err: any) {
    if (ctrl?.signal.aborted) {
      throw new ApiError(0, `请求超时（${Math.round(timeoutMs / 1000)}s）：交易所响应过慢，请检查网络后重试`, null)
    }
    throw new ApiError(0, `网络错误: ${err?.message || '无法连接后端'}`, null)
  } finally {
    if (timer !== null) window.clearTimeout(timer)
  }
  if (res.status === 401) {
    setToken('')
    if (!location.pathname.startsWith('/login')) location.hash = '#/login'
    throw new ApiError(401, '登录已失效', null)
  }
  const text = await res.text()
  const payload = text ? safeJson(text) : null
  if (res.status === 403 && payload?.code === 'password_change_required') {
    // 后端拦下来说明仍是出厂密码：把标记记下来并把人送到改密页，
    // 否则用户只会看到一串莫名其妙的"请求失败"
    setMustChangePassword(true)
    if (!location.hash.startsWith('#/admin/settings/params')) location.hash = '#/admin/settings/params'
    throw new ApiError(403, detailOf(payload), payload)
  }
  if (!res.ok) throw new ApiError(res.status, detailOf(payload), payload)
  return payload as T
}

function safeJson(text: string) {
  try {
    return JSON.parse(text)
  } catch {
    return { detail: text.slice(0, 200) }
  }
}

export const http = {
  get: <T = any>(path: string, timeoutMs = 0) => api<T>(path, {}, timeoutMs),
  post: <T = any>(path: string, body?: any, timeoutMs = 0) =>
    api<T>(path, { method: 'POST', body: body === undefined ? undefined : JSON.stringify(body) }, timeoutMs),
  put: <T = any>(path: string, body?: any) => api<T>(path, { method: 'PUT', body: JSON.stringify(body ?? {}) }),
  patch: <T = any>(path: string, body?: any) => api<T>(path, { method: 'PATCH', body: JSON.stringify(body ?? {}) }),
  del: <T = any>(path: string, body?: any) =>
    api<T>(path, { method: 'DELETE', body: body === undefined ? undefined : JSON.stringify(body) }),
}

export function wsUrl(): string {
  // token 不进 URL：会留在 uvicorn access log、反向代理日志和浏览器历史里。
  // 改为连接后首帧发送 {"type":"auth","token":...}，见 ShellLayout / KlineBoard。
  const proto = location.protocol === 'https:' ? 'wss' : 'ws'
  return `${proto}://${location.host}/api/v1/ws`
}
