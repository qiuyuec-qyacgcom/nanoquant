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
}

/// 软参数：只有配置默认值/审计展示语义，不参与特征或信号计算。
///
/// 注册表里的整数策略参数都必须在「生效证据」里出现；软参数在此显式登记豁免，
/// 避免「注册了却不被计算」的装饰参数被静默放过。
pub(crate) const SOFT_PARAMS: &[(&str, &str)] = &[("strategy", "stale_exit_hours")];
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
    // 全局资金止损/止盈（单仓保证金收益率%），0.5 秒扫描；0 = 关闭该侧保护。
    // ATR 动态杠杆：allowed = 100 / (stop_atr_mult × ATR% + buffer%)。
    ("risk", "daily_loss_limit_pct", 0.01, 100.0, 1.0),
    ("risk", "symbol_cooldown_minutes", 0.0, 1440.0, 1.0),
    // 策略级奖罚：止损次数与近期平均盈利触发后只锁该策略的新开仓。
    // 实盘开仓风险预算：按本次止损距离把名义额压到权益风险上限内；0 = 关闭。
    ("risk", "max_trade_risk_pct", 0.0, 20.0, 0.5),
    ("risk", "max_portfolio_risk_pct", 0.0, 40.0, 0.5),
    // 净边际门槛：0 = 关闭；开启后低于门槛的新开仓被拒并写审计。
    // 实盘净边际估算使用的单边滑点假设；不影响实际下单价格。
    // 开仓止损距离 = 该倍数 × ATR%，与杠杆无关。
    ("risk", "stop_distance_atr_mult", 0.5, 8.0, 0.1),
    // 止盈距离至少是该倍数 × 止损距离；允许 0.5 以支持高胜率小止盈结构，
    // 回测验证必须同时看扣费后的 profit factor，不能只看胜率。
    ("risk", "min_reward_risk_ratio", 0.5, 10.0, 0.05),
    // 下单 RTT 超过该阈值时暂停开仓（不阻塞平仓），单位毫秒。
    ("strategy", "ema_fast", 1.0, 400.0, 1.0),
    ("strategy", "ema_slow", 2.0, 400.0, 1.0),
    ("strategy", "rsi_period", 2.0, 200.0, 1.0),
    ("strategy", "atr_period", 2.0, 100.0, 1.0),
    ("strategy", "exit_threshold", 0.0, 1.0, 0.01),
    ("strategy", "valid_bars", 1.0, 24.0, 1.0),
    (
        "strategy",
        "min_24h_quote_volume",
        0.0,
        1_000_000_000.0,
        100_000.0,
    ),
    ("strategy", "max_spread_pct", 0.0, 1.0, 0.001),
    ("strategy", "max_data_gaps", 0.0, 20.0, 1.0),
    ("strategy", "data_stale_mult", 1.0, 20.0, 0.1),
    ("strategy", "range_entry_edge", 0.05, 0.5, 0.01),
    // OI 4h 暴增阈值与大户持仓比分位门禁；分位取 0-1。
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
    // RL 执行层：只影响下单方式与限价偏移，默认关闭。
    ("rl_exec", "epsilon", 0.0, 0.5, 0.01),
    ("rl_exec", "max_wait_ms", 0.0, 10000.0, 500.0),
    ("rl_exec", "alpha", 0.01, 1.0, 0.01),
    ("rl_exec", "gamma", 0.5, 0.99, 0.01),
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
    (
        "loss_signature",
        "observe_min_evidence_n",
        1.0,
        10000.0,
        1.0,
    ),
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
        let mut meta = Map::new();
        for (key, default) in object {
            if is_sensitive(group, key) {
                continue;
            }
            let visible = is_visible(group, key);
            let (min, max, step) = range_of(group, key);
            if !visible {
                hidden.push(json!(key));
            }
            meta.insert(
                key.clone(),
                json!({
                    "kind": kind_of(default),
                    "min": min,
                    "max": max,
                    "step": step,
                    "visible": visible,

                    "soft": is_soft(group, key),
                }),
            );
        }
        groups.insert(group.clone(), json!({ "hidden": hidden, "meta": meta }));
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
            strategy["meta"]["range_entry_edge"]["visible"],
            json!(true),
            "非敏感隐藏参数应恢复到参数页: {catalog}"
        );
        assert!(
            !strategy["hidden"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "range_entry_edge"),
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
        assert!(is_soft("strategy", "stale_exit_hours"));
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
    fn v2_threshold_params_are_registered() {
        let d = defaults();
        assert_eq!(d["strategy"]["valid_bars"], json!(6));
        assert!(find("strategy", "valid_bars").is_some());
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
}
