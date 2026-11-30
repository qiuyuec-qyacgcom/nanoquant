//! NQ-QXQY 模型回放适配器：与线上模型进程共用模型 lib，保证同一帧输出一致。
//!
//! 回放逐 bar 推进，每个 `as_of` 只能看到 `close_time <= as_of` 的 bar；
//! 交易模拟（开平仓、费用、滑点）沿用 `backtest_engine` 的现有口径，本模块只负责信号。

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, Signal, SignalBatch, SymbolFeatures};

/// 单帧回放：与主进程模型客户端输出保持一致。
pub fn evaluate_frame(frame: &FeatureFrame) -> Result<SignalBatch, String> {
    nq_qxqy::evaluate_frame(frame).map_err(|error| error.to_string())
}

/// 单根 bar 的模型信号：供 `backtest_engine` 交易模拟使用。
pub fn signal_at(
    symbol: &str,
    bars: &[nanoquant_model_sdk::Bar],
    as_of: i64,
) -> Result<Option<Signal>, String> {
    let frame = replay_frame(symbol, bars.to_vec(), as_of);
    let batch = evaluate_frame(&frame)?;
    Ok(batch
        .signals
        .into_iter()
        .find(|signal| signal.action.is_directional()))
}

fn replay_frame(symbol: &str, window: Vec<Bar>, as_of: i64) -> FeatureFrame {
    FeatureFrame {
        as_of,
        mode: "replay".into(),
        symbols: vec![SymbolFeatures {
            symbol: symbol.to_string(),
            candles_1h: window,
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: Some(100_000_000.0),
            listing_age_days: Some(365),
            cross_section_rank: Some(0.5),
        }],
        market: MarketContext {
            regime: "unknown".into(),
            regime_confidence: 0.0,
            btc_return_24h: None,
            universe_size: 1,
            median_spread_bps: None,
        },
    }
}

/// 逐 bar 回放：返回每个 `as_of` 的模型信号（未出现的标的即 flat）。
pub fn replay_bars(symbol: &str, bars: &[Bar]) -> Result<Vec<(i64, Vec<Signal>)>, String> {
    let mut sorted = bars.to_vec();
    sorted.sort_by_key(|bar| bar.close_time);
    let mut output = Vec::with_capacity(sorted.len());
    for index in 0..sorted.len() {
        let as_of = sorted[index].close_time;
        let frame = replay_frame(symbol, sorted[..=index].to_vec(), as_of);
        let batch = evaluate_frame(&frame)?;
        output.push((as_of, batch.signals));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn trend_bars(count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = 100.0 * 1.003f64.powi(index as i32);
                Bar {
                    open_time: index as i64 * HOUR_MS,
                    close_time: (index as i64 + 1) * HOUR_MS,
                    open: close,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    #[test]
    fn replay_never_includes_future_bars() {
        let bars = trend_bars(120);
        let replay = replay_bars("BTCUSDT", &bars).unwrap();
        assert_eq!(replay.len(), bars.len());
        for (index, (as_of, _)) in replay.iter().enumerate() {
            assert_eq!(*as_of, bars[index].close_time);
            // 第 N 帧只用了前 N+1 根 bar：模型在 60 根之前没有方向。
            if index + 1 < 60 {
                assert!(replay[index].1.is_empty(), "数据不足时应 flat");
            }
        }
    }

    #[test]
    fn replay_last_frame_matches_direct_evaluation() {
        let bars = trend_bars(120);
        let replay = replay_bars("BTCUSDT", &bars).unwrap();
        let last = replay.last().unwrap();
        let frame = replay_frame("BTCUSDT", bars.clone(), last.0);
        let direct = evaluate_frame(&frame).unwrap();
        assert_eq!(last.1, direct.signals);
    }
}