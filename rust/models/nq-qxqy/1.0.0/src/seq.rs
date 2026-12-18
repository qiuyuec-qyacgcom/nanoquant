//! 端到端序列输入：7 个价量通道 + 12 维当前上下文。
//!
//! 这里只做纯粹的输入组装，不做交易决策；训练器与线上推理共用同一份实现。

use nanoquant_model_sdk::{Bar, MarketContext, SymbolFeatures};

use crate::indicators::atr_pct;
use crate::model::classify_regime_bars;
use crate::timeframe::infer_interval_ms;

/// 序列窗口长度。
pub const SEQ_LEN: usize = 128;
/// 序列通道数。
pub const SEQ_CHANNELS: usize = 7;
/// v1 上下文特征数。
pub const CONTEXT_FEATURES_V1: usize = 12;
/// v2 上下文特征数：在 v1 基础上加入 taker 主动买卖差与资金费分位。
pub const CONTEXT_FEATURES_V2: usize = 14;
/// 当前训练/导出使用的上下文特征数；v2 起启用 taker 流与资金费分位。
pub const CONTEXT_FEATURES: usize = CONTEXT_FEATURES_V2;
/// 序列通道版本；改动通道含义时必须递增。
pub const CHANNEL_VERSION: u32 = 1;
/// 当前训练/导出使用的上下文特征版本；v2 = 14 维。
pub const CONTEXT_VERSION: u32 = 2;
/// 标签版本；2 = 在 triple-barrier 之外追加前向收益回归目标。
pub const LABEL_VERSION: u32 = 2;
/// 成交量 zscore 的回看窗口。
pub const VOLUME_LOOKBACK: usize = 72;
/// 回看不足该根数时 volume_z 记 0，避免小样本噪声。
const MIN_VOLUME_SAMPLES: usize = 10;

pub const CHANNEL_NAMES: [&str; SEQ_CHANNELS] = [
    "ret_1",
    "range",
    "body",
    "upper_wick",
    "lower_wick",
    "volume_z",
    "log_quote_volume",
];

/// 按通道版本返回通道数；v2 为 ASTRA JSON packet 特征。
pub fn channel_count(version: u32) -> usize {
    if version == crate::json::JSON_CHANNEL_VERSION {
        crate::json::JSON_CHANNELS
    } else {
        SEQ_CHANNELS
    }
}

/// 按通道版本返回通道名；未知版本按 v1 处理，由权重校验负责拒绝。
pub fn channel_names(version: u32) -> Vec<&'static str> {
    if version == crate::json::JSON_CHANNEL_VERSION {
        crate::json::JSON_CHANNEL_NAMES.to_vec()
    } else {
        CHANNEL_NAMES.to_vec()
    }
}

/// 按通道版本取最近 `SEQ_LEN` 根的序列；v1 保持原固定数组实现，v2 使用 JSON packet。
pub fn sequence_for_channel_version(
    bars: &[Bar],
    version: u32,
) -> Option<Vec<Vec<f32>>> {
    if version == crate::json::JSON_CHANNEL_VERSION {
        crate::json::json_sequence_from_bars(bars, SEQ_LEN)
    } else {
        sequence_from_bars(bars).map(|rows| rows.into_iter().map(|row| row.to_vec()).collect())
    }
}

pub const CONTEXT_NAMES_V1: [&str; CONTEXT_FEATURES_V1] = [
    "funding_rate",
    "oi_change_pct",
    "spread_bps",
    "quote_volume_24h_log",
    "cross_section_rank",
    "btc_return_24h",
    "universe_size",
    "median_spread_bps",
    "atr_pct",
    "regime_trend_up",
    "regime_range",
    "regime_chaos",
];

pub const CONTEXT_NAMES_V2: [&str; CONTEXT_FEATURES_V2] = [
    "funding_rate",
    "oi_change_pct",
    "spread_bps",
    "quote_volume_24h_log",
    "cross_section_rank",
    "btc_return_24h",
    "universe_size",
    "median_spread_bps",
    "atr_pct",
    "regime_trend_up",
    "regime_range",
    "regime_chaos",
    "taker_delta",
    "funding_percentile",
];

pub const CONTEXT_NAMES: [&str; CONTEXT_FEATURES] = CONTEXT_NAMES_V2;

/// 按上下文版本返回维度；未知版本按最新版处理。
pub fn context_feature_count(version: u32) -> usize {
    if version <= 1 {
        CONTEXT_FEATURES_V1
    } else {
        CONTEXT_FEATURES_V2
    }
}

/// 按上下文版本返回特征名；未知版本按最新版处理。
pub fn context_feature_names(version: u32) -> &'static [&'static str] {
    if version <= 1 {
        &CONTEXT_NAMES_V1
    } else {
        &CONTEXT_NAMES_V2
    }
}

