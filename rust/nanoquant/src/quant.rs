//! 量化内核：只做纯计算，不碰数据库、网络、时钟与全局状态。
//!
//! 依赖方向固定为 `runtime → quant`：内核只接收已经加载好的行情与参数，
//! 输出候选开仓信号与落库所需的特征文本。这样实盘、回测与单测可以共用
//! 同一套规则，不会因为取数路径不同而算出两种结论。
//!
//! 半 AI 边界：内核只产出「量化结论」，不判断 AI 是否同意；
//! AI 复核与最终下单由 runtime 在上层处理。

use nanoquant_model_sdk::{Action, Signal};
use serde_json::{json, Value};

/// 一次候选开仓的量化结论。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EntrySignal {
    pub(crate) side: String,
    pub(crate) score: f64,
    pub(crate) quant_side: Option<String>,
    pub(crate) quant_score: Option<f64>,
    pub(crate) preview_side: Option<String>,
    pub(crate) preview_score: Option<f64>,
    pub(crate) quant_passed: bool,
    /// 量化信号给出的理由；仅审计用，空表示没有信号。
    pub(crate) reason: Option<String>,
    pub(crate) leverage: f64,
    pub(crate) margin_pct: f64,
    pub(crate) stop_price: f64,
    pub(crate) take_profit: f64,
    pub(crate) scale: f64,
    pub(crate) journal_snapshot: Value,
}

/// 特征与标识构建的输入：注入 ID 需要先拿到信号方向，故分两步。
pub(crate) struct EntryFeatureInput<'a> {
    pub(crate) mode: &'a str,
    pub(crate) symbol: &'a str,
    pub(crate) close_time: i64,
    pub(crate) atr_pct: f64,
    pub(crate) vol_ratio: f64,
    pub(crate) quote_volume: f64,
    pub(crate) spread_bps: f64,
    pub(crate) trend_consistency: f64,
    pub(crate) volume_impact: f64,
    pub(crate) chase_distance_pct: f64,
    pub(crate) signal: &'a EntrySignal,
}

/// 落库所需的特征文本与确定性标识。
pub(crate) struct EntryFeatures {
    pub(crate) features_text: String,
    pub(crate) client_id: String,
    pub(crate) decision_id: String,
}

/// 决策 ID：mode + symbol + 信号 K 线 close_time + 方向。
///
/// 同一根 K 线在同一环境下重复扫描必须得到同一个 ID，用来把
/// 信号审计、订单、持仓、成交串成一条链；方向不同视为两次不同决策。
pub(crate) fn decision_id_of(mode: &str, symbol: &str, close_time: i64, side: &str) -> String {
    format!("{mode}:{symbol}:{close_time}:{side}")
}

/// 半 AI 模式下由本地规则决定杠杆：基准杠杆按评分相对中性值 0.5 做加减，
/// 最后夹到全局上下限并取整。杠杆只跟随信号强度，不再跟随波动目标。
pub(crate) fn local_leverage(
    score: f64,
    base: f64,
    score_weight: f64,
    min_lev: f64,
    max_lev: f64,
) -> f64 {
    // 评分带方向：负数是空头，杠杆按强度计算；只有真正的 0 分
    // （如非 fusion 预览信号）才按中性 0.5 处理，避免空头被当成无评分。
    let score = if !score.is_finite() || score == 0.0 {
        0.5
    } else {
        score.abs().clamp(0.0, 1.0)
    };
    (base + (score - 0.5) * score_weight)
        .clamp(min_lev, max_lev)
        .round()
}

