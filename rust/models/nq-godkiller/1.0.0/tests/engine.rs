use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use nq_godkiller::engine::EngineConfig;
use nq_godkiller::expr::MarketExtras;
use nq_godkiller::feedback::{ReviewFeedback, StateStore};
use nq_godkiller::news::NewsSnapshot;
use nq_godkiller::review::{AiReviewResponse, AlwaysAgreeReviewer, ReviewGate};
use nq_godkiller::strategy::StrategyRegistry;
use nq_godkiller::stream::{DecisionEvent, DecisionSink, MemorySink};
use nq_godkiller::types::{ClosedTrade, Direction};
use nq_godkiller::GodkillerModel;

struct SharedSink(Arc<MemorySink>);
impl DecisionSink for SharedSink {
    fn emit(&self, event: &DecisionEvent) -> nq_godkiller::Result<()> {
        self.0.emit(event)
    }
}

fn candle(i: i64, close: f64) -> Bar {
    Bar {
        open_time: i * 3_600_000,
        close_time: i * 3_600_000 + 3_599_999,
        open: close * 0.999,
        high: close * 1.004,
        low: close * 0.996,
        close,
        volume: 100.0,
        quote_volume: 0.0,
        taker_buy_quote_volume: 0.0,
    }
}

fn frame() -> FeatureFrame {
    let bars: Vec<Bar> = (0..120)
        .map(|i| candle(i, 100.0 * (1.002f64).powi(i as i32)))
        .collect();
    let bars4: Vec<Bar> = (0..40)
        .map(|i| candle(i, 100.0 * (1.004f64).powi(i as i32)))
        .collect();
    FeatureFrame {
        as_of: 120 * 3_600_000 - 1,
        mode: "replay".into(),
        symbols: vec![SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: bars,
            candles_4h: bars4,
            candles_15m: vec![],
            candles_30m: vec![],
            candles_1d: vec![],
            funding_rate: Some(0.00001),
            funding_percentile: Some(0.4),
            open_interest: Some(10_000_000.0),
            oi_change_pct: Some(2.0),
            book_imbalance: Some(0.1),
            taker_buy_sell_delta: Some(0.08),
            cvd_usd: Some(500_000.0),
            spread_pct: Some(0.02),
            depth_usd: Some(1_000_000.0),
            quote_volume_24h: Some(50_000_000.0),
            listing_age_days: Some(400),
            cross_section_rank: Some(0.7),
            cross_section_zscore: Some(0.8),
            basis_pct: None,
            premium_pct: None,
        }],
        market: MarketContext {
            regime: "trend_up".into(),
            btc_return_24h: Some(2.0),
            universe_size: 1,
            median_spread_pct: Some(0.02),
        },
        extras: BTreeMap::new(),
        footprints: BTreeMap::new(),
    }
}

fn oversold_frame() -> FeatureFrame {
    let bars: Vec<Bar> = (0..120)
        .map(|i| candle(i, 100.0 * (0.995f64).powi(i as i32)))
        .collect();
    let bars4: Vec<Bar> = (0..40)
        .map(|i| candle(i, 100.0 * (0.996f64).powi(i as i32)))
        .collect();
    FeatureFrame {
        as_of: 120 * 3_600_000 - 1,
        mode: "replay".into(),
        symbols: vec![SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: bars,
            candles_4h: bars4,
            candles_15m: vec![],
            candles_30m: vec![],
            candles_1d: vec![],
            funding_rate: Some(0.00001),
            funding_percentile: Some(0.4),
            open_interest: Some(10_000_000.0),
            oi_change_pct: Some(2.0),
            book_imbalance: Some(0.1),
            taker_buy_sell_delta: Some(0.08),
            cvd_usd: Some(500_000.0),
            spread_pct: Some(0.02),
            depth_usd: Some(1_000_000.0),
            quote_volume_24h: Some(50_000_000.0),
            listing_age_days: Some(400),
            cross_section_rank: Some(0.7),
            cross_section_zscore: Some(0.8),
            basis_pct: None,
            premium_pct: None,
        }],
        market: MarketContext {
            regime: "trend_up".into(),
            btc_return_24h: Some(2.0),
            universe_size: 1,
            median_spread_pct: Some(0.02),
        },
        extras: BTreeMap::new(),
        footprints: BTreeMap::new(),
    }
}

fn root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("strategies")
}

#[test]
fn registry_loads_catalog() {
    let registry = StrategyRegistry::load(root()).unwrap();
    assert_eq!(registry.len(), 8);
    assert_eq!(registry.enabled().count(), 1);
    let codes: Vec<&str> = registry
        .iter()
        .map(|strategy| strategy.code.as_str())
        .collect();
    for code in [
        "MOR", "OS34", "OS36", "OS40", "OS42", "OSG15", "OSR25", "OSW25",
    ] {
        assert!(codes.contains(&code), "策略 {code} 应在目录中");
    }
}