fn finite_f32(value: f64) -> f32 {
    if value.is_finite() {
        value as f32
    } else {
        f32::NAN
    }
}

/// 单根 bar 的 7 个通道；窗口不足或价格非法时返回 `None`。
pub fn channel_at(bars: &[Bar], index: usize) -> Option<[f32; SEQ_CHANNELS]> {
    let bar = bars.get(index)?;
    if bar.close <= 0.0 || bar.open <= 0.0 || !bar.close.is_finite() || !bar.open.is_finite() {
        return None;
    }
    let close = bar.close;
    let range = (bar.high - bar.low) / close;
    let body = (bar.close - bar.open) / close;
    let upper_wick = (bar.high - bar.open.max(bar.close)) / close;
    let lower_wick = (bar.open.min(bar.close) - bar.low) / close;
    let ret_1 = if index == 0 {
        0.0
    } else {
        let previous = bars[index - 1].close;
        if previous > 0.0 {
            (close / previous).ln()
        } else {
            0.0
        }
    };
    let volume_z = volume_zscore(bars, index);
    let log_quote_volume = (close * bar.volume).ln_1p();
    Some([
        finite_f32(ret_1),
        finite_f32(range),
        finite_f32(body),
        finite_f32(upper_wick),
        finite_f32(lower_wick),
        finite_f32(volume_z),
        finite_f32(log_quote_volume),
    ])
}

fn volume_zscore(bars: &[Bar], index: usize) -> f64 {
    let start = index.saturating_sub(VOLUME_LOOKBACK);
    let window = &bars[start..index];
    if window.len() < MIN_VOLUME_SAMPLES {
        return 0.0;
    }
    let mean = window.iter().map(|bar| bar.volume).sum::<f64>() / window.len() as f64;
    let variance = window
        .iter()
        .map(|bar| {
            let delta = bar.volume - mean;
            delta * delta
        })
        .sum::<f64>()
        / window.len() as f64;
    let std = variance.sqrt();
    if std <= 1e-12 || !std.is_finite() {
        0.0
    } else {
        ((bars[index].volume - mean) / std).clamp(-10.0, 10.0)
    }
}

/// 取最近 `SEQ_LEN` 根 bar 的通道序列；不足 `SEQ_LEN` 返回 `None`。
pub fn sequence_from_bars(bars: &[Bar]) -> Option<Vec<[f32; SEQ_CHANNELS]>> {
    if bars.len() < SEQ_LEN {
        return None;
    }
    let start = bars.len() - SEQ_LEN;
    let mut out = Vec::with_capacity(SEQ_LEN);
    for index in start..bars.len() {
        out.push(channel_at(bars, index)?);
    }
    Some(out)
}

/// 当前时刻的上下文向量；缺失值用 NaN 表示，标准化阶段再替换成训练中位数。
pub fn context_from_features(
    symbol: &SymbolFeatures,
    market: &MarketContext,
    version: u32,
) -> Vec<f32> {
    if version <= 1 {
        return context_at(
            &symbol.candles_1h,
            symbol.funding_rate,
            symbol.oi_change_pct,
            symbol.spread_bps,
            symbol.quote_volume_24h,
            symbol.cross_section_rank,
            market,
        )
        .to_vec();
    }
    context_at_v2(
        &symbol.candles_1h,
        symbol.funding_rate,
        symbol.oi_change_pct,
        symbol.spread_bps,
        symbol.quote_volume_24h,
        symbol.cross_section_rank,
        symbol.taker_buy_sell_delta,
        symbol.funding_percentile,
        market,
    )
    .to_vec()
}

/// v2 上下文：v1 的 12 维 + taker 主动买卖差 + 资金费分位。
#[allow(clippy::too_many_arguments)]
pub fn context_at_v2(
    bars: &[Bar],
    funding_rate: Option<f64>,
    oi_change_pct: Option<f64>,
    spread_bps: Option<f64>,
    quote_volume_24h: Option<f64>,
    cross_section_rank: Option<f64>,
    taker_delta: Option<f64>,
    funding_percentile: Option<f64>,
    market: &MarketContext,
) -> [f32; CONTEXT_FEATURES_V2] {
    let base = context_at(
        bars,
        funding_rate,
        oi_change_pct,
        spread_bps,
        quote_volume_24h,
        cross_section_rank,
        market,
    );
    let mut out = [0.0f32; CONTEXT_FEATURES_V2];
    out[..CONTEXT_FEATURES_V1].copy_from_slice(&base);
    out[12] = taker_delta.map(finite_f32).unwrap_or(f32::NAN);
    out[13] = funding_percentile.map(finite_f32).unwrap_or(f32::NAN);
    out
}