/// ATR 动态杠杆上限：让 1.8×ATR 的止损距离始终小于强平距离。
///
/// `allowed = floor(100 / (stop_atr_mult × atr_pct + buffer_pct))`，
/// 其中 buffer 覆盖维持保证金与滑点/跳空；结果夹到配置的上下限。
pub(crate) fn atr_leverage_cap(risk: &Value, atr_pct: f64) -> Option<f64> {
    if !risk["atr_leverage_enabled"].as_bool().unwrap_or(true) {
        return None;
    }
    if !(atr_pct.is_finite() && atr_pct > 0.0) {
        return None;
    }
    let stop_mult = risk["stop_distance_atr_mult"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.0);
    let buffer = risk["atr_leverage_buffer_pct"]
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.8);
    let min_cap = risk["atr_leverage_min"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(5.0);
    let max_cap = risk["atr_leverage_max"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(16.0)
        // 复用全局杠杆上限：ATR 上限不能高于 max_leverage。
        .min(
            risk["max_leverage"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(100.0),
        );
    let min_cap = min_cap.min(max_cap);
    let distance_pct = stop_mult * atr_pct + buffer;
    if !(distance_pct.is_finite() && distance_pct > 0.0) {
        return None;
    }
    Some((100.0 / distance_pct).floor().clamp(min_cap, max_cap))
}

/// NQ-QXQY 模型方向的输入：模型只给方向/评分/止损建议，杠杆与仓位仍由本地风控计算。
pub(crate) struct ModelEntryInput<'a> {
    pub(crate) signal: &'a Signal,
    pub(crate) mark_price: f64,
    pub(crate) atr_pct: f64,
    pub(crate) risk: &'a Value,
    pub(crate) strategy: &'a Value,
    pub(crate) exchange_max_leverage: Option<i64>,
    pub(crate) model_version: &'a str,
}

/// 把模型信号转成入场内核的统一信号：杠杆/保证金/波动缩放全部本地计算，
/// 止损价按模型建议距离换算后再由风控层裁剪。
pub(crate) fn evaluate_model_entry(input: &ModelEntryInput<'_>) -> EntrySignal {
    let action = input.signal.action;
    let side = action.as_str().to_string();
    let strength = input.signal.score.clamp(0.0, 1.0);
    // 方向分必须保留符号：多头正分、空头负分。
    // 杠杆等强度逻辑统一对分数取绝对值，避免空头被当成 0 分或正分。
    let score = match action {
        Action::Short => -strength,
        Action::Flat => 0.0,
        Action::Long => strength,
    };
    let upper = input.risk["max_leverage"]
        .as_i64()
        .unwrap_or(100)
        .min(
            input
                .exchange_max_leverage
                .filter(|value| *value > 0)
                .unwrap_or(100),
        )
        .clamp(1, 100);
    let lower = input.risk["min_leverage"]
        .as_i64()
        .unwrap_or(1)
        .clamp(1, upper);
    let leverage = local_leverage(
        score,
        input.risk["local_leverage_base"].as_f64().unwrap_or(10.0),
        input.risk["local_leverage_score_weight"]
            .as_f64()
            .unwrap_or(10.0),
        lower as f64,
        upper as f64,
    );
    // ATR 越高，1.8×ATR 止损离强平价越近；用动态上限把杠杆压在爆仓线以内。
    let leverage =
        atr_leverage_cap(input.risk, input.atr_pct).map_or(leverage, |cap| leverage.min(cap));
    // 单仓保证金比例来自 risk.margin_pct：名义额 = 权益 × margin% × 杠杆。
    let margin_pct = input.risk["margin_pct"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(100.0)
        .clamp(0.0, 100.0);
    // 止损与止盈同源：SL 价差 = stop_distance_atr_mult × ATR%，不再由模型建议距离决定。
    let stop_mult = input.risk["stop_distance_atr_mult"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.0);
    let stop_pct = (stop_mult * input.atr_pct).clamp(0.5, 8.0);
    // 止盈与止损同源：TP 价差 = take_profit_atr_mult × ATR%，不再按保证金收益率换算。
    // 盈亏比下限来自 risk.min_reward_risk_ratio：TP 至少是 SL 的该倍数。
    // TP 比 SL 近时，40% 左右的胜率扣费后必亏；止损被 ATR 上限钳制时
    // 也按实际止损距离守住这个比例。
    let min_rr = input.risk["min_reward_risk_ratio"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0);
    let take_profit_mult = input.strategy["take_profit_atr_mult"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.5);
    let tp_move_pct = (take_profit_mult * input.atr_pct)
        .max(stop_pct * min_rr)
        .clamp(0.1, 50.0);
    let base_price = input.mark_price;
    let take_profit = if take_profit_mult > 0.0 && input.atr_pct > 0.0 {
        match action {
            Action::Long => base_price * (1.0 + tp_move_pct / 100.0),
            Action::Short => base_price * (1.0 - tp_move_pct / 100.0),
            Action::Flat => 0.0,
        }
    } else {
        0.0
    };
    let stop_price = match action {
        Action::Long => base_price * (1.0 - stop_pct / 100.0),
        Action::Short => base_price * (1.0 + stop_pct / 100.0),
        Action::Flat => 0.0,
    };
    let scale = 1.0;
    let votes = serde_json::to_value(&input.signal.factor_scores).unwrap_or_else(|_| json!([]));
    EntrySignal {
        side,
        score,
        quant_side: Some(action.as_str().to_string()),
        quant_score: Some(score),
        preview_side: Some(action.as_str().to_string()),
        preview_score: Some(score),
        quant_passed: true,
        reason: Some(format!(
            "nq_qxqy:{version}:score={score:.3}:edge_bps={edge:.1}",
            version = input.model_version,
            edge = input.signal.expected_edge_bps
        )),
        leverage,
        margin_pct,
        stop_price,
        take_profit,
        scale,
        journal_snapshot: json!({
            "model_version": input.model_version,
            "model_score": score,
            "factor_scores": votes,
            "expected_edge_bps": input.signal.expected_edge_bps,
            "horizon_bars": input.signal.horizon_bars,
            "max_hold_minutes": input.signal.max_hold_minutes,
            "suggested_stop_atr_band": input.signal.stop_atr_band,
            "direction_strength": input.signal.direction_strength,
        }),
    }
}

/// 组装落库特征与确定性标识。AI 注入 ID 由调用方查好后传入，
/// 这里只做纯序列化，保证同一输入产生完全一致的特征文本。
pub(crate) fn entry_features(input: EntryFeatureInput<'_>) -> EntryFeatures {
    let signal = input.signal;
    let features_text = serde_json::to_string(&json!({
        "decision_id": decision_id_of(input.mode, input.symbol, input.close_time, &signal.side),

        "atr_pct": input.atr_pct,
        "vol_ratio": input.vol_ratio,
        "quote_volume": input.quote_volume,
        "spread_bps": input.spread_bps,
        "trend_consistency": input.trend_consistency,
        "volume_impact": input.volume_impact,
        "chase_distance_pct": input.chase_distance_pct,
        "journal_snapshot": &signal.journal_snapshot,
        "quant_side": &signal.quant_side,
        "quant_score": signal.quant_score,
        "preview_side": &signal.preview_side,
        "preview_score": signal.preview_score,
        "quant_passed": signal.quant_passed,
        "signal_reason": signal.reason.as_deref(),
    }))
    .unwrap_or_else(|_| "{}".to_string());
    EntryFeatures {
        features_text,
        client_id: format!("demo-entry-{}-{}", input.close_time, input.symbol),
        decision_id: decision_id_of(input.mode, input.symbol, input.close_time, &signal.side),
    }
}

/// 四舍五入到指定小数位；非有限值原样返回，由调用方决定兜底口径。
pub(crate) fn round_to(value: f64, digits: i32) -> f64 {
    let scale = 10_f64.powi(digits);
    (value * scale).round() / scale
}

/// 保留两位小数。
pub(crate) fn round2(value: f64) -> f64 {
    round_to(value, 2)
}

/// 保留四位小数。
pub(crate) fn round4(value: f64) -> f64 {
    round_to(value, 4)
}

/// 已排序样本的分位值；空样本返回 0，避免接口出现 null。
pub(crate) fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 * q).floor() as usize).min(sorted.len() - 1);
    round2(sorted[index])
}

