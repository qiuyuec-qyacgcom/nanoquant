import type { FieldMeta } from './types'

//: 面向普通用户的白话说明：覆盖原始技术描述（仅影响展示）
export const PLAIN_HINTS: Record<string, string> = {
  cycle_interval_sec: '多久扫描一次行情；15 秒以上，间隔越短越耗交易所额度',
  max_symbols_per_cycle: '每轮最多检查几个标的（按标的池顺序）',
  scan_concurrency: '同时拉几路 K 线；只影响信号新旧，不增加请求数',
  max_positions: '最多同时持有几个仓位',

  margin_pct: '单仓保证金中心值；引擎按 ATR 波动率在 0.25–2 倍内缩放，AI 只缩下单数量',
  local_leverage_base: '波动与评分都中性时的杠杆；实际值再按 ATR 与评分加减并夹在上下限内',
  local_leverage_vol_target: 'ATR% 等于该值时杠杆不缩放；波动越小杠杆越高，波动越大杠杆越低',
  local_leverage_score_weight: '评分每高出中性值 1.0 就多加这么多倍杠杆；0=评分不影响杠杆',
  max_exposure_pct: '所有持仓名义额合计最多是权益的几倍',
  max_same_direction: '同一方向最多同时持有几个仓；0=不限制',
  daily_loss_limit_pct: '当天亏到这个比例就停止开新仓',
  max_drawdown_pct: '权益从最高点回撤到这个比例就停机',
  drawdown_peak_window_days: '回撤基准只看最近几天的最高权益；0=用历史最高',

  volume_ratio_min: '成交量低于该倍数时不参与',
  atr_pct_min: '波动太小（赚不回手续费）时不做',
  atr_pct_max: '波动太大（容易被扫止损）时不做',

  trailing_pct: '从浮盈高点回撤这么多保证金收益率就离场（价格回撤 = 该值 ÷ 杠杆）；0=关闭',
  breakeven_at_r: '浮盈达到初始止损距离的几倍时，把止损移到开仓价',
  partial_tp_at_r: '浮盈达到初始止损距离的几倍时，先平掉一部分仓位；0=关闭',
  partial_tp_ratio: '部分止盈先平掉几成仓位（0.5 = 平一半）',
  roi_table: '按保证金收益率自动平仓：每档填「持仓分钟 + 保证金赚到百分之几就全平」，可增删档位自行配比；清空=关闭',
  max_spread_bps: '买卖价差超过该值就放弃；短线建议 5–12bps',
  min_notional_buffer: '交易所最小下单额的倍数，防止下单被拒',
  fee_rate_taker: '吃单手续费率，0.0005 = 0.05%',
  fee_rate_maker: '挂单手续费率，0.0002 = 0.02%',
  vol_target_atr_pct: '波动越大自动减仓；0=关闭',
}

