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
})