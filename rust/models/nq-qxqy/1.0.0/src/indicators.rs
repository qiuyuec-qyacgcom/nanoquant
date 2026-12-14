//! 模型内部技术指标。只依赖 SDK 的 `Bar`，不引入主服务依赖。

use nanoquant_model_sdk::Bar;

pub fn closes(bars: &[Bar]) -> Vec<f64> {
    bars.iter().map(|bar| bar.close).collect()
}

pub fn ema_last(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() < period {
        return None;
    }
    let seed = values[..period].iter().sum::<f64>() / period as f64;
    let k = 2.0 / (period as f64 + 1.0);
    let mut ema = seed;
    for value in &values[period..] {
        ema = value * k + ema * (1.0 - k);
    }
    Some(ema)
}

pub fn sma_last(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() < period {
        return None;
    }
    Some(values[values.len() - period..].iter().sum::<f64>() / period as f64)
}

/// Wilder RSI（简单平均版，足够用于方向过滤）。
pub fn rsi_last(closes: &[f64], period: usize) -> Option<f64> {
    if period == 0 || closes.len() < period + 1 {
        return None;
    }
    let start = closes.len() - 1 - period;
    let mut gain = 0.0;
    let mut loss = 0.0;
    for index in start..closes.len() - 1 {
        let change = closes[index + 1] - closes[index];
        if change >= 0.0 {
            gain += change;
        } else {
            loss -= change;
        }
    }
    if loss <= f64::EPSILON {
        return Some(if gain > 0.0 { 100.0 } else { 50.0 });
    }
    let rs = gain / loss;
    Some(100.0 - 100.0 / (1.0 + rs))
}

/// ATR 占最新收盘价的百分比。
pub fn atr_pct(bars: &[Bar], period: usize) -> Option<f64> {
    if period == 0 || bars.len() <= period {
        return None;
    }
    let mut sum = 0.0;
    for index in bars.len() - period..bars.len() {
        let bar = &bars[index];
        let previous = bars[index - 1].close;
        let range = (bar.high - bar.low)
            .max((bar.high - previous).abs())
            .max((bar.low - previous).abs());
        sum += range;
    }
    let close = bars.last()?.close;
    if close <= 0.0 || !sum.is_finite() {
        return None;
    }
    Some(sum / period as f64 / close * 100.0)
}

/// Wilder ADX 近似：用最近 `period` 根的平均 +DM/-DM/TR 计算 DX。
pub fn adx(bars: &[Bar], period: usize) -> Option<f64> {
    if period < 2 || bars.len() < period + 1 {
        return None;
    }
    let start = bars.len() - period;
    let mut tr_sum = 0.0;
    let mut plus_sum = 0.0;
    let mut minus_sum = 0.0;
    for index in start..bars.len() {
        let bar = &bars[index];
        let previous = &bars[index - 1];
        let up = bar.high - previous.high;
        let down = previous.low - bar.low;
        let plus = if up > down && up > 0.0 { up } else { 0.0 };
        let minus = if down > up && down > 0.0 { down } else { 0.0 };
        let range = (bar.high - bar.low)
            .max((bar.high - previous.close).abs())
            .max((bar.low - previous.close).abs());
        tr_sum += range;
        plus_sum += plus;
        minus_sum += minus;
    }
    if tr_sum <= f64::EPSILON {
        return None;
    }
    let plus_di = 100.0 * plus_sum / tr_sum;
    let minus_di = 100.0 * minus_sum / tr_sum;
    let sum = plus_di + minus_di;
    if sum <= f64::EPSILON {
        return Some(0.0);
    }
    Some(100.0 * (plus_di - minus_di).abs() / sum)
}

