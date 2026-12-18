export type SettingCategory = 'trade' | 'system'

export interface SettingCategoryDef {
  id: SettingCategory
  label: string
}

export interface SettingGroup {
  id: string
  label: string
  hint: string
  category: SettingCategory
}

export interface SettingSection {
  title: string
  hint?: string
  fields: string[]
}

/** 参数页顶部两级分类：交易链路在前，数据与运维在后。 */
export const SETTING_CATEGORIES: readonly SettingCategoryDef[] = [
  { id: 'trade', label: '交易与开仓' },
  { id: 'system', label: '数据与运维' },
]

export const SETTINGS_GROUPS: readonly SettingGroup[] = [
  { id: 'engine', category: 'trade', label: '交易节奏与执行', hint: '扫描节奏、交易时段、最大持仓与下单方式' },
  { id: 'symbol_scan', category: 'trade', label: '自动换池', hint: '全市场扫描、TP 速度评分与上市/深度门槛' },
  { id: 'strategy', category: 'trade', label: '信号与开仓闸门', hint: '指标、行情准入、开仓保护、多策略与出场' },
  { id: 'ai', category: 'trade', label: 'AI 复核', hint: '复核开关、主模型、缓存、熔断与调用限制' },
  { id: 'risk', category: 'trade', label: '仓位与风控', hint: '保证金、杠杆、止损、熔断与执行成本' },
  { id: 'rl_exec', category: 'trade', label: '执行优化', hint: '只决定下单时机、限价偏移与拆单，不改方向/杠杆/止损止盈；默认关闭' },
  { id: 'news', category: 'trade', label: '资讯与开仓否决', hint: '1ms.news 实时资讯、情绪与负面否决' },
  { id: 'data', category: 'system', label: '交易所接入', hint: '网络、代理与 API 凭证' },
  { id: 'evolution', category: 'system', label: '自进化', hint: '平仓复盘与执行记录（心法/经验库已删除）' },
  { id: 'loss_signature', category: 'system', label: '败率归因', hint: '平仓后 AI 特征归因观察；开仓门禁在「信号与开仓闸门」' },
  { id: 'system', category: 'system', label: '通知与系统', hint: '告警、日志与数据保留' },
  { id: 'public', category: 'system', label: '公开站点', hint: '公开前台展示开关与文案' },
  { id: 'backup', category: 'system', label: '备份', hint: '保留与加密' },
  { id: 'security', category: 'system', label: '安全', hint: '登录与会话' },
]

