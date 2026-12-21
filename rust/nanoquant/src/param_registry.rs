use std::sync::OnceLock;

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParamMeta {
    pub group: String,
    pub key: String,
    pub kind: &'static str,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
    pub visible: bool,
    pub ai_writable: bool,
}

/// 这些组的全部非敏感字段可写（含页面可见字段）。
pub(crate) const AI_FULL_WRITABLE_GROUPS: &[&str] = &["strategy"];

/// 组级黑名单：即使整组对 AI 不可见也不得写入，避免新组默认变成可写。
const AI_BLOCKED_GROUPS: &[&str] = &["risk", "symbol_scan", "rl_exec"];

/// 运行时开关：即使不可见也不交给 AI，避免它把自己关掉或切环境。
/// v2 业务门槛同理：盈亏比门槛与信号有效期由人工配置，AI 不得自行放宽。
const AI_BLOCKED_KEYS: &[(&str, &str)] = &[
    ("engine", "mode"),
    ("engine", "enabled"),
    ("engine", "close_on_halt"),
    ("backup", "encrypt"),
    // 指标周期与扫描闸门由人工维护，AI 只能读取，不能改写。
    ("strategy", "ema_fast"),
    ("strategy", "ema_slow"),
    ("strategy", "rsi_period"),
    ("strategy", "atr_period"),
    ("strategy", "valid_bars"),
    ("strategy", "atr_pct_min"),
    ("strategy", "atr_pct_max"),
    ("strategy", "volume_ratio_min"),
    ("strategy", "min_24h_quote_volume"),
    ("strategy", "max_spread_bps"),
    ("strategy", "funding_veto_bps"),
    ("strategy", "max_data_gaps"),
    ("strategy", "data_stale_mult"),
    // 方向集中度由人工维护，AI 不得放宽或关闭以避免自我豁免。
    ("strategy", "same_side_score_penalty"),
];

/// 软参数：只有配置默认值/审计展示语义，不参与特征或信号计算。
///
/// 注册表里的整数策略参数都必须在「生效证据」里出现；软参数在此显式登记豁免，
/// 避免「注册了却不被计算」的装饰参数被静默放过。
pub(crate) const SOFT_PARAMS: &[(&str, &str)] = &[
    ("strategy", "entry_position_guard_max_leverage"),
    ("strategy", "stale_exit_hours"),
];
pub(crate) fn is_soft(group: &str, key: &str) -> bool {
    SOFT_PARAMS.contains(&(group, key))
}

/// 注册表里所有整数语义的策略参数（步长 1）。
///
/// 「注册即生效」回归测试据此推导清单：新增整数参数必须补生效证据或登记为软参数。
#[cfg(test)]
pub(crate) fn integer_strategy_params() -> impl Iterator<Item = &'static str> {
    RANGES
        .iter()
        .filter(|(group, _, _, _, step)| *group == "strategy" && *step == 1.0)
        .map(|(_, key, ..)| *key)
}