/// 标准正态分布累积分布（Abramowitz-Stegun 7.1.26 近似，误差 < 1.5e-7）。
pub(crate) fn normal_cdf(value: f64) -> f64 {
    0.5 * (1.0 + erf(value / 2.0_f64.sqrt()))
}

fn erf(value: f64) -> f64 {
    let sign = if value < 0.0 { -1.0 } else { 1.0 };
    let x = value.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let y = 1.0
        - (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736) * t
            + 0.254_829_592)
            * t
            * (-x * x).exp();
    sign * y
}

#[cfg(test)]
mod tests {
    use super::*;

    fn risk() -> Value {
        json!({
            "max_leverage": 20,
            "min_leverage": 2,
            "local_leverage_base": 10.0,
            "local_leverage_score_weight": 10.0,
            "margin_pct": 15.0,
            "stop_distance_atr_mult": 1.8,
            "min_reward_risk_ratio": 1.25,
        })
    }

    fn strategy() -> Value {
        json!({
            "take_profit_atr_mult": 2.5,
        })
    }

    fn signal(action: Action) -> Signal {
        Signal {
            symbol: "BTCUSDT".into(),
            action,
            score: 0.8,
            expected_edge_bps: 18.0,
            horizon_bars: 8,
            max_hold_minutes: 480,
            direction_probs: [0.6, 0.3, 0.1],
            direction_strength: 2,
            stop_atr_band: [1.8, 2.2],
            factor_scores: vec![("trend".into(), 0.7)],
            plan_band: None,
        }
    }

