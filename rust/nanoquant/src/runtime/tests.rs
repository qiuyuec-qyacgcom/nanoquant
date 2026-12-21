use std::collections::{BTreeMap as Map, HashMap};

use super::EngineRuntime;
use crate::providers::{AccountSnapshot, CandleSnapshot, MarketSnapshot, TradingSnapshot};

fn candle(index: i64, close: f64) -> CandleSnapshot {
    let volume = 100.0;
    CandleSnapshot {
        close_time: index * 3_600_000,
        open: close * 0.999,
        high: close * 1.004,
        low: close * 0.996,
        close,
        volume,
        quote_volume: close * volume,
        taker_buy_quote_volume: close * volume * 0.55,
    }
}

#[test]
fn build_godkiller_frame_uses_1h_4h_and_regime() {
    crate::market_context::set_symbol_context_for_test("BTCUSDT", Some(0.05));
    let h1: Vec<CandleSnapshot> = (0..40).map(|i| candle(i, 100.0 + i as f64)).collect();
    let h4: Vec<CandleSnapshot> = (0..20)
        .map(|i| candle(i, 100.0 * 1.01_f64.powi(i as i32)))
        .collect();
    let m15: Vec<CandleSnapshot> = (0..40).map(|i| candle(i, 100.0 + i as f64 * 0.25)).collect();
    let m30: Vec<CandleSnapshot> = (0..40).map(|i| candle(i, 100.0 + i as f64 * 0.5)).collect();
    let market = MarketSnapshot {
        symbol: "BTCUSDT".into(),
        mark_price: 140.0,
        timestamp: 40 * 3_600_000,
        quote_volume: 50_000_000.0,
        funding_rate: 0.00001,
        spread_bps: 2.0,
        candles: h1.clone(),
        ..Default::default()
    };
    let snapshot = TradingSnapshot {
        markets: vec![market],
        account: AccountSnapshot {
            equity: 10_000.0,
            wallet: 10_000.0,
            available_balance: 10_000.0,
        },
        positions: Vec::new(),
        open_orders: Vec::new(),
    };
    let by_1h = HashMap::from([("BTCUSDT".to_string(), h1.clone())]);
    let by_4h = HashMap::from([("BTCUSDT".to_string(), h4)]);
    let by_15m = HashMap::from([("BTCUSDT".to_string(), m15)]);
    let by_30m = HashMap::from([("BTCUSDT".to_string(), m30)]);
    let frame = EngineRuntime::build_godkiller_frame(
        "live",
        &snapshot,
        &by_1h,
        &by_4h,
        &by_15m,
        &by_30m,
    )
    .expect("frame");
    assert_eq!(frame.mode, "live");
    assert_eq!(frame.symbols.len(), 1);
    assert_eq!(frame.symbols[0].candles_1h.len(), 40);
    assert_eq!(frame.symbols[0].candles_4h.len(), 20);
    assert_eq!(frame.symbols[0].candles_15m.len(), 40);
    assert_eq!(frame.symbols[0].candles_30m.len(), 40);
    // 逐 K 线成交额必须从 CandleSnapshot 透传到 SDK Bar，供 taker_buy 特征使用。
    let bar = &frame.symbols[0].candles_1h[0];
    assert_eq!(bar.quote_volume, bar.close * bar.volume);
    assert!((bar.taker_buy_quote_volume / bar.quote_volume - 0.55).abs() < 1e-9);
    // basis_pct=0.05% 应换算为 5 bp，而不是放大 100 倍的 500 bp。
    assert!((frame.symbols[0].basis_bps.unwrap() - 5.0).abs() < 1e-9);
    assert!((frame.symbols[0].premium_bps.unwrap() - 5.0).abs() < 1e-9);
    assert_eq!(frame.market.regime, "trend_up");
    assert!(frame.as_of > 0);
    frame.validate().expect("valid frame");
}

