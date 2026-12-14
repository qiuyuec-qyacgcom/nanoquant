//! 统一路径推理耗时：100 标的单帧前向的墙钟时间（预注册 §8.4 工程门禁）。
//!
//! 用法：`unified-bench <weights.json> [plugins.json] [标的数=100] [每标的 1h K 线根数=600] [轮数=10]`
//!
//! 合成帧：确定性随机游走 K 线，字段与实盘帧同形；计时包含证据层（14 策略 + 8 因子）与思考层前向。

use std::path::Path;
use std::time::Instant;

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use nanoquant_signals::declarative::DeclarativeSpec;
use nq_qxqy::evidence::EvidenceEngine;
use nq_qxqy::{evaluate_frame_with_plugins, meta::MetaParams, weights::Weights};

const HOUR_MS: i64 = 3_600_000;

fn next(state: &mut u64) -> f64 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    ((*state >> 33) as f64) / (u32::MAX as f64)
}

fn symbol(index: usize, bars: usize, state: &mut u64) -> SymbolFeatures {
    let mut price = 100.0 + index as f64;
    let mut candles = Vec::with_capacity(bars);
    for step in 0..bars {
        let drift = (next(state) - 0.5) * 0.01;
        let open = price;
        price = (price * (1.0 + drift)).max(1.0);
        let high = open.max(price) * (1.0 + next(state) * 0.004);
        let low = open.min(price) * (1.0 - next(state) * 0.004);
        candles.push(Bar {
            open_time: step as i64 * HOUR_MS,
            close_time: (step as i64 + 1) * HOUR_MS,
            open,
            high,
            low,
            close: price,
            volume: 1000.0 + next(state) * 500.0,
        });
    }
    SymbolFeatures {
        symbol: format!("SYM{index:03}USDT"),
        candles_1h: candles,
        candles_4h: vec![],
        candles_1d: vec![],
        funding_rate: Some(0.0001),
        funding_percentile: Some(0.5),
        open_interest: Some(1e6),
        oi_change_pct: Some(1.0),
        book_imbalance: Some(0.2),
        taker_buy_sell_delta: Some(0.1),
        cvd_usd: Some(1e5),
        spread_bps: Some(2.0),
        depth_usd: Some(5e5),
        quote_volume_24h: Some(1e8),
        listing_age_days: Some(300),
        cross_section_rank: Some(0.5),
        cross_section_zscore: Some(0.1),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || args.len() > 6 {
        eprintln!("用法: unified-bench <weights.json> [plugins.json] [标的数=100] [K 线根数=600] [轮数=10]");
        std::process::exit(2);
    }
    let weights = Weights::load(Path::new(&args[1])).unwrap_or_else(|error| {
        eprintln!("权重非法: {error}");
        std::process::exit(1);
    });
    let plugins = args.get(2).filter(|path| path.ends_with(".json"));
    let engine = match plugins {
        Some(path) => {
            let text = std::fs::read_to_string(path).unwrap();
            let spec = DeclarativeSpec::from_json(&text).unwrap();
            EvidenceEngine::with_declarative(MetaParams::default(), spec).unwrap()
        }
        None => EvidenceEngine::builtin(MetaParams::default()),
    };
    let count: usize = args.get(3).and_then(|value| value.parse().ok()).unwrap_or(100);
    let bars: usize = args.get(4).and_then(|value| value.parse().ok()).unwrap_or(600);
    let rounds: usize = args.get(5).and_then(|value| value.parse().ok()).unwrap_or(10);
    let mut state = 0x1234_5678_9abc_def0u64;
    let symbols: Vec<SymbolFeatures> = (0..count).map(|index| symbol(index, bars, &mut state)).collect();
    let as_of = bars as i64 * HOUR_MS;
    let frame = FeatureFrame {
        as_of,
        mode: "replay".into(),
        symbols,
        market: MarketContext {
            regime: "range".into(),
            btc_return_24h: Some(0.5),
            universe_size: count as i64,
            median_spread_bps: Some(2.0),
        },
        extras: Default::default(),
        footprints: Default::default(),
    };
    let params = MetaParams::default();
    // 预热一轮（权重与插件的首次开销不计入）。
    let warm = evaluate_frame_with_plugins(&frame, &params, Some(&weights), &engine).unwrap();
    // 证据层单独计时（14 策略 + 8 因子），用于定位耗时。
    let evidence_started = Instant::now();
    for _ in 0..rounds {
        let _ = engine.evaluate_frame(&frame);
    }
    let evidence_ms = evidence_started.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    let started = Instant::now();
    let mut signals = 0usize;
    for _ in 0..rounds {
        let batch = evaluate_frame_with_plugins(&frame, &params, Some(&weights), &engine).unwrap();
        signals += batch.signals.len();
    }
    let mean_ms = started.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    println!(
        "{{\"symbols\":{count},\"bars\":{bars},\"rounds\":{rounds},\"mean_ms\":{mean_ms:.3},\"evidence_ms\":{evidence_ms:.3},\"signals_per_round\":{:.2},\"warm_signals\":{}}}",
        signals as f64 / rounds as f64,
        warm.signals.len()
    );
}