    #[test]
    fn model_entry_uses_local_leverage_and_atr_stop() {
        let signal = signal(Action::Long);
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert_eq!(entry.side, "long");
        assert_eq!(entry.quant_side.as_deref(), Some("long"));
        assert!(entry.stop_price < 100.0);
        assert!(
            (entry.stop_price - 98.2).abs() < 1e-9,
            "SL 价差应等于 1.8 × ATR%，不再采用模型建议止损"
        );
        assert!((2.0..=20.0).contains(&entry.leverage));
        assert_eq!(entry.journal_snapshot["model_version"], "nq-qxqy-1.0.0");
        assert_eq!(entry.journal_snapshot["factor_scores"][0][0], "trend");
    }

    #[test]
    fn model_entry_take_profit_is_atr_multiple_of_atr() {
        let signal = signal(Action::Long);
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.2,
            risk: &risk(),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert!(
            (entry.take_profit - 103.0).abs() < 1e-9,
            "TP 价差应等于 take_profit_atr_mult × ATR%：{}",
            entry.take_profit
        );
    }

    #[test]
    fn model_entry_take_profit_does_not_depend_on_leverage() {
        let signal = signal(Action::Long);
        let low = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.2,
            risk: &json!({
                "max_leverage": 20,
                "min_leverage": 2,
                "local_leverage_base": 5.0,
                "local_leverage_score_weight": 0.0,
                "margin_pct": 15.0,
            }),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        let high = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.2,
            risk: &json!({
                "max_leverage": 20,
                "min_leverage": 2,
                "local_leverage_base": 20.0,
                "local_leverage_score_weight": 0.0,
                "margin_pct": 15.0,
            }),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert_eq!(
            low.take_profit, high.take_profit,
            "TP/SL 同为 ATR 倍数后，R:R 不随杠杆漂移"
        );
    }

    #[test]
    fn take_profit_is_at_least_125_times_the_stop() {
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &json!({
                "max_leverage": 20,
                "min_leverage": 2,
                "local_leverage_base": 10.0,
                "local_leverage_score_weight": 10.0,
                "margin_pct": 15.0,
                "stop_distance_atr_mult": 2.0,
                "min_reward_risk_ratio": 1.25,
            }),
            strategy: &json!({"take_profit_atr_mult": 1.8}),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert!((entry.stop_price - 98.0).abs() < 1e-9);
        assert!(
            (entry.take_profit - 102.5).abs() < 1e-9,
            "TP 比 SL 近时必须抬到 1.25×SL：{}",
            entry.take_profit
        );
    }

    #[test]
    fn wider_configured_take_profit_is_kept() {
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &json!({
                "max_leverage": 20,
                "min_leverage": 2,
                "local_leverage_base": 10.0,
                "local_leverage_score_weight": 10.0,
                "margin_pct": 15.0,
                "stop_distance_atr_mult": 2.0,
                "min_reward_risk_ratio": 1.25,
            }),
            strategy: &json!({"take_profit_atr_mult": 4.0}),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert!((entry.take_profit - 104.0).abs() < 1e-9);
    }

    #[test]
    fn model_entry_short_stop_is_above_price() {
        let mut signal = signal(Action::Short);
        signal.stop_atr_band = [2.0, 2.0];
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert_eq!(entry.side, "short");
        assert!((entry.score + 0.8).abs() < 1e-9, "空头信号分必须为负");
        assert!((entry.quant_score.unwrap() + 0.8).abs() < 1e-9);
        assert!((entry.stop_price - 101.8).abs() < 1e-9);
        assert!((entry.take_profit - 97.5).abs() < 1e-9);
    }

