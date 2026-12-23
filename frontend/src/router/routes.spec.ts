import { describe, expect, it } from 'vitest'
import type { RouteRecordRaw } from 'vue-router'
import { WORKSPACES, workspaceHome } from '../workspaces'
import { routes } from './routes'

/**
 * 单测只做结构校验，不实例化 router / 不加载 .vue 组件：
 * 真实页面渲染走 Playwright e2e。
 */
const admin = routes.find((route) => route.path === '/admin')
const children: readonly RouteRecordRaw[] = admin?.children || []

function child(segment: string): RouteRecordRaw | undefined {
  return children.find((route) => route.path === segment)
}

function redirectTarget(segment: string, query: Record<string, string> = {}, hash = '') {
  const record = child(segment)
  expect(record, `缺少路由 ${segment}`).toBeTruthy()
  const redirect = record?.redirect
  expect(typeof redirect, `${segment} 必须是重定向`).toBe('function')
  return (redirect as (to: { query: Record<string, string>; hash: string }) => unknown)({
    query,
    hash,
  })
}

describe('后台工作区路由', () => {
  it('每个工作区页签都挂在对应工作区下且路由名一致', () => {
    for (const workspace of WORKSPACES) {
      const record = child(workspace.id)
      expect(record?.meta?.workspace, workspace.id).toBe(workspace.id)
      const home = record?.children?.find((item) => item.path === '')
      expect(home?.redirect, `${workspace.id} 默认落点`).toBe(workspaceHome(workspace))
      for (const tab of workspace.tabs) {
        const segment = tab.path.slice(`${workspace.root}/`.length)
        const matched = record?.children?.find((item) => item.path === segment)
        expect(matched?.name, tab.path).toBe(tab.name)
      }
    }
  })

  it('旧地址兼容跳转保留 query 与 hash', () => {
    expect(redirectTarget('strategy', { group: 'engine' }, '#risk')).toEqual({
      path: '/admin/settings/params',
      query: { group: 'engine' },
      hash: '#risk',
    })
  })

  it('全部旧地址都有有效落点，已删除页面统一指向现存页', () => {
    const expected: Record<string, string> = {
      dashboard: '/admin/overview/dashboard',
      system: '/admin/overview/system',
      onboarding: '/admin/overview/onboarding',
      symbols: '/admin/trading/symbols',
      signals: '/admin/trading/decision-stream',
      news: '/admin/research/news',
      'ai/models': '/admin/models/exit-model',
      'ai/exit-model': '/admin/models/exit-model',
      'ai/shadow': '/admin/models/exit-model',
      'ai/signal-model': '/admin/models/exit-model',
      'ai/model-reasoning': '/admin/models/exit-model',
      'ai/model-evolution': '/admin/models/exit-model',
      'research/backtest': '/admin/overview/dashboard',
      'research/strategy-factors': '/admin/research/strategy-factors',
      'research/strategies': '/admin/research/strategy-factors',
      strategy: '/admin/settings/params',
      strategies: '/admin/research/strategy-factors',
      backtest: '/admin/overview/dashboard',
      backup: '/admin/settings/backup',
      'dead-letters': '/admin/settings/dead-letters',
    }
    for (const [segment, target] of Object.entries(expected)) {
      expect(redirectTarget(segment), segment).toEqual({ path: target, query: {}, hash: '' })
    }
  })
})
