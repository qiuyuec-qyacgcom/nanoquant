import type { FieldMeta } from './types'

//: 面向普通用户的白话说明：覆盖原始技术描述（仅影响展示）
export const PLAIN_HINTS: Record<string, string> = {
  cycle_interval_sec: '多久扫描一次行情；15 秒以上，间隔越短越耗交易所额度',
  max_symbols_per_cycle: '每轮最多检查几个标的（按标的池顺序）',
  scan_concurrency: '同时拉几路 K 线；只影响信号新旧，不增加请求数',
  local_leverage_base: '波动与评分都中性时的杠杆；实际值再按 ATR 与评分加减并夹在上下限内',
  local_leverage_score_weight: '评分每高出中性值 1.0 就多加这么多倍杠杆；0=评分不影响杠杆',
  daily_loss_limit_pct: '当天亏到这个比例就停止开新仓',
  max_drawdown_pct: '权益从最高点回撤到这个比例就停机',

  trailing_pct: '价格从浮盈高点回撤这么多就离场（与杠杆无关）；0=关闭',
  partial_tp_at_r: '浮盈达到初始止损距离的几倍时，先平掉一部分仓位；0=关闭',
  partial_tp_ratio: '部分止盈先平掉几成仓位（0.5 = 平一半）',
  roi_table: '按保证金收益率自动平仓：每档填「持仓分钟 + 保证金赚到百分之几就全平」，清空=关闭',
  min_notional_buffer: '交易所最小下单额的倍数，防止下单被拒',
  fee_rate_taker: '吃单手续费率，0.0005 = 0.05%',
  fee_rate_maker: '挂单手续费率，0.0002 = 0.02%',
}

