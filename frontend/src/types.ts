interface Account {
  wallet: number
  available: number
  unrealized: number
  margin_used: number
  equity: number
  mode?: string
  source?: string
  stale?: boolean
  updated_at?: number
  positions?: number
  positions_unrealized?: number
  error?: string
}

interface Position {
  id: number
  symbol: string
  partial_tp?: boolean
  partial_taken_at?: number
  side: 'long' | 'short'
  qty: number
  entry_price: number
  mark_price: number
  leverage: number
  margin: number
  sl_price: number
  tp_price: number
  tp_mode?: 'exchange' | 'roi'
  peak_price?: number
  opened_at: number
  closed_at?: number
  exit_price?: number
  exit_reason?: string
  realized_pnl?: number
  unrealized?: number
  unrealized_source?: 'exchange' | 'estimated'
  venue_ts?: number
  notional?: number
  roi_pct?: number
  liquidation_price?: number
  liquidation_estimated?: boolean
  ai_confidence?: number
  ai_reason?: string
  signal_score?: number
  mode: string
  status: string
  trade_id?: number
}

export interface EngineStatus {
  enabled: boolean
  /** 开启后新开仓方向与信号相反，止盈止损按反向仓位镜像 */
  reverse_entry?: boolean
  /** demo=模拟盘(币安测试网), live=实盘(币安主网) */
  mode: 'demo' | 'live'
  env?: string
  env_label?: string
  running: boolean
  heartbeat_age: number
  /** 扫描周期（秒）：后端按这个周期算判活阈值，不是写死的 180 */
  cycle_interval_sec?: number
  /** 判活阈值（秒）：两倍周期加一分钟余量 */
  liveness_threshold_sec?: number
  /** 后台任务状态：alive / stopped / panic / lock_failed / starting */
  runtime_task?: string
  uptime: number
  last_cycle_ts: number
  last_cycle_ms: number
  last_error: string
  halted: string
  account: Account
  positions: Position[]
  /** 交易所限频观测（后端 WeightLimiter 状态） */
  rate_limit?: {
    banned: boolean
    /** 本地试探倒计时（秒），不是交易所解封时间 */
    ban_remaining: number
    /** 交易所声明的真实解封信息；长封禁时才有 */
    declared_until?: number
    declared_remaining?: number
    declared_label?: string
    used_weight: number
    capacity: number
  }
  /** 交易模式体检（双向持仓 + 逐仓） */
  trade_mode?: {
    hedge_mode?: boolean
    need_hedge?: boolean
    need_isolated?: string[]
    margin_known?: number
    with_positions?: string[]
    can_switch?: boolean
    margin?: Record<string, string>
    hint?: string
  }
  stats: {
    trades: number
    win_rate: number
    realized_pnl: number
    consecutive_losses: number
    cooldowns: Record<string, { until: number; reason: string; remaining: number }>
  }
}


export interface NewsItem {
  id: number
  ts: number
  time?: string
  title: string
  summary?: string
  sentiment: string
  importance?: number | null
  symbols: string[]
  source?: { id?: string | null; name?: string | null; type?: string | null } | null
  url?: string
  original?: string
  tags?: string[]
  asset?: string | null
  category?: string | null
  ai?: boolean
  original_truncated?: boolean
  event?: { id: number; sources: number; messages: number; title: string } | null
}

export interface NewsOverview {
  hours: number
  total: number
  events: number
  sources: number
  sentiment: { up: number; down: number; neutral: number }
  sentiment_index: number
  top_symbols: { symbol: string; count: number }[]
}

export interface NewsEvent {
  id: number
  title: string
  sources: number
  messages: number
  first_at?: string | null
  last_update_at?: string | null
  items: NewsItem[]
}

export interface NewsSource {
  id: string
  name: string
  type: string
  members?: number
  recent_messages?: number
  description?: string
}

export interface NewsDigest {
  hour_start: string
  hour_end: string
  message_count: number
  items: { text: string; sentiment: string; sources: string[]; links: string[] }[]
}

export interface NewsStatus {
  enabled: boolean
  configured: boolean
  prefix: string
  mode: string
  last_sync_at: number
  last_id: number
  last_error: string
  messages: number
  events: number
  sources: number
  me: any
}

export interface Mantra {
  id: number
  title: string
  rule: string
  tags: string[]
  category: string
  source: string
  confidence: number
  health: number
  hits: number
  wins: number
  losses: number
  enabled: boolean
  version: number
  superseded_by: number
  created_at: number
  updated_at: number
  expires_at: number
  expired: boolean
  evidence: Record<string, any>
}

export interface AiModel {
  id: number
  provider_id: number
  model: string
  temperature: number
  max_tokens: number
  reasoning_effort?: 'auto' | 'none' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max'
  timeout_sec: number
  created_at: number
  updated_at: number
}

export interface AiProvider {
  id: number
  name: string
  protocol: string
  base_url: string
  model: string
  temperature: number
  max_tokens: number
  reasoning_effort?: 'auto' | 'none' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max'
  timeout_sec: number
  json_mode: boolean
  enabled: boolean
  priority: number
  role: string
  api_key_masked: string
  has_key: boolean
  extra: Record<string, any>
  models: AiModel[]
}

export interface Trade {
  id: number
  symbol: string
  side: string
  qty: number
  entry_price: number
  exit_price: number
  leverage: number
  notional: number
  pnl: number
  pnl_pct: number
  roi_pct: number
  fees: number
  opened_at: number
  closed_at: number
  hold_seconds: number
  exit_reason: string
  ai_confidence: number
  ai_reason: string
  signal_score: number
  mode: string
  reviewed: boolean
  review_note: string
  mantra_ids: number[]
  ai_action: string
  ai_scale: number
  ai_reviewed: boolean
  ai_provider: string
  ai_model: string
  ai_prompt_profile: string
  ai_latency_ms: number
  regime: string
  sub_regime: string
  strategy_type: string
  regime_metrics: Record<string, any>
}

export interface EventItem {
  id: number
  ts: number
  level: string
  category: string
  message: string
  payload: Record<string, any>
}