pub(crate) const RANGES: &[(&str, &str, f64, f64, f64)] = &[
    ("engine", "cycle_interval_sec", 15.0, 3600.0, 1.0),
    ("engine", "max_positions", 1.0, 10.0, 1.0),
    ("engine", "max_symbols_per_cycle", 1.0, 100.0, 1.0),
    ("engine", "scan_concurrency", 1.0, 20.0, 1.0),
    ("engine", "timezone_offset", -12.0, 14.0, 1.0),
    ("engine", "recv_window_ms", 1000.0, 60000.0, 1000.0),
    ("risk", "max_leverage", 1.0, 100.0, 1.0),
    ("risk", "min_leverage", 1.0, 100.0, 1.0),
    ("risk", "margin_pct", 1.0, 100.0, 1.0),
    ("risk", "trend_max_leverage", 1.0, 20.0, 1.0),
    ("risk", "trend_global_stop_mult", 1.0, 4.0, 0.1),
    // 全局资金止损/止盈（单仓保证金收益率%），0.5 秒扫描；0 = 关闭该侧保护。
    ("risk", "global_stop_loss_pct", 0.0, 100.0, 1.0),
    ("risk", "global_take_profit_pct", 0.0, 100.0, 1.0),
    ("risk", "adl_reduce_score_pct", 0.0, 500.0, 1.0),
    ("risk", "adl_reduce_ratio", 0.05, 1.0, 0.05),
    ("risk", "adl_reduce_cooldown_minutes", 0.0, 1440.0, 5.0),
    (
        "risk",
        "liquidation_cascade_min_usd",
        0.0,
        100000000.0,
        10000.0,
    ),
    ("risk", "liquidation_cascade_volume_ratio", 0.0, 5.0, 0.05),
    ("risk", "liquidation_cascade_ratio", 1.0, 20.0, 0.1),
    ("risk", "liquidation_cascade_slippage_mult", 1.0, 50.0, 0.5),
    ("risk", "liquidation_cascade_reduce_ratio", 0.0, 0.95, 0.05),
    (
        "risk",
        "liquidation_cascade_cooldown_minutes",
        0.0,
        1440.0,
        5.0,
    ),
    ("risk", "liquidation_cascade_oi_drop_pct", 0.0, 50.0, 0.5),
    ("risk", "liquidation_cascade_price_move_pct", 0.0, 50.0, 0.5),
    ("risk", "local_leverage_base", 1.0, 25.0, 1.0),
    ("risk", "local_leverage_score_weight", 0.0, 20.0, 1.0),
    // ATR 动态杠杆：allowed = 100 / (stop_atr_mult × ATR% + buffer%)。
    ("risk", "atr_leverage_buffer_pct", 0.0, 10.0, 0.1),
    ("risk", "atr_leverage_min", 1.0, 50.0, 1.0),
    ("risk", "atr_leverage_max", 1.0, 100.0, 1.0),
    ("risk", "daily_loss_limit_pct", 0.01, 100.0, 1.0),
    ("risk", "max_drawdown_pct", 0.0, 100.0, 1.0),
    ("risk", "consecutive_loss_limit", 1.0, 100.0, 1.0),
    ("risk", "cooldown_minutes", 0.0, 1440.0, 1.0),
    ("risk", "symbol_cooldown_minutes", 0.0, 1440.0, 1.0),
    ("risk", "range_cooldown_minutes", 0.0, 1440.0, 1.0),
    // 策略级奖罚：止损次数与近期平均盈利触发后只锁该策略的新开仓。
    ("risk", "strategy_stop_loss_limit", 0.0, 20.0, 1.0),
    (
        "risk",
        "strategy_stop_loss_window_minutes",
        10.0,
        1440.0,
        10.0,
    ),
    ("risk", "strategy_low_profit_min_trades", 0.0, 50.0, 1.0),
    ("risk", "strategy_low_profit_threshold", -100.0, 100.0, 0.5),
    ("risk", "strategy_cooldown_minutes", 0.0, 1440.0, 5.0),
    ("risk", "min_notional_buffer", 1.0, 10.0, 0.01),
    // 实盘开仓风险预算：按本次止损距离把名义额压到权益风险上限内；0 = 关闭。
    ("risk", "max_trade_risk_pct", 0.0, 20.0, 0.5),
    ("risk", "max_portfolio_risk_pct", 0.0, 40.0, 0.5),
    ("risk", "max_daily_entries", 0.0, 200.0, 1.0),
    // 净边际门槛：0 = 关闭；开启后低于门槛的新开仓被拒并写审计。
    ("risk", "min_expected_net_edge_bps", 0.0, 100.0, 0.5),
    // 实盘净边际估算使用的单边滑点假设；不影响实际下单价格。
    ("risk", "estimated_slippage_bps", 0.0, 100.0, 0.1),
    // 开仓止损距离 = 该倍数 × ATR%，与杠杆无关。
    ("risk", "stop_distance_atr_mult", 0.5, 8.0, 0.1),
    // 止盈距离至少是该倍数 × 止损距离，防止结构变成负期望。
    ("risk", "min_reward_risk_ratio", 1.0, 10.0, 0.05),
    ("risk", "min_equity_usdt", 0.0, 100000.0, 0.1),
    ("risk", "fee_rate_taker", 0.0, 0.01, 0.0001),
    ("risk", "fee_rate_maker", 0.0, 0.01, 0.0001),
    // 下单 RTT 超过该阈值时暂停开仓（不阻塞平仓），单位毫秒。
    ("risk", "max_order_rtt_ms", 100.0, 60000.0, 100.0),
    ("strategy", "ema_fast", 1.0, 400.0, 1.0),
    ("strategy", "ema_slow", 2.0, 400.0, 1.0),
    ("strategy", "rsi_period", 2.0, 200.0, 1.0),
    ("strategy", "atr_period", 2.0, 100.0, 1.0),
    ("strategy", "exit_threshold", 0.0, 1.0, 0.01),
    ("strategy", "valid_bars", 1.0, 24.0, 1.0),
    ("strategy", "atr_pct_min", 0.0, 10.0, 0.01),
    ("strategy", "atr_pct_max", 0.1, 20.0, 0.01),
    ("strategy", "volume_ratio_min", 0.0, 10.0, 0.1),
    (
        "strategy",
        "min_24h_quote_volume",
        0.0,
        1_000_000_000.0,
        100_000.0,
    ),
    ("strategy", "max_spread_bps", 0.0, 100.0, 0.1),
    ("strategy", "funding_veto_bps", 0.0, 100.0, 0.1),
    ("strategy", "max_data_gaps", 0.0, 20.0, 1.0),
    ("strategy", "data_stale_mult", 1.0, 20.0, 0.1),
    ("strategy", "entry_position_guard_pct", 0.5, 1.0, 0.01),
    (
        "strategy",
        "entry_position_guard_max_leverage",
        1.0,
        100.0,
        1.0,
    ),
    // |24h 涨跌| 达到该值暂停追单；0=关闭。
    ("strategy", "entry_extreme_move_pct", 0.0, 100.0, 0.5),
    // 高位追多：区间位置 ≥ 阈值且 24h 涨幅 ≥ 阈值时拒单。
    ("strategy", "entry_chase_range_pos", 0.5, 1.0, 0.01),
    ("strategy", "range_entry_edge", 0.05, 0.5, 0.01),
    ("strategy", "entry_chase_trend_pct", 0.0, 100.0, 0.5),
    // OI 4h 暴增阈值与大户持仓比分位门禁；分位取 0-1。
    ("strategy", "oi_surge_4h_pct", 0.0, 100.0, 0.5),
    ("strategy", "top_ratio_short_low_pct", 0.0, 1.0, 0.01),
    ("strategy", "top_ratio_short_high_pct", 0.0, 1.0, 0.01),
    ("strategy", "top_ratio_long_high_pct", 0.0, 1.0, 0.01),
    // 最长持仓小时数；0=关闭。
    ("strategy", "max_hold_hours", 0.0, 168.0, 0.5),
    // 止盈价差 = 该倍数 × ATR%，与杠杆无关。
    ("strategy", "take_profit_atr_mult", 0.5, 10.0, 0.1),
    ("strategy", "trailing_pct", 0.0, 200.0, 0.1),
    ("strategy", "trailing_arm_r", 0.0, 20.0, 0.1),
    ("strategy", "stale_exit_hours", 0.0, 72.0, 1.0),
    ("strategy", "partial_tp_at_r", 0.0, 20.0, 0.1),
    ("strategy", "partial_tp_ratio", 0.0, 1.0, 0.01),
    // 时间阶梯止盈的 R 门槛；0 表示不设门槛。
    ("strategy", "roi_min_r", 0.0, 20.0, 0.1),
    // 已有同向持仓时新同向候选的降分系数；1=关闭。
    ("strategy", "same_side_score_penalty", 0.5, 1.0, 0.01),
    // RL 执行层：只影响下单方式与限价偏移，默认关闭。
    ("rl_exec", "epsilon", 0.0, 0.5, 0.01),
    ("rl_exec", "max_wait_ms", 0.0, 10000.0, 500.0),
    ("rl_exec", "alpha", 0.01, 1.0, 0.01),
    ("rl_exec", "gamma", 0.5, 0.99, 0.01),
    ("symbol_scan", "interval_hours", 1.0, 24.0, 1.0),
    // 0=全市场；>0 时按成交额截断，仅作为请求保护。
    ("symbol_scan", "max_scan_symbols", 0.0, 800.0, 10.0),
    // 自动换池的目标池大小；缺省回落到 data.max_pool_size，且不超过它。
    ("symbol_scan", "target_pool_size", 1.0, 200.0, 1.0),
    ("symbol_scan", "min_listing_days", 0.0, 365.0, 1.0),
    ("symbol_scan", "min_depth_usd", 0.0, 1.0e9, 1000.0),
    // universe 历史快照保留天数：0=永久；长区间回测依赖该窗口避免幸存者偏差。
    ("symbol_scan", "universe_retention_days", 0.0, 3650.0, 1.0),
    // TP 速度回放。
    ("symbol_scan", "min_resolved_samples", 1.0, 500.0, 1.0),
    ("symbol_scan", "min_tp_hits", 0.0, 500.0, 1.0),
    ("symbol_scan", "min_tp_hit_rate", 0.0, 1.0, 0.01),
    ("symbol_scan", "max_timeout_rate", 0.0, 1.0, 0.01),
    ("ai", "max_calls_per_hour", 1.0, 10000.0, 1.0),
    ("ai", "timeout_sec", 1.0, 300.0, 1.0),
    ("ai", "temperature", 0.0, 2.0, 0.1),
    ("ai", "review_cache_ttl_sec", 0.0, 600.0, 1.0),
    ("ai", "review_concurrency", 1.0, 16.0, 1.0),
    ("ai", "review_budget_sec", 5.0, 120.0, 1.0),
    ("ai", "circuit_breaker_failures", 0.0, 10.0, 1.0),
    ("ai", "circuit_breaker_sec", 10.0, 600.0, 10.0),
    ("data", "kline_limit", 10.0, 1000.0, 10.0),
    ("data", "ticker_ttl_sec", 1.0, 3600.0, 1.0),
    ("data", "kline_ttl_sec", 1.0, 3600.0, 1.0),
    ("data", "keep_days", 1.0, 3650.0, 1.0),
    ("data", "max_pool_size", 1.0, 500.0, 1.0),
    ("data", "book_stale_ms", 500.0, 30000.0, 500.0),
    ("backup", "retention", 1.0, 200.0, 1.0),
    ("system", "event_retention_days", 1.0, 3650.0, 1.0),
    ("system", "signal_retention_days", 1.0, 3650.0, 1.0),
    ("system", "equity_retention_days", 1.0, 3650.0, 1.0),
    ("system", "alert_cooldown_sec", 0.0, 86400.0, 1.0),
    ("system", "alert_digest_minutes", 1.0, 1440.0, 1.0),
    ("system", "api_rate_limit_per_min", 0.0, 100000.0, 1.0),
    ("loss_signature", "observe_daily_budget", 0.0, 10000.0, 1.0),
    (
        "loss_signature",
        "observe_min_evidence_n",
        1.0,
        10000.0,
        1.0,
    ),
    ("loss_signature", "observe_cooldown_hours", 0.0, 720.0, 1.0),
    ("exit_model", "reduce_fraction", 0.05, 0.95, 0.05),
    ("exit_model", "eval_hz", 0.1, 10.0, 0.1),
    ("exit_model", "seq_len", 120.0, 120.0, 1.0),
    ("exit_model", "warmup_bars", 120.0, 480.0, 1.0),
];