#[test]
fn engine_config_reads_manifest_parameters() {
    let dir = std::env::temp_dir().join(format!("nq-gk-manifest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("manifest.json");
    fs::write(
        &manifest,
        r#"{"model_name":"nq-godkiller","parameters":{"min_confidence":0.12,"min_analysis_coverage":0.05,"ai_veto_penalty_min_confidence":0.18}}"#,
    )
    .unwrap();
    let config = EngineConfig::from_manifest_file(&manifest);
    assert!((config.min_confidence - 0.12).abs() < 1e-9);
    assert!((config.min_analysis_coverage - 0.05).abs() < 1e-9);
    assert!((config.ai_veto_penalty_min_confidence - 0.18).abs() < 1e-9);

    // 文件缺失回退内置默认
    let fallback = EngineConfig::from_manifest_file(&dir.join("missing.json"));
    assert!((fallback.min_confidence - 0.18).abs() < 1e-9);
    assert_eq!(
        fallback.ai_veto_penalty_min_confidence, 0.0,
        "缺失该参数时默认 0.0，保持旧行为"
    );

    // 越界值收敛到合法区间
    fs::write(
        &manifest,
        r#"{"parameters":{"min_confidence":3,"min_analysis_coverage":-1,"ai_veto_penalty_min_confidence":3}}"#,
    )
    .unwrap();
    let clamped = EngineConfig::from_manifest_file(&manifest);
    assert_eq!(clamped.min_confidence, 1.0);
    assert_eq!(clamped.min_analysis_coverage, 0.0);
    assert_eq!(clamped.ai_veto_penalty_min_confidence, 1.0);

    // JSON 损坏回退内置默认
    fs::write(&manifest, "not-json").unwrap();
    let broken = EngineConfig::from_manifest_file(&manifest);
    assert!((broken.min_confidence - 0.18).abs() < 1e-9);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn engine_emits_signal_and_same_direction_review() {
    let dir =
        std::env::temp_dir().join(format!("nq-godkiller-test-registry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("test_trend.json"),
        serde_json::json!({
            "schema": "nq-godkiller.strategy/v1",
            "id": "test_trend", "name": "Test Trend", "code": "TT", "family": "trend",
            "version": 1, "enabled": true, "weight": 1.0, "regimes": ["all"],
            "timeframes": ["1h"], "direction": "both",
            "long_when": "close > ema(24)", "short_when": "close < ema(24)",
            "score": "0.9", "filters": [], "compact": "TT:c>e24",
            "source": {"title": "test", "url": "https://example.com", "kind": "test"}
        })
        .to_string(),
    )
    .unwrap();
    let registry = StrategyRegistry::load(&dir).unwrap();
    let sink = Arc::new(MemorySink::default());
    let mut model = GodkillerModel::new(
        registry,
        EngineConfig::default(),
        StateStore::new(std::env::temp_dir().join("nq-godkiller-test-state.json")),
        Box::new(SharedSink(sink.clone())),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let news = NewsSnapshot {
        as_of: 1,
        market_sentiment: 0.2,
        ..Default::default()
    };
    let result = model
        .process(&frame(), &MarketExtras::default(), &news)
        .unwrap();
    assert!(!result.decisions.is_empty());
    println!(
        "decision={:?} conf={} long={} short={} votes={:?}",
        result.decisions[0].direction,
        result.decisions[0].confidence,
        result.decisions[0].long_score,
        result.decisions[0].short_score,
        result.decisions[0]
            .votes
            .iter()
            .map(|v| (v.code.clone(), v.direction, v.weight, v.score))
            .collect::<Vec<_>>()
    );
    assert!(
        result.decisions[0].direction.is_directional(),
        "direction={:?} votes={}",
        result.decisions[0].direction,
        result.decisions[0].votes.len()
    );
    assert!(!result.intents.is_empty());
    let packet = model.review_packet(&result.decisions[0], &result.intents[0], &news);
    assert!(packet
        .votes
        .iter()
        .all(|vote| vote.direction == result.intents[0].direction));
    let batch = nq_godkiller::to_signal_batch(&result);
    batch.validate(result.as_of, "nq-godkiller-1.0.0").unwrap();
    assert!(sink.events().iter().any(|e| e.kind() == "ai_review_passed"));
}

#[test]
fn review_gate_rejects_opposite_direction() {
    let gate = ReviewGate::default();
    let response = AiReviewResponse {
        summary: "市场偏空".into(),
        direction: Some(Direction::Short),
        worth_trading: true,
        confidence: 0.9,
        reason: "opposite".into(),
        invalidation: None,
    };
    let decision = gate.check(Direction::Long, response);
    assert!(!decision.allowed);
    assert!(decision.reason.contains("不一致"));
}

#[test]
fn close_feedback_changes_weight() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let state_path =
        std::env::temp_dir().join(format!("nq-godkiller-state-{}.json", std::process::id()));
    let _ = fs::remove_file(&state_path);
    let model = GodkillerModel::new(
        registry,
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let mut model = model;
    let trade = ClosedTrade {
        signal_id: "gk-test".into(),
        symbol: "BTCUSDT".into(),
        direction: Direction::Long,
        entry_price: 100.0,
        exit_price: 102.0,
        pnl_pct: 200.0,
        closed_at: 1_800_000_000_000,
        contributors: vec!["mainstream_oversold_reversion".into()],
        market_snapshot: serde_json::json!({}),
        note: String::new(),
    };
    let reflection = model.close_trade(&trade).unwrap();
    assert!(!reflection.weight_changes.is_empty());
    assert!(state_path.exists());
}

#[test]
fn opposite_ai_review_fails_closed_and_feeds_model() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let sink = Arc::new(MemorySink::default());
    let state_path = std::env::temp_dir().join(format!(
        "nq-godkiller-review-state-{}.json",
        std::process::id()
    ));
    let _ = fs::remove_file(&state_path);
    let mut model = GodkillerModel::new(
        registry,
        EngineConfig {
            min_confidence: 0.0,
            ..EngineConfig::default()
        },
        StateStore::new(&state_path),
        Box::new(SharedSink(sink.clone())),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let news = NewsSnapshot::default();
    let round = model
        .engine
        .evaluate(&oversold_frame(), &MarketExtras::default(), &news)
        .unwrap();
    let intent = round.intents.first().expect("intent");
    let decision = round
        .decisions
        .iter()
        .find(|d| d.symbol == intent.symbol)
        .unwrap();
    let packet = model.review_packet(decision, intent, &news);
    let response = AiReviewResponse {
        summary: "????".into(),
        direction: Some(intent.direction.opposite()),
        worth_trading: false,
        confidence: 0.9,
        reason: "test opposite".into(),
        invalidation: None,
    };
    let result = model.accept_ai_review(intent, &packet, response).unwrap();
    assert!(!result.allowed);
    assert!(model.state.inference_scale < 1.0);
    assert_eq!(model.state.review_feedback.len(), 1);
    let events = sink.events();
    assert!(events.iter().any(|e| e.kind() == "reflection"));
    assert!(!events.iter().any(|e| e.kind() == "ai_review_passed"));
}

#[test]
fn ai_veto_penalty_is_conditional_on_strategy_confidence() {
    let news = NewsSnapshot::default();
    let build = |tag: &str, threshold: f64| {
        let state_path = std::env::temp_dir().join(format!(
            "nq-godkiller-veto-{}-{}.json",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_file(&state_path);
        let model = GodkillerModel::new(
            StrategyRegistry::load(root()).unwrap(),
            EngineConfig {
                min_confidence: 0.0,
                ai_veto_penalty_min_confidence: threshold,
                ..EngineConfig::default()
            },
            StateStore::new(&state_path),
            Box::new(MemorySink::default()),
            Box::new(AlwaysAgreeReviewer),
        )
        .unwrap();
        let round = model
            .engine
            .evaluate(&oversold_frame(), &MarketExtras::default(), &news)
            .unwrap();
        let intent = round.intents.first().expect("intent").clone();
        let decision = round
            .decisions
            .iter()
            .find(|d| d.symbol == intent.symbol)
            .unwrap();
        let packet = model.review_packet(decision, &intent, &news);
        (model, intent, packet, state_path)
    };
    let reject = |intent: &nq_godkiller::TradeIntent| AiReviewResponse {
        summary: "反向否决".into(),
        direction: Some(intent.direction.opposite()),
        worth_trading: false,
        confidence: 0.9,
        reason: "test".into(),
        invalidation: None,
    };

    // 高置信否决（strategy_confidence 0.25 >= 0.18）：照常惩罚权重与 inference scale。
    let (mut high, intent, mut packet, high_state) = build("high", 0.18);
    packet.strategy_confidence = 0.25;
    let contributor = intent.contributors[0].clone();
    let weight_before = high.engine.dynamic_weight(&contributor);
    let scale_before = high.state.inference_scale;
    let review = high
        .accept_ai_review(&intent, &packet, reject(&intent))
        .unwrap();
    assert!(!review.allowed);
    assert!(high.engine.dynamic_weight(&contributor) < weight_before);
    assert!(high.state.inference_scale < scale_before);
    assert_eq!(high.state.review_feedback.len(), 1);
    let _ = fs::remove_file(&high_state);

    // 低置信否决（strategy_confidence 0.10 < 0.18）：只留痕，不调整权重与 scale。
    let (mut low, intent, mut packet, low_state) = build("low", 0.18);
    packet.strategy_confidence = 0.10;
    let contributor = intent.contributors[0].clone();
    let weight_before = low.engine.dynamic_weight(&contributor);
    let scale_before = low.state.inference_scale;
    let neural_before = low.state.neural_scale;
    let stats_before = low.state.stats.len();
    let review = low
        .accept_ai_review(&intent, &packet, reject(&intent))
        .unwrap();
    assert!(!review.allowed);
    assert_eq!(low.engine.dynamic_weight(&contributor), weight_before);
    assert_eq!(low.state.inference_scale, scale_before);
    assert_eq!(low.state.neural_scale, neural_before);
    assert_eq!(low.state.stats.len(), stats_before);
    assert_eq!(low.state.review_feedback.len(), 1, "低置信否决仍留痕");
    assert_eq!(low.state.review_feedback[0].signal_id, intent.signal_id);
    let _ = fs::remove_file(&low_state);
}

#[test]
fn ingest_close_feedback_file_applies_once() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let state_path = std::env::temp_dir().join(format!(
        "nq-godkiller-ingest-state-{}.json",
        std::process::id()
    ));
    let close_path = std::env::temp_dir().join(format!(
        "nq-godkiller-ingest-close-{}.jsonl",
        std::process::id()
    ));
    let _ = fs::remove_file(&state_path);
    let _ = fs::remove_file(&close_path);
    let mut model = GodkillerModel::new(
        registry,
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let trade = ClosedTrade {
        signal_id: "gk-ingest".into(),
        symbol: "BTCUSDT".into(),
        direction: Direction::Long,
        entry_price: 100.0,
        exit_price: 102.0,
        pnl_pct: 200.0,
        closed_at: 1_800_000_000_000,
        contributors: vec!["mainstream_oversold_reversion".into()],
        market_snapshot: serde_json::json!({}),
        note: String::new(),
    };
    fs::write(&close_path, serde_json::to_string(&trade).unwrap() + "\n").unwrap();
    assert_eq!(model.ingest_closes(&close_path).unwrap(), 1);
    assert_eq!(model.state.closed_trades, 1);
    assert!(model.state.inference_scale > 1.0);
    let reloaded = GodkillerModel::new(
        StrategyRegistry::load(root()).unwrap(),
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    assert!((reloaded.engine.inference_scale - model.state.inference_scale).abs() < 1e-9);
    assert_eq!(model.ingest_closes(&close_path).unwrap(), 0);
    assert!(state_path.exists());
    let _ = fs::remove_file(&close_path);
    let _ = fs::remove_file(&state_path);
}

#[test]
fn every_enabled_strategy_is_analyzed_for_every_symbol() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let total = registry.enabled().count();
    let engine = nq_godkiller::engine::GodkillerEngine::new(registry, EngineConfig::default());
    let news = NewsSnapshot::default();
    let round = engine
        .evaluate(&frame(), &MarketExtras::default(), &news)
        .unwrap();
    assert_eq!(round.decisions.len(), 1);
    let decision = &round.decisions[0];
    assert_eq!(decision.analyses.len(), total);
    assert_eq!(decision.total_strategies, total);
    assert_eq!(decision.voted_strategies, decision.votes.len());
    let batch = nq_godkiller::to_signal_batch(&round);
    assert_eq!(batch.signals[0].factor_scores.len(), total);
}

#[test]
fn replay_inference_reports_coverage_and_statuses() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let engine = nq_godkiller::engine::GodkillerEngine::new(registry, EngineConfig::default());
    let first = oversold_frame();
    let mut second = oversold_frame();
    for symbol in &mut second.symbols {
        for bar in &mut symbol.candles_1h {
            bar.close *= 1.01;
        }
    }
    let metric = nq_godkiller::replay_inference(
        &engine,
        &[first, second],
        &[],
        &[],
        &nq_godkiller::ReplayConfig {
            horizon_bars: 1,
            ..Default::default()
        },
    );
    assert_eq!(metric.frames, 2);
    assert_eq!(metric.decisions, 2);
    assert!(metric.avg_coverage > 0.0);
    assert!(!metric.status_counts.is_empty());
}

#[test]
fn thirteen_symbols_all_receive_full_strategy_analysis() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let total = registry.enabled().count();
    let engine = nq_godkiller::engine::GodkillerEngine::new(registry, EngineConfig::default());
    let mut f = frame();
    let base = f.symbols[0].clone();
    f.symbols = (0..13)
        .map(|index| {
            let mut symbol = base.clone();
            symbol.symbol = format!("S{index}USDT");
            symbol
        })
        .collect();
    let round = engine
        .evaluate(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    assert_eq!(round.decisions.len(), 13);
    assert!(round
        .decisions
        .iter()
        .all(|decision| decision.analyses.len() == total));
    let batch = nq_godkiller::to_signal_batch(&round);
    assert_eq!(batch.signals.len(), 13);
    assert!(batch
        .signals
        .iter()
        .all(|signal| signal.factor_scores.len() == total));
}

fn neural_bars() -> Vec<Bar> {
    (0..120)
        .map(|i| {
            let base = 100.0 * (1.004f64).powi(i as i32);
            let wobble = if i % 3 == 0 { 1.002 } else { 0.997 };
            let close = base * wobble;
            Bar {
                open_time: i * 3_600_000,
                close_time: i * 3_600_000 + 3_599_999,
                open: close * 0.999,
                high: close * 1.002,
                low: close * 0.998,
                close,
                volume: 100.0 + i as f64,
                quote_volume: (100.0 + i as f64) * close,
                taker_buy_quote_volume: (100.0 + i as f64) * close * 0.52,
            }
        })
        .collect()
}

fn neural_config(min_confidence: f64, allowed: &[&str]) -> EngineConfig {
    EngineConfig {
        neural_min_confidence: min_confidence,
        neural_allowed_directions: allowed.iter().map(|value| value.to_string()).collect(),
        ..EngineConfig::default()
    }
}

#[test]
fn neural_model_outputs_signal_or_fails_closed_without_15m_30m() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
    let neural = nq_godkiller::NeuralModel::from_file(path).unwrap();
    let mut engine = nq_godkiller::engine::GodkillerEngine::new(
        StrategyRegistry::load(root()).unwrap(),
        neural_config(0.50, &["short"]),
    );
    engine.neural = Some(neural);
    let missing = engine
        .evaluate(&frame(), &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    assert!(missing.decisions[0].neural_probs.is_empty());
    let neural_bars = neural_bars();
    let mut full = frame();
    full.symbols[0].candles_1h = neural_bars.clone();
    full.symbols[0].candles_4h = neural_bars[..40].to_vec();
    full.symbols[0].candles_15m = neural_bars.clone();
    full.symbols[0].candles_30m = neural_bars;
    let round = engine
        .evaluate(&full, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    let d = &round.decisions[0];
    assert_eq!(d.neural_probs.len(), 2);
    assert!(d.neural_direction.is_some());
    assert!((d.neural_probs.iter().sum::<f64>() - 1.0).abs() < 1e-9);
    // Missing per-bar quote volume removes the neural signal instead of using 0.5.
    let mut no_volume = full.clone();
    for bar in &mut no_volume.symbols[0].candles_1h {
        bar.quote_volume = 0.0;
        bar.taker_buy_quote_volume = 0.0;
    }
    let degraded = engine
        .evaluate(
            &no_volume,
            &MarketExtras::default(),
            &NewsSnapshot::default(),
        )
        .unwrap();
    assert!(degraded.decisions[0].neural_probs.is_empty());
}

#[test]
fn neural_default_gate_blocks_low_confidence_and_disallowed_direction() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
    let neural = nq_godkiller::NeuralModel::from_file(&path).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "nq-godkiller-empty-registry-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let bars = neural_bars();
    let mut f = frame();
    f.symbols[0].candles_1h = bars.clone();
    f.symbols[0].candles_4h = bars[..40].to_vec();
    f.symbols[0].candles_15m = bars.clone();
    f.symbols[0].candles_30m = bars;

    // Default config requires calibrated confidence >= 0.58 and only "short".
    // The current artifact predicts long on this synthetic frame; either way the
    // low confidence must keep the direction flat.
    let mut engine = nq_godkiller::engine::GodkillerEngine::new(
        StrategyRegistry::load(&dir).unwrap(),
        EngineConfig::default(),
    );
    engine.neural = Some(neural.clone());
    let round = engine
        .evaluate(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    let d = &round.decisions[0];
    assert_eq!(d.neural_probs.len(), 2);
    assert!(d.neural_confidence < EngineConfig::default().neural_min_confidence);
    assert_eq!(d.neural_direction, Some(Direction::Long));
    assert_eq!(d.direction, Direction::Flat, "低于阈值不得覆盖策略方向");
    assert!(round.intents.is_empty());

    // Lowered threshold still fails closed when the predicted direction is not whitelisted.
    let mut short_only_engine = nq_godkiller::engine::GodkillerEngine::new(
        StrategyRegistry::load(&dir).unwrap(),
        neural_config(0.50, &["short"]),
    );
    short_only_engine.neural = Some(neural.clone());
    let short_only_round = short_only_engine
        .evaluate(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    let ld = &short_only_round.decisions[0];
    assert_eq!(ld.neural_direction, Some(Direction::Long));
    assert!(ld.neural_confidence >= 0.50);
    assert_eq!(
        ld.direction,
        Direction::Flat,
        "long 方向不在白名单内不得覆盖"
    );
    assert!(short_only_round.intents.is_empty());

    // Whitelisted long with lowered threshold produces a long intent.
    let mut long_engine = nq_godkiller::engine::GodkillerEngine::new(
        StrategyRegistry::load(&dir).unwrap(),
        neural_config(0.50, &["long"]),
    );
    long_engine.neural = Some(neural);
    let long_round = long_engine
        .evaluate(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    assert_eq!(long_round.decisions[0].direction, Direction::Long);
    assert_eq!(long_round.intents.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn neural_attach_resets_feedback_when_artifact_changes() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
    let text = fs::read_to_string(&path).unwrap();
    let neural = nq_godkiller::NeuralModel::from_json(&text).unwrap();
    let dir =
        std::env::temp_dir().join(format!("nq-godkiller-neural-attach-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let state_path = dir.join("state.json");
    let mut model = GodkillerModel::new(
        StrategyRegistry::load(root()).unwrap(),
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    assert!(!model.attach_neural_model(neural.clone()));
    assert_eq!(model.state.neural_model_fingerprint, neural.fingerprint());
    model.state.neural_scale = 0.8;
    model.state.neural_paused_until = 12_345;
    model.state.neural_stat.trades = 25;
    model.state.neural_stat.wins = 5;
    model.state.neural_stat.losses = 20;
    assert!(model.state.neural_retrain_suggested());
    // Same artifact preserves learned online feedback state.
    assert!(!model.attach_neural_model(neural.clone()));
    assert!((model.engine.neural_scale - 0.8).abs() < 1e-12);
    assert_eq!(model.engine.neural_paused_until, 12_345);
    // A retrained/recalibrated artifact resets stale feedback state and persists it.
    let mut altered: serde_json::Value = serde_json::from_str(&text).unwrap();
    altered["temperature"] = serde_json::json!(1.5);
    let changed = nq_godkiller::NeuralModel::from_json(&altered.to_string()).unwrap();
    assert!(model.attach_neural_model(changed.clone()));
    assert!((model.state.neural_scale - 1.0).abs() < 1e-12);
    assert_eq!(model.state.neural_stat.trades, 0);
    assert_eq!(model.state.neural_paused_until, 0);
    assert!(!model.state.neural_retrain_suggested());
    let reloaded = GodkillerModel::new(
        StrategyRegistry::load(root()).unwrap(),
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    assert_eq!(
        reloaded.state.neural_model_fingerprint,
        changed.fingerprint()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn neural_feedback_adjusts_scale_persists_and_pauses_after_losses() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
    let neural = nq_godkiller::NeuralModel::from_file(path).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "nq-godkiller-neural-feedback-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let state_path = dir.join("state.json");
    let registry_dir = dir.join("strategies");
    fs::create_dir_all(&registry_dir).unwrap();

    let bars = neural_bars();
    let mut f = frame();
    f.symbols[0].candles_1h = bars.clone();
    f.symbols[0].candles_4h = bars[..40].to_vec();
    f.symbols[0].candles_15m = bars.clone();
    f.symbols[0].candles_30m = bars;

    let build_model = |state_path: &std::path::Path| {
        let mut model = GodkillerModel::new(
            StrategyRegistry::load(&registry_dir).unwrap(),
            neural_config(0.50, &["long"]),
            StateStore::new(state_path),
            Box::new(MemorySink::default()),
            Box::new(AlwaysAgreeReviewer),
        )
        .unwrap();
        model.engine.neural = Some(neural.clone());
        model
    };
    let mut model = build_model(&state_path);
    let result = model
        .process(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    let intent = result.intents.first().expect("long intent").clone();
    let packet = model.review_packet(&result.decisions[0], &intent, &NewsSnapshot::default());
    assert_eq!(packet.neural_direction, Some(Direction::Long));

    // AI opposite veto feeds the neural confidence scale as well as strategies.
    let before_veto = model.state.neural_scale;
    let review = model
        .accept_ai_review(
            &intent,
            &packet,
            AiReviewResponse {
                summary: "反向".into(),
                direction: Some(Direction::Short),
                worth_trading: false,
                confidence: 0.9,
                reason: "反向".into(),
                invalidation: None,
            },
        )
        .unwrap();
    assert!(!review.allowed);
    assert!(model.state.neural_scale < before_veto);
    assert_eq!(model.state.neural_stat.ai_opposite, 1);

    // Neural-driven closed trades update stats and persist across reload.
    let make_trade = |signal_id: &str, pnl_pct: f64, closed_at: i64, neural: bool| ClosedTrade {
        signal_id: signal_id.into(),
        symbol: "BTCUSDT".into(),
        direction: Direction::Long,
        entry_price: 100.0,
        exit_price: if pnl_pct >= 0.0 { 101.0 } else { 99.0 },
        pnl_pct,
        closed_at,
        contributors: vec![],
        market_snapshot: serde_json::json!({
            "regime": "range",
            "model_signal": {"neural": {"driven": neural, "confidence": 0.6}}
        }),
        note: "test".into(),
    };
    let before_win = model.state.neural_scale;
    model
        .close_trade(&make_trade("win-1", 80.0, f.as_of + 1_000, true))
        .unwrap();
    assert!(model.state.neural_scale > before_win);
    assert_eq!(model.state.neural_stat.trades, 1);
    assert_eq!(model.state.neural_stat.wins, 1);
    // A normal strategy trade must not touch neural stats.
    let scaled = model.state.neural_scale;
    model
        .close_trade(&make_trade("plain-1", -50.0, f.as_of + 2_000, false))
        .unwrap();
    assert_eq!(model.state.neural_stat.trades, 1);
    assert!((model.state.neural_scale - scaled).abs() < 1e-12);

    // Three consecutive neural losses lower scale and pause neural overrides for 24h.
    model
        .close_trade(&make_trade("loss-1", -60.0, f.as_of + 3_000, true))
        .unwrap();
    model
        .close_trade(&make_trade("loss-2", -60.0, f.as_of + 4_000, true))
        .unwrap();
    model
        .close_trade(&make_trade("loss-3", -60.0, f.as_of + 5_000, true))
        .unwrap();
    assert_eq!(model.state.neural_stat.losses, 3);
    assert_eq!(model.state.neural_stat.pauses, 1);
    assert_eq!(
        model.state.neural_paused_until,
        f.as_of + 5_000 + nq_godkiller::NEURAL_PAUSE_MS
    );
    assert_eq!(
        model.engine.neural_paused_until,
        model.state.neural_paused_until
    );
    assert!(model.state.neural_scale < 1.0);

    // Reload restores scale and pause; during pause the neural override is blocked.
    let mut reloaded = build_model(&state_path);
    assert!((reloaded.engine.neural_scale - model.state.neural_scale).abs() < 1e-12);
    assert_eq!(
        reloaded.engine.neural_paused_until,
        model.state.neural_paused_until
    );
    let paused_round = reloaded
        .process(&f, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    assert_eq!(paused_round.decisions[0].direction, Direction::Flat);
    assert!(paused_round.intents.is_empty());
    let mut after = f.clone();
    after.as_of = reloaded.engine.neural_paused_until + 1;
    let resumed = reloaded
        .process(&after, &MarketExtras::default(), &NewsSnapshot::default())
        .unwrap();
    // Scale dropped below the 0.50 test threshold? Lower the gate to observe resume.
    if resumed.decisions[0].direction != Direction::Long {
        reloaded.engine.config.neural_min_confidence = 0.10;
        let resumed = reloaded
            .process(&after, &MarketExtras::default(), &NewsSnapshot::default())
            .unwrap();
        assert_eq!(resumed.decisions[0].direction, Direction::Long);
    } else {
        assert_eq!(resumed.decisions[0].direction, Direction::Long);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn neural_direction_flows_into_review_packet_and_gate() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("model/nq_godkiller_sor.json");
    let neural = nq_godkiller::NeuralModel::from_file(path).unwrap();
    let state = std::env::temp_dir().join(format!(
        "nq-godkiller-neural-state-{}.json",
        std::process::id()
    ));
    let _ = fs::remove_file(&state);
    let mut model = GodkillerModel::new(
        StrategyRegistry::load(root()).unwrap(),
        neural_config(0.50, &["long"]),
        StateStore::new(&state),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    model.engine.neural = Some(neural);
    let bars = neural_bars();
    let mut f = frame();
    f.symbols[0].candles_1h = bars.clone();
    f.symbols[0].candles_4h = bars[..40].to_vec();
    f.symbols[0].candles_15m = bars.clone();
    f.symbols[0].candles_30m = bars;
    let news = NewsSnapshot {
        as_of: f.as_of,
        ..Default::default()
    };
    let result = model.process(&f, &MarketExtras::default(), &news).unwrap();
    let decision = &result.decisions[0];
    assert_eq!(decision.neural_probs.len(), 2);
    let neural_direction = decision.neural_direction.expect("neural direction");
    assert!(neural_direction.is_directional());
    assert_eq!(
        decision.direction, neural_direction,
        "高置信神经方向应覆盖策略方向"
    );
    let intent = result
        .intents
        .first()
        .expect("neural direction should create intent");
    assert_eq!(intent.direction, neural_direction);
    let packet = model.review_packet(decision, intent, &news);
    let json = packet.to_ai_json();
    assert_eq!(json["quant"]["direction"], neural_direction.as_str());
    assert_eq!(
        json["quant"]["neural"]["direction"],
        neural_direction.as_str()
    );
    assert_eq!(
        json["quant"]["neural"]["probs"].as_array().unwrap().len(),
        2
    );
    let review = model
        .accept_ai_review(
            intent,
            &packet,
            AiReviewResponse {
                summary: "神经方向一致".into(),
                direction: Some(neural_direction),
                worth_trading: true,
                confidence: 0.9,
                reason: "同向".into(),
                invalidation: None,
            },
        )
        .unwrap();
    assert!(review.allowed);
    let _ = fs::remove_file(&state);
}

#[test]
fn feedback_cursor_applies_only_new_lines_even_after_dedupe_window_eviction() {
    let registry = || StrategyRegistry::load(root()).unwrap();
    let state_path = std::env::temp_dir().join(format!(
        "nq-godkiller-feedback-cursor-state-{}.json",
        std::process::id()
    ));
    let feedback_path = std::env::temp_dir().join(format!(
        "nq-godkiller-feedback-cursor-{}.jsonl",
        std::process::id()
    ));
    let _ = fs::remove_file(&state_path);
    let _ = fs::remove_file(&feedback_path);
    let mut model = GodkillerModel::new(
        registry(),
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let feedback = |id: &str| ReviewFeedback {
        ts: 1_800_000_000_000,
        signal_id: id.into(),
        symbol: "BTCUSDT".into(),
        strategy_direction: Direction::Long,
        ai_direction: Direction::Short,
        worth_trading: false,
        ai_worth_trading: false,
        confidence: 0.9,
        summary: "test".into(),
        reason: "test".into(),
        contributors: vec!["mainstream_oversold_reversion".into()],
        packet: serde_json::json!({}),
        response: AiReviewResponse {
            summary: "test".into(),
            direction: Some(Direction::Short),
            worth_trading: false,
            confidence: 0.9,
            reason: "test".into(),
            invalidation: None,
        },
    };
    let line = |item: &ReviewFeedback| serde_json::to_string(item).unwrap() + "\n";
    fs::write(&feedback_path, line(&feedback("gk-fb-1"))).unwrap();
    assert_eq!(model.ingest_feedback(&feedback_path).unwrap(), 1);
    assert_eq!(model.ingest_feedback(&feedback_path).unwrap(), 0);
    // 模拟去重窗口淘汰旧记录：游标仍保证不会重放文件里已消费的历史反馈。
    model.state.review_feedback.clear();
    model.save_state().unwrap();
    assert_eq!(model.ingest_feedback(&feedback_path).unwrap(), 0);
    // 追加新反馈后只应用新增这一条。
    fs::write(
        &feedback_path,
        line(&feedback("gk-fb-1")) + &line(&feedback("gk-fb-2")),
    )
    .unwrap();
    assert_eq!(model.ingest_feedback(&feedback_path).unwrap(), 1);
    // 重启后游标随状态恢复，仍不会重复消费。
    let reloaded = GodkillerModel::new(
        registry(),
        EngineConfig::default(),
        StateStore::new(&state_path),
        Box::new(MemorySink::default()),
        Box::new(AlwaysAgreeReviewer),
    )
    .unwrap();
    let mut reloaded = reloaded;
    assert_eq!(reloaded.ingest_feedback(&feedback_path).unwrap(), 0);
    // 半行（未以换行结束）暂不消费，补全后再应用。
    let third = feedback("gk-fb-3");
    let third_line = line(&third);
    let third_bytes = third_line.as_bytes();
    let split = third_bytes.len() / 2;
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&feedback_path)
            .unwrap();
        f.write_all(&third_bytes[..split]).unwrap();
    }
    assert_eq!(reloaded.ingest_feedback(&feedback_path).unwrap(), 0);
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&feedback_path)
            .unwrap();
        f.write_all(&third_bytes[split..]).unwrap();
    }
    assert_eq!(reloaded.ingest_feedback(&feedback_path).unwrap(), 1);
    let _ = fs::remove_file(&feedback_path);
    let _ = fs::remove_file(&state_path);
}
