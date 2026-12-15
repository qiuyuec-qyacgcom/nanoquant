//! 全新全异（NQ-QXQY）单模型因子内核。
//!
//! 原来的 trend / mean_reversion / breakout / carry / cross_section / flow
//! 六个factor已合并到此文件，由模型内部统一计算、统一加权，不再单独拆factor模块。

use std::collections::BTreeMap;

use nanoquant_model_sdk::{Bar, SymbolFeatures};

use crate::indicators::{
    adx, atr_pct, bollinger, closes, donchian_position, ema_last, hurst, returns, rsi_last,
    volume_ratio, vwap, zscore,
};
use crate::meta::MetaParams;
use crate::timeframe::{atr_to_1h_scale, atr_to_24h_scale, bars_for_24h, infer_interval_ms};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactorScore {
    pub name: &'static str,
    pub score: f64,
    pub weight: f64,
}

impl FactorScore {
    pub fn new(name: &'static str, score: f64, weight: f64) -> Self {
        Self {
            name,
            score: score.clamp(-1.0, 1.0),
            weight: weight.clamp(0.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Context {
    pub universe: usize,
    pub btc_return_24h: Option<f64>,
    pub returns_24h: BTreeMap<String, f64>,
    pub atr_pct: BTreeMap<String, f64>,
    /// 折算到 24h 窗口的 ATR%，用于跨周期可比的动量/残差评分。
    pub atr_24h: BTreeMap<String, f64>,
    pub vol_rank: BTreeMap<String, f64>,
}

impl Context {
    pub fn build(symbols: &[SymbolFeatures], btc_return_24h: Option<f64>) -> Self {
        let mut returns_24h = BTreeMap::new();
        let mut atr = BTreeMap::new();
        let mut atr_24h = BTreeMap::new();
        for symbol in symbols {
            let bars = &symbol.candles_1h;
            let interval = infer_interval_ms(bars);
            let lookback = bars_for_24h(interval);
            if lookback > 0 && bars.len() > lookback {
                let current = bars[bars.len() - 1].close;
                let base = bars[bars.len() - 1 - lookback].close;
                if base > 0.0 {
                    returns_24h.insert(symbol.symbol.clone(), (current / base - 1.0) * 100.0);
                }
            }
            if let Some(value) = atr_pct(bars, 14) {
                atr.insert(symbol.symbol.clone(), value);
                atr_24h.insert(symbol.symbol.clone(), value * atr_to_24h_scale(interval));
            }
        }
        let mut sorted: Vec<(String, f64)> = atr
            .iter()
            .map(|(key, value)| (key.clone(), *value))
            .collect();
        sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
        let count = sorted.len();
        let mut vol_rank = BTreeMap::new();
        for (index, (symbol, _)) in sorted.iter().enumerate() {
            vol_rank.insert(
                symbol.clone(),
                if count <= 1 {
                    0.5
                } else {
                    index as f64 / (count - 1) as f64
                },
            );
        }
        Self {
            universe: symbols.len(),
            btc_return_24h,
            returns_24h,
            atr_pct: atr,
            atr_24h,
            vol_rank,
        }
    }
}

/// 行情状态闸门：由主模型统一判断趋势/震荡/混乱。
pub fn classify_regime(symbol: &SymbolFeatures, fallback: &str) -> String {
    classify_regime_bars(&symbol.candles_1h, fallback)
}

/// 与 `classify_regime` 同一套规则，但直接接收 K 线，供序列/上下文构建复用。
pub fn classify_regime_bars(bars: &[Bar], fallback: &str) -> String {
    if bars.len() < 60 {
        return fallback.to_string();
    }
    let closing = closes(bars);
    let Some(atr) = atr_pct(bars, 14) else {
        return fallback.to_string();
    };
    let adx14 = adx(bars, 14);
    classify_with(bars, &closing, atr, adx14, fallback)
}

fn classify_with(
    bars: &[Bar],
    closing: &[f64],
    atr: f64,
    adx: Option<f64>,
    fallback: &str,
) -> String {
    let atr_1h = atr * atr_to_1h_scale(infer_interval_ms(bars));
    let adx = adx.unwrap_or(0.0);
    let Some(fast) = ema_last(closing, 20) else {
        return fallback.to_string();
    };
    let Some(slow) = ema_last(closing, 60) else {
        return fallback.to_string();
    };
    if slow <= 0.0 || !atr.is_finite() {
        return fallback.to_string();
    }
    let slope = (fast / slow - 1.0) * 100.0;
    // hurst 只影响 chaos 判定；高波动或趋势足够强时无需计算，结果完全相同。
    let chaos = if atr_1h > 5.0 {
        true
    } else if adx < 15.0 {
        hurst(closing).unwrap_or(0.5) < 0.35
    } else {
        false
    };
    if chaos {
        "chaos".to_string()
    } else if adx >= 20.0 && slope.abs() > 0.15 {
        if slope > 0.0 {
            "trend_up".to_string()
        } else {
            "trend_down".to_string()
        }
    } else {
        "range".to_string()
    }
}

/// 计算八个因子并直接在模型内部组合；不再存在独立factor进程/结构。
pub fn evaluate_factors(symbol: &SymbolFeatures, context: &Context) -> Vec<FactorScore> {
    evaluate_factors_with_params(symbol, context, &MetaParams::default())
}

pub fn evaluate_factors_with_params(
    symbol: &SymbolFeatures,
    context: &Context,
    params: &MetaParams,
) -> Vec<FactorScore> {
    evaluate_factors_with_vol_rank(symbol, context, params, None)
}

/// 同 `evaluate_factors_with_params`，可临时覆盖单标的的 `vol_rank`
/// （统一证据路径从 extras 注入时避免克隆整张 `Context`）。
pub(crate) fn evaluate_factors_with_vol_rank(
    symbol: &SymbolFeatures,
    context: &Context,
    params: &MetaParams,
    vol_rank_override: Option<f64>,
) -> Vec<FactorScore> {
    let bars = &symbol.candles_1h;
    // 各因子共用同一份收盘价与常用指标，避免逐因子重复分配与重算；
    // 各指标的计算顺序与原逐因子实现一致，结果逐位相同。
    let closing = closes(bars);
    let interval = infer_interval_ms(bars);
    let atr = atr_pct(bars, 14);
    let adx14 = adx(bars, 14);
    let donchian20 = donchian_position(bars, 20);
    let momentum = returns(&closing, bars_for_24h(interval));
    factors_from(
        symbol,
        context,
        params,
        &closing,
        interval,
        atr,
        adx14,
        donchian20,
        momentum,
        vol_rank_override,
    )
}

/// 同一标的的 regime 与因子共用一份指标，供参数模型整帧评估使用。
pub(crate) fn evaluate_symbol_with_params(
    symbol: &SymbolFeatures,
    context: &Context,
    params: &MetaParams,
    fallback_regime: &str,
) -> (String, Option<f64>, Vec<FactorScore>) {
    let bars = &symbol.candles_1h;
    let closing = closes(bars);
    let interval = infer_interval_ms(bars);
    let atr = atr_pct(bars, 14);
    let adx14 = adx(bars, 14);
    let donchian20 = donchian_position(bars, 20);
    let momentum = returns(&closing, bars_for_24h(interval));
    let regime = if bars.len() < 60 {
        fallback_regime.to_string()
    } else {
        match atr {
            Some(atr) => classify_with(bars, &closing, atr, adx14, fallback_regime),
            None => fallback_regime.to_string(),
        }
    };
    let factors = factors_from(
        symbol,
        context,
        params,
        &closing,
        interval,
        atr,
        adx14,
        donchian20,
        momentum,
        None,
    );
    (regime, atr, factors)
}

#[allow(clippy::too_many_arguments)]
fn factors_from(
    symbol: &SymbolFeatures,
    context: &Context,
    params: &MetaParams,
    closing: &[f64],
    interval: i64,
    atr: Option<f64>,
    adx14: Option<f64>,
    donchian20: Option<f64>,
    momentum: Option<f64>,
    vol_rank_override: Option<f64>,
) -> Vec<FactorScore> {
    let mut factors = Vec::with_capacity(8);
    if let Some(factor) = trend(
        symbol,
        context.btc_return_24h,
        closing,
        atr,
        adx14,
        donchian20,
        interval,
        momentum,
    ) {
        factors.push(factor);
    }
    if let Some(factor) = mean_reversion(symbol, closing, atr, adx14, donchian20) {
        factors.push(factor);
    }
    if let Some(factor) = cross_section(symbol, context, vol_rank_override) {
        factors.push(factor);
    }
    if let Some(factor) = breakout(symbol, closing, donchian20) {
        factors.push(factor);
    }
    if let Some(factor) = carry(symbol, momentum) {
        factors.push(factor);
    }
    if let Some(factor) = flow(symbol) {
        factors.push(factor);
    }
    if let Some(factor) = reversal(symbol, params, closing, atr) {
        factors.push(factor);
    }
    if let Some(factor) = volume_vol(symbol, params, atr) {
        factors.push(factor);
    }
    factors
}

#[allow(clippy::too_many_arguments)]
fn trend(
    symbol: &SymbolFeatures,
    btc_return_24h: Option<f64>,
    closing: &[f64],
    atr: Option<f64>,
    adx14: Option<f64>,
    donchian: Option<f64>,
    interval: i64,
    momentum: Option<f64>,
) -> Option<FactorScore> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let fast = ema_last(closing, 12)?;
    let slow = ema_last(closing, 48)?;
    let atr = atr?;
    let atr_24h = atr * atr_to_24h_scale(interval);
    let adx = adx14.unwrap_or(15.0);
    let donchian = donchian?;
    let momentum = momentum?;
    if slow <= 0.0 || !atr.is_finite() || atr <= 0.0 {
        return None;
    }
    let ema_score = (((fast / slow - 1.0) * 100.0) / 1.5).clamp(-1.0, 1.0);
    let momentum_score = (momentum / atr_24h.max(0.2) * 0.5).clamp(-1.0, 1.0);
    let residual_score = match btc_return_24h {
        Some(btc) if btc.is_finite() => {
            ((momentum - btc) / atr_24h.max(0.2) * 0.5).clamp(-1.0, 1.0)
        }
        _ => momentum_score,
    };
    let score = 0.35 * ema_score + 0.25 * momentum_score + 0.20 * donchian + 0.20 * residual_score;
    let weight = (0.35 + 0.65 * (adx / 30.0).min(1.0)).clamp(0.0, 1.0);
    (score.abs() >= 0.05).then(|| FactorScore::new("trend", score, weight))
}

fn mean_reversion(
    symbol: &SymbolFeatures,
    closing: &[f64],
    atr: Option<f64>,
    adx14: Option<f64>,
    donchian: Option<f64>,
) -> Option<FactorScore> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let z = zscore(closing, 48)?;
    let rsi = rsi_last(closing, 14)?;
    let (pct_b, _) = bollinger(closing, 20)?;
    let atr = atr?;
    let adx = adx14.unwrap_or(0.0);
    let donchian = donchian?;
    let vwap = vwap(bars, 48)?;
    if vwap <= 0.0 || atr <= 0.0 {
        return None;
    }
    let z_score = (-(z / 2.0)).clamp(-1.0, 1.0);
    let rsi_score = ((50.0 - rsi) / 25.0).clamp(-1.0, 1.0);
    let bb_score = ((0.5 - pct_b) * 2.0).clamp(-1.0, 1.0);
    let vwap_score = (-(closing.last()? / vwap - 1.0) * 100.0 / atr.max(0.2)).clamp(-1.0, 1.0);
    let mut score = 0.40 * z_score + 0.30 * rsi_score + 0.20 * bb_score + 0.10 * vwap_score;
    if adx > 30.0 && donchian.abs() > 0.85 {
        return None;
    }
    if donchian.abs() > 0.9 {
        score *= 0.25;
    }
    let weight = (0.65 - 0.5 * (adx / 40.0).min(0.5)).clamp(0.2, 0.9);
    (score.abs() >= 0.05).then(|| FactorScore::new("mean_reversion", score, weight))
}

fn breakout(symbol: &SymbolFeatures, closing: &[f64], donchian: Option<f64>) -> Option<FactorScore> {
    let bars = &symbol.candles_1h;
    if bars.len() < 60 {
        return None;
    }
    let donchian = donchian?;
    let (_, bandwidth) = bollinger(closing, 20)?;
    let mut sum = 0.0;
    let mut count = 0;
    for end in (bars.len() - 48..bars.len()).step_by(4) {
        if end >= 20 {
            if let Some((_, width)) = bollinger(&closing[..end], 20) {
                sum += width;
                count += 1;
            }
        }
    }
    let squeeze = if count > 0 && sum > 0.0 {
        bandwidth / (sum / count as f64)
    } else {
        1.0
    };
    let volume = volume_ratio(bars, 3, 20).unwrap_or(1.0);
    let mut score = donchian * 0.9;
    let breakout = donchian.abs() > 0.9;
    if breakout && squeeze < 0.8 {
        score = score.signum();
    }
    if breakout && volume <= 1.1 {
        score *= 0.7;
    }
    let weight =
        (0.35 + 0.30 * (volume.min(2.0) / 2.0) + if squeeze < 0.8 { 0.25 } else { 0.0 }).min(1.0);
    (score.abs() >= 0.08).then(|| FactorScore::new("breakout", score, weight))
}

fn carry(symbol: &SymbolFeatures, result_24h: Option<f64>) -> Option<FactorScore> {
    let percentile = symbol.funding_percentile?;
    let rate = symbol.funding_rate?;
    if !rate.is_finite() {
        return None;
    }
    let result_24h = result_24h?;
    let crowd = (-(percentile - 0.5) * 1.4).clamp(-1.0, 1.0);
    let heat = (rate.abs() * 10_000.0 / 5.0).min(1.0);
    let mut score = crowd * (0.6 + 0.2 * heat);
    if let Some(oi_change) = symbol.oi_change_pct.filter(|value| value.is_finite()) {
        if oi_change.abs() > 5.0 && result_24h.abs() > 0.2 {
            score += (oi_change / 25.0).clamp(-0.6, 0.6) * result_24h.signum() * 0.3;
        }
    }
    let weight = if percentile > 0.9 || percentile < 0.1 {
        0.80
    } else {
        0.50
    };
    (score.abs() >= 0.05).then(|| FactorScore::new("carry_funding", score, weight))
}

fn cross_section(
    symbol: &SymbolFeatures,
    context: &Context,
    vol_rank_override: Option<f64>,
) -> Option<FactorScore> {
    let rank = symbol.cross_section_rank?;
    if context.universe < 10 {
        return None;
    }
    let quote_volume = symbol.quote_volume_24h?;
    if quote_volume < 10_000_000.0 {
        return None;
    }
    let result_24h = context.returns_24h.get(&symbol.symbol).copied()?;
    let atr = context.atr_24h.get(&symbol.symbol).copied()?;
    let rank_score = (rank - 0.5) * 2.0;
    let low_vol = 0.5
        - vol_rank_override
            .or_else(|| context.vol_rank.get(&symbol.symbol).copied())
            .unwrap_or(0.5);
    let residual_score = match context.btc_return_24h {
        Some(btc) if btc.is_finite() => ((result_24h - btc) / atr.max(0.5) * 0.4).clamp(-1.0, 1.0),
        _ => 0.0,
    };
    let score = match symbol
        .cross_section_zscore
        .filter(|value| value.is_finite())
    {
        Some(zscore) => {
            let zscore_score = (zscore / 2.0).clamp(-1.0, 1.0);
            0.35 * rank_score + 0.15 * zscore_score + 0.20 * low_vol + 0.30 * residual_score
        }
        None => 0.50 * rank_score + 0.20 * low_vol + 0.30 * residual_score,
    };
    let weight = (0.40 + 0.40 * (context.universe as f64 / 200.0).min(1.0)).min(0.9);
    (score.abs() >= 0.08).then(|| FactorScore::new("cross_section", score, weight))
}

fn flow(symbol: &SymbolFeatures) -> Option<FactorScore> {
    let mut weighted = 0.0;
    let mut weight = 0.0;
    if let Some(imbalance) = symbol.book_imbalance {
        weighted += imbalance * 0.6;
        weight += 0.6;
    }
    if let Some(delta) = symbol.taker_buy_sell_delta {
        weighted += delta * 0.4;
        weight += 0.4;
    }
    if let Some(cvd) = symbol.cvd_usd.filter(|value| value.is_finite()) {
        if let Some(volume) = symbol.quote_volume_24h.filter(|value| *value > 0.0) {
            let normalized = (cvd / volume * 20.0).clamp(-1.0, 1.0);
            weighted += normalized * 0.3;
            weight += 0.3;
        }
    }
    if weight <= 0.0 {
        return None;
    }
    let mut score = weighted / weight;
    let mut factor_weight = 0.45 + 0.25 * weight;
    if let Some(spread) = symbol.spread_bps {
        if spread > 8.0 {
            score *= 0.3;
            factor_weight *= 0.5;
        }
    }
    if let Some(depth) = symbol.depth_usd {
        if depth < 50_000.0 {
            score *= 0.3;
            factor_weight *= 0.5;
        }
    }
    (score.abs() >= 0.05).then(|| FactorScore::new("flow", score, factor_weight))
}

/// 短周期反转：1/3/6/12/24 根收益取负，按 ATR 归一化后取均值。
fn reversal(
    symbol: &SymbolFeatures,
    params: &MetaParams,
    closing: &[f64],
    atr: Option<f64>,
) -> Option<FactorScore> {
    let bars = &symbol.candles_1h;
    if bars.len() < 30 {
        return None;
    }
    let atr = atr?;
    if atr <= 0.0 {
        return None;
    }
    let mut sum = 0.0;
    let mut count = 0.0;
    for window in [1usize, 3, 6, 12, 24] {
        if let Some(ret) = returns(closing, window) {
            // 正收益给负分（反转动量），负收益给正分。
            sum += -ret / atr.max(0.2);
            count += 1.0;
        }
    }
    if count <= 0.0 {
        return None;
    }
    let score = (sum / count * params.factor("reversal.scale")).clamp(-1.0, 1.0);
    if score.abs() < params.factor("reversal.min_score") {
        return None;
    }
    Some(FactorScore::new(
        "reversal",
        score,
        params.factor("reversal.weight"),
    ))
}

/// 波动扩张/收缩：当前 ATR 相对最近 72 根均值，减去 24h/168h 量比。
fn volume_vol(
    symbol: &SymbolFeatures,
    params: &MetaParams,
    atr: Option<f64>,
) -> Option<FactorScore> {
    let bars = &symbol.candles_1h;
    if bars.len() < 80 {
        return None;
    }
    let atr = atr?;
    if atr <= 0.0 {
        return None;
    }
    let window = 72.min(bars.len() - 1);
    let mut sum = 0.0;
    let mut count = 0.0;
    for index in bars.len() - window..bars.len() {
        let bar = &bars[index];
        let previous = bars[index - 1].close;
        let range = (bar.high - bar.low)
            .max((bar.high - previous).abs())
            .max((bar.low - previous).abs());
        if bar.close > 0.0 && range.is_finite() {
            sum += range / bar.close * 100.0;
            count += 1.0;
        }
    }
    if count <= 0.0 {
        return None;
    }
    let atr_avg = sum / count;
    if atr_avg <= 0.0 {
        return None;
    }
    let atr_ratio = atr / atr_avg - 1.0;
    let volume_ratio_24h = volume_ratio(bars, 24, 168).unwrap_or(1.0);
    let score = (atr_ratio * params.factor("volume_vol.atr_ratio_scale")
        - (volume_ratio_24h - 1.0) * params.factor("volume_vol.volume_scale"))
    .clamp(-1.0, 1.0);
    if score.abs() < params.factor("volume_vol.min_score") {
        return None;
    }
    Some(FactorScore::new(
        "volume_vol",
        score,
        params.factor("volume_vol.weight"),
    ))
}