export const BASE_META: Record<string, FieldMeta> = {

  auto_protect_external: {
    label: '自动补挂保护单',
    hint: '发现没有止损/止盈的外部（手动）仓位时，自动按 ATR 挂保护单；默认关，先告警由人决定更稳',
  },
  enabled: { label: '启用', hint: '关闭后该模块不参与运行' },
  cycle_interval_sec: {
    label: '轮询间隔',
    unit: '秒',
    hint: '最小 15 秒；策略跑 15m K 线，更快只会增加 REST 权重与信号表写入，不会更灵敏',
    min: 15,
  },
  max_symbols_per_cycle: { label: '每轮扫描标的', unit: '个', hint: '按信号分从标的池取前 N 个' },
  max_positions: {
    label: '最大持仓数',
    unit: '个',
    hint: '同时允许持有的最大仓位数；1=单仓模式，达到上限后不再开新仓',
    min: 1,
    max: 10,
  },
  scan_concurrency: { label: '扫描并发', unit: '路', hint: '串行时 12 个标的约 2.2s；并发只降延迟，不增加权重' },
  trading_windows: {
    label: '交易时段',
    widget: 'time-windows',
    hint: '只在时段内开新仓，持仓管理不受限；勾选「全天」即 00:00-24:00，支持跨夜与多段',
  },
  loss_signature: {
    label: '败率特征门禁',
    widget: 'json',
    hint: '硬门禁以「败率特征库」为准；本区只作为本地覆盖层，允许放宽阈值或停用单条，不能新增条目',
  },
  ensemble: {
    label: '多策略独立评估',
    widget: 'json',
    hint: '每条策略独立判断每个标的，同族去重后最高分胜出并进入风控与 AI 复核；分数只用于同轮排序，不再作为开仓门槛；可分别启停与调阈值；JSON 中可配置 disabled_families 数组冻结族（momentum / breakout / mean_reversion / relative_value / carry / flow）',
  },
  take_profit_atr_mult: {
    label: '止盈 ATR 倍数',
    unit: '×',
    hint: '止盈价差 = 该倍数 × ATR%，与杠杆无关；默认 2.5，与止损同源',
  },
  observe_enabled: {
    label: '归因观察开关',
    hint: '开启后每笔亏损平仓在预算与去重允许时调用 AI 提取结构化特征；失败只记录不阻断',
  },
  observe_daily_budget: {
    label: '每日归因预算',
    unit: '次',
    hint: '每天最多调用多少次 AI 归因；0=不限制',
  },
  observe_min_evidence_n: {
    label: '候选最少样本',
    unit: '条',
    hint: '同一新判据累计多少条亏损观察后才提示候选达到证据门槛',
  },
  observe_cooldown_hours: {
    label: '同标的同向去重',
    unit: '小时',
    hint: '同一 symbol+方向在窗口内只归因一次；0=不去重',
  },
  timezone_offset: { label: '时区偏移', unit: '小时', hint: '交易时段所用时区，中国为 +8；仅此一处生效' },
  order_type: {
    label: '下单类型',
    widget: 'seg',
    options: [
      ['market', '市价'],
      ['limit_post_only', '只做 Maker'],
    ],
    hint: '市价优先成交；只做 Maker 挂单失败即放弃，省手续费',
  },
  recv_window_ms: { label: '签名有效窗口', unit: 'ms', hint: '建议 5000，系统时钟漂移时调大' },
  close_on_halt: { label: '熔断时平仓', hint: '关闭则只锁新开仓，不动已有持仓' },

  tradfi_entry_enabled: {
    label: '允许 TradFi 开仓',
    hint: '股票/商品类永续开关；关闭时只交易加密标的，换池扫描也会把 TradFi 替换掉；开启时最多占整池 1/3',
  },

  min_leverage: {
    label: '杠杆下限', unit: 'x', min: 1,
    hint: '本地杠杆规则的下限：算出的杠杆低于该值会抬到此处',
  },
  margin_pct: {
    label: '单仓保证金比例',
    unit: '%',
    min: 1,
    max: 100,
    hint: '每笔开仓占用权益的比例；名义额 = 权益 × 该比例 × 杠杆，并受可用余额约束',
  },
  max_trade_risk_pct: {
    label: '单笔风险预算',
    unit: '%',
    min: 0,
    max: 100,
    hint: '单笔开仓的风险上限 = 权益 × 该比例，按实盘止损距离反推名义额上限；0 = 关闭',
  },
  max_portfolio_risk_pct: {
    label: '组合风险预算',
    unit: '%',
    min: 0,
    max: 100,
    hint: '在途仓位合计风险上限 = 权益 × 该比例，超出部分不再开新仓；0 = 关闭',
  },
  max_daily_entries: {
    label: '每日开仓上限',
    unit: '笔',
    min: 0,
    max: 200,
    hint: '每个自然日（按引擎时区）最多新开的仓位数，独立于 max_positions 的持仓槽位；失败/撤单不计，0 = 关闭',
  },
  min_expected_net_edge_bps: {
    label: '净边际门槛',
    unit: 'bps',
    min: 0,
    max: 100,
    hint: '预期方向边际扣除往返手续费、滑点、点差与跨槽资金费后的净边际低于该值时不开仓；0 = 关闭',
  },
  estimated_slippage_bps: {
    label: '预估单边滑点',
    unit: 'bps',
    min: 0,
    max: 100,
    hint: '实盘净边际估算使用的单边滑点假设，只影响门槛审计，不改变实际下单价格',
  },
  liquidation_risk_enabled: {
    label: '清算级联风控',
    hint: '清算级联期间暂停该标的新开仓、滑点按倍数惩罚并对同向持仓主动降仓',
  },
  liquidation_cascade_min_usd: {
    label: '级联强平金额下限',
    unit: 'USDT',
    min: 0,
    max: 100000000,
    hint: '5 分钟单边强平金额超过该值才视为级联；与 24h 成交额折算门槛取较大值',
  },
  liquidation_cascade_volume_ratio: {
    label: '级联成交额折算比例',
    unit: '比例',
    min: 0,
    max: 5,
    hint: '阈值 = max(强平金额下限, 24h 成交额 / 288 × 该比例)，避免小币噪声；0=只用下限',
  },
  liquidation_cascade_ratio: {
    label: '级联方向强平倍数',
    unit: '×',
    min: 1,
    max: 20,
    hint: '单边 5 分钟强平金额 > 反向 × 该倍数，才判定为单边清算级联',
  },
  liquidation_cascade_slippage_mult: {
    label: '级联滑点倍数',
    unit: '×',
    min: 1,
    max: 50,
    hint: '级联期间该标的退出/减仓的滑点按基础滑点乘该倍数计价；回测按此模拟',
  },
  liquidation_cascade_reduce_ratio: {
    label: '级联主动降仓比例',
    unit: '比例',
    min: 0,
    max: 0.95,
    hint: '级联方向与持仓同向时减掉的比例；0=不自动降仓；冷却期内不重复触发',
  },
  liquidation_cascade_cooldown_minutes: {
    label: '级联冷却',
    unit: '分钟',
    min: 0,
    max: 1440,
    hint: '触发后暂停该标的新开仓与重复降仓的冷却时长；0=不冷却',
  },
  liquidation_cascade_oi_drop_pct: {
    label: '回测代理 OI 降幅',
    unit: '%',
    min: 0,
    max: 50,
    hint: '无真实强平流的回测/代理模式：4h OI 降幅达到该值才视为级联；0=关闭代理',
  },
  liquidation_cascade_price_move_pct: {
    label: '回测代理价格波动',
    unit: '%',
    min: 0,
    max: 50,
    hint: '无真实强平流的回测/代理模式：2 根 K 线价格涨跌达到该值才视为级联；0=关闭代理',
  },
  trend_max_leverage: {
    label: '趋势/突破杠杆上限',
    unit: 'x',
    min: 1,
    max: 20,
    hint: '趋势与突破类策略的杠杆上限；压低后 ATR 止损才会先于 15% 资金止损生效',
  },
  trend_global_stop_mult: {
    label: '趋势/突破资金止损倍数',
    unit: '×',
    min: 1,
    max: 4,
    hint: '趋势/突破仓的资金止损 = global_stop_loss_pct × 该倍数，避免趋势刚起步就被 15% ROI 扫掉',
  },
  max_leverage: {
    label: '杠杆上限', unit: 'x', max: 100,
    hint: '本地杠杆规则的硬上限；单标的配置也只能收紧不能突破',
  },
  stop_distance_atr_mult: {
    label: '开仓止损 ATR 倍数',
    unit: '×',
    hint: '开仓止损价差 = 该倍数 × ATR%，引擎统一计算，与杠杆无关；模型建议止损距离不再生效',
  },
  min_reward_risk_ratio: {
    label: '最低盈亏比',
    unit: '倍',
    hint: '止盈距离至少是止损距离的该倍数；防止止盈比止损还近导致负期望',
  },
  global_stop_loss_pct: {
    label: '单仓资金止损',
    unit: '%',
    hint: '按保证金收益率止损：该仓位亏损达到此比例时，0.5 秒快速风控立即整仓平仓；0=关闭',
  },
  global_take_profit_pct: {
    label: '单仓资金止盈',
    unit: '%',
    hint: '按保证金收益率止盈：该仓位盈利达到此比例时，0.5 秒快速风控立即整仓平仓；0=关闭',
  },
  settlement_avoid_minutes: {
    label: '结算窗口回避',
    unit: '分钟',
    hint: '资金费结算前后该窗口内不开新仓，等下一轮扫描重新评估；0=关闭',
  },
  settlement_extra_slippage_bps: {
    label: '结算窗口额外滑点',
    unit: 'bps',
    hint: '结算窗口内市价单深度收缩多付的滑点，回测与成本预估使用；0=不计',
  },
  adl_reduce_score_pct: {
    label: 'ADL 减仓阈值',
    unit: '%',
    hint: 'ADL 优先级 = 浮盈价格比例 × 有效杠杆；达到该阈值时主动减仓，0=关闭',
  },
  adl_reduce_ratio: {
    label: 'ADL 减仓比例',
    unit: '%',
    hint: '触发 ADL 防护时按该比例减仓；例如 0.25 表示减掉 25% 仓位',
  },
  adl_reduce_cooldown_minutes: {
    label: 'ADL 减仓冷却',
    unit: '分钟',
    hint: '同一仓位触发 ADL 减仓后的冷却时间，冷却期内不重复减仓；0=不限制',
  },
  local_leverage_base: {
    label: '本地杠杆基准',
    unit: 'x',
    hint: '波动率中性（ATR% = 波动目标）且评分中性（0.5）时的杠杆；实际值再按波动与评分加减并夹在上限内',
  },
  local_leverage_score_weight: {
    label: '杠杆评分权重',
    unit: 'x',
    hint: '评分相对 0.5 每高 1.0 增加的杠杆；0=评分不影响杠杆',
  },
  atr_leverage_enabled: {
    label: 'ATR 动态杠杆',
    hint: '按 ATR 止损距离自动压低杠杆，保证止损距离小于强平距离；关闭后只受上下限约束',
  },
  atr_leverage_buffer_pct: {
    label: '强平缓冲',
    unit: '%',
    hint: 'ATR 止损之外的强平缓冲，覆盖维持保证金与滑点；0.8 表示 0.8%',
  },
  atr_leverage_min: {
    label: 'ATR 杠杆下限',
    unit: 'x',
    hint: 'ATR 动态上限的最低值；高波动时杠杆不会低于该值',
  },
  atr_leverage_max: {
    label: 'ATR 杠杆上限',
    unit: 'x',
    hint: 'ATR 动态上限的最高值；低波动时杠杆不会高于该值',
  },
  entry_position_guard_enabled: {
    label: '高位追多保护',
    hint: '多头价格位于前 24h 区间高位时自动压低杠杆，不直接禁单',
  },
  entry_position_guard_pct: {
    label: '高位阈值',
    unit: '%',
    hint: '价格位于前 24h 区间上方的比例；75 表示进入区间最高 25% 时触发保护',
  },
  entry_position_guard_max_leverage: {
    label: '高位杠杆上限',
    unit: 'x',
    hint: '触发高位追多保护后允许的最大杠杆；建议 8–10',
  },
  entry_extreme_move_pct: {
    label: '极端涨跌阈值',
    unit: '%',
    hint: '前 24h 涨跌幅绝对值达到该值就暂停开仓，避免在极端行情末端追单；0=关闭',
  },
  entry_chase_guard_enabled: {
    label: '高位追多硬拒单',
    hint: '开启后，多头在前 24h 区间高位且已有涨幅时直接拒单，不再只降杠杆',
  },
  entry_chase_range_pos: {
    label: '追多区间位置阈值',
    unit: '比例',
    hint: '价格位于前 24h 区间上沿的比例；0.75 表示进入最高 25% 区间',
  },
  entry_chase_trend_pct: {
    label: '追多涨幅阈值',
    unit: '%',
    hint: '前 24h 涨幅达到该值且处于区间高位时，多头直接拒单',
  },
  same_side_score_penalty: {
    label: '同向持仓降分系数',
    unit: '×',
    hint: '已有同向持仓时，新的同向候选评分乘以该系数，降低同涨同跌暴露；1=关闭',
  },
  range_entry_edge: {
    label: '震荡市边缘阈值',
    unit: '比例',
    hint: '震荡市只在区间边缘开仓：多单要求 range_pos ≤ 该值，空单要求 ≥ 1-该值；0.30 表示只在最低/最高 30% 区间开仓',
  },
  oi_surge_guard_enabled: {
    label: 'OI 暴增门禁',
    hint: '开启后，持仓量在 4 小时内快速堆积时拒绝新开仓，规避拥挤交易',
  },
  oi_surge_4h_pct: {
    label: 'OI 4h 暴增阈值',
    unit: '%',
    hint: '4 小时持仓量变化达到该值即拒单；数据缺失时自动放行',
  },
  top_ratio_guard_enabled: {
    label: '大户持仓比门禁',
    hint: '开启后，按大户多空持仓比的历史分位识别极端拥挤仓位',
  },
  top_ratio_short_low_pct: {
    label: '空头低位分位阈值',
    unit: '比例',
    hint: '大户持仓比处于历史极低分位时拒绝做空；0.10 表示最低 10% 分位',
  },
  top_ratio_short_high_pct: {
    label: '空头高位分位阈值',
    unit: '比例',
    hint: '大户持仓比处于历史极高分位时拒绝做空；0.85 表示最高 15% 分位',
  },
  top_ratio_long_high_pct: {
    label: '多头高位分位阈值',
    unit: '比例',
    hint: '大户持仓比处于历史极高分位时拒绝做多；0.90 表示最高 10% 分位',
  },
  stale_exit_hours: {
    label: '时间止损小时',
    unit: 'h',
    hint: '持仓超过该时长仍未达到部分止盈 R 时，把止损收紧到保本；0=关闭',
  },
  max_hold_hours: {
    label: '最长持仓小时',
    unit: 'h',
    hint: '持仓超过该时长仍未止盈/止损时直接市价离场，避免水下仓位长期占用；0=关闭',
  },
  profit_hedge_enabled: {
    label: '启用盈利对冲腿',
    hint: '主仓盈利接近止盈线时开反向腿：双向模式独立锁盈，单向模式退化为减仓',
  },
  profit_hedge_trigger_ratio: {
    label: '盈利对冲触发距离',
    unit: '比例',
    hint: '剩余止盈距离 ≤ 该比例时触发（0.2 = 只剩 20% 止盈空间）',
  },
  profit_hedge_ratio: {
    label: '盈利对冲腿数量',
    unit: '比例',
    hint: '对冲腿数量相对主仓的比例',
  },
  loss_hedge_enabled: {
    label: '启用亏损对冲腿',
    hint: '主仓亏损接近止损线时开反向对冲腿：双向模式独立持仓，单向模式退化为 reduce-only 减仓',
  },
  loss_hedge_trigger_ratio: {
    label: '亏损对冲触发距离',
    unit: '比例',
    hint: '剩余止损距离 ≤ 该比例时触发（0.15 = 只剩 15% 止损空间）',
  },
  loss_hedge_ratio: {
    label: '亏损对冲腿数量',
    unit: '比例',
    hint: '对冲腿数量相对主仓的比例（0.5 = 主仓的 50%）',
  },
  loss_hedge_stop_r: {
    label: '对冲腿止损',
    unit: 'R',
    hint: '对冲腿自身止损距离，以主仓 R（开仓价到止损价）为单位',
  },
  daily_loss_limit_pct: { label: '日内亏损上限', unit: '%', hint: '触发后当日停止开新仓' },
  max_drawdown_pct: { label: '最大回撤', unit: '%', hint: '基于权益峰值' },
  consecutive_loss_limit: { label: '连亏熔断', unit: '笔', hint: '连续亏损达到该笔数就暂停开新仓' },
  cooldown_minutes: { label: '熔断冷静期', unit: '分钟', hint: '熔断后暂停开新仓的分钟数' },
  symbol_cooldown_minutes: { label: '单标的冷却', unit: '分钟', hint: '亏损后该标的的冷却时间' },
  range_cooldown_minutes: {
    label: '震荡市冷却',
    unit: '分钟',
    hint: '震荡市止损后该标的的冷却时间，取它与单标的冷却的较大值，避免被同一段行情二次扫损',
  },
  strategy_stop_loss_limit: {
    label: '策略止损上限',
    unit: '次',
    hint: '单个策略在统计窗口内止损达到该次数就冷却该策略；0=关闭',
  },
  strategy_stop_loss_window_minutes: {
    label: '策略止损统计窗口',
    unit: '分钟',
    hint: '统计策略止损次数的时间窗口',
  },
  strategy_low_profit_min_trades: {
    label: '策略低盈利样本',
    unit: '笔',
    hint: '最近这么多笔的平均盈利低于阈值时冷却该策略；0=关闭',
  },
  strategy_low_profit_threshold: {
    label: '策略低盈利阈值',
    unit: 'USDT',
    hint: '最近样本的平均每笔净盈亏低于该值时触发冷却',
  },
  strategy_cooldown_minutes: {
    label: '策略冷却时长',
    unit: '分钟',
    hint: '策略触发止损上限或低盈利规则后暂停该策略的分钟数；0=关闭',
  },
  min_equity_usdt: { label: '最低运行权益', unit: 'USDT', hint: '低于该值停止开仓' },
  min_notional_buffer: { label: '最小名义额缓冲', unit: '×', hint: '交易所下限的倍数，防止 -1013' },
  fee_rate_taker: { label: '吃单费率', hint: '0.0005 = 0.05%' },
  fee_rate_maker: { label: '挂单费率', hint: '0.0002 = 0.02%' },

  timeframe: {
    label: 'K 线周期',
    widget: 'seg',
    options: [
      ['15m', '15m'],
      ['30m', '30m'],
      ['1h', '1h'],
      ['4h', '4h'],
      ['1d', '1d'],
    ],
    hint: '15 分钟–1 天主周期',
  },
  ema_fast: { label: 'EMA 快线', unit: '根', hint: 'AI 特征与信号计算共用的快线周期；必须小于 EMA 慢线，非法组合回退 9/21' },
  ema_slow: { label: 'EMA 慢线', unit: '根', hint: 'AI 特征与信号计算共用的慢线周期；必须大于 EMA 快线，不能超过可用 K 线窗口' },
  rsi_period: { label: 'RSI 周期', unit: '根', hint: 'AI 特征快照使用的 RSI 周期；范围 2–200，默认 14' },
  atr_period: { label: 'ATR 周期', unit: '根', hint: 'ATR、止损与波动率指标共用周期；范围 2–100，且不能超过换池 K 线长度' },
  valid_bars: { label: 'AI 信号有效期', unit: '根', hint: 'AI 未给有效期时的默认信号有效根数；范围 1–24' },
  atr_pct_min: { label: 'ATR 下限', unit: '%', hint: 'ATR% 低于该值的标的直接跳过，避免无波动；默认 0.05%' },
  atr_pct_max: { label: 'ATR 上限', unit: '%', hint: 'ATR% 高于该值的标的直接跳过，避免极端波动；默认 4%' },
  volume_ratio_min: { label: '最低量比', unit: '×', hint: '当前成交量相对均量的最低倍数；默认 0.8' },
  min_24h_quote_volume: { label: '最低 24h 成交额', unit: 'USDT', hint: '低于该成交额的标的跳过，避免流动性不足；默认 300 万' },
  max_spread_bps: { label: '点差上限', unit: 'bps', hint: '买一卖一价差超过该值拒绝开仓；默认 8bps' },
  funding_veto_bps: { label: '资金费否决', unit: 'bps', hint: '资金费率绝对值超过该值且方向不利时拒绝开仓；0=关闭，默认 5bps' },
  max_data_gaps: { label: '最大数据缺口', unit: '根', hint: 'K 线序列允许的最大缺口数，超过则该标的跳过' },
  data_stale_mult: { label: '数据过期倍数', unit: '×', hint: '最后一根 K 线必须是当前最新已收盘 bar；该倍数只用于进一步收紧，最长不超过「周期 + 收盘同步容忍」' },
  exit_threshold: { label: '反转平仓阈值', hint: '反向信号分超过该值就平掉当前仓位' },
  trailing_pct: { label: '移动止损回撤', unit: '%', hint: '价格从峰值的回撤百分比，与杠杆无关；建议 1.5–2.0，0 表示关闭' },
  trailing_arm_r: { label: '移动止损激活', unit: 'R', hint: '浮盈先走到 N 倍风险才让移动止损接管，否则会在止损前被噪声扫掉（实盘 24 笔全亏的根因）' },
  partial_tp_at_r: { label: '部分止盈触发', unit: 'R', hint: '浮盈达到该 R 倍数先平一部分，同时作为保本/时间止损的 R 基准；0=关闭' },
  partial_tp_ratio: { label: '部分止盈比例', unit: '比例', hint: '0.5 = 平一半，剩余交给移动止损' },
  roi_table: {
    label: '时间阶梯止盈',
    widget: 'roi',
    hint: '按保证金收益率自动平仓：每档填「持仓分钟 + 保证金赚到百分之几就全平」，可增删档位自行配比；清空=关闭',
  },
  roi_min_r: { label: 'ROI 阶梯最低 R', unit: 'R', hint: '浮盈先达到该 R 倍数，时间阶梯止盈才生效；0=不设门槛' },

  live_base_url: { label: '实盘域名', hint: '币安 U 本位主网 fapi 地址' },
  demo_base_url: { label: '模拟盘域名', hint: '币安测试网地址（模拟盘真实下单环境）' },
  demo_backup_urls: { label: '模拟盘备用域名', widget: 'tags', hint: '测试网主域名不可达时按顺序尝试' },
  backup_base_urls: { label: '实盘备用域名', widget: 'tags', hint: '主域名不可达时按顺序尝试' },
  proxy: { label: 'HTTP 代理', hint: '形如 http://127.0.0.1:7890，留空不使用' },
  kline_limit: { label: 'K 线长度', unit: '根', hint: '引擎内部取价使用，不作为对外行情接口' },
  ticker_ttl_sec: { label: '行情缓存', unit: '秒', hint: '引擎内部 ticker 缓存，减少 API 权重' },
  kline_ttl_sec: { label: 'K 线缓存', unit: '秒', hint: '引擎内部 K 线缓存时长，减少重复拉取与 API 权重' },
  book_ws_enabled: { label: '本地盘口', hint: '开启后用 bookTicker WebSocket 维护买一/卖一；关闭则完全走 REST' },
  book_stale_ms: { label: '盘口过期', unit: '毫秒', hint: '本地盘口超过该时长未更新就回退 REST' },

  max_pool_size: { label: '标的池上限', unit: '个', hint: '与 astra 规则一致，超限拒绝添加' },


  review_on_close: { label: '平仓即复盘', hint: '每笔平仓后自动做一次复盘' },

  retention: { label: '备份保留份数', unit: '份', hint: '只保留最近几份备份' },
  encrypt: { label: '备份加密', hint: 'Fernet 对称加密' },
  auto_daily: { label: '每日自动备份', hint: '每天自动生成一次备份' },
  include_logs: { label: '包含日志文件', hint: '备份时是否一并打包日志' },

  username: { label: '管理员账号', hint: '后台登录使用的账号名' },
  password_is_default: { label: '仍为默认密码', hint: '仅展示；首次登录后应尽快修改密码' },
  require_login: { label: '强制登录', hint: '关闭后访问后台不再要求登录（不建议）' },
  session_ttl_hours: { label: '会话有效期', unit: '小时', hint: '登录后多久需要重新认证' },
  login_fail_limit: { label: '登录失败锁定阈值', unit: '次', hint: '同一 IP 连续失败达到该次数就锁定' },
  login_fail_window_sec: { label: '失败计数窗口', unit: '秒', hint: '窗口内同一 IP 失败达阈值即锁定；按 IP 隔离，攻击者刷错密码不会锁死管理员' },

  log_level: {
    label: '日志级别',
    widget: 'seg',
    hint: 'DEBUG 最详细；生产建议 INFO，排查问题再临时调到 DEBUG',
    options: [
      ['DEBUG', 'DEBUG'],
      ['INFO', 'INFO'],
      ['WARNING', 'WARN'],
      ['ERROR', 'ERROR'],
    ],
  },
  event_retention_days: { label: '事件保留', unit: '天', hint: '事件日志保留天数，过期清理' },
  signal_retention_days: { label: '信号保留', unit: '天', hint: '过期先归档到 data/archive/ 再删除' },
  equity_retention_days: { label: '权益曲线保留', unit: '天', hint: '权益采样保留天数' },
  risk_disclaimer_accepted: { label: '已确认风险声明', hint: '首次进入实盘前需要确认；仅展示状态' },
  alert_enabled: { label: '启用告警', hint: '事件级别达到阈值时推送，失败不影响交易' },
  alert_min_level: {
    label: '最低级别',
    widget: 'seg',
    hint: '达到该级别才推送；info 最吵，error 只推严重问题',
    options: [
      ['info', 'INFO'],
      ['warn', 'WARN'],
      ['error', 'ERROR'],
    ],
  },
  alert_webhook_url: { label: 'Webhook 地址', hint: '钉钉 / 飞书 / 企业微信 文本机器人 URL' },
  alert_error_webhook_url: { label: 'Error 专用 Webhook', hint: '值班群；留空则回落到上面的默认 Webhook' },
  alert_telegram_token: { label: 'Telegram Bot Token', hint: '向 BotFather 申请；留空则不发 Telegram' },
  alert_telegram_chat_id: { label: 'Telegram Chat ID', hint: '接收告警的会话或群组 ID' },
  alert_cooldown_sec: { label: '同类告警冷却', unit: '秒', hint: '同一类别在窗口内只发一次' },
  alert_quiet_hours: {
    label: '静默时段',
    widget: 'time-range',
    hint: '静默期间只放行 error 级告警；开始晚于结束表示跨夜，留空=不静默',
  },
  alert_template: { label: '消息模板', hint: '支持 {level} {category} {message} {time}；留空=默认格式' },
  alert_digest_enabled: { label: '摘要模式', hint: '开启后 warn 攒到间隔合并成一条，error 仍然即时' },
  alert_digest_minutes: { label: '摘要间隔', unit: '分钟', hint: 'warn 级告警合并成一条的间隔' },

  api_rate_limit_per_min: {
    label: 'API 限频',
    unit: '次/分/IP',
    hint: '0=关闭；防爆破与刷接口，健康检查与 /metrics 不计数',
  },
  metrics_enabled: {
    label: 'Prometheus 指标',
    hint: '开放只读 /metrics（仅队列、死信、比对计数与状态位，无账户数据）',
  },

  site_enabled: { label: '启用公开前台', hint: '关闭后访客只能看到维护页，后台不受影响' },
  site_title: { label: '站点名称', hint: '公开前台顶部显示的站点名' },
  site_tagline: { label: '站点副标题', hint: '公开前台顶部显示的副标题' },
  hero_note: { label: '首页备注', hint: '可选，展示在首页英雄区' },
  show_engine_status: { label: '展示引擎状态', hint: '仅开关与模式，不含资金数据' },
  show_performance: { label: '展示绩效指标', hint: '胜率/盈亏比等比例数据，不含金额' },

  epsilon: { label: '探索率 ε', unit: '', min: 0, max: 0.5, step: 0.01, hint: 'epsilon-greedy 的探索概率；上限 0.5，默认 0.05' },
  max_wait_ms: { label: '最长等待', unit: '毫秒', min: 0, max: 10000, step: 500, hint: '等待动作的上限；超过上限或执行器不支持时退化为限价挂单' },
  alpha: { label: '学习率 α', min: 0.01, max: 1, step: 0.01, hint: '离线回放更新 Q 值的步长' },
  gamma: { label: '折扣因子 γ', min: 0.5, max: 0.99, step: 0.01, hint: '未来奖励折扣；越接近 1 越看重后续滑点' },

  max_order_rtt_ms: { label: '最大下单 RTT', unit: '毫秒', hint: '下单往返超过该值时暂停开新仓，不阻塞平仓' },
  request_timeout_sec: { label: '请求超时', unit: '秒', hint: '1ms.news REST/SSE 单次请求的最长等待' },
}