export const SETTINGS_SECTIONS: Record<string, readonly SettingSection[]> = {
  engine: [

    { title: '扫描与持仓', hint: '最大持仓数为 1 时即单仓模式；达到上限后不再开新仓', fields: ['cycle_interval_sec', 'max_positions', 'max_symbols_per_cycle', 'scan_concurrency'] },
    { title: '交易时段', hint: '交易时段决定是否允许开仓', fields: ['trading_windows', 'timezone_offset'] },
    { title: '下单与保护', fields: ['order_type', 'recv_window_ms', 'close_on_halt'] },
  ],
  strategy: [
    {
      title: '信号周期与指标',
      hint: 'AI 特征快照与信号计算共用这些周期；EMA 快线必须短于慢线',
      fields: ['timeframe', 'ema_fast', 'ema_slow', 'rsi_period', 'atr_period', 'valid_bars'],
    },
    {
      title: '行情准入闸门',
      hint: '波动、量能、点差、资金费与数据完整性，任一项不达标都不开仓',
      fields: ['atr_pct_min', 'atr_pct_max', 'volume_ratio_min', 'min_24h_quote_volume', 'max_spread_bps', 'funding_veto_bps', 'max_data_gaps', 'data_stale_mult'],
    },
    {
      title: '开仓保护',
      hint: '高位追多、OI 暴增、大户持仓比与极端涨跌的温度计；命中后降杠杆或直接拒单',
      fields: ['entry_position_guard_enabled', 'entry_position_guard_pct', 'entry_position_guard_max_leverage', 'entry_extreme_move_pct', 'entry_chase_guard_enabled', 'entry_chase_range_pos', 'entry_chase_trend_pct', 'range_entry_edge', 'oi_surge_guard_enabled', 'oi_surge_4h_pct', 'top_ratio_guard_enabled', 'top_ratio_short_low_pct', 'top_ratio_short_high_pct', 'top_ratio_long_high_pct'],
    },
    {
      title: '方向集中度',
      hint: '不再使用 24h 涨跌或 regime 做方向门禁；已有同向持仓时，新同向候选按系数降分',
      fields: ['same_side_score_penalty'],
    },
    {
      title: '多策略独立评估',
      hint: '每条策略独立判断每个标的，同族去重后最高分胜出并进入风控与 AI 复核；可用 JSON 启停单条策略、调整阈值或冻结族（disabled_families）',
      fields: ['ensemble'],
    },
    {
      title: '败率特征门禁',
      hint: '硬门禁以「败率特征库」为准；本区只作为本地覆盖层，允许放宽阈值或停用单条，不能新增条目',
      fields: ['loss_signature'],
    },
    {
      title: '出场与保护',
      hint: '止盈与止损同源：TP 价差 = take_profit_atr_mult × ATR%，SL 价差 = risk.stop_distance_atr_mult × ATR%；时间阶梯止盈按保证金收益率随持仓时间递减；反转信号平仓也在本段',
      fields: [
        'take_profit_atr_mult',
        'trailing_pct',
        'trailing_arm_r',
        'stale_exit_hours',
        'max_hold_hours',
        'partial_tp_at_r',
        'partial_tp_ratio',
        'roi_table',
        'roi_min_r',
        'exit_threshold',
      ],
    },
    {
      title: '对冲双腿',
      hint: '盈利接近止盈时开反向对冲腿锁盈；亏损接近止损时按方案 B 开反向对冲腿，止盈放主仓止损价。双向模式独立持仓，单向模式改为 reduce-only 减仓',
      fields: [
        'profit_hedge_enabled',
        'profit_hedge_trigger_ratio',
        'profit_hedge_ratio',
        'loss_hedge_enabled',
        'loss_hedge_trigger_ratio',
        'loss_hedge_ratio',
        'loss_hedge_stop_r',
      ],
    },
    {
      title: '信号模型',
      hint: '统一信号层由独立模型进程输出方向、评分、交易计划与推理轨迹，作为候选与审计输入；模型版本在「AI 相关 → 信号模型」上传、构建、激活与回滚。',
      fields: [],
    },
  ],
  ai: [
    { title: '复核开关与主模型', fields: ['enabled', 'provider_id'] },
    { title: '复核行为', hint: 'gate=结论生效；shadow=只记录不执行；off=不调用 AI。AI 不可用/超时在 gate 下按 fail-closed 不开仓', fields: ['review_mode', 'use_invalidation_price', 'use_entry_price', 'review_budget_sec'] },
    { title: '复核缓存与并发', hint: '结论按标的+方向+评分桶缓存；复核按并发上限并行执行', fields: ['review_cache_ttl_sec', 'review_concurrency'] },
    { title: '供应商熔断', hint: '单个供应商连续失败达到阈值后暂停调用，避免反复打 503/超时', fields: ['circuit_breaker_failures', 'circuit_breaker_sec'] },
    { title: '调用限制', fields: ['max_calls_per_hour', 'timeout_sec', 'temperature'] },
    { title: '上下文注入', fields: ['inject_news'] },
    { title: '提示词档位', hint: '完整=14 根 K 线；瘦身=8 根，仅压缩注入上下文，不改 prompt 文本与输出上限', fields: ['prompt_profile'] },
  ],
  rl_exec: [
    {
      title: '开关与探索',
      hint: '只影响下单方式（市价/限价/等待/拆单）；关闭时完全走原执行逻辑，Q 表不参与',
      fields: ['enabled', 'epsilon'],
    },
    {
      title: '等待与学习',
      hint: '等待与拆单暂无执行器支持时自动退化为限价挂单/单笔；alpha/gamma 用于离线回放训练',
      fields: ['max_wait_ms', 'alpha', 'gamma'],
    },
  ],
  symbol_scan: [
    { title: '扫描与换池', fields: ['enabled', 'interval_hours', 'max_scan_symbols', 'target_pool_size'] },
    { title: '标的质量门槛', hint: '上市时间不足或盘口深度不够的标的不进入交易池', fields: ['min_listing_days', 'min_depth_usd'] },
    {
      title: 'TP 速度门槛',
      hint: '按真实 TP/SL 几何回放最近 K 线，优先选择中位止盈耗时更短的标的；达标候选不足时按速度补位',
      fields: [
        'min_resolved_samples',
        'min_tp_hits',
        'min_tp_hit_rate',
        'max_timeout_rate',
      ],
    },
    { title: '快照保留', fields: ['universe_retention_days'] },
  ],
  risk: [
    {
      title: '仓位与杠杆',
      hint: '单仓保证金 = 权益 × margin_pct% × 杠杆；杠杆由本地规则按 ATR% 与信号评分计算，并夹在上下限之间',
      fields: [
        'margin_pct',
        'trend_max_leverage',
        'trend_global_stop_mult',
        'min_leverage',
        'max_leverage',
        'local_leverage_base',
        'local_leverage_score_weight',
        'atr_leverage_enabled',
        'atr_leverage_buffer_pct',
        'atr_leverage_min',
        'atr_leverage_max',
      ],
    },
    {
      title: '仓位与频率约束',
      hint: '单笔/组合风险按止损距离压缩名义额；每日开仓上限按自然日限制新开仓笔数，三项 0 均为关闭',
      fields: ['max_trade_risk_pct', 'max_portfolio_risk_pct', 'max_daily_entries'],
    },
    {
      title: '净边际门禁',
      hint: '预期净边际 = 预期方向边际 − 往返手续费/滑点/点差 − 跨槽资金费；低于门槛的新开仓被拒绝并写入信号审计，0=关闭',
      fields: ['min_expected_net_edge_bps', 'estimated_slippage_bps'],
    },
    {
      title: '止损与盈亏比',
      hint: '开仓止损价差 = stop_distance_atr_mult × ATR%，与杠杆无关；止盈不得比止损更近',
      fields: ['stop_distance_atr_mult', 'min_reward_risk_ratio'],
    },
    {
      title: '资金止盈止损',
      hint: '0.5 秒快速风控按保证金收益率逐仓检查，命中立即整仓平仓；0=关闭',
      fields: ['global_stop_loss_pct', 'global_take_profit_pct'],
    },
    {
      title: 'ADL 防护',
      hint: '浮盈价格比例 × 有效杠杆达到阈值时主动减仓，避免高杠杆浮盈仓被自动减仓；冷却期内不重复触发',
      fields: ['adl_reduce_score_pct', 'adl_reduce_ratio', 'adl_reduce_cooldown_minutes'],
    },
    {
      title: '清算风控开关',
      hint: '原 LiquidationReversal 已降级：清算级联期间暂停开仓、滑点 ×倍数并对同向持仓主动降仓；无强平流时回测用 OI+价格代理模拟级联日',
      fields: [
        'liquidation_risk_enabled',
        'liquidation_cascade_min_usd',
        'liquidation_cascade_volume_ratio',
        'liquidation_cascade_ratio',
        'liquidation_cascade_slippage_mult',
        'liquidation_cascade_reduce_ratio',
        'liquidation_cascade_cooldown_minutes',
        'liquidation_cascade_oi_drop_pct',
        'liquidation_cascade_price_move_pct',
      ],
    },
    {
      title: '结算窗口',
      hint: '资金费结算前后盘口深度收缩时回避开仓，并把额外滑点计入成本',
      fields: ['settlement_avoid_minutes', 'settlement_extra_slippage_bps'],
    },
    {

      title: '熔断与冷却',
      hint: '触发后只锁新开仓，不强制平仓',
      fields: ['daily_loss_limit_pct', 'max_drawdown_pct', 'consecutive_loss_limit', 'cooldown_minutes', 'symbol_cooldown_minutes', 'range_cooldown_minutes'],
    },
    {
      title: '策略级奖罚',
      hint: '单个策略止损过多或近期平均亏损时只冷却该策略；触发后不强制平仓，其他策略照常开仓',
      fields: ['strategy_stop_loss_limit', 'strategy_stop_loss_window_minutes', 'strategy_low_profit_min_trades', 'strategy_low_profit_threshold', 'strategy_cooldown_minutes'],
    },
    {
      title: '高级风控',
      hint: '默认关闭或保持保守值；这些参数会实际参与仓位与保护判定',
      fields: [
        'min_equity_usdt',
        'tradfi_entry_enabled',
        'auto_protect_external',
      ],
    },
    {
      title: '执行成本',
      fields: ['min_notional_buffer', 'fee_rate_taker', 'fee_rate_maker', 'max_order_rtt_ms'],
    },
  ],
  data: [
    {
      title: '交易所网络',
      hint: '模拟盘走测试网，实盘走主网；API 凭证在上方单独维护',
      fields: ['demo_base_url', 'live_base_url', 'backup_base_urls', 'demo_backup_urls', 'proxy'],
    },
    {
      title: '行情缓存',
      hint: '只影响引擎内部取价与 API 权重，不改变对外行情接口',
      fields: ['kline_limit', 'ticker_ttl_sec', 'kline_ttl_sec', 'max_pool_size', 'keep_days'],
    },
    {
      title: '本地盘口',
      hint: 'WebSocket bookTicker 优先，关闭或过期时回退 REST',
      fields: ['book_ws_enabled', 'book_stale_ms'],
    },
  ],
  news: [
    { title: '资讯接入', fields: ['enabled', 'base_url', 'request_timeout_sec', 'poll_interval_sec', 'hours', 'limit', 'keep_days', 'realtime_enabled'] },
    { title: '开仓否决', hint: '1ms.news 利空且命中交易对时否决同向开多；API Key 在「AI 相关 → 资讯情绪」页配置', fields: ['veto_enabled', 'veto_window_min', 'veto_min_importance', 'veto_max_items'] },
  ],
  evolution: [
    { title: '开关与复盘', hint: '平仓后自动复盘写入 trades.reviewed/review_note；心法/经验库已整链删除', fields: ['enabled', 'review_on_close'] },
  ],
  system: [
    { title: '运行与日志', fields: ['log_level'] },
    { title: '数据保留', fields: ['event_retention_days', 'signal_retention_days', 'equity_retention_days'] },
    {
      title: '告警',
      hint: '引擎停摆、账户异常与连续止损等事件推送到 Webhook 或 Telegram',
      fields: [
        'alert_enabled',
        'alert_min_level',
        'alert_webhook_url',
        'alert_error_webhook_url',
        'alert_telegram_token',
        'alert_telegram_chat_id',
        'alert_cooldown_sec',
        'alert_quiet_hours',
        'alert_template',
        'alert_digest_enabled',
        'alert_digest_minutes',
      ],
    },
    {
      title: '安全与观测',
      hint: 'API 限频按 IP 计；健康检查与 /metrics 不计数',
      fields: ['api_rate_limit_per_min', 'metrics_enabled', 'risk_disclaimer_accepted'],
    },
  ],
  public: [
    { title: '站点信息', fields: ['site_enabled', 'site_title', 'site_tagline', 'hero_note'] },
    { title: '展示项', fields: ['show_engine_status', 'show_performance'] },
  ],
  loss_signature: [
    { title: '平仓后归因', hint: '只对亏损平仓触发；AI 只提取特征，命中判定由引擎完成；失败不阻断复盘', fields: ['observe_enabled', 'observe_daily_budget', 'observe_min_evidence_n', 'observe_cooldown_hours'] },
  ],
  backup: [{ title: '备份策略', fields: ['retention', 'encrypt', 'auto_daily', 'include_logs'] }],
  security: [{ title: '登录与会话', fields: ['username', 'require_login', 'session_ttl_hours', 'login_fail_limit', 'login_fail_window_sec'] }],
}

/** section 内显式展示的字段。目录失败时页面只允许显示这些字段。 */
export function explicitKeys(group: string): Set<string> {
  return new Set((SETTINGS_SECTIONS[group] || []).flatMap((section) => section.fields))
}

/** 目录失败时不回落到“显示全部”：只保留 section 显式字段。 */
export function visibleSettingKeys(
  group: string,
  keys: string[],
  skip: Set<string>,
  catalogFailed: boolean,
): string[] {
  const explicit = explicitKeys(group)
  return keys.filter((key) => !skip.has(key) && (!catalogFailed || explicit.has(key)))
}
