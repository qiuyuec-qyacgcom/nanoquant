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
      'strategy',
      'ai',
      'rl_exec',
      'symbol_scan',
      'risk',
      'data',
      'news',
      'evolution',
      'system',
      'public',
      'loss_signature',
      'backup',
      'security',
    ])
    expect(groupIds).toContain('evolution')
    expect(groupIds).not.toContain('journal')
    expect(groupIds).toContain('public')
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
      'max_positions',
      'trading_windows',
      'order_type',
      'timeframe',
      'exit_threshold',

      'trailing_pct',
      'partial_tp_at_r',
      'max_spread_bps',
      'entry_high_reverse_enabled',
      'entry_high_reverse_shadow',

      'margin_pct',
      'min_leverage',
      'max_leverage',
      'max_exposure_pct',
      'min_equity_usdt',
      'category_exposure_limit_pct',
      'auto_protect_external',
      'daily_loss_limit_pct',
      'max_drawdown_pct',
      'consecutive_loss_limit',
      'fee_rate_taker',
      'fee_rate_maker',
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


  it('自动换池分组覆盖六个字段', () => {
    const keys = [...explicitKeys('symbol_scan')].sort()
    expect(keys).toEqual([
      'enabled',
      'interval_hours',
      'market_limit',
      'min_depth_usd',
      'min_listing_days',
      'universe_retention_days',
    ])
  })

  it('风控不再提供默认杠杆，只保留上下限', () => {
    const risk = explicitKeys('risk')
    expect(risk.has('default_leverage')).toBe(false)
    expect(risk.has('min_leverage')).toBe(true)
    expect(risk.has('max_leverage')).toBe(true)
  })

  it('风控暴露本地杠杆规则参数', () => {
    const risk = explicitKeys('risk')
    expect(risk.has('local_leverage_base')).toBe(true)
    expect(risk.has('local_leverage_score_weight')).toBe(true)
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

  it('valid_bars 紧跟 K 线周期', () => {
    const basic = SETTINGS_SECTIONS.strategy.find((s) => s.title === '基础')
    const fields = basic?.fields || []
    expect(fields.slice(0, 2)).toEqual(['timeframe', 'valid_bars'])
  })

  it('止盈 ATR 倍数与败率特征门禁出现在策略页', () => {
    const filter = SETTINGS_SECTIONS.strategy.find((s) => s.title === '入场过滤')
    expect(filter?.fields).not.toContain('min_entry_rr')
    expect(explicitKeys('strategy').has('take_profit_atr_mult')).toBe(true)
    expect(explicitKeys('strategy').has('loss_signature')).toBe(true)
  })

  it('AI 复核分组覆盖复核与缓存开关', () => {
    const keys = [...explicitKeys('ai')]
    for (const key of [
      'enabled',
      'provider_id',

      'review_timeout_sec',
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

  it('自进化配置字段具备中文标签', () => {
    const evolution = GROUP_META.evolution
    expect(evolution, '自进化配置必须有显示元数据').toBeTruthy()
    const labels: Record<string, string> = {
      model_id: '自进化模型',
      reasoning_effort: '推理强度',
      thinking_timeout: '思考超时',
      analysis_depth: '分析深度',
      start_time: '复盘开始时间',
      scheduler_enabled: '定时复盘（默认关闭）',
      scheduler_interval_min: '定时复盘间隔（分钟）',
    }
    for (const [key, label] of Object.entries(labels)) {
      expect(evolution[key]?.label, key).toBe(label)
      expect(evolution[key]?.hint, key).toBeTruthy()
    }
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