// BASE_META 是按"字段名"索引的扁平表，但有些 key 在多个分组里语义不同。
// 这里按分组覆盖，避免同名字段串成
// "信号模型 trend/meanrev"这种完全不对的标签和选项。
export const GROUP_META: Record<string, Record<string, FieldMeta>> = {
  ai: {
    review_cache_ttl_sec: {
      label: '复核结果缓存',
      unit: '秒',
      min: 0, max: 600, step: 1,
      hint: '同一标的、方向与评分桶的 AI 结论在该时间内复用；0=关闭缓存',
    },
    review_concurrency: {
      label: '复核并发',
      unit: '路',
      min: 1, max: 16, step: 1,
      hint: '中间区候选并行调用 AI 的上限；越高越快，也更容易触发供应商限频',
    },
    review_budget_sec: {
      label: '每轮复核时限',
      unit: '秒',
      min: 5, max: 120, step: 1,
      hint: '一轮扫描里 AI 复核的总时长；耗尽后剩余候选不再调用 AI，直接降仓执行',
    },
    provider_id: {
      label: '当前模型',
      widget: 'model',
      hint: 'AI 复核使用的主模型；从已添加模型中选择，选择后自动同步供应商。模型管理入口在「AI 相关 → AI 供应商」',
    },
    max_calls_per_hour: {
      label: '每小时调用上限',
      unit: '次',
      min: 1, max: 10000, step: 1,
      hint: '每小时最多调用多少次 AI；只限制调用次数，不涉及费用',
    },
    timeout_sec: {
      label: '模型请求超时',
      unit: '秒',
      hint: '单次供应商 HTTP 请求超时；复核路径另受「单次复核超时」约束',
    },
    temperature: {
      label: '模型温度',
      min: 0, max: 2, step: 0.1,
      hint: '越低输出越稳定；复核建议 0.1–0.3',
    },

    inject_news: { label: '注入资讯', hint: '把 1ms.news 最近资讯与情绪放进 AI 复核上下文' },


    use_invalidation_price: { label: '启用 AI 失效价平仓', hint: '开启后持仓触及 AI 失效价即平仓' },
    use_entry_price: { label: '启用 AI 建议限价', hint: '仅只做 Maker 模式生效；偏离现价超过 0.5% 或方向不符（BUY 高于现价 / SELL 低于现价）时忽略' },
    provider_order_mode: {
      label: '供应商排序',
      widget: 'select',
      options: [['fastest', '按延迟 P95 升序（最近 24h）'], ['config', '按配置顺序']],
      hint: '样本不足 5 次时保持配置顺序；熔断中的供应商会被自动跳过',
    },
    prompt_profile: {
      label: '提示词档位',
      widget: 'select',
      options: [['full', '完整上下文'], ['slim', '瘦身（8 根 K 线 / 4 条资讯 / 3 条经验与心法）']],
      hint: '瘦身只压缩注入上下文，不改 prompt 文本与输出上限；用于对比延迟与效果',
    },
    review_mode: {
      label: '复核模式',
      widget: 'select',
      options: [['gate', 'gate：AI 结论生效'], ['shadow', 'shadow：只记录不执行'], ['off', 'off：不调用 AI']],
      hint: 'shadow 用于验证 AI 是否有正期望；off 时量化信号独立开仓',
    },
    circuit_breaker_failures: {
      label: '连续失败熔断阈值', unit: '次', min: 0, max: 10, step: 1,
      hint: '连续失败达到该次数后暂停调用该供应商；0=关闭熔断',
    },
    circuit_breaker_sec: {
      label: '熔断冷却时长', unit: '秒', min: 10, max: 600, step: 10,
      hint: '熔断后跳过该供应商的秒数，到期自动恢复',
    },

  },
  news: {
    enabled: { label: '启用资讯', hint: '关闭后不再拉取 1ms.news' },
    base_url: { label: '1ms.news 地址', hint: '默认 https://api.1ms.news' },
    poll_interval_sec: { label: 'REST 对账间隔', unit: '秒', hint: 'SSE 实时之外，按该间隔用 since_id 补漏；范围 5–3600' },
    hours: { label: '首次回填', unit: '小时', hint: '首次没有本地数据时拉取最近多少小时；范围 1–336' },
    limit: { label: '单次拉取上限', unit: '条', hint: '范围 1–200' },
    keep_days: { label: '本地保留', unit: '天', hint: '超过该天数的资讯自动清理' },
    realtime_enabled: { label: 'SSE 实时', hint: '配置 API Key 后启用；断线自动用 since_id 重连' },
    veto_enabled: { label: '负面否决', hint: '利空且命中交易对时否决同向开多' },
    veto_window_min: { label: '否决回看窗口', unit: '分钟', hint: '范围 5–240' },
    veto_min_importance: { label: '最低重要度', min: 0, max: 3, step: 1, hint: '0–3，低于该等级的利空不触发否决' },
    veto_max_items: { label: '否决引用条数', unit: '条', hint: '范围 1–10' },
  },
  data: {

    keep_days: { label: '行情保留天数', unit: '天', hint: '落库的 K 线保留多久；超期自动清理，0=不清理' },
  },

  symbol_scan: {
    enabled: { label: '启用自动换池', widget: 'switch', hint: '开启后按间隔自动扫描并替换标的' },
    interval_hours: { label: '扫描间隔', unit: '小时', min: 1, max: 24, hint: '范围 1–24 小时' },
    max_scan_symbols: { label: '全市场扫描上限', unit: '个', min: 0, max: 800, step: 10, hint: '0=全市场；大于 0 时按 24h 成交额截断，仅作为请求保护' },
    target_pool_size: { label: '目标池大小', unit: '个', min: 1, max: 200, step: 1, hint: '自动换池把标的池补到该数量；缺省回落到「标的池上限」且不超过它。与「每轮扫描标的」互不影响' },
    min_resolved_samples: { label: '速度样本下限', unit: '次', min: 1, max: 500, step: 1, hint: 'TP 速度回放至少需要多少次入场样本，默认 20' },
    min_tp_hits: { label: 'TP 命中下限', unit: '次', min: 0, max: 500, step: 1, hint: '回放中至少命中多少次止盈；不足视为不可入池，默认 5' },
    min_tp_hit_rate: { label: 'TP 命中率下限', unit: '比例', min: 0, max: 1, step: 0.01, hint: '0=不设死线；达标候选不足时会自动放宽并按速度补位' },
    max_timeout_rate: { label: '超时率上限', unit: '比例', min: 0, max: 1, step: 0.01, hint: '回放中超出最长持仓仍未止盈/止损的比例上限，默认 0.6' },
    min_listing_days: { label: '最短上线天数', unit: '天', min: 0, max: 365, step: 1, hint: '只挑选合约上线已满该天数的标的；0=不限制，默认 30 天' },
    min_depth_usd: { label: '最低盘口深度', unit: 'USD', min: 0, max: 1000000000, step: 1000, hint: '盘口 ±1% 名义深度下限，低于该值不进入全市场可交易集合；0=不限制，默认 5 万美元' },
    universe_retention_days: { label: 'universe 快照保留', unit: '天', min: 0, max: 3650, step: 1, hint: '历史全市场快照保留天数，0=永久；默认 365 天，长区间回测依赖它避免幸存者偏差' },
  },
  rl_exec: {
    enabled: { label: '启用 RL 执行', widget: 'switch', hint: '只决定下单方式与限价偏移；关闭时完全走原执行逻辑' },
  },
  exit_model: {
    mode: { label: 'NQ-Exit 模式', hint: 'model=模型决策；shadow=只记录不执行；off=关闭' },
    version: { label: '出场模型版本', hint: 'NQ-Exit 权重版本号，需与模型目录一致' },
    reduce_fraction: { label: '默认减仓比例', unit: '比例', hint: '模型建议减仓时默认平掉的仓位比例；范围 0–1' },
    eval_hz: { label: '评估频率', unit: 'Hz', hint: '持仓出场模型评估频率，1=每秒一次' },
    seq_len: { label: '序列长度', unit: '根', hint: '出场模型输入的 K 线根数' },
    interval: { label: 'K 线周期', hint: '出场模型使用的 K 线周期，默认 1m' },
    warmup_bars: { label: '预热根数', unit: '根', hint: '启动或恢复后先积攒多少根 K 线再开始评估' },
    block_new_entries_on_unavailable: {
      label: '模型不可用时禁止新开仓',
      widget: 'switch',
      hint: '出场模型不可用时是否阻断新开仓（fail-closed）',
    },
  },
}
