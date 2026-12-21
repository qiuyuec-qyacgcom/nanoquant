//! 对冲双腿的纯决策逻辑：盈利接近止盈时开反向腿锁盈，亏损接近止损时开部分反向腿。
//!
//! 这里只做价格/数量计算，不访问数据库与交易所，便于用单测钉住边界。
//! 真正落库与下单由 runtime 的分腿执行层负责。

use serde_json::Value;

/// 对冲配置。默认全关，避免升级后改变既有交易行为。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LegConfig {
    pub(crate) profit_hedge_enabled: bool,
    /// 剩余止盈距离占总目标的比例，达到该比例视为“即将到止盈线”。
    pub(crate) profit_hedge_trigger_ratio: f64,
    /// 盈利对冲腿数量相对主仓的比例。
    pub(crate) profit_hedge_ratio: f64,
    /// 亏损方向对冲：接近止损时反向开部分仓位，替代同向救援加仓。
    pub(crate) loss_hedge_enabled: bool,
    /// 剩余止损距离占总风险的比例，达到该比例视为“即将到止损线”。
    pub(crate) loss_hedge_trigger_ratio: f64,
    /// 亏损对冲腿数量相对主仓的比例。
    pub(crate) loss_hedge_ratio: f64,
    /// 对冲腿自身止损距离，单位是主仓 R（1.0 = 主仓止损距离）。
    pub(crate) loss_hedge_stop_r: f64,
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
            profit_hedge_enabled: strategy["profit_hedge_enabled"].as_bool().unwrap_or(false),
            profit_hedge_trigger_ratio: ratio("profit_hedge_trigger_ratio", 0.2, 0.01, 0.9),
            profit_hedge_ratio: ratio("profit_hedge_ratio", 0.5, 0.05, 1.0),
            loss_hedge_enabled: strategy["loss_hedge_enabled"].as_bool().unwrap_or(false),
            loss_hedge_trigger_ratio: ratio("loss_hedge_trigger_ratio", 0.15, 0.01, 0.9),
            loss_hedge_ratio: ratio("loss_hedge_ratio", 0.5, 0.05, 1.0),
            loss_hedge_stop_r: ratio("loss_hedge_stop_r", 0.5, 0.1, 3.0),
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
        self.profit_hedge_enabled || self.loss_hedge_enabled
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

/// 按主仓比例计算对冲腿数量，向下取整到交易步长；低于最小数量返回 0。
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

/// 盈利对冲腿自身的止盈/止损价。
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

/// 亏损对冲腿自身的止盈/止损价。
///
/// `side` 是对冲腿方向（与主仓相反），`entry` 是对冲腿开仓/成交价；
/// `parent_sl` 是主仓止损价，`parent_risk` 是主仓 entry 到 sl 的距离；
/// `stop_r` 是对冲腿自身止损距离（以主仓 R 为单位）。
/// 止盈放在主仓止损价：价格继续走坏时，对冲腿盈利抵消主仓亏损。
pub(crate) fn loss_hedge_levels(
    side: &str,
    entry: f64,
    parent_sl: f64,
    parent_risk: f64,
    stop_r: f64,
) -> (f64, f64) {
    if !finite_positive(entry)
        || !finite_positive(parent_sl)
        || !parent_risk.is_finite()
        || parent_risk <= 0.0
        || !stop_r.is_finite()
    {
        return (0.0, 0.0);
    }
    let stop_r = stop_r.clamp(0.1, 3.0);
    let (tp, sl) = match side {
        "short" => (parent_sl, entry + parent_risk * stop_r),
        "long" => (parent_sl, entry - parent_risk * stop_r),
        _ => return (0.0, 0.0),
    };
    // 止盈必须在对冲腿的盈利方向；否则不挂止盈。
    let tp_valid = match side {
        "short" => tp < entry,
        "long" => tp > entry,
        _ => false,
    };
    let tp = if tp_valid { tp } else { 0.0 };
    let sl = if sl.is_finite() && sl > 0.0 { sl } else { 0.0 };
    (tp, sl)
}

/// 对冲腿方向：与主仓相反。
fn opposite_side(side: &str) -> &'static str {
    if side == "long" {
        "short"
    } else {
        "long"
    }
}

/// 对冲腿开仓提案：方向、数量与自身 TP/SL。
pub(crate) struct HedgeProposal {
    pub(crate) side: &'static str,
    pub(crate) qty: f64,
    pub(crate) tp: f64,
    pub(crate) sl: f64,
}