static DEFAULTS: OnceLock<Value> = OnceLock::new();

fn defaults() -> &'static Value {
    DEFAULTS.get_or_init(|| {
        serde_json::from_str(crate::config::DEFAULT_SETTINGS_JSON).expect("default_settings.json")
    })
}

pub(crate) fn is_sensitive(group: &str, key: &str) -> bool {
    if group == "security" {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    [
        "secret",
        "password",
        "token",
        "api_key",
        "_enc",
        "webhook",
        "credential",
        "authorization",
        "chat_id",
        "private_key",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 参数页可见性：非敏感字段一律可见，与是否可被 AI 写入无关。
fn is_visible(group: &str, key: &str) -> bool {
    !is_sensitive(group, key)
}

fn is_ai_writable(group: &str, key: &str) -> bool {
    if group == "ai"
        || AI_BLOCKED_GROUPS.contains(&group)
        || AI_BLOCKED_KEYS.contains(&(group, key))
    {
        return false;
    }
    if is_sensitive(group, key) {
        return false;
    }
    // 参数页已全量显示非敏感字段，不再用「是否可见」推断 AI 可写范围；
    // AI 只允许写显式开放的全可写组，其余组保持人工维护。
    AI_FULL_WRITABLE_GROUPS.contains(&group)
}

pub(crate) fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

fn range_of(group: &str, key: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    RANGES
        .iter()
        .find(|(name, field, ..)| *name == group && *field == key)
        .map(|(_, _, min, max, step)| (Some(*min), Some(*max), Some(*step)))
        .unwrap_or((None, None, None))
}

pub(crate) fn catalog() -> Value {
    let mut groups = Map::new();
    for (group, object) in defaults().as_object().unwrap() {
        if group == "security" {
            continue;
        }
        let Some(object) = object.as_object() else {
            continue;
        };
        let mut hidden = Vec::new();
        let mut writable = Vec::new();
        let mut meta = Map::new();
        for (key, default) in object {
            if is_sensitive(group, key) {
                continue;
            }
            let visible = is_visible(group, key);
            let ai_writable = is_ai_writable(group, key);
            let (min, max, step) = range_of(group, key);
            if !visible {
                hidden.push(json!(key));
            }
            if ai_writable {
                writable.push(json!(key));
            }
            meta.insert(
                key.clone(),
                json!({
                    "kind": kind_of(default),
                    "min": min,
                    "max": max,
                    "step": step,
                    "visible": visible,
                    "ai_writable": ai_writable,

                    "soft": is_soft(group, key),
                }),
            );
        }
        groups.insert(
            group.clone(),
            json!({ "hidden": hidden, "writable": writable, "meta": meta }),
        );
    }
    json!({ "groups": groups })
}

pub(crate) fn find(group: &str, key: &str) -> Option<ParamMeta> {
    if is_sensitive(group, key) {
        return None;
    }
    let value = defaults().get(group)?.get(key)?;
    let (min, max, step) = range_of(group, key);
    Some(ParamMeta {
        group: group.to_string(),
        key: key.to_string(),
        kind: kind_of(value),
        min,
        max,
        step,
        visible: is_visible(group, key),
        ai_writable: is_ai_writable(group, key),
    })
}

/// 读取 `strategy` 组里一个注册过的整数参数，并按注册范围校验。
pub(crate) fn strategy_int(strategy: &Value, key: &str) -> Option<usize> {
    let meta = find("strategy", key)?;
    let min = meta.min?;
    let max = meta.max?;
    strategy
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0 && value.fract() == 0.0)
        .filter(|value| (min..=max).contains(value))
        .map(|value| value as usize)
}

/// EMA 快慢周期：两个值都必须在合理范围内，且快线必须短于慢线。
/// 任一缺失、越界或非整数，或快线不短于慢线，一律回退缺省 (9, 21)。
pub(crate) fn ema_periods(strategy: &Value) -> (usize, usize) {
    let fast = strategy
        .get("ema_fast")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && value.fract() == 0.0)
        .map(|value| value as i64)
        .filter(|value| (1..=400).contains(value));
    let slow = strategy
        .get("ema_slow")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && value.fract() == 0.0)
        .map(|value| value as i64)
        .filter(|value| (2..=400).contains(value));
    match (fast, slow) {
        (Some(fast), Some(slow)) if fast < slow => (fast as usize, slow as usize),
        _ => (9, 21),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_hides_sensitive_fields_and_covers_strategy() {
        let catalog = catalog();
        let strategy = &catalog["groups"]["strategy"];
        assert_eq!(
            strategy["meta"]["entry_position_guard_pct"]["visible"],
            json!(true),
            "非敏感隐藏参数应恢复到参数页: {catalog}"
        );
        assert!(
            !strategy["hidden"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "entry_position_guard_pct"),
            "{catalog}"
        );
        assert!(catalog["groups"].get("security").is_none());
        assert!(!serde_json::to_string(&catalog).unwrap().contains("api_key"));
    }

    #[test]
    fn soft_params_are_registered_and_marked_in_the_catalog() {
        for (group, key) in SOFT_PARAMS {
            assert!(find(group, key).is_some(), "{group}.{key} 必须注册");
        }
        assert!(is_soft("strategy", "entry_position_guard_max_leverage"));
        assert!(!is_soft("strategy", "atr_period"));
        assert!(find("strategy", "valid_bars").is_some());
        assert!(find("strategy", "atr_period").is_some());
    }

    #[test]
    fn integer_strategy_params_cover_every_step_one_entry() {
        let listed: Vec<&str> = integer_strategy_params().collect();
        for key in [
            "rsi_period",
            "atr_period",
            "ema_fast",
            "ema_slow",
            "valid_bars",
        ] {
            assert!(listed.contains(&key), "参数必须重新注册: {key}");
        }
        assert!(listed.contains(&"entry_position_guard_max_leverage"));
    }

    #[test]
    fn ema_periods_read_config_and_reject_inverted_pairs() {
        assert_eq!(ema_periods(&json!({})), (9, 21));
        assert_eq!(
            ema_periods(&json!({"ema_fast": 5, "ema_slow": 30})),
            (5, 30)
        );
        assert_eq!(
            ema_periods(&json!({"ema_fast": 30, "ema_slow": 5})),
            (9, 21),
            "快线不短于慢线必须整体回退"
        );
    }

    #[test]
    fn registry_ranges_match_settings_validation() {
        assert_eq!(
            find("engine", "cycle_interval_sec").unwrap().min,
            Some(15.0)
        );
        assert_eq!(find("risk", "max_leverage").unwrap().max, Some(100.0));
        assert_eq!(
            find("risk", "daily_loss_limit_pct").unwrap().min,
            Some(0.01)
        );
        assert_eq!(find("backup", "retention").unwrap().max, Some(200.0));
    }

    #[test]
    fn sensitive_and_runtime_switches_are_not_ai_writable() {
        assert!(is_sensitive("system", "alert_webhook_url"));
        assert!(is_sensitive("system", "alert_telegram_chat_id"));
        assert!(find("system", "alert_webhook_url").is_none());
        assert!(!find("engine", "enabled").unwrap().ai_writable);

        assert!(!find("backup", "encrypt").unwrap().ai_writable);
        assert!(!find("risk", "max_leverage").unwrap().ai_writable);
    }

    #[test]
    fn every_non_sensitive_default_field_is_registered() {
        let defaults: Value = serde_json::from_str(crate::config::DEFAULT_SETTINGS_JSON).unwrap();
        for (group, object) in defaults.as_object().unwrap() {
            if group == "security" {
                continue;
            }
            for key in object.as_object().unwrap().keys() {
                if is_sensitive(group, key) {
                    continue;
                }
                assert!(find(group, key).is_some(), "{group}.{key} 未注册");
            }
        }
    }

    #[test]
    fn require_agreement_is_removed_from_defaults() {
        let defaults: Value = serde_json::from_str(crate::config::DEFAULT_SETTINGS_JSON).unwrap();
        assert!(
            defaults
                .get("ai")
                .and_then(|ai| ai.get("require_agreement"))
                .is_none(),
            "default_settings.json 不应再包含 ai.require_agreement"
        );
        assert!(
            find("ai", "require_agreement").is_none(),
            "param_registry 不应再注册 ai.require_agreement"
        );
    }

    #[test]
    fn ai_cannot_write_its_own_config_or_engine_mode() {
        assert!(!is_ai_writable("ai", "enabled"));
        assert!(!is_ai_writable("engine", "mode"));
    }

    #[test]
    fn ai_writable_covers_hidden_and_core_groups_only() {
        assert!(
            find("strategy", "entry_position_guard_max_leverage")
                .unwrap()
                .ai_writable,
            "隐藏参数可写"
        );
        assert!(
            !find("risk", "max_leverage").unwrap().ai_writable,
            "风控核心不可写"
        );
        assert!(
            !find("engine", "cycle_interval_sec").unwrap().ai_writable,
            "可见运行参数不可写"
        );
        assert!(
            !find("system", "log_level").unwrap().ai_writable,
            "可见日志参数不可写"
        );
        assert!(
            !is_ai_writable("ai", "enabled"),
            "调参总开关必须由人工维护，AI 不可写"
        );
    }

    #[test]
    fn risk_is_not_ai_writable_after_a_phase() {
        assert!(
            !crate::param_registry::find("risk", "max_leverage")
                .unwrap()
                .ai_writable
        );
        assert!(
            !crate::param_registry::find("risk", "stop_distance_atr_mult")
                .unwrap()
                .ai_writable
        );
        assert!(!is_ai_writable("risk", "future_hidden_field"));
    }

    #[test]
    fn symbol_scan_group_is_visible_and_ai_blocked() {
        let value = crate::param_registry::catalog();
        let group = &value["groups"]["symbol_scan"];
        assert_eq!(
            group["meta"]["enabled"]["visible"],
            serde_json::json!(true),
            "enabled 应可见"
        );
        for key in [
            "interval_hours",
            "max_scan_symbols",
            "min_listing_days",
            "min_depth_usd",
            "universe_retention_days",
            "min_resolved_samples",
            "min_tp_hits",
            "min_tp_hit_rate",
            "max_timeout_rate",
        ] {
            assert_eq!(
                group["meta"][key]["visible"],
                serde_json::json!(true),
                "{key} 应可见"
            );
        }
        assert_eq!(group["writable"], serde_json::json!([]));
        assert_eq!(
            find("symbol_scan", "interval_hours").unwrap().min,
            Some(1.0)
        );
        assert_eq!(
            find("symbol_scan", "interval_hours").unwrap().max,
            Some(24.0)
        );
        assert_eq!(
            find("symbol_scan", "max_scan_symbols").unwrap().min,
            Some(0.0)
        );
        assert_eq!(
            find("symbol_scan", "max_scan_symbols").unwrap().max,
            Some(800.0)
        );
        assert_eq!(
            find("symbol_scan", "min_listing_days").unwrap().min,
            Some(0.0)
        );
        assert_eq!(
            find("symbol_scan", "min_listing_days").unwrap().max,
            Some(365.0)
        );
        assert_eq!(
            find("symbol_scan", "min_listing_days").unwrap().step,
            Some(1.0)
        );
        assert_eq!(
            find("symbol_scan", "interval_hours").unwrap().step,
            Some(1.0)
        );
        assert_eq!(
            find("symbol_scan", "max_scan_symbols").unwrap().step,
            Some(10.0)
        );
        let defaults = defaults();
        assert_eq!(defaults["symbol_scan"]["enabled"], json!(true));
        assert_eq!(defaults["symbol_scan"]["interval_hours"], json!(3));
        assert_eq!(defaults["symbol_scan"]["max_scan_symbols"], json!(0));
        assert_eq!(defaults["symbol_scan"]["min_listing_days"], json!(30));
        assert_eq!(defaults["symbol_scan"]["min_depth_usd"], json!(50000));
        assert_eq!(defaults["symbol_scan"]["min_resolved_samples"], json!(20));
        assert_eq!(
            defaults["symbol_scan"]["universe_retention_days"],
            json!(365)
        );
        assert!(!is_ai_writable("symbol_scan", "enabled"));
        assert!(!is_ai_writable("symbol_scan", "future_hidden_field"));
    }

    #[test]
    fn v2_threshold_params_are_registered() {
        let d = defaults();
        assert_eq!(d["strategy"]["valid_bars"], json!(6));
        assert!(find("strategy", "valid_bars").is_some());
        assert_eq!(d["ai"]["use_invalidation_price"], json!(false));
        assert_eq!(d["ai"]["use_entry_price"], json!(false));
        assert!(is_visible("ai", "use_invalidation_price"));
        assert!(is_visible("ai", "use_entry_price"));
    }

    #[test]
    fn max_symbols_per_cycle_is_visible_in_manual_settings() {
        assert!(
            is_visible("engine", "max_symbols_per_cycle"),
            "每轮扫描标的必须能在参数配置页修改"
        );
        assert_eq!(
            find("engine", "max_symbols_per_cycle").unwrap().min,
            Some(1.0)
        );
    }

    #[test]
    fn provider_order_and_circuit_params_are_registered() {
        let d = defaults();
        assert_eq!(d["ai"]["provider_order_mode"], json!("fastest"));
        assert_eq!(d["ai"]["circuit_breaker_failures"], json!(3));
        assert_eq!(d["ai"]["circuit_breaker_sec"], json!(60));
        for key in [
            "provider_order_mode",
            "circuit_breaker_failures",
            "circuit_breaker_sec",
        ] {
            assert!(is_visible("ai", key), "{key} 应在 AI 参数页可见");
        }
        assert_eq!(
            find("ai", "circuit_breaker_failures").unwrap().max,
            Some(10.0)
        );
        assert_eq!(find("ai", "circuit_breaker_sec").unwrap().min, Some(10.0));
        assert_eq!(find("ai", "circuit_breaker_sec").unwrap().max, Some(600.0));
        assert!(!is_ai_writable("ai", "provider_order_mode"));
    }

    #[test]

    fn prompt_profile_param_is_registered() {
        assert_eq!(defaults()["ai"]["prompt_profile"], json!("full"));
        assert!(is_visible("ai", "prompt_profile"), "档位应在 AI 参数页可见");
        assert_eq!(find("ai", "prompt_profile").unwrap().kind, "string");
        assert!(!is_ai_writable("ai", "prompt_profile"));
    }
}
