import { describe, expect, it } from 'vitest'
import { explicitKeys, SETTINGS_GROUPS, SETTINGS_SECTIONS, visibleSettingKeys } from './settingsCatalog'
import { BASE_META, GROUP_META } from './settings/meta'

const groupIds = SETTINGS_GROUPS.map((group) => group.id)
const sectionKeys = Object.values(SETTINGS_SECTIONS)
  .flat()
  .flatMap((section) => section.fields)

describe('参数配置目录', () => {
  it('只保留量化系统常见的分组', () => {
    expect(groupIds).toEqual([
      'engine',
      'symbol_scan',
      'strategy',
      'ai',
      'risk',
      'rl_exec',
      'news',
      'data',
      'evolution',
      'loss_signature',
      'system',
      'public',
      'backup',
      'security',
    ])
    expect(groupIds).toContain('evolution')
    expect(groupIds).not.toContain('journal')
    expect(groupIds).toContain('public')
  })

  it('交易与开仓参数归入同一分类并排在前面', () => {
    const trade = SETTINGS_GROUPS.filter((group) => group.category === 'trade').map((group) => group.id)
    expect(trade).toEqual(['engine', 'symbol_scan', 'strategy', 'ai', 'risk', 'rl_exec', 'news'])
    expect(SETTINGS_GROUPS[0].category).toBe('trade')
  })

  it('交易执行不再展示运行开关及其三个参数', () => {
    const engineKeys = SETTINGS_SECTIONS.engine.flatMap((section) => section.fields)
    expect(SETTINGS_SECTIONS.engine.some((section) => section.title === '运行开关')).toBe(false)
    for (const key of ['enabled', 'mode', 'isolated']) {
      expect(engineKeys, key).not.toContain(key)
    }
  })

  it('不再暴露研究实验与内部调参字段', () => {
    const removed = [
      'weight_trend',
      'weight_momentum',
      'weight_volume',
      'weight_funding',
      'weight_oi',

      'adx_filter',
      'adx_min',
      'mr_window',
      'mr_z_entry',
      'mr_min_risk_reward',
      'mr_block_in_trend',
      'mr_trend_gap_pct',
      'rsi_adaptive',
      'adx_period',
    ]
    for (const key of removed) {
      expect(sectionKeys, key).not.toContain(key)
    }
  })

  it('RL 执行分组只暴露执行层参数', () => {
    const sections = SETTINGS_SECTIONS.rl_exec
    expect(sections, 'RL 执行参数必须可配置').toBeTruthy()
    expect(sections.flatMap((section) => section.fields)).toEqual([
      'enabled',
      'epsilon',
      'max_wait_ms',
      'alpha',
      'gamma',
    ])
  })

  it('策略分组展示当前唯一信号模型', () => {
    const model = SETTINGS_SECTIONS.strategy.find((section) => section.title.includes('信号模型'))
    expect(model, '策略页必须能直接看到当前信号模型，便于排查').toBeTruthy()
    expect(model?.hint).toContain('统一信号层')
    expect(model?.fields).toEqual([])
  })

  it('策略分组不再展示均值回归参数', () => {
    const section = SETTINGS_SECTIONS.strategy.find((s) => s.title.includes('均值回归'))
    expect(section).toBeUndefined()
  })

  it('保留实盘常用参数', () => {
    const required = [
      'cycle_interval_sec',
      'trading_windows',
      'order_type',
      'timeframe',
      'exit_threshold',

      'trailing_pct',
      'partial_tp_at_r',
      'roi_table',
      'roi_min_r',

      'min_leverage',
      'max_leverage',
      'daily_loss_limit_pct',
      'live_base_url',
      'proxy',

      'alert_enabled',
      'alert_webhook_url',
      'retention',
      'session_ttl_hours',
    ]
    for (const key of required) {
      expect(sectionKeys, key).toContain(key)
    }
  })

  it('分组字段不重复', () => {
    for (const [group, sections] of Object.entries(SETTINGS_SECTIONS)) {
      const keys = sections.flatMap((section) => section.fields)
      expect(new Set(keys).size, group).toBe(keys.length)
    }
  })


  it('自动换池分组覆盖全市场扫描与速度门槛字段', () => {
    const keys = [...explicitKeys('symbol_scan')].sort()
    expect(keys).toEqual([
      'enabled',
      'interval_hours',
      'max_scan_symbols',
      'max_timeout_rate',
      'min_depth_usd',
      'min_listing_days',
      'min_resolved_samples',
      'min_tp_hit_rate',
      'min_tp_hits',
      'target_pool_size',
      'universe_retention_days',
    ])
  })

  it('风控不再提供默认杠杆，只保留上下限', () => {
    const risk = explicitKeys('risk')
    expect(risk.has('default_leverage')).toBe(false)
    expect(risk.has('min_leverage')).toBe(true)
    expect(risk.has('max_leverage')).toBe(true)
  })

  it('风控组只保留 AstraQuant 口径的字段', () => {
    expect([...explicitKeys('risk')].sort()).toEqual([
      'daily_loss_limit_pct',
      'margin_pct',
      'max_leverage',
      'max_portfolio_risk_pct',
      'max_trade_risk_pct',
      'min_leverage',
      'min_reward_risk_ratio',
      'stop_distance_atr_mult',
      'symbol_cooldown_minutes',
    ])
  })

  it('风控只暴露单笔/组合风险预算，不再暴露每日开仓上限', () => {
    const risk = explicitKeys('risk')
    expect(risk.has('max_trade_risk_pct')).toBe(true)
    expect(risk.has('max_portfolio_risk_pct')).toBe(true)
    expect(risk.has('max_daily_entries')).toBe(false)
  })

  it('风控不再暴露本地杠杆规则参数', () => {
    const risk = explicitKeys('risk')
    expect(risk.has('local_leverage_base')).toBe(false)
    expect(risk.has('local_leverage_score_weight')).toBe(false)
    expect(risk.has('local_leverage_vol_target')).toBe(false)
  })

  it('不再导出前端写死的隐藏清单', async () => {
    const catalog = await import('./settingsCatalog')
    expect('HIDDEN_BY_GROUP' in catalog).toBe(false)
    expect('HIDDEN_SETTINGS' in catalog).toBe(false)
  })

  it('目录失败时只显示 section 显式字段', () => {
    const keys = visibleSettingKeys('strategy', ['legacy_key', 'exit_threshold', 'timeframe'], new Set(), true)
    expect(keys).toEqual(['exit_threshold', 'timeframe'])
    expect(explicitKeys('strategy').has('legacy_key')).toBe(false)
  })

  it('目录正常时保留 section 之外的字段', () => {
    const keys = visibleSettingKeys('strategy', ['ema_fast', 'exit_threshold'], new Set(), false)
    expect(keys).toEqual(['ema_fast', 'exit_threshold'])
  })

  it('信号周期与指标集中在一段', () => {
    const section = SETTINGS_SECTIONS.strategy.find((s) => s.title === '信号周期与指标')
    expect(section?.fields).toEqual([
      'timeframe',
      'ema_fast',
      'ema_slow',
      'rsi_period',
      'atr_period',
      'valid_bars',
    ])
  })

  it('指标周期与扫描闸门重新可配置', () => {
    const keys = explicitKeys('strategy')
    for (const key of [
      'ema_fast', 'ema_slow', 'rsi_period', 'atr_period', 'valid_bars',
      'min_24h_quote_volume', 'max_spread_pct', 'max_data_gaps', 'data_stale_mult',
    ]) {
      expect(keys.has(key), key).toBe(true)
    }
  })

  it('止盈 ATR 倍数与败率特征门禁出现在策略页', () => {
    const filter = SETTINGS_SECTIONS.strategy.find((s) => s.title === '行情准入闸门')
    expect(filter?.fields).not.toContain('min_entry_rr')
    expect(explicitKeys('strategy').has('take_profit_atr_mult')).toBe(true)
    expect(explicitKeys('strategy').has('loss_signature')).toBe(true)
  })

  it('AI 复核分组覆盖复核与缓存开关', () => {
    const keys = [...explicitKeys('ai')]
    for (const key of [
      'enabled',
      'provider_id',

      'review_budget_sec',
      'review_cache_ttl_sec',
      'review_concurrency',

      'circuit_breaker_failures',
      'circuit_breaker_sec',
      'prompt_profile',
    ]) {
      expect(keys, key).toContain(key)
    }
    expect(keys).not.toContain('fail_open_scale')
    expect(keys).not.toContain('high_score_threshold')
    expect(keys).not.toContain('low_score_threshold')
    expect(keys).not.toContain('allow_param_tuning')
  })

  it('AI 决策配置不再展示决策模式和多席位议会', () => {
    const keys = [...explicitKeys('ai')]
    expect(keys).not.toContain('mode')
    expect(keys).not.toContain('personas')
    expect(keys).toContain('provider_id')
  })

  it('AI 复核不再展示月度费用预算', () => {
    const keys = [...explicitKeys('ai')]
    expect(keys).not.toContain('monthly_budget_usd')
  })

  it('所有显式参数都有显示标签', () => {
    for (const group of groupIds) {
      for (const key of explicitKeys(group)) {
        const label = GROUP_META[group]?.[key]?.label || BASE_META[key]?.label || ''
        expect(label, `${group}.${key} 缺少显示标签`).toBeTruthy()
      }
    }
  })
})
