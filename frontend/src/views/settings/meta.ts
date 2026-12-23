import type { FieldMeta } from './types'

//: 面向普通用户的白话说明：覆盖原始技术描述（仅影响展示）
export const PLAIN_HINTS: Record<string, string> = {
  cycle_interval_sec: '多久扫描一次行情；15 秒以上，间隔越短越耗交易所额度',
  max_symbols_per_cycle: '每轮最多检查几个标的（按标的池顺序）',
  scan_concurrency: '同时拉几路 K 线；只影响信号新旧，不增加请求数',
  daily_loss_limit_pct: '当天亏到这个比例就停止开新仓',

  trailing_pct: '价格从浮盈高点回撤这么多就离场（与杠杆无关）；0=关闭',
  partial_tp_at_r: '浮盈达到初始止损距离的几倍时，先平掉一部分仓位；0=关闭',
  partial_tp_ratio: '部分止盈先平掉几成仓位（0.5 = 平一半）',
  roi_table: '按保证金收益率自动平仓：每档填「持仓分钟 + 保证金赚到百分之几就全平」，清空=关闭',
}

export const BASE_META: Record<string, FieldMeta> = {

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
  take_profit_atr_mult: {
    label: '止盈 ATR 倍数',
    unit: '×',
    hint: '止盈价差 = 该倍数 × ATR%，与杠杆无关；当前默认 1.0，与止损同源',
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
    hint: '止盈距离至少是止损距离的该倍数；允许 0.5 支持高胜率小止盈，但必须同时检查扣费后利润因子与期望',
  },
  range_entry_edge: {
    label: '震荡市边缘阈值',
    unit: '比例',
    hint: '震荡市只在区间边缘开仓：多单要求 range_pos ≤ 该值，空单要求 ≥ 1-该值；0.30 表示只在最低/最高 30% 区间开仓',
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
  symbol_cooldown_minutes: { label: '单标的冷却', unit: '分钟', hint: '亏损后该标的的冷却时间' },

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
  ema_fast: { label: 'EMA 快线', unit: '根', hint: '信号计算使用的快线周期；必须小于 EMA 慢线，非法组合回退 9/21' },
  ema_slow: { label: 'EMA 慢线', unit: '根', hint: '信号计算使用的慢线周期；必须大于 EMA 快线，不能超过可用 K 线窗口' },
  rsi_period: { label: 'RSI 周期', unit: '根', hint: '信号计算使用的 RSI 周期；范围 2–200，默认 14' },
  atr_period: { label: 'ATR 周期', unit: '根', hint: 'ATR、止损与波动率指标共用周期；范围 2–100，且不能超过行情 K 线长度' },
  valid_bars: { label: '信号有效期', unit: '根', hint: '默认信号有效根数；范围 1–24' },
  min_24h_quote_volume: { label: '最低 24h 成交额', unit: 'USDT', hint: '低于该成交额的标的跳过，避免流动性不足；默认 300 万' },
  max_spread_pct: { label: '点差上限', unit: '%', hint: '买一卖一价差超过该值拒绝开仓；默认 0.08%' },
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

  request_timeout_sec: { label: '请求超时', unit: '秒', hint: '1ms.news REST/SSE 单次请求的最长等待' },
}

// BASE_META 是按"字段名"索引的扁平表，但有些 key 在多个分组里语义不同。
// 这里按分组覆盖，避免同名字段串成
// "信号模型 trend/meanrev"这种完全不对的标签和选项。
export const GROUP_META: Record<string, Record<string, FieldMeta>> = {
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
