//! 量化内核：只做纯计算，不碰数据库、网络、时钟与全局状态。
//!
//! 依赖方向固定为 `runtime → quant`：内核只接收已经加载好的行情与参数，
//! 输出候选开仓信号与落库所需的特征文本。这样实盘、回测与单测可以共用
//! 同一套规则，不会因为取数路径不同而算出两种结论。
//!
//! 半 AI 边界：内核只产出「量化结论」，不判断 AI 是否同意；
//! AI 复核、fail-open 与最终下单由 runtime 在上层处理。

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
    pub(crate) signal: &'a EntrySignal,
    pub(crate) injected_mantra_ids: Vec<i64>,
    pub(crate) injected_experience_ids: Vec<i64>,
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

/// 半 AI 模式下由本地规则决定杠杆：ATR% 相对波动目标给出 0.5–2 倍缩放，
/// 评分相对中性值 0.5 再做加减，最后夹到全局上下限并取整。
pub(crate) fn local_leverage(
    atr_pct: f64,
    score: f64,
    base: f64,
    vol_target: f64,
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
    let vol = if atr_pct > 0.0 {
        (vol_target / atr_pct).clamp(0.5, 2.0)
    } else {
        1.0
    };
    (base * vol + (score - 0.5) * score_weight)
        .clamp(min_lev, max_lev)
        .round()
}

/// NQ-QXQY 模型方向的输入：模型只给方向/置信度/止损建议，杠杆与仓位仍由本地风控计算。
pub(crate) struct ModelEntryInput<'a> {
    pub(crate) signal: &'a Signal,
    pub(crate) mark_price: f64,
    pub(crate) atr_pct: f64,
    pub(crate) risk: &'a Value,
    pub(crate) exchange_max_leverage: Option<i64>,
    pub(crate) model_version: &'a str,
}

/// 把模型信号转成入场内核的统一结构：杠杆/保证金/波动缩放全部本地计算，
/// 止损价按模型建议距离换算后再由风控层裁剪。
pub(crate) fn evaluate_model_entry(input: &ModelEntryInput<'_>) -> EntrySignal {
    let action = input.signal.action;
    let side = action.as_str().to_string();
    let score = input.signal.confidence.clamp(0.0, 1.0);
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
        input.atr_pct,
        score,
        input.risk["local_leverage_base"].as_f64().unwrap_or(10.0),
        input.risk["local_leverage_vol_target"]
            .as_f64()
            .unwrap_or(2.0),
        input.risk["local_leverage_score_weight"]
            .as_f64()
            .unwrap_or(10.0),
        lower as f64,
        upper as f64,
    );
    let margin_pct = input.risk["margin_pct"].as_f64().unwrap_or(20.0);
    let take_profit_pct = input.risk["global_take_profit_pct"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0);
    let tp_move_pct = (take_profit_pct / leverage.max(1.0)).clamp(0.1, 50.0);
    let take_profit = if take_profit_pct > 0.0 {
        match action {
            Action::Long => input.mark_price * (1.0 + tp_move_pct / 100.0),
            Action::Short => input.mark_price * (1.0 - tp_move_pct / 100.0),
            Action::Flat => 0.0,
        }
    } else {
        0.0
    };
    // 止损距离硬夹在 0.5%–8%：模型建议超出范围时以风控口径为准。
    let stop_pct = input.signal.stop_distance_pct.clamp(0.5, 8.0);
    let stop_price = match action {
        Action::Long => input.mark_price * (1.0 - stop_pct / 100.0),
        Action::Short => input.mark_price * (1.0 + stop_pct / 100.0),
        Action::Flat => 0.0,
    };
    let target = input.risk["vol_target_atr_pct"].as_f64().unwrap_or(0.0);
    let scale = if target > 0.0 && input.atr_pct > 0.0 {
        (target / input.atr_pct).clamp(0.25, 2.0)
    } else {
        1.0
    };
    let votes = serde_json::to_value(&input.signal.expert_votes).unwrap_or_else(|_| json!([]));
    EntrySignal {
        side,
        score,
        quant_side: Some(action.as_str().to_string()),
        quant_score: Some(score),
        preview_side: Some(action.as_str().to_string()),
        preview_score: Some(score),
        quant_passed: true,
        reason: Some(format!(
            "nq_qxqy:{version}:confidence={score:.3}:edge_bps={edge:.1}",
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
            "model_confidence": score,
            "expert_votes": votes,
            "expected_edge_bps": input.signal.expected_edge_bps,
            "horizon_bars": input.signal.horizon_bars,
            "suggested_stop_pct": input.signal.stop_distance_pct,
            "invalidation_price": input.signal.invalidation_price,
        }),
    }
}