#[test]
fn godkiller_drafts_use_model_direction_and_risk_terms() {
    use std::collections::BTreeMap;

    use super::{EngineRuntime, ModelSignalState};
    use crate::live::SymbolFilter;
    use crate::providers::{CandleMetrics, MarketSnapshot};
    use crate::scan::ScanGates;
    use nanoquant_model_sdk::{Action, Signal};

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, enabled INTEGER, max_leverage INTEGER);\
         INSERT INTO trading_symbols VALUES('BTCUSDT',1,20);",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let h1: Vec<CandleSnapshot> = (0..40).map(|i| candle(i, 100.0 + i as f64)).collect();
    let market = MarketSnapshot {
        symbol: "BTCUSDT".into(),
        mark_price: 140.0,
        timestamp: 40 * 3_600_000,
        quote_volume: 50_000_000.0,
        spread_bps: 2.0,
        candles: h1,
        ..Default::default()
    };
    let snapshot = TradingSnapshot {
        markets: vec![market],
        account: AccountSnapshot {
            equity: 10_000.0,
            wallet: 10_000.0,
            available_balance: 10_000.0,
        },
        positions: Vec::new(),
        open_orders: Vec::new(),
    };
    let metrics = BTreeMap::from([(
        "BTCUSDT",
        CandleMetrics {
            atr: 1.4,
            atr_pct: 1.0,
            vol_ratio: 1.5,
        },
    )]);
    let filters = Map::from([("BTCUSDT".to_string(), SymbolFilter::default())]);
    let gates = ScanGates {
        atr_pct_min: 0.0,
        atr_pct_max: 100.0,
        volume_ratio_min: 0.0,
        min_24h_quote_volume: 0.0,
        spread_bps_max: 100.0,
        funding_veto_bps: 0.0,
    };
    let state = ModelSignalState {
        as_of: 40 * 3_600_000,
        model_version: "nq-godkiller-1.0.0".into(),
        available: true,
        reason: String::new(),
        review_packets: std::collections::HashMap::new(),
        elapsed_ms: 0,
        state_bytes: 0,
        neural_scale: 1.0,
        neural_paused_until: 0,
        neural_retrain_suggested: false,
        signals: vec![Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 0.8,
            expected_edge_bps: 20.0,
            horizon_bars: 24,
            max_hold_minutes: 1440,
            direction_probs: [0.8, 0.1, 0.1],
            direction_strength: 3,
            stop_atr_band: [1.8, 2.2],
            factor_scores: vec![("ER".into(), 0.8)],
            plan_band: None,
        }],
    };
    let strategy = serde_json::json!({"timeframe":"1h","take_profit_atr_mult":2.5});
    let risk = serde_json::json!({
        "min_leverage":1,"max_leverage":10,"margin_pct":10,
        "stop_distance_atr_mult":2.0,"min_reward_risk_ratio":1.0
    });
    let drafts = EngineRuntime::godkiller_drafts(
        &tx,
        "demo",
        &snapshot,
        &metrics,
        &["BTCUSDT".to_string()],
        &filters,
        &std::collections::BTreeSet::new(),
        &risk,
        &strategy,
        &gates,
        &state,
    )
    .unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].side, "long");
    assert_eq!(drafts[0].strategy_type, "nq_godkiller");
    assert!(drafts[0].stop_price < drafts[0].mark_price);
    assert!(drafts[0].take_profit > drafts[0].mark_price);
    assert_eq!(drafts[0].leverage, 10.0);
}

#[test]
fn godkiller_news_reads_symbol_sentiment() {
    let path = std::env::temp_dir().join(format!("nq-godkiller-news-{}.db", std::process::id()));
    let db = crate::test_support::temp_db(
        &path,
        "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); CREATE TABLE news_messages(ts INTEGER, sentiment TEXT, importance INTEGER, symbols TEXT);",
    );
    let now = 1_800_000_000_000_i64;
    db.lock()
        .execute(
            "INSERT INTO news_messages VALUES(?1,'up',3,'[\"BTCUSDT\"]')",
            [now - 60_000],
        )
        .unwrap();
    let snapshot = EngineRuntime::godkiller_news(&db, &["BTCUSDT".to_string()], now);
    assert!(snapshot.symbols.get("BTCUSDT").copied().unwrap_or(0.0) > 0.0);
    let _ = std::fs::remove_file(path);
}

#[test]
fn neural_signal_metadata_extracts_review_packet_fields() {
    let packet = serde_json::json!({
        "strategy_direction": "short",
        "neural_direction": "short",
        "neural_confidence": 0.61,
        "neural_probs": [0.61, 0.39],
        "neural_override": true
    });
    let metadata = super::neural_signal_metadata(&packet).expect("neural metadata");
    assert_eq!(metadata["neural"]["driven"], true);
    assert_eq!(metadata["neural"]["direction"], "short");
    assert_eq!(metadata["neural"]["confidence"], 0.61);
    assert_eq!(metadata["neural"]["probs"].as_array().unwrap().len(), 2);

    let packet = serde_json::json!({
        "strategy_direction": "short",
        "neural_direction": "short",
        "neural_confidence": 0.41,
        "neural_probs": [0.41, 0.59],
        "neural_override": false
    });
    let metadata = super::neural_signal_metadata(&packet).expect("metadata even when not overridden");
    assert_eq!(metadata["neural"]["driven"], false);

    let fallback = serde_json::json!({"model_action": "short", "model_score": 0.2});
    assert!(super::neural_signal_metadata(&fallback).is_none());
}
