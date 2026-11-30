export const EVOLVED_STATUS_SET = new Set([
  'CHANGED',
  'EVOLVED',
  'ADD',
  'REVISE',
  'INVALIDATE',
  'UPDATED',
])

export type EvolutionCategory = 'EVOLVED' | 'NO_CHANGE' | 'RUNNING' | 'FAILED' | 'UNKNOWN' | 'EMPTY'

export interface EvolutionStatusResolved {
  key: string
  category: EvolutionCategory
  hudClass: string
  hudTextClass: string
  adminBadgeClass: string
}

export function resolveEvolutionStatus(rawStatus?: unknown, rawError?: unknown): EvolutionStatusResolved {
  const key = String(rawStatus || '').trim().toUpperCase()
  const errorStr = String(rawError || '').trim()
  const hasError = Boolean(errorStr) || key === 'FAILED'

  if (hasError) {
    return {
      key,
      category: 'FAILED',
      hudClass: 'tag-short',
      hudTextClass: 'down',
      adminBadgeClass: 'tag-short',
    }
  }

  if (EVOLVED_STATUS_SET.has(key)) {
    return {
      key,
      category: 'EVOLVED',
      hudClass: 'tag-long',
      hudTextClass: 'up',
      adminBadgeClass: key === 'INVALIDATE' ? 'tag-warn' : 'tag-long',
    }
  }

  if (key === 'NO_CHANGE') {
    return {
      key,
      category: 'NO_CHANGE',
      hudClass: 'tag-dim',
      hudTextClass: 'muted',
      adminBadgeClass: 'tag-dim',
    }
  }

  if (key === 'RUNNING') {
    return {
      key,
      category: 'RUNNING',
      hudClass: 'tag-warn',
      hudTextClass: 'warn',
      adminBadgeClass: 'tag-warn',
    }
  }

  if (key) {
    return {
      key,
      category: 'UNKNOWN',
      hudClass: 'tag-dim',
      hudTextClass: 'muted',
      adminBadgeClass: 'tag-dim',
    }
  }

  return {
    key: '',
    category: 'EMPTY',
    hudClass: '',
    hudTextClass: 'muted',
    adminBadgeClass: 'tag-dim',
  }
}