    #[test]
    fn leverage_is_clamped_by_exchange_cap_and_risk_range() {
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
            strategy: &strategy(),
            exchange_max_leverage: Some(4),
            model_version: "nq-qxqy-1.0.0",
        });
        assert!(
            (2.0..=4.0).contains(&entry.leverage),
            "杠杆必须落在风控上下限与交易所上限之内: {}",
            entry.leverage
        );
    }

    #[test]
    fn decision_id_is_stable_for_the_same_bar() {
        let first = decision_id_of("demo", "BTCUSDT", 1_700_000_000_000, "long");
        assert_eq!(
            first,
            decision_id_of("demo", "BTCUSDT", 1_700_000_000_000, "long"),
            "同一根 K 线重复扫描必须得到同一个决策 ID"
        );
        assert_ne!(
            first,
            decision_id_of("live", "BTCUSDT", 1_700_000_000_000, "long"),
            "环境不同不能共用决策 ID"
        );
        assert_ne!(
            first,
            decision_id_of("demo", "BTCUSDT", 1_700_000_000_001, "long"),
            "下一根 K 线是新决策"
        );
        assert_ne!(
            first,
            decision_id_of("demo", "BTCUSDT", 1_700_000_000_000, "short"),
            "方向不同是两次决策"
        );
    }

    #[test]
    fn atr_leverage_cap_keeps_stop_inside_liquidation_distance() {
        let risk = json!({
            "stop_distance_atr_mult": 1.8,
            "atr_leverage_buffer_pct": 0.8,
            "atr_leverage_min": 5.0,
            "atr_leverage_max": 16.0,
        });
        assert_eq!(atr_leverage_cap(&risk, 1.0), Some(16.0));
        assert_eq!(atr_leverage_cap(&risk, 5.0), Some(10.0));
        assert_eq!(atr_leverage_cap(&risk, 10.0), Some(5.0));
        assert_eq!(
            atr_leverage_cap(&json!({"atr_leverage_enabled": false}), 2.0),
            None
        );
    }

    #[test]
    fn local_leverage_follows_signal_strength() {
        assert_eq!(
            local_leverage(0.9, 10.0, 10.0, 1.0, 100.0),
            14.0,
            "高评分应放大到基准之上"
        );
        assert_eq!(
            local_leverage(0.1, 10.0, 10.0, 1.0, 100.0),
            6.0,
            "低评分应压到基准之下"
        );
    }

    #[test]
    fn local_leverage_treats_short_score_by_strength() {
        let long = local_leverage(0.8, 6.0, 4.0, 5.0, 16.0);
        let short = local_leverage(-0.8, 6.0, 4.0, 5.0, 16.0);
        assert_eq!(short, long, "同样强度的空头评分不能因为负号被当成中性 0.5");
        assert_eq!(short, 7.0, "强度 0.8 应在基准 6x 之上");
    }

    #[test]
    fn local_leverage_clamps_to_bounds() {
        assert_eq!(
            local_leverage(1.0, 10.0, 10.0, 1.0, 5.0),
            5.0,
            "超过上限时夹到全局杠杆上限"
        );
        assert_eq!(
            local_leverage(0.0, 1.0, 10.0, 8.0, 100.0),
            8.0,
            "低于下限时夹到全局杠杆下限"
        );
    }

    #[test]
    fn local_leverage_treats_zero_score_as_neutral() {
        assert_eq!(
            local_leverage(0.0, 10.0, 10.0, 1.0, 100.0),
            local_leverage(0.5, 10.0, 10.0, 1.0, 100.0),
            "无评分应与中性评分 0.5 等价"
        );
    }

    #[test]
    fn entry_features_carry_decision_id() {
        let signal = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 0.5,
            risk: &risk(),
            strategy: &strategy(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        let features = entry_features(EntryFeatureInput {
            mode: "demo",
            symbol: "BTCUSDT",
            close_time: 1_700_000_000_000,
            atr_pct: 0.5,
            vol_ratio: 1.2,
            quote_volume: 1000.0,
            spread_bps: 2.0,
            trend_consistency: 0.2,
            volume_impact: 0.5,
            chase_distance_pct: 0.2,
            signal: &signal,
        });
        let value: Value = serde_json::from_str(&features.features_text).unwrap();
        assert_eq!(value["decision_id"], "demo:BTCUSDT:1700000000000:long");

        assert_eq!(value["quant_side"], "long");
        assert_eq!(
            features.client_id, "demo-entry-1700000000000-BTCUSDT",
            "客户端订单号保持既有格式"
        );
        assert_eq!(features.decision_id, value["decision_id"]);
    }
}
