import { timeStr } from './format'

export interface FreshnessInfo {
  text: string
  ageText: string
  stale: boolean
}

/** 数据新鲜度：超过 24 小时没有新记录就标记过期，页面必须把截止时间摆出来。 */
export function freshnessInfo(latestTs: number, nowSec: number = Date.now() / 1000): FreshnessInfo {
  if (!latestTs || !Number.isFinite(latestTs)) {
    return { text: '暂无数据', ageText: '', stale: false }
  }
  const diff = Math.max(0, Math.floor(nowSec - latestTs))
  let ageText: string
  if (diff < 60) ageText = '刚刚'
  else if (diff < 3600) ageText = `${Math.floor(diff / 60)} 分钟前`
  else if (diff < 86400) ageText = `${Math.floor(diff / 3600)} 小时前`
  else ageText = `${Math.floor(diff / 86400)} 天前`
  return {
    text: `数据截止 ${timeStr(latestTs)}（${ageText}）`,
    ageText,
    stale: diff > 86400,
  }
}

/** 实际数据跨度：查询窗口（近 N 天）与真实有数据的范围是两回事。 */
export function spanText(earliestTs: number, latestTs: number): string {
  if (!earliestTs || !latestTs || !Number.isFinite(earliestTs) || !Number.isFinite(latestTs)) {
    return '—'
  }
  const diff = Math.max(0, latestTs - earliestTs)
  if (diff < 3600) return '1 天以内'
  if (diff < 86400) return `${Math.max(1, Math.round(diff / 3600))} 小时`
  return `${Math.max(1, Math.round(diff / 86400))} 天`
}
