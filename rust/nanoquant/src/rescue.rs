//! 救援双腿的纯决策逻辑：亏损接近止损时开同向救援腿，盈利接近止盈时开反向对冲腿。
//!
//! 这里只做价格/数量计算，不访问数据库与交易所，便于用单测钉住边界。
//! 真正落库与下单由 runtime 的分腿执行层负责。

use serde_json::Value;

/// 救援与对冲的配置。默认全关，避免升级后改变既有交易行为。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LegConfig {
    pub(crate) rescue_enabled: bool,
    /// 剩余止损距离占总风险的比例，达到该比例视为“即将到止损线”。
    pub(crate) rescue_trigger_ratio: f64,
    /// 救援腿数量相对主仓的比例。
    pub(crate) rescue_add_ratio: f64,
    /// 每个主仓最多允许开几条救援腿。
    pub(crate) rescue_max_adds: usize,
    /// 合并后按主仓止损价计算的亏损上限（占总权益百分比）。
    pub(crate) rescue_max_risk_pct: f64,
    pub(crate) profit_hedge_enabled: bool,
    /// 剩余止盈距离占总目标的比例，达到该比例视为“即将到止盈线”。
    pub(crate) profit_hedge_trigger_ratio: f64,
    /// 对冲腿数量相对主仓的比例。
    pub(crate) profit_hedge_ratio: f64,
    pub(crate) qty_step: f64,
    pub(crate) min_qty: f64,
}