/// 组装落库特征与确定性标识。AI 注入 ID 由调用方查好后传入，
/// 这里只做纯序列化，保证同一输入产生完全一致的特征文本。
pub(crate) fn entry_features(input: EntryFeatureInput<'_>) -> EntryFeatures {
    let signal = input.signal;
    let features_text = serde_json::to_string(&json!({
        "decision_id": decision_id_of(input.mode, input.symbol, input.close_time, &signal.side),
        "injected_mantra_ids": &input.injected_mantra_ids,
        "injected_experience_ids": &input.injected_experience_ids,
        "atr_pct": input.atr_pct,
        "vol_ratio": input.vol_ratio,
        "quote_volume": input.quote_volume,
        "spread_bps": input.spread_bps,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn risk() -> Value {
        json!({
            "max_leverage": 20,
            "min_leverage": 2,
            "local_leverage_base": 10.0,
            "local_leverage_vol_target": 2.0,
            "local_leverage_score_weight": 10.0,
            "margin_pct": 15.0,
            "stop_distance_atr_mult": 1.3,
            "vol_target_atr_pct": 0.0,
        })
    }

    fn signal(action: Action) -> Signal {
        Signal {
            symbol: "BTCUSDT".into(),
            action,
            confidence: 0.8,
            expected_edge_bps: 18.0,
            horizon_bars: 8,
            stop_distance_pct: 1.5,
            invalidation_price: 98.5,
            max_hold_minutes: 480,
            expert_votes: vec![("trend".into(), 0.7)],
        }
    }

    #[test]
    fn model_entry_uses_local_leverage_and_suggested_stop() {
        let signal = signal(Action::Long);
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert_eq!(entry.side, "long");
        assert_eq!(entry.quant_side.as_deref(), Some("long"));
        assert!(entry.stop_price < 100.0);
        assert!((entry.stop_price - 98.5).abs() < 1e-9);
        assert!((2.0..=20.0).contains(&entry.leverage));
        assert_eq!(entry.journal_snapshot["model_version"], "nq-qxqy-1.0.0");
        assert_eq!(entry.journal_snapshot["expert_votes"][0][0], "trend");
    }

    #[test]
    fn model_entry_short_stop_is_above_price() {
        let mut signal = signal(Action::Short);
        signal.stop_distance_pct = 2.0;
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal,
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
            exchange_max_leverage: Some(20),
            model_version: "nq-qxqy-1.0.0",
        });
        assert_eq!(entry.side, "short");
        assert!((entry.stop_price - 102.0).abs() < 1e-9);
    }

    #[test]
    fn leverage_is_clamped_by_exchange_cap_and_risk_range() {
        let entry = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 1.0,
            risk: &risk(),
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
    fn local_leverage_rises_for_low_atr_high_score() {
        let leverage = local_leverage(1.0, 0.9, 10.0, 2.0, 10.0, 1.0, 100.0);
        assert_eq!(leverage, 24.0, "低波动 + 高评分应放大到基准之上");
    }

    #[test]
    fn local_leverage_falls_for_high_atr_low_score() {
        let leverage = local_leverage(4.0, 0.1, 10.0, 2.0, 10.0, 1.0, 100.0);
        assert_eq!(leverage, 1.0, "高波动 + 低评分应压到基准之下");
    }

    #[test]
    fn local_leverage_treats_short_score_by_strength() {
        let long = local_leverage(2.0, 0.8, 6.0, 2.0, 4.0, 5.0, 16.0);
        let short = local_leverage(2.0, -0.8, 6.0, 2.0, 4.0, 5.0, 16.0);
        assert_eq!(short, long, "同样强度的空头评分不能因为负号被当成中性 0.5");
        assert_eq!(short, 7.0, "强度 0.8 应在基准 6x 之上");
    }

    #[test]
    fn local_leverage_clamps_to_bounds() {
        assert_eq!(
            local_leverage(0.5, 1.0, 10.0, 2.0, 10.0, 1.0, 5.0),
            5.0,
            "超过上限时夹到全局杠杆上限"
        );
        assert_eq!(
            local_leverage(8.0, 0.0, 10.0, 2.0, 10.0, 8.0, 100.0),
            8.0,
            "低于下限时夹到全局杠杆下限"
        );
    }

    #[test]
    fn local_leverage_treats_zero_score_as_neutral() {
        assert_eq!(
            local_leverage(1.0, 0.0, 10.0, 2.0, 10.0, 1.0, 100.0),
            local_leverage(1.0, 0.5, 10.0, 2.0, 10.0, 1.0, 100.0),
            "无评分应与中性评分 0.5 等价"
        );
    }

    #[test]
    fn local_leverage_handles_zero_atr() {
        assert_eq!(
            local_leverage(0.0, 0.5, 10.0, 2.0, 10.0, 1.0, 100.0),
            10.0,
            "ATR 缺失时波动倍率回落到 1，按评分中性值给基准杠杆"
        );
    }

    #[test]
    fn entry_features_carry_decision_id_and_injections() {
        let signal = evaluate_model_entry(&ModelEntryInput {
            signal: &signal(Action::Long),
            mark_price: 100.0,
            atr_pct: 0.5,
            risk: &risk(),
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
            signal: &signal,
            injected_mantra_ids: vec![1, 2],
            injected_experience_ids: vec![7],
        });
        let value: Value = serde_json::from_str(&features.features_text).unwrap();
        assert_eq!(value["decision_id"], "demo:BTCUSDT:1700000000000:long");
        assert_eq!(value["injected_mantra_ids"], json!([1, 2]));
        assert_eq!(value["injected_experience_ids"], json!([7]));
        assert_eq!(value["quant_side"], "long");
        assert_eq!(
            features.client_id, "demo-entry-1700000000000-BTCUSDT",
            "客户端订单号保持既有格式"
        );
        assert_eq!(features.decision_id, value["decision_id"]);
    }
}