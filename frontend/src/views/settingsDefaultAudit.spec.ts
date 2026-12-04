import { describe, expect, it } from 'vitest'
import defaults from '../../../rust/nanoquant/src/default_settings.json'
import { BASE_META, GROUP_META } from './settings/meta'

/** 不在参数表单渲染、只由其它入口或后端维护的字段。 */
const HIDDEN = new Set([
  'engine.enabled',
  'engine.mode',
  'engine.isolated',
  'engine.symbols',
  'ai.fallback_provider_ids',
  'ai.provider_order_mode',
  'ai.model_id',
  'evolution.model_id',
  'security.password_hash',
  'security.token_version',
  'security.password_is_default',
  'data.demo_api_key_enc',
  'data.demo_api_secret_enc',
  'data.live_api_key_enc',
  'data.live_api_secret_enc',
  'news.api_key_enc',
  'backup.last_run_ts',
])

describe('默认参数元数据', () => {
  it('每个会在表单出现的默认字段都有中文标签与说明', () => {
    const missing: string[] = []
    for (const [group, config] of Object.entries(defaults as Record<string, Record<string, unknown>>)) {
      for (const key of Object.keys(config)) {
        if (HIDDEN.has(`${group}.${key}`)) continue
        const meta = GROUP_META[group]?.[key] || BASE_META[key]
        if (!meta?.label || !meta?.hint) missing.push(`${group}.${key}`)
      }
    }
    expect(missing, '缺少中文标签或说明').toEqual([])
  })

  it('元数据不能残留默认配置中不存在的字段', () => {
    const collectKeys = (obj: Record<string, unknown>, out = new Set<string>()) => {
      for (const [key, value] of Object.entries(obj)) {
        out.add(key)
        if (value && typeof value === 'object' && !Array.isArray(value)) {
          collectKeys(value as Record<string, unknown>, out)
        }
      }
      return out
    }
    const allDefaults = new Set<string>()
    for (const config of Object.values(defaults as Record<string, Record<string, unknown>>)) {
      collectKeys(config, allDefaults)
    }
    const stale: string[] = []
    for (const key of Object.keys(BASE_META)) {
      if (!allDefaults.has(key)) stale.push(`BASE_META.${key}`)
    }
    for (const [group, keys] of Object.entries(GROUP_META)) {
      const known = collectKeys(
        ((defaults as Record<string, Record<string, unknown>>)[group] || {}) as Record<string, unknown>,
      )
      for (const key of Object.keys(keys)) {
        if (!known.has(key)) stale.push(`GROUP_META.${group}.${key}`)
      }
    }
    expect(stale, '这些标签已无对应默认参数，应删除').toEqual([])
  })
})