impl LegConfig {
    pub(crate) fn from_strategy(strategy: &Value) -> Self {
        let ratio = |key: &str, default: f64, low: f64, high: f64| {
            strategy[key]
                .as_f64()
                .filter(|value| value.is_finite())
                .unwrap_or(default)
                .clamp(low, high)
        };
        Self {
            rescue_enabled: strategy["rescue_enabled"].as_bool().unwrap_or(false),
            rescue_trigger_ratio: ratio("rescue_trigger_ratio", 0.2, 0.01, 0.9),
            rescue_add_ratio: ratio("rescue_add_ratio", 0.3, 0.05, 1.0),
            rescue_max_adds: strategy["rescue_max_adds"]
                .as_i64()
                .unwrap_or(1)
                .clamp(0, 3) as usize,
            rescue_max_risk_pct: ratio("rescue_max_risk_pct", 1.5, 0.1, 10.0),
            profit_hedge_enabled: strategy["profit_hedge_enabled"].as_bool().unwrap_or(false),
            profit_hedge_trigger_ratio: ratio("profit_hedge_trigger_ratio", 0.2, 0.01, 0.9),
            profit_hedge_ratio: ratio("profit_hedge_ratio", 0.5, 0.05, 1.0),
            qty_step: strategy["qty_step"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(0.001),
            min_qty: strategy["min_qty"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(0.001),
        }
    }

    pub(crate) fn any_enabled(&self) -> bool {
        self.rescue_enabled || self.profit_hedge_enabled
    }
}

/// 多头：价格跌到 entry 与 sl 之间、且剩余距离 ≤ ratio 时触发；
/// 空头镜像。价格已越过止损时返回 false，交给硬止损处理。
pub(crate) fn near_stop_loss(side: &str, entry: f64, sl: f64, mark: f64, ratio: f64) -> bool {
    if !finite_positive(entry) || !finite_positive(sl) || !finite_positive(mark) {
        return false;
    }
    let risk = (entry - sl).abs();
    if risk <= 0.0 {
        return false;
    }
    let (on_loss_side, remaining) = match side {
        "long" => (mark < entry && mark > sl, (mark - sl) / risk),
        "short" => (mark > entry && mark < sl, (sl - mark) / risk),
        _ => return false,
    };
    on_loss_side && remaining <= ratio
}

/// 多头：价格涨到 entry 与 tp 之间、且剩余距离 ≤ ratio 时触发；空头镜像。
pub(crate) fn near_take_profit(side: &str, entry: f64, tp: f64, mark: f64, ratio: f64) -> bool {
    if !finite_positive(entry) || !finite_positive(tp) || !finite_positive(mark) {
        return false;
    }
    let reward = (tp - entry).abs();
    if reward <= 0.0 {
        return false;
    }
    let (on_profit_side, remaining) = match side {
        "long" => (mark > entry && mark < tp, (tp - mark) / reward),
        "short" => (mark < entry && mark > tp, (mark - tp) / reward),
        _ => return false,
    };
    on_profit_side && remaining <= ratio
}

/// 按主仓比例计算救援腿数量，向下取整到交易步长；低于最小数量返回 0。
pub(crate) fn leg_qty(parent_qty: f64, ratio: f64, step: f64, min_qty: f64) -> f64 {
    if !finite_positive(parent_qty) || !ratio.is_finite() || ratio <= 0.0 {
        return 0.0;
    }
    let raw = parent_qty * ratio;
    let stepped = if step.is_finite() && step > 0.0 {
        (raw / step).floor() * step
    } else {
        raw
    };
    let qty = if stepped >= min_qty { stepped } else { 0.0 };
    if qty > 0.0 {
        (qty * 1e8).round() / 1e8
    } else {
        0.0
    }
}

/// 合并主仓与救援腿后，按主仓止损价计算的亏损额。
pub(crate) fn projected_loss(
    parent_qty: f64,
    parent_entry: f64,
    add_qty: f64,
    add_price: f64,
    sl: f64,
) -> f64 {
    let total = parent_qty + add_qty;
    if !finite_positive(total)
        || !finite_positive(parent_entry)
        || !finite_positive(add_price)
        || !finite_positive(sl)
    {
        return f64::INFINITY;
    }
    let average = (parent_qty * parent_entry + add_qty * add_price) / total;
    (average - sl).abs() * total
}

/// 从主仓 entry/sl/tp 反推价格百分比（百分数，1.0 = 1%）。
pub(crate) fn risk_percentages(entry: f64, sl: f64, tp: f64) -> (f64, f64) {
    if !finite_positive(entry) {
        return (0.0, 0.0);
    }
    let stop_pct = if finite_positive(sl) {
        (sl - entry).abs() / entry * 100.0
    } else {
        0.0
    };
    let tp_pct = if finite_positive(tp) {
        (tp - entry).abs() / entry * 100.0
    } else {
        0.0
    };
    (stop_pct, tp_pct)
}

/// 反向子腿自身的止盈/止损价。
///
/// `side` 是子腿方向（与主仓相反），`entry` 是子腿开仓/成交价；
/// `stop_pct`/`tp_pct` 来自主仓（百分数）。返回 `(tp, sl)`；
/// `tp_pct` 为 0 表示不挂止盈，此时 `tp` 返回 0。
pub(crate) fn hedge_levels(side: &str, entry: f64, stop_pct: f64, tp_pct: f64) -> (f64, f64) {
    if !finite_positive(entry) || !stop_pct.is_finite() || !tp_pct.is_finite() {
        return (0.0, 0.0);
    }
    let stop_pct = stop_pct.clamp(0.01, 50.0);
    let tp_pct = tp_pct.max(0.0);
    let (tp, sl) = match side {
        "short" => (
            entry * (1.0 - tp_pct / 100.0),
            entry * (1.0 + stop_pct / 100.0),
        ),
        "long" => (
            entry * (1.0 + tp_pct / 100.0),
            entry * (1.0 - stop_pct / 100.0),
        ),
        _ => return (0.0, 0.0),
    };
    let tp = if tp_pct > 0.0 && tp.is_finite() && tp > 0.0 {
        tp
    } else {
        0.0
    };
    let sl = if sl.is_finite() && sl > 0.0 { sl } else { 0.0 };
    (tp, sl)
}

/// 救援腿并入主仓后，按新均价和原止盈百分比重算止盈。
///
/// 止损价保持不变，继续守原风险上限；`old_tp <= 0` 时返回 0（不挂止盈）。
pub(crate) fn recalc_take_profit(side: &str, old_entry: f64, old_tp: f64, new_entry: f64) -> f64 {
    if !finite_positive(old_entry) || !finite_positive(new_entry) || !finite_positive(old_tp) {
        return 0.0;
    }
    let tp_pct = (old_tp - old_entry).abs() / old_entry;
    let tp = match side {
        "long" => new_entry * (1.0 + tp_pct),
        "short" => new_entry * (1.0 - tp_pct),
        _ => 0.0,
    };
    if tp.is_finite() && tp > 0.0 {
        tp
    } else {
        0.0
    }
}

/// 从仓位 features JSON 读取腿类型；老仓没有该字段时按主仓处理。
pub(crate) fn leg_type(features: &str) -> String {
    serde_json::from_str::<Value>(features)
        .ok()
        .and_then(|value| {
            value
                .get("leg_type")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// 从仓位 features JSON 读取父仓 id；主仓返回 None。
pub(crate) fn parent_id(features: &str) -> Option<i64> {
    serde_json::from_str::<Value>(features)
        .ok()
        .and_then(|value| value.get("parent_position_id").and_then(Value::as_i64))
}

/// 生成腿元数据，写入 positions.features，避免额外加列。
pub(crate) fn leg_features(kind: &str, parent_id: i64) -> String {
    serde_json::json!({
        "leg_type": kind,
        "parent_position_id": parent_id,
    })
    .to_string()
}

/// 主仓 features 里已记录的救援腿数量。实盘救援腿合并进主仓，用该数组留痕。
pub(crate) fn rescue_leg_count(features: &str) -> usize {
    serde_json::from_str::<Value>(features)
        .ok()
        .and_then(|value| {
            value
                .get("rescue_legs")
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(0)
}

/// 把一条救援腿追加进主仓 features，保留原有策略上下文。
pub(crate) fn append_rescue_leg(
    features: &str,
    qty: f64,
    price: f64,
    ts: i64,
    order_id: &str,
) -> String {
    let mut value = serde_json::from_str::<Value>(features)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let Some(object) = value.as_object_mut() else {
        return features.to_string();
    };
    let legs = object
        .entry("rescue_legs")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(rows) = legs.as_array_mut() {
        rows.push(serde_json::json!({
            "qty": qty,
            "price": price,
            "ts": ts,
            "client_order_id": order_id,
        }));
    }
    value.to_string()
}

fn finite_positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_loss_trigger_only_fires_near_the_line() {
        assert!(near_stop_loss("long", 100.0, 90.0, 92.0, 0.2));
        assert!(!near_stop_loss("long", 100.0, 90.0, 95.0, 0.2));
        assert!(!near_stop_loss("long", 100.0, 90.0, 89.0, 0.2));
        assert!(near_stop_loss("short", 100.0, 110.0, 108.0, 0.2));
        assert!(!near_stop_loss("short", 100.0, 110.0, 105.0, 0.2));
        assert!(!near_stop_loss("short", 100.0, 110.0, 111.0, 0.2));
    }

    #[test]
    fn take_profit_trigger_only_fires_near_the_target() {
        assert!(near_take_profit("long", 100.0, 120.0, 118.0, 0.2));
        assert!(!near_take_profit("long", 100.0, 120.0, 110.0, 0.2));
        assert!(near_take_profit("short", 100.0, 80.0, 82.0, 0.2));
        assert!(!near_take_profit("short", 100.0, 80.0, 90.0, 0.2));
    }

    #[test]
    fn leg_qty_respects_step_and_minimum() {
        assert_eq!(leg_qty(1.0, 0.3, 0.001, 0.001), 0.3);
        assert_eq!(leg_qty(0.01, 0.3, 0.001, 0.001), 0.003);
        assert_eq!(leg_qty(0.001, 0.3, 0.001, 0.001), 0.0);
        assert_eq!(leg_qty(1.0, 0.0, 0.001, 0.001), 0.0);
    }

    #[test]
    fn projected_loss_uses_combined_average_entry() {
        // 主仓 1@100，补 0.3@92，止损 90：均价 98.1538，1.3 张总亏损 10.6
        let loss = projected_loss(1.0, 100.0, 0.3, 92.0, 90.0);
        assert!((loss - 10.6).abs() < 1e-9);
    }

    #[test]
    fn risk_percentages_derive_from_parent_levels() {
        let (stop, tp) = risk_percentages(100.0, 90.0, 120.0);
        assert!((stop - 10.0).abs() < 1e-9);
        assert!((tp - 20.0).abs() < 1e-9);
        assert_eq!(risk_percentages(0.0, 90.0, 120.0), (0.0, 0.0));
        assert_eq!(risk_percentages(100.0, 0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn hedge_levels_inherit_parent_percentages() {
        let (tp, sl) = hedge_levels("short", 117.0, 10.0, 20.0);
        assert!((sl - 128.7).abs() < 1e-9);
        assert!((tp - 93.6).abs() < 1e-9);
        let (tp, sl) = hedge_levels("long", 117.0, 10.0, 20.0);
        assert!((tp - 140.4).abs() < 1e-9);
        assert!((sl - 105.3).abs() < 1e-9);
    }

    #[test]
    fn hedge_levels_without_take_profit_only_returns_stop() {
        let (tp, sl) = hedge_levels("short", 117.0, 10.0, 0.0);
        assert_eq!(tp, 0.0);
        assert!((sl - 128.7).abs() < 1e-9);
    }

    #[test]
    fn recalc_take_profit_keeps_percentage_on_new_entry() {
        let tp = recalc_take_profit("long", 100.0, 110.0, 97.923_076_923_076_92);
        assert!((tp - 107.715_384_615_384_6).abs() < 1e-9);
        let tp = recalc_take_profit("short", 100.0, 90.0, 98.0);
        assert!((tp - 88.2).abs() < 1e-9);
        assert_eq!(recalc_take_profit("long", 100.0, 0.0, 98.0), 0.0);
        assert_eq!(recalc_take_profit("long", 100.0, 110.0, 0.0), 0.0);
    }

    #[test]
    fn rescue_leg_ledger_preserves_existing_features() {
        let features = r#"{"regime":"range","rescue_legs":[{"qty":0.1}]}"#;
        assert_eq!(rescue_leg_count(features), 1);
        let updated = append_rescue_leg(features, 0.2, 95.0, 123, "nq-rescue-1");
        let value: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(value["regime"], "range");
        assert_eq!(value["rescue_legs"].as_array().unwrap().len(), 2);
        assert_eq!(rescue_leg_count(&updated), 2);
    }

    #[test]
    fn rescue_leg_ledger_starts_from_empty_or_invalid_features() {
        let updated = append_rescue_leg("", 0.3, 90.0, 1, "nq-rescue-2");
        assert_eq!(rescue_leg_count(&updated), 1);
    }

    #[test]
    fn config_is_disabled_by_default_and_clamps_values() {
        let cfg = LegConfig::from_strategy(&json!({}));
        assert!(!cfg.any_enabled());
        assert_eq!(cfg.rescue_trigger_ratio, 0.2);
        assert_eq!(cfg.rescue_max_adds, 1);

        let cfg = LegConfig::from_strategy(&json!({
            "rescue_enabled": true,
            "rescue_trigger_ratio": 5.0,
            "rescue_max_adds": 9,
            "rescue_max_risk_pct": 0.0,
        }));
        assert!(cfg.rescue_enabled);
        assert_eq!(cfg.rescue_trigger_ratio, 0.9);
        assert_eq!(cfg.rescue_max_adds, 3);
        assert_eq!(cfg.rescue_max_risk_pct, 0.1);
    }
}