/// 亏损对冲提案；未启用、未触发或价位无效返回 None。
#[allow(clippy::too_many_arguments)]
pub(crate) fn loss_hedge_proposal(
    parent_side: &str,
    parent_qty: f64,
    parent_entry: f64,
    parent_sl: f64,
    mark: f64,
    cfg: &LegConfig,
    qty_step: f64,
    min_qty: f64,
) -> Option<HedgeProposal> {
    if !cfg.loss_hedge_enabled
        || !near_stop_loss(
            parent_side,
            parent_entry,
            parent_sl,
            mark,
            cfg.loss_hedge_trigger_ratio,
        )
    {
        return None;
    }
    let side = opposite_side(parent_side);
    let qty = leg_qty(parent_qty, cfg.loss_hedge_ratio, qty_step, min_qty);
    let parent_risk = (parent_entry - parent_sl).abs();
    let (tp, sl) = loss_hedge_levels(side, mark, parent_sl, parent_risk, cfg.loss_hedge_stop_r);
    (tp > 0.0 && sl > 0.0).then_some(HedgeProposal { side, qty, tp, sl })
}

/// 盈利对冲提案；未启用、未触发或价位无效返回 None。
#[allow(clippy::too_many_arguments)]
pub(crate) fn profit_hedge_proposal(
    parent_side: &str,
    parent_qty: f64,
    parent_entry: f64,
    parent_sl: f64,
    parent_tp: f64,
    mark: f64,
    cfg: &LegConfig,
    qty_step: f64,
    min_qty: f64,
) -> Option<HedgeProposal> {
    if !cfg.profit_hedge_enabled
        || !near_take_profit(
            parent_side,
            parent_entry,
            parent_tp,
            mark,
            cfg.profit_hedge_trigger_ratio,
        )
    {
        return None;
    }
    let side = opposite_side(parent_side);
    let qty = leg_qty(parent_qty, cfg.profit_hedge_ratio, qty_step, min_qty);
    let (stop_pct, tp_pct) = risk_percentages(parent_entry, parent_sl, parent_tp);
    let (tp, sl) = hedge_levels(side, mark, stop_pct, tp_pct);
    (sl > 0.0).then_some(HedgeProposal { side, qty, tp, sl })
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
    fn loss_hedge_targets_parent_stop_with_bounded_risk() {
        // 多头主仓 100 -> 90，止损价 90；价格 91 时开空头对冲。
        let (tp, sl) = loss_hedge_levels("short", 91.0, 90.0, 10.0, 0.5);
        assert!((tp - 90.0).abs() < 1e-9);
        assert!((sl - 96.0).abs() < 1e-9);

        // 空头主仓 100 -> 110，止损价 110；价格 109 时开多头对冲。
        let (tp, sl) = loss_hedge_levels("long", 109.0, 110.0, 10.0, 0.5);
        assert!((tp - 110.0).abs() < 1e-9);
        assert!((sl - 104.0).abs() < 1e-9);
    }

    #[test]
    fn loss_hedge_rejects_invalid_levels() {
        assert_eq!(loss_hedge_levels("short", 0.0, 90.0, 10.0, 0.5), (0.0, 0.0));
        assert_eq!(loss_hedge_levels("short", 91.0, 0.0, 10.0, 0.5), (0.0, 0.0));
        assert_eq!(loss_hedge_levels("short", 91.0, 90.0, 0.0, 0.5), (0.0, 0.0));
        // 对冲方向不对：空头对冲止盈应低于开仓价，传错价格时止盈返回 0。
        let (tp, sl) = loss_hedge_levels("short", 89.0, 90.0, 10.0, 0.5);
        assert_eq!(tp, 0.0);
        assert!(sl > 0.0);
    }

    #[test]
    fn config_is_disabled_by_default_and_clamps_values() {
        let cfg = LegConfig::from_strategy(&json!({}));
        assert!(!cfg.any_enabled());
        assert_eq!(cfg.profit_hedge_trigger_ratio, 0.2);
        assert_eq!(cfg.loss_hedge_trigger_ratio, 0.15);
        assert_eq!(cfg.loss_hedge_ratio, 0.5);
        assert_eq!(cfg.loss_hedge_stop_r, 0.5);

        let cfg = LegConfig::from_strategy(&json!({
            "profit_hedge_enabled": true,
            "profit_hedge_trigger_ratio": 5.0,
            "loss_hedge_enabled": true,
            "loss_hedge_trigger_ratio": -1.0,
            "loss_hedge_ratio": 9.0,
            "loss_hedge_stop_r": 9.0,
        }));
        assert!(cfg.profit_hedge_enabled);
        assert!(cfg.loss_hedge_enabled);
        assert_eq!(cfg.profit_hedge_trigger_ratio, 0.9);
        assert_eq!(cfg.loss_hedge_trigger_ratio, 0.01);
        assert_eq!(cfg.loss_hedge_ratio, 1.0);
        assert_eq!(cfg.loss_hedge_stop_r, 3.0);
    }
}