export const BASE_META: Record<string, FieldMeta> = {

  label_after_sec: { label: '补打标窗口', unit: '秒', hint: '仅用于手动补打标历史待处理记录；新决策在对应仓位平仓后自动打标' },


  liquidation_warn_pct: { label: '强平价告警', unit: '%', hint: '标记价距强平价小于该百分比就告警；0=关闭' },
  category_exposure_limit_pct: { label: '相关性组敞口', unit: '%', hint: 'BTC/ETH/主流/山寨 各组名义额占权益上限；山寨彼此高度相关，0=关闭' },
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
  scan_concurrency: { label: '扫描并发', unit: '路', hint: '串行时 12 个标的约 2.2s；并发只降延迟，不增加权重' },
  max_positions: { label: '最大同时持仓', unit: '个', hint: '同时持有的最大仓位数；与「同向持仓上限」同时生效，取更小值' },
  trading_windows: {
    label: '交易时段',
    widget: 'time-windows',
    hint: '只在时段内开新仓，持仓管理不受限；勾选「全天」即 00:00-24:00，支持跨夜与多段',
  },
  margin_windows: {
    label: '时段保证金系数',
    widget: 'json',
    hint: '按北京时间配置三项：12:00-18:00=1.0，其余时段=0.5；只调保证金大小，不禁止开仓',
  },
  loss_signature: {
    label: '败率特征门禁',
    widget: 'json',
    hint: '硬门禁以「败率特征库」为准；本区只作为本地覆盖层，允许放宽阈值或停用单条，不能新增条目',
  },
  take_profit_atr_mult: {
    label: '止盈 ATR 倍数',
    unit: '×',
    hint: '止盈价差 = 该倍数 × ATR%，与杠杆无关；默认 2.0，与止损同源',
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

  margin_pct: {
    label: '单仓保证金中枢',
    unit: '%',
    hint: '中心值 = 权益 × 该比例；引擎按 ATR 波动率在 0.25–2 倍内缩放，最终仍受可用余额与最小名义额约束；AI 只能缩下单数量',
  },

  min_leverage: {
    label: '杠杆下限', unit: 'x', min: 1,
    hint: '本地杠杆规则的下限：算出的杠杆低于该值会抬到此处',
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
  local_leverage_base: {
    label: '本地杠杆基准',
    unit: 'x',
    hint: '波动率中性（ATR% = 波动目标）且评分中性（0.5）时的杠杆；实际值再按波动与评分加减并夹在上限内',
  },
  local_leverage_vol_target: {
    label: '杠杆波动目标',
    unit: '%',
    hint: 'ATR% 等于该值时波动倍率为 1；ATR% 越低倍率越高（最高 2x），越高越低（最低 0.5x）',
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
  stock_short_filter_enabled: {
    label: '股票代币空单过滤',
    hint: '信号审计样本内股票代币空单胜率仅 25%；开启后直接拒单，可随时关闭',
  },
  stock_long_high_block_enabled: {
    label: '股票代币追多过滤',
    hint: '股票代币多头位于前 24h 区间高位（≥高位阈值）时直接拒单；样本胜率 35%',
  },
  stale_exit_hours: {
    label: '时间止损小时',
    unit: 'h',
    hint: '持仓超过该时长仍未达到时间止损 R 时，把止损收紧到保本；0=关闭',
  },
  stale_min_r: {
    label: '时间止损 R',
    unit: 'R',
    hint: '超时后浮盈低于该 R 才收紧止损；1 表示未到 1R 才处理',
  },
  max_exposure_pct: { label: '总敞口上限', unit: '%', hint: '所有持仓名义额 / 权益' },
  max_same_direction: {
    label: '同向持仓上限',
    unit: '个',
    hint: '0=不限制；与「最大持仓」同时生效，取更小值；币种高度相关，小资金建议设 1',
  },
  correlation_limit: {
    label: '高相关同向上限',
    unit: '个',
    hint: '同向高相关币种最多几个；BTC/ETH/SOL 视为同一簇，其余按基础资产归组；1–5',
  },
  direction_exposure_limit_pct: {
    label: '同向敞口上限',
    unit: '%',
    hint: '同一方向持仓名义额（含本次）/ 权益；与总敞口上限同时生效，取更小值',
  },
  vol_target_atr_pct: {
    label: '波动率目标',
    unit: '%',
    hint: '如 1.5：ATR% 高于它自动缩仓、低于它放大（0.25–2x）；0=关闭',
  },
  daily_loss_limit_pct: { label: '日内亏损上限', unit: '%', hint: '触发后当日停止开新仓' },
  max_drawdown_pct: { label: '最大回撤', unit: '%', hint: '基于权益峰值' },
  global_stop_loss_pct: { label: '仓位止损率', unit: '%', hint: '保证金亏损达到该比例就整仓平仓，由 0.5 秒快平任务实时判定；与波动保护止损价先到者生效，0=关闭' },
  drawdown_peak_window_days: { label: '回撤峰值窗口', unit: '天', hint: '0=历史最高（永不遗忘）；>0 只看最近 N 天，小资金腰斩后不会永久卡死' },
  consecutive_loss_limit: { label: '连亏熔断', unit: '笔', hint: '连续亏损达到该笔数就暂停开新仓' },
  cooldown_minutes: { label: '熔断冷静期', unit: '分钟', hint: '熔断后暂停开新仓的分钟数' },
  symbol_cooldown_minutes: { label: '单标的冷却', unit: '分钟', hint: '亏损后该标的的冷却时间' },
  stoploss_guard_count: { label: '止损熔断阈值', unit: '次', hint: '窗口内触发这么多次止损就全局暂停开仓；0=关闭' },
  stoploss_guard_window_min: { label: '止损熔断窗口', unit: '分钟', hint: '统计窗口' },
  stoploss_guard_pause_min: { label: '止损熔断暂停', unit: '分钟', hint: '暂停时长' },
  min_equity_usdt: { label: '最低运行权益', unit: 'USDT', hint: '低于该值停止开仓' },
  max_slippage_pct: { label: '最大滑点', unit: '%', hint: '模拟盘撮合与实盘保护价参考' },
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
  ema_fast: { label: '快线 EMA', hint: '短周期均线，用于判断短期趋势方向' },
  ema_slow: { label: '慢线 EMA', hint: '长周期均线，用于判断中期趋势方向' },
  rsi_period: { label: 'RSI 周期', hint: 'RSI 计算使用的 K 线根数' },
  atr_period: { label: 'ATR 周期', hint: 'ATR 计算使用的 K 线根数' },


  exit_threshold: { label: '反转平仓阈值', hint: '反向信号分超过该值就平掉当前仓位' },
  volume_ratio_min: { label: '最小量比', hint: '低于该值的信号被过滤' },
  atr_pct_min: { label: 'ATR 下限', unit: '%', hint: '波动太小不足以覆盖手续费' },
  atr_pct_max: { label: 'ATR 上限', unit: '%', hint: '波动过大不参与' },
  min_24h_quote_volume: { label: '24H 最小成交额', unit: 'USDT', hint: '24 小时成交额低于该值的标的不参与本轮扫描' },

  trailing_pct: { label: '移动止损回撤', unit: '%', hint: '保证金收益率回撤；价格回撤 = 该值 ÷ 杠杆，0 表示关闭' },
  trailing_arm_r: { label: '移动止损激活', unit: 'R', hint: '浮盈先走到 N 倍风险才让移动止损接管，否则会在止损前被噪声扫掉（实盘 24 笔全亏的根因）' },
  breakeven_at_r: { label: '保本触发', unit: 'R', hint: '浮盈达到该 R 倍数后止损上移到开仓价' },
  partial_tp_at_r: { label: '部分止盈触发', unit: 'R', hint: '浮盈达到该 R 倍数先平一部分；0=关闭' },
  partial_tp_ratio: { label: '部分止盈比例', unit: '比例', hint: '0.5 = 平一半，剩余交给移动止损' },
  max_spread_bps: { label: '盘口点差上限', unit: 'bps', hint: '买一卖一价差超过该值就放弃开仓；0=关闭。短线建议 5–12bps' },
  funding_veto_bps: { label: '资金费率否决', unit: 'bps', hint: '资金费率超过该值时，禁止开同向仓（正费率禁多、负费率禁空）', min: 0, max: 50, step: 0.5 },

  roi_table: {
    label: '时间阶梯止盈',
    widget: 'roi',
    hint: '按保证金收益率自动平仓：每档填「持仓分钟 + 保证金赚到百分之几就全平」，可增删档位自行配比',
  },

  roi_min_r: { label: 'ROI 阶梯最低 R', unit: 'R', hint: '浮盈先达到该 R 倍数，时间阶梯止盈才生效；0=不设门槛' },
  max_data_gaps: { label: '最大数据缺口', unit: '根', hint: 'K 线允许缺失的根数；超过就视为行情不可用' },
  data_stale_mult: { label: '行情过期倍数', hint: '最新 K 线超过「周期 × 该倍数」就停止开仓' },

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
  max_injected: { label: '最多注入心法', unit: '条', hint: '每次决策最多注入几条心法' },
  ttl_days: { label: '心法有效期', unit: '天', hint: '过期自动退出注入' },

  global_review_every_trades: { label: '全局复盘间隔', unit: '笔', hint: '闭环交易累计每多少笔做一次全局复盘；0=关闭自动触发' },
  guard_strict: { label: '严格防污染', hint: '拦截放宽风控类结论' },
  auto_disable_negative: { label: '负向心法自动降权', hint: '命中后表现持续为负的心法自动降低注入权重，避免反复污染决策' },
  max_rule_chars: { label: '心法最大字数', unit: '字', hint: '单条心法正文的最大字数，超出会在保存时截断，避免挤占上下文预算' },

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
  ui_refresh_sec: { label: '面板刷新', unit: '秒', hint: '前端面板静默刷新间隔' },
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
  min_lesson_sample: { label: '最少教训样本', unit: '笔', hint: '不足该样本时只记录复盘、不形成教训' },
  min_health_sample: { label: '心法健康样本', unit: '笔', hint: '心法健康度统计所需的最小样本' },
  archive_health_threshold: { label: '心法归档阈值', hint: '健康度低于该阈值时归档不再注入' },
}

// BASE_META 是按"字段名"索引的扁平表，但有些 key 在多个分组里语义不同。
// 这里按分组覆盖，避免同名字段串成
// "信号模型 trend/meanrev"这种完全不对的标签和选项。
export const GROUP_META: Record<string, Record<string, FieldMeta>> = {
  strategy: {
    valid_bars: { label: '信号有效期', unit: '根 K 线', min: 1, max: 24, step: 1, hint: 'AI 给出的判断有效期（K 线根数）；1 根 = 1 个当前 K 线周期，仅供审计展示，不改变开仓行为' },
    min_entry_rr: { label: '最低开仓盈亏比', unit: 'R', min: 0, max: 10, step: 0.1, hint: 'AI 预期盈亏比低于该值时不开仓' },

  },
  ai: {

    allow_param_tuning: {
      label: '自动调参总开关',
      hint: '关闭后立即停止每小时模型调参与系统参数调参；不影响在模型管理页人工激活版本',
    },
    param_tuning_min_interval_sec: {
      label: '自动调参间隔',
      unit: '秒',
      min: 60, max: 604800, step: 60,
      hint: '默认 3600 秒；信号模型调参必须同时满足样本 ≥30 笔并通过回测门禁',
    },

    fail_open_scale: {
      label: 'AI 不可用时仓位',
      unit: '×',
      min: 0, max: 1, step: 0.05,
      hint: 'AI 超时、报错或复核时限耗尽时仍按量化信号开仓，但仓位乘该系数；0.5=半仓；AI 明确否决/观望仍不开仓',
    },
    high_score_threshold: {
      label: '高分免复核线',
      min: 0.5, max: 1, step: 0.01,
      hint: '量化评分达到该值的正式信号跳过 AI 复核，按满仓执行',
    },
    low_score_threshold: {
      label: '低分直接拒绝线',
      min: 0, max: 0.7, step: 0.01,
      hint: '量化评分低于该值的正式信号直接拒绝，不消耗 AI 调用',
    },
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
    review_timeout_sec: {
      label: '单次复核超时',
      unit: '秒',
      min: 5, max: 120, step: 1,
      hint: '单次 AI 复核的最长等待；超时按 AI 不可用降仓处理',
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
      hint: 'AI 复核使用的主模型；从已添加模型中选择，选择后自动同步供应商。模型管理入口在「AI 治理 → AI 供应商」',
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

    decision_schema_version: {
      label: '决策协议版本',
      widget: 'seg',
      options: [
        [2, 'v2 紧凑'],
        [1, 'v1 详细'],
      ],
      hint: 'AI 输出协议版本；建议保持 v2，切换前确认模型提示词兼容',
    },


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
    circuit_breaker_failures: {
      label: '连续失败熔断阈值', unit: '次', min: 0, max: 10, step: 1,
      hint: '连续失败达到该次数后暂停调用该供应商；0=关闭熔断',
    },
    circuit_breaker_sec: {
      label: '熔断冷却时长', unit: '秒', min: 10, max: 600, step: 10,
      hint: '熔断后跳过该供应商的秒数，到期自动恢复',
    },

  },
  evolution: {

    model_id: { label: '自进化模型', widget: 'model', hint: 'auto=跟随启用的供应商，也可指定某个已添加模型；选择入口已迁到「AI 治理 → 运行模型」' },
    reasoning_effort: {
      label: '推理强度',
      widget: 'select',
      options: [
        ['low', '低 · 速度优先'],
        ['medium', '中'],
        ['high', '高 · 推荐'],
        ['max', '极值 · 最慢最深入'],
      ],
      hint: '越高思考越深、耗时越长；复盘建议 high',
    },
    thinking_timeout: { label: '思考超时', unit: '秒', min: 60, max: 600, step: 10, hint: '单次自进化复盘思考的最长等待；范围 60–600 秒' },
    analysis_depth: {
      label: '分析深度',
      widget: 'select',
      options: [
        ['standard', '常规复盘'],
        ['deep', '深度复盘 · 含证据与离场归因'],
      ],
      hint: 'deep 会分析证据链与离场机制，token 消耗更高',
    },
    start_time: {
      label: '复盘开始时间',
      widget: 'datetime',
      hint: '早于此时间的历史人工订单将被过滤，仅复盘之后的量化实盘单；留空=不限制',
    },
    scheduler_enabled: { label: '定时复盘（默认关闭）', hint: '开启后进程内每 60 秒检查一次，到期自动跑批量复盘；关闭时仅保留手动执行' },
    scheduler_interval_min: { label: '定时复盘间隔（分钟）', unit: '分钟', hint: '范围 5–1440 分钟；两次自动批量复盘的最小间隔' },
  },
  journal: {
    enabled: { label: '启用决策经验闭环', hint: '关闭后不再记录决策、不打标、不归档、不注入' },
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
    market_limit: { label: '扫描数量', unit: '个', min: 50, max: 500, hint: '范围 50–500 个；按 24h 成交额取前 N 个 USDT 永续' },
    min_listing_days: { label: '最短上线天数', unit: '天', min: 0, max: 365, step: 1, hint: '只挑选合约上线已满该天数的标的；0=不限制，默认 30 天' },
    min_depth_usd: { label: '最低盘口深度', unit: 'USD', min: 0, max: 1000000000, step: 1000, hint: '盘口 ±1% 名义深度下限，低于该值不进入全市场可交易集合；0=不限制，默认 5 万美元' },
    universe_retention_days: { label: 'universe 快照保留', unit: '天', min: 0, max: 3650, step: 1, hint: '历史全市场快照保留天数，0=永久；默认 365 天，长区间回测依赖它避免幸存者偏差' },
  },
  rl_exec: {
    enabled: { label: '启用 RL 执行', widget: 'switch', hint: '只决定下单方式与限价偏移；关闭时完全走原执行逻辑' },
  },
}