/// v1 上下文；保留给旧权重与旧测试。
#[allow(clippy::too_many_arguments)]
pub fn context_at(
    bars: &[Bar],
    funding_rate: Option<f64>,
    oi_change_pct: Option<f64>,
    spread_bps: Option<f64>,
    quote_volume_24h: Option<f64>,
    cross_section_rank: Option<f64>,
    market: &MarketContext,
) -> [f32; CONTEXT_FEATURES_V1] {
    let start = bars.len().saturating_sub(SEQ_LEN);
    let bars = &bars[start..];
    let regime = classify_regime_bars(bars, &market.regime);
    let (trend_up, range, chaos) = match regime.as_str() {
        "trend_up" => (1.0, 0.0, 0.0),
        "range" => (0.0, 1.0, 0.0),
        "chaos" => (0.0, 0.0, 1.0),
        _ => (0.0, 0.0, 0.0),
    };
    let atr = atr_pct(bars, 14).unwrap_or(f64::NAN);
    [
        funding_rate.map(finite_f32).unwrap_or(f32::NAN),
        oi_change_pct.map(finite_f32).unwrap_or(f32::NAN),
        spread_bps.map(finite_f32).unwrap_or(f32::NAN),
        quote_volume_24h
            .map(|value| finite_f32((1.0 + value).ln()))
            .unwrap_or(f32::NAN),
        cross_section_rank.map(finite_f32).unwrap_or(f32::NAN),
        market.btc_return_24h.map(finite_f32).unwrap_or(f32::NAN),
        finite_f32(market.universe_size as f64),
        market.median_spread_bps.map(finite_f32).unwrap_or(f32::NAN),
        finite_f32(atr),
        trend_up,
        range,
        chaos,
    ]
}

/// 当前 K 线的周期；用于权重文件与输入一致性校验。
pub fn interval_of(bars: &[Bar]) -> i64 {
    infer_interval_ms(bars)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn bars(count: usize, start: f64, step: f64) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = start + index as f64 * step;
                Bar {
                    open_time: index as i64 * HOUR_MS,
                    close_time: (index as i64 + 1) * HOUR_MS,
                    open: close * 0.999,
                    high: close * 1.002,
                    low: close * 0.998,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    fn symbol(bars: Vec<Bar>) -> SymbolFeatures {
        SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: bars,
            funding_rate: Some(0.0001),
            open_interest: Some(1_000_000.0),
            oi_change_pct: Some(1.2),
            spread_bps: Some(1.5),
            quote_volume_24h: Some(100_000_000.0),
            cross_section_rank: Some(0.8),
            ..Default::default()
        }
    }

    fn market() -> MarketContext {
        MarketContext {
            regime: "unknown".into(),
            btc_return_24h: Some(2.0),
            universe_size: 30,
            median_spread_bps: Some(2.0),
        }
    }

    #[test]
    fn sequence_has_expected_shape_and_finite_channels() {
        let sequence = sequence_from_bars(&bars(130, 100.0, 0.3)).expect("足够历史应生成序列");
        assert_eq!(sequence.len(), SEQ_LEN);
        for row in &sequence {
            assert!(row.iter().all(|value| value.is_finite()), "{row:?}");
        }
    }

    #[test]
    fn short_history_is_rejected() {
        assert!(sequence_from_bars(&bars(SEQ_LEN - 1, 100.0, 0.3)).is_none());
    }

    #[test]
    fn missing_context_becomes_nan() {
        let mut symbol = symbol(bars(SEQ_LEN, 100.0, 0.3));
        symbol.funding_rate = None;
        symbol.oi_change_pct = None;
        symbol.spread_bps = None;
        symbol.quote_volume_24h = None;
        symbol.cross_section_rank = None;
        let context = context_from_features(&symbol, &market(), 2);
        for index in [0usize, 1, 2, 3, 4] {
            assert!(context[index].is_nan(), "index {index} 应为 NaN");
        }
        assert!(context[5].is_finite());
        assert!((context[6] - 30.0).abs() < 1e-6);
    }

    #[test]
    fn regime_one_hot_is_exclusive() {
        let symbol = symbol(bars(SEQ_LEN, 100.0, 0.3));
        let context = context_from_features(&symbol, &market(), 2);
        let sum = context[9] + context[10] + context[11];
        assert!(sum <= 1.0);
    }

    #[test]
    fn flat_volume_has_zero_zscore() {
        let sequence = sequence_from_bars(&bars(SEQ_LEN, 100.0, 0.0)).unwrap();
        assert_eq!(sequence.last().unwrap()[5], 0.0);
    }
}
