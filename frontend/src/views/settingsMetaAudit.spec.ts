import { describe, expect, it } from 'vitest'
import { SETTINGS_SECTIONS } from './settingsCatalog'
import { BASE_META, GROUP_META } from './settings/meta'

/**
 * 参数配置是排障入口，任何显式展示的字段都必须有中文标签和一句可执行说明；
 * 缺说明的字段往往也是「不知道怎么填」的来源，用测试把这条约束固定住。
 */
describe('参数配置字段说明', () => {
  it('每个显式字段都有中文标签和说明', () => {
    const missingLabel: string[] = []
    const missingHint: string[] = []
    for (const [group, sections] of Object.entries(SETTINGS_SECTIONS)) {
      for (const section of sections) {
        for (const key of section.fields) {
          const meta = GROUP_META[group]?.[key] || BASE_META[key]
          if (!meta?.label) missingLabel.push(`${group}.${key}`)
          if (!meta?.hint) missingHint.push(`${group}.${key}`)
        }
      }
    }
    expect(missingLabel, '缺少中文标签').toEqual([])
    expect(missingHint, '缺少字段说明').toEqual([])
  })

  it('时间字段使用专用选择控件而不是文本输入', () => {
    expect(BASE_META.trading_windows?.widget).toBe('time-windows')
    expect(BASE_META.alert_quiet_hours?.widget).toBe('time-range')
    expect(GROUP_META.evolution.start_time?.widget).toBe('datetime')
  })

  it('主模型字段保留在参数配置并改为模型下拉', () => {
    const ai = SETTINGS_SECTIONS.ai.flatMap((section) => section.fields)
    expect(ai).toContain('provider_id')
    expect(GROUP_META.ai.provider_id?.widget).toBe('model')
  })
})