pub fn zscore(closes: &[f64], period: usize) -> Option<f64> {
    if period < 2 || closes.len() < period {
        return None;
    }
    let window = &closes[closes.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let variance = window
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / period as f64;
    let deviation = variance.sqrt();
    if deviation <= f64::EPSILON {
        return None;
    }
    Some((closes.last()? - mean) / deviation)
}

/// 布林带 `(%B, 带宽百分比)`。
pub fn bollinger(closes: &[f64], period: usize) -> Option<(f64, f64)> {
    if period < 2 || closes.len() < period {
        return None;
    }
    let window = &closes[closes.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let variance = window
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / period as f64;
    let deviation = variance.sqrt();
    let upper = mean + 2.0 * deviation;
    let lower = mean - 2.0 * deviation;
    if upper - lower <= f64::EPSILON || mean <= 0.0 {
        return None;
    }
    let pct_b = (closes.last()? - lower) / (upper - lower);
    Some((pct_b, (upper - lower) / mean * 100.0))
}

/// Donchian 通道位置：`-1` 贴下轨，`+1` 贴上轨。
pub fn donchian_position(bars: &[Bar], period: usize) -> Option<f64> {
    if period < 2 || bars.len() < period {
        return None;
    }
    let window = &bars[bars.len() - period..];
    let high = window
        .iter()
        .map(|bar| bar.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let low = window
        .iter()
        .map(|bar| bar.low)
        .fold(f64::INFINITY, f64::min);
    let close = bars.last()?.close;
    let half = (high - low) / 2.0;
    if half <= f64::EPSILON {
        return None;
    }
    Some(((close - (high + low) / 2.0) / half).clamp(-1.0, 1.0))
}

/// 最近 `lookback` 根的收益率（百分比）。
pub fn returns(closes: &[f64], lookback: usize) -> Option<f64> {
    if lookback == 0 || closes.len() <= lookback {
        return None;
    }
    let current = closes.last()?;
    let base = closes[closes.len() - 1 - lookback];
    if base <= 0.0 {
        return None;
    }
    Some((current / base - 1.0) * 100.0)
}

/// 最近 `short` 根平均成交量 / 前 `long` 根平均成交量。
pub fn volume_ratio(bars: &[Bar], short: usize, long: usize) -> Option<f64> {
    if short == 0 || long < short || bars.len() < long {
        return None;
    }
    let recent = &bars[bars.len() - short..];
    let base = &bars[bars.len() - long..bars.len() - short];
    let recent_avg = recent.iter().map(|bar| bar.volume).sum::<f64>() / short as f64;
    let base_avg = base.iter().map(|bar| bar.volume).sum::<f64>() / (long - short) as f64;
    if base_avg <= f64::EPSILON {
        return None;
    }
    Some(recent_avg / base_avg)
}

/// VWAP（以典型价加权），用于均值回归偏离。
pub fn vwap(bars: &[Bar], period: usize) -> Option<f64> {
    if period == 0 || bars.len() < period {
        return None;
    }
    let mut volume = 0.0;
    let mut notional = 0.0;
    for bar in &bars[bars.len() - period..] {
        if !bar.volume.is_finite() || bar.volume <= 0.0 {
            continue;
        }
        let typical = (bar.high + bar.low + bar.close) / 3.0;
        volume += bar.volume;
        notional += typical * bar.volume;
    }
    if volume <= f64::EPSILON {
        return None;
    }
    Some(notional / volume)
}

/// Hurst 指数（R/S 双尺度回归的简化估计）；样本不足返回 None。
pub fn hurst(closes: &[f64]) -> Option<f64> {
    if closes.len() < 65 {
        return None;
    }
    let returns: Vec<f64> = closes
        .windows(2)
        .filter_map(|pair| {
            let previous = pair[0];
            if previous > 0.0 && pair[1] > 0.0 {
                Some((pair[1] / previous).ln())
            } else {
                None
            }
        })
        .collect();
    if returns.len() < 64 {
        return None;
    }
    let rs = |size: usize| -> Option<f64> {
        let window = &returns[returns.len() - size..];
        let mean = window.iter().sum::<f64>() / size as f64;
        let mut cumulative = 0.0;
        let mut min = f64::MAX;
        let mut max = f64::MIN;
        let mut variance = 0.0;
        for value in window {
            let deviation = value - mean;
            cumulative += deviation;
            min = min.min(cumulative);
            max = max.max(cumulative);
            variance += deviation * deviation;
        }
        let deviation = (variance / size as f64).sqrt();
        if deviation <= f64::EPSILON || max <= min {
            return None;
        }
        Some((max - min) / deviation)
    };
    let Some(first) = rs(32) else {
        // 收益率方差近零说明价格几乎沿直线运动，按强持续性处理。
        return Some(1.0);
    };
    let Some(second) = rs(64) else {
        return Some(1.0);
    };
    if first <= 0.0 || second <= 0.0 {
        return None;
    }
    Some(((second.ln() - first.ln()) / (64.0f64.ln() - 32.0f64.ln())).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(close: f64, volume: f64) -> Bar {
        Bar {
            open_time: 0,
            close_time: 0,
            open: close,
            high: close * 1.01,
            low: close * 0.99,
            close,
            volume,
        }
    }

    #[test]
    fn ema_and_rsi_follow_direction() {
        let up: Vec<f64> = (0..80).map(|index| 100.0 + index as f64).collect();
        assert!(ema_last(&up, 12).unwrap() > ema_last(&up, 48).unwrap());
        assert_eq!(rsi_last(&up, 14), Some(100.0));
        let down: Vec<f64> = (0..80).map(|index| 200.0 - index as f64).collect();
        assert_eq!(rsi_last(&down, 14), Some(0.0));
    }

    #[test]
    fn atr_and_adx_need_enough_bars() {
        let bars: Vec<Bar> = (0..80)
            .map(|index| bar(100.0 + index as f64, 1.0))
            .collect();
        assert!(atr_pct(&bars, 14).unwrap() > 0.0);
        assert!(adx(&bars, 14).unwrap() > 0.0);
        assert!(atr_pct(&bars[..5], 14).is_none());
    }

    #[test]
    fn hurst_trend_series_is_high_and_white_noise_is_low() {
        let trend: Vec<f64> = (0..300)
            .map(|index| 100.0 * (1.001f64).powi(index))
            .collect();
        assert!(hurst(&trend).unwrap() > 0.5);
        // 固定周期的确定性震荡：R/S 增长慢于随机游走。
        let oscillating: Vec<f64> = (0..300)
            .map(|index| 100.0 + ((index as f64) * 0.9).sin() * 5.0)
            .collect();
        assert!(hurst(&oscillating).unwrap() < 0.5);
    }

    #[test]
    fn bollinger_and_vwap_are_finite() {
        let closes: Vec<f64> = (0..60).map(|index| 100.0 + (index % 5) as f64).collect();
        let (pct_b, bandwidth) = bollinger(&closes, 20).unwrap();
        assert!(pct_b.is_finite() && bandwidth.is_finite());
        let bars: Vec<Bar> = (0..60)
            .map(|index| bar(100.0 + index as f64, 2.0))
            .collect();
        assert!(vwap(&bars, 48).unwrap() > 0.0);
        assert!(volume_ratio(&bars, 3, 20).is_some());
    }
}
