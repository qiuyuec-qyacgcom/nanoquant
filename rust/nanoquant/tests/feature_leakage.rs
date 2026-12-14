//! 特征回放泄漏测试：直接引入纯函数模块，确保未来 bar 不可能进入特征帧。
//!
//! 这里模拟逐 bar 回放：对每个 `as_of` 只允许 `close_time <= as_of` 的 bar
//! 进入区间；再故意注入一根未来 bar，验证 SDK 契约校验会拒绝整帧。

#[path = "../src/signal_model/features.rs"]
mod features;

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};

fn bar(close_time: i64, close: f64) -> Bar {
    Bar {
        open_time: close_time - 3_600_000,
        close_time,
        open: close,
        high: close + 0.5,
        low: close - 0.5,
        close,
        volume: 1.0,
    }
}

fn frame(as_of: i64, bars: Vec<Bar>) -> FeatureFrame {
    FeatureFrame {
        footprints: Default::default(),
        extras: Default::default(),
        as_of,
        mode: "replay".into(),
        symbols: vec![SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: bars,
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
            cross_section_zscore: None,
        }],
        market: MarketContext {
            regime: "range".into(),

            btc_return_24h: None,
            universe_size: 1,
            median_spread_bps: None,
        },
    }
}

#[test]
fn replay_never_uses_future_bars() {
    let all: Vec<Bar> = (0..10)
        .map(|index| bar(1_000_000 + index * 3_600_000, 100.0 + index as f64))
        .collect();
    for index in 0..all.len() {
        let as_of = all[index].close_time;
        let (kept, dropped) = features::closed_bars(&all, as_of);
        assert_eq!(kept.len(), index + 1, "as_of={as_of} 只能看到已收盘 bar");
        assert_eq!(dropped, all.len() - index - 1);
        assert!(kept.iter().all(|bar| bar.close_time <= as_of));
    }
}

#[test]
fn injected_future_bar_fails_contract_validation() {
    let as_of = 1_000_000 + 3_600_000;
    let visible = bar(as_of, 101.0);
    let future = bar(as_of + 3_600_000, 102.0);
    let clean = frame(as_of, vec![visible.clone()]);
    assert!(clean.validate().is_ok());

    let (filtered, dropped) = features::closed_bars(&[visible, future.clone()], as_of);
    assert_eq!(dropped, 1);
    assert!(frame(as_of, filtered).validate().is_ok());

    let injected = frame(as_of, vec![future]);
    let error = injected.validate().unwrap_err();
    assert_eq!(
        error.code,
        nanoquant_model_sdk::ModelErrorCode::InvalidFrame
    );
    assert!(error.message.contains("未来 bar"));
}
