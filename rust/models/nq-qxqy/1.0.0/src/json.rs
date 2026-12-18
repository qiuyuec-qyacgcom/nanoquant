//! ASTRA JSON packet 风格的逐 bar 序列特征（channel_version = 2）。
//!
//! 这里把 `gpt-6.3-astra/v1` 的核心字段数值化，保证训练与推理共用同一份实现：
//! K 线解剖/形态、regime、EMA 排列、RSI/MACD、ADX/DMI、ATR 分位、相对成交量、
//! 结构突破代理、PDH/PDL/VWAP 偏离，以及多空共振分数与五个因子。
//!
//! 所有特征严格因果：第 i 行只使用第 i 根及之前的 K 线；未来数据不会进入特征。

use std::collections::VecDeque;

use nanoquant_model_sdk::Bar;

use crate::timeframe::infer_interval_ms;

/// JSON packet 特征通道数。
pub const JSON_CHANNELS: usize = 63;
/// JSON packet 通道版本。
pub const JSON_CHANNEL_VERSION: u32 = 2;

pub const JSON_CHANNEL_NAMES: [&str; JSON_CHANNELS] = [
    "direction_sign",
    "body_frac",
    "upper_wick_frac",
    "lower_wick_frac",
    "range_atr",
    "close_position",
    "gap",
    "closed_above_prev_high",
    "closed_below_prev_low",
    "pattern_doji",
    "pattern_hammer",
    "pattern_shooting_star",
    "pattern_bull_engulfing",
    "pattern_bear_engulfing",
    "pattern_bull_marubozu",
    "pattern_bear_marubozu",
    "pattern_inside_bar",
    "pattern_outside_bar",
    "pattern_wide_range_bull",
    "pattern_wide_range_bear",
    "ema_fast_distance",
    "ema_mid_ratio",
    "ema_slow_distance",
    "ema_stack_fast_mid",
    "ema_stack_mid_slow",
    "ema_slow_slope",
    "htf_bias_bull",
    "htf_bias_bear",
    "rsi",
    "macd_hist_atr",
    "macd_hist_rising",
    "adx",
    "di_diff",
    "di_sum",
    "atr_pct",
    "atr_percentile",
    "log_relative_volume",
    "regime_high_volatility",
    "regime_trend_up",
    "regime_trend_down",
    "regime_range",
    "swing_high_distance",
    "swing_low_distance",
    "structure_break_up",
    "structure_break_down",
    "structure_bias_bull",
    "structure_bias_bear",
    "vwap_distance",
    "prev_day_high_distance",
    "prev_day_low_distance",
    "score_long_trend",
    "score_long_momentum",
    "score_long_strength",
    "score_long_volume",
    "score_long_htf",
    "score_short_trend",
    "score_short_momentum",
    "score_short_strength",
    "score_short_volume",
    "score_short_htf",
    "score_long",
    "score_short",
    "score_diff",
];

const EPS: f64 = 1e-9;

fn finite(value: f64) -> f32 {
    if value.is_finite() {
        value as f32
    } else {
        f32::NAN
    }
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(values.len());
    if values.is_empty() {
        return out;
    }
    let alpha = 2.0 / (period.max(1) as f64 + 1.0);
    let mut state = values[0];
    out.push(state);
    for value in &values[1..] {
        state = alpha * *value + (1.0 - alpha) * state;
        out.push(state);
    }
    out
}

fn rma_series(values: &[f64], period: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(values.len());
    if values.is_empty() {
        return out;
    }
    let alpha = 1.0 / period.max(1) as f64;
    let mut state = values[0];
    out.push(state);
    for value in &values[1..] {
        state = alpha * *value + (1.0 - alpha) * state;
        out.push(state);
    }
    out
}

fn rolling_sum(values: &[f64], window: usize) -> Vec<f64> {
    let n = values.len();
    let window = window.max(1).min(n.max(1));
    let mut out = Vec::with_capacity(n);
    let mut sum = 0.0;
    for index in 0..n {
        sum += values[index];
        if index >= window {
            sum -= values[index - window];
        }
        out.push(sum);
    }
    out
}

fn rolling_mean(values: &[f64], window: usize) -> Vec<f64> {
    let n = values.len();
    let window = window.max(1).min(n.max(1));
    rolling_sum(values, window)
        .into_iter()
        .enumerate()
        .map(|(index, sum)| sum / (index.min(window - 1) + 1) as f64)
        .collect()
}

fn rolling_extreme(values: &[f64], window: usize, maximum: bool) -> Vec<f64> {
    let n = values.len();
    let window = window.max(1).min(n.max(1));
    let mut out = Vec::with_capacity(n);
    let mut deque: VecDeque<usize> = VecDeque::new();
    for index in 0..n {
        while let Some(back) = deque.back() {
            let worse = if maximum {
                values[*back] <= values[index]
            } else {
                values[*back] >= values[index]
            };
            if worse {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back(index);
        while let Some(front) = deque.front() {
            if *front + window <= index {
                deque.pop_front();
            } else {
                break;
            }
        }
        out.push(values[*deque.front().unwrap_or(&index)]);
    }
    out
}

fn previous(values: &[f64], index: usize) -> Option<f64> {
    index.checked_sub(1).and_then(|index| values.get(index).copied())
}

/// 为整段 K 线一次算出 JSON packet 通道；返回与 `bars` 等长的 `Vec<Vec<f32>>`。
pub fn json_channels(bars: &[Bar]) -> Vec<Vec<f32>> {
    let n = bars.len();
    if n == 0 {
        return Vec::new();
    }
    let interval = infer_interval_ms(bars);
    let day_bars = ((86_400_000.0 / interval.max(1) as f64).round() as usize).max(1);
    let closes: Vec<f64> = bars.iter().map(|bar| bar.close).collect();
    let highs: Vec<f64> = bars.iter().map(|bar| bar.high).collect();
    let lows: Vec<f64> = bars.iter().map(|bar| bar.low).collect();
    let opens: Vec<f64> = bars.iter().map(|bar| bar.open).collect();
    let volumes: Vec<f64> = bars.iter().map(|bar| bar.volume).collect();

    let ema20 = ema_series(&closes, 20);
    let ema50 = ema_series(&closes, 50);
    let ema200 = ema_series(&closes, 200);
    let ema12 = ema_series(&closes, 12);
    let ema26 = ema_series(&closes, 26);
    let macd: Vec<f64> = ema12.iter().zip(ema26.iter()).map(|(a, b)| a - b).collect();
    let macd_signal = ema_series(&macd, 9);
    let macd_hist: Vec<f64> = macd
        .iter()
        .zip(macd_signal.iter())
        .map(|(a, b)| a - b)
        .collect();

    let mut true_range = Vec::with_capacity(n);
    let mut plus_dm = Vec::with_capacity(n);
    let mut minus_dm = Vec::with_capacity(n);
    let mut gain = Vec::with_capacity(n);
    let mut loss = Vec::with_capacity(n);
    for index in 0..n {
        let previous_close = previous(&closes, index).unwrap_or(closes[index]);
        let range = (highs[index] - lows[index])
            .max((highs[index] - previous_close).abs())
            .max((lows[index] - previous_close).abs());
        true_range.push(range);
        if index == 0 {
            plus_dm.push(0.0);
            minus_dm.push(0.0);
            gain.push(0.0);
            loss.push(0.0);
            continue;
        }
        let up = highs[index] - highs[index - 1];
        let down = lows[index - 1] - lows[index];
        plus_dm.push(if up > down && up > 0.0 { up } else { 0.0 });
        minus_dm.push(if down > up && down > 0.0 { down } else { 0.0 });
        let change = closes[index] - closes[index - 1];
        gain.push(change.max(0.0));
        loss.push((-change).max(0.0));
    }
    let tr_smooth = rma_series(&true_range, 14);
    let plus_smooth = rma_series(&plus_dm, 14);
    let minus_smooth = rma_series(&minus_dm, 14);
    let plus_di: Vec<f64> = plus_smooth
        .iter()
        .zip(tr_smooth.iter())
        .map(|(value, tr)| 100.0 * value / tr.max(EPS))
        .collect();
    let minus_di: Vec<f64> = minus_smooth
        .iter()
        .zip(tr_smooth.iter())
        .map(|(value, tr)| 100.0 * value / tr.max(EPS))
        .collect();
    let dx: Vec<f64> = plus_di
        .iter()
        .zip(minus_di.iter())
        .map(|(plus, minus)| 100.0 * (plus - minus).abs() / (plus + minus + EPS))
        .collect();
    let adx = rma_series(&dx, 14);
    let avg_gain = rma_series(&gain, 14);
    let avg_loss = rma_series(&loss, 14);
    let rsi: Vec<f64> = avg_gain
        .iter()
        .zip(avg_loss.iter())
        .map(|(gain, loss)| {
            if *loss <= EPS {
                if *gain > EPS {
                    100.0
                } else {
                    50.0
                }
            } else {
                100.0 - 100.0 / (1.0 + gain / loss)
            }
        })
        .collect();
    let atr_pct: Vec<f64> = true_range
        .iter()
        .zip(closes.iter())
        .map(|(range, close)| range / close.max(EPS))
        .collect();
    let atr_rma = rma_series(&atr_pct, 14);
    let volume_mean = rolling_mean(&volumes, 20);
    let swing_high = rolling_extreme(&highs, 20, true);
    let swing_low = rolling_extreme(&lows, 20, false);
    let atr_high = rolling_extreme(&atr_rma, 100, true);
    let atr_low = rolling_extreme(&atr_rma, 100, false);
    let day_high = rolling_extreme(&highs, day_bars, true);
    let day_low = rolling_extreme(&lows, day_bars, false);
    let hlc3: Vec<f64> = bars
        .iter()
        .map(|bar| (bar.high + bar.low + bar.close) / 3.0)
        .collect();
    let vwap_num = rolling_sum(
        &hlc3
            .iter()
            .zip(volumes.iter())
            .map(|(price, volume)| price * volume)
            .collect::<Vec<f64>>(),
        day_bars,
    );
    let vwap_den = rolling_sum(&volumes, day_bars);

    let mut out = Vec::with_capacity(n);
    for index in 0..n {
        let bar = &bars[index];
        if bar.close <= 0.0 || bar.open <= 0.0 || !bar.close.is_finite() || !bar.open.is_finite() {
            out.push(vec![f32::NAN; JSON_CHANNELS]);
            continue;
        }
        let previous_close = previous(&closes, index).unwrap_or(bar.close);
        let previous_open = previous(&opens, index).unwrap_or(bar.open);
        let previous_high = previous(&highs, index).unwrap_or(bar.high);
        let previous_low = previous(&lows, index).unwrap_or(bar.low);
        let range = (bar.high - bar.low).max(EPS);
        let body = bar.close - bar.open;
        let upper = bar.high - bar.open.max(bar.close);
        let lower = bar.open.min(bar.close) - bar.low;
        let atr_price = atr_rma[index] * bar.close;
        let range_atr = (bar.high - bar.low) / atr_price.max(EPS);
        let relative_volume = volumes[index] / volume_mean[index].max(EPS);
        let ema_fast_distance = bar.close / ema20[index].max(EPS) - 1.0;
        let ema_mid_ratio = ema20[index] / ema50[index].max(EPS) - 1.0;
        let ema_slow_distance = bar.close / ema200[index].max(EPS) - 1.0;
        let slow_slope = if index >= 5 {
            ema200[index] / ema200[index - 5].max(EPS) - 1.0
        } else {
            0.0
        };
        let htf_bull = bar.close > ema200[index];
        let htf_bear = bar.close < ema200[index];
        let hist = macd_hist[index];
        let previous_hist = previous(&macd_hist, index).unwrap_or(hist);
        let macd_rising = hist > previous_hist;
        let atr_rank = (atr_rma[index] - atr_low[index])
            / (atr_high[index] - atr_low[index]).max(EPS);
        let high_vol = atr_rank >= 0.9;
        let trend_up = bar.close > ema200[index] && slow_slope > 0.0 && adx[index] >= 20.0;
        let trend_down = bar.close < ema200[index] && slow_slope < 0.0 && adx[index] >= 20.0;
        let range_regime = !high_vol && !trend_up && !trend_down;
        let previous_swing_high = previous(&swing_high, index).unwrap_or(swing_high[index]);
        let previous_swing_low = previous(&swing_low, index).unwrap_or(swing_low[index]);
        let structure_high_up = swing_high[index] > swing_high[index.saturating_sub(5)];
        let structure_low_up = swing_low[index] > swing_low[index.saturating_sub(5)];
        let prev_day_high = if index >= day_bars {
            day_high[index - day_bars]
        } else {
            f64::NAN
        };
        let prev_day_low = if index >= day_bars {
            day_low[index - day_bars]
        } else {
            f64::NAN
        };
        let vwap = if vwap_den[index] > 1e-12 {
            vwap_num[index] / vwap_den[index]
        } else {
            bar.close
        };
        let bull = bar.close > bar.open;
        let bear = bar.close < bar.open;
        let previous_bull = previous_close > previous_open;
        let previous_bear = previous_close < previous_open;
        let body_frac = body.abs() / range;
        let upper_frac = upper / range;
        let lower_frac = lower / range;
        let long_trend = 7.0 * (ema20[index] > ema50[index]) as i32 as f64
            + 7.0 * (ema50[index] > ema200[index]) as i32 as f64
            + 6.0 * (bar.close > ema20[index]) as i32 as f64;
        let short_trend = 7.0 * (ema20[index] < ema50[index]) as i32 as f64
            + 7.0 * (ema50[index] < ema200[index]) as i32 as f64
            + 6.0 * (bar.close < ema20[index]) as i32 as f64;
        let long_momentum = (rsi[index] > 50.0) as i32 as f64
            * if rsi[index] >= 75.0 { 4.0 } else { 10.0 }
            + 5.0 * (hist > 0.0) as i32 as f64
            + 5.0 * macd_rising as i32 as f64;
        let short_momentum = (rsi[index] < 50.0) as i32 as f64
            * if rsi[index] <= 25.0 { 4.0 } else { 10.0 }
            + 5.0 * (hist < 0.0) as i32 as f64
            + 5.0 * (!macd_rising) as i32 as f64;
        let long_strength = 10.0 * (plus_di[index] > minus_di[index]) as i32 as f64
            + 10.0
                * ((plus_di[index] > minus_di[index]) && adx[index] >= 20.0) as i32 as f64;
        let short_strength = 10.0 * (minus_di[index] > plus_di[index]) as i32 as f64
            + 10.0
                * ((minus_di[index] > plus_di[index]) && adx[index] >= 20.0) as i32 as f64;
        let long_volume = if bull && relative_volume >= 1.5 {
            20.0
        } else if bull && relative_volume >= 1.0 {
            12.0
        } else if bull {
            6.0
        } else {
            0.0
        };
        let short_volume = if bear && relative_volume >= 1.5 {
            20.0
        } else if bear && relative_volume >= 1.0 {
            12.0
        } else if bear {
            6.0
        } else {
            0.0
        };
        let long_htf = if htf_bull {
            20.0
        } else if htf_bear {
            0.0
        } else {
            10.0
        };
        let short_htf = if htf_bear {
            20.0
        } else if htf_bull {
            0.0
        } else {
            10.0
        };
        let long_score = long_trend + long_momentum + long_strength + long_volume + long_htf;
        let short_score = short_trend + short_momentum + short_strength + short_volume + short_htf;
        let mut row = Vec::with_capacity(JSON_CHANNELS);
        row.push(finite(if bull {
            1.0
        } else if bear {
            -1.0
        } else {
            0.0
        }));
        row.push(finite(body_frac));
        row.push(finite(upper_frac));
        row.push(finite(lower_frac));
        row.push(finite(range_atr));
        row.push(finite((bar.close - bar.low) / range));
        row.push(finite((bar.open - previous_close) / previous_close.max(EPS)));
        row.push(finite((bar.close > previous_high) as i32 as f64));
        row.push(finite((bar.close < previous_low) as i32 as f64));
        row.push(finite((body_frac <= 0.1) as i32 as f64));
        row.push(finite(
            (lower_frac >= 2.0 * body_frac && upper_frac <= 0.15) as i32 as f64,
        ));
        row.push(finite(
            (upper_frac >= 2.0 * body_frac && lower_frac <= 0.15) as i32 as f64,
        ));
        row.push(finite(
            (bull && previous_bear && bar.close >= previous_open && bar.open <= previous_close)
                as i32 as f64,
        ));
        row.push(finite(
            (bear && previous_bull && bar.close <= previous_open && bar.open >= previous_close)
                as i32 as f64,
        ));
        row.push(finite((bull && body_frac >= 0.9) as i32 as f64));
        row.push(finite((bear && body_frac >= 0.9) as i32 as f64));
        row.push(finite(
            (bar.high < previous_high && bar.low > previous_low) as i32 as f64,
        ));
        row.push(finite(
            (bar.high > previous_high && bar.low < previous_low) as i32 as f64,
        ));
        row.push(finite(
            (bull && bar.high - bar.low >= 1.8 * atr_price) as i32 as f64,
        ));
        row.push(finite(
            (bear && bar.high - bar.low >= 1.8 * atr_price) as i32 as f64,
        ));
        row.push(finite(ema_fast_distance));
        row.push(finite(ema_mid_ratio));
        row.push(finite(ema_slow_distance));
        row.push(finite((ema20[index] > ema50[index]) as i32 as f64));
        row.push(finite((ema50[index] > ema200[index]) as i32 as f64));
        row.push(finite(slow_slope));
        row.push(finite(htf_bull as i32 as f64));
        row.push(finite(htf_bear as i32 as f64));
        row.push(finite(rsi[index] / 100.0));
        row.push(finite(hist / atr_price.max(EPS)));
        row.push(finite(macd_rising as i32 as f64));
        row.push(finite(adx[index] / 100.0));
        row.push(finite((plus_di[index] - minus_di[index]) / 100.0));
        row.push(finite((plus_di[index] + minus_di[index]) / 100.0));
        row.push(finite(atr_rma[index]));
        row.push(finite(atr_rank));
        row.push(finite(relative_volume.max(0.0).ln_1p()));
        row.push(finite(high_vol as i32 as f64));
        row.push(finite((trend_up && !high_vol) as i32 as f64));
        row.push(finite((trend_down && !high_vol) as i32 as f64));
        row.push(finite(range_regime as i32 as f64));
        row.push(finite((bar.close - swing_high[index]) / bar.close.max(EPS)));
        row.push(finite((bar.close - swing_low[index]) / bar.close.max(EPS)));
        row.push(finite((bar.close > previous_swing_high) as i32 as f64));
        row.push(finite((bar.close < previous_swing_low) as i32 as f64));
        row.push(finite((structure_high_up && structure_low_up) as i32 as f64));
        row.push(finite((!structure_high_up && !structure_low_up) as i32 as f64));
        row.push(finite(bar.close / vwap.max(EPS) - 1.0));
        row.push(finite((bar.close - prev_day_high) / bar.close.max(EPS)));
        row.push(finite((bar.close - prev_day_low) / bar.close.max(EPS)));
        row.push(finite(long_trend / 20.0));
        row.push(finite(long_momentum / 20.0));
        row.push(finite(long_strength / 20.0));
        row.push(finite(long_volume / 20.0));
        row.push(finite(long_htf / 20.0));
        row.push(finite(short_trend / 20.0));
        row.push(finite(short_momentum / 20.0));
        row.push(finite(short_strength / 20.0));
        row.push(finite(short_volume / 20.0));
        row.push(finite(short_htf / 20.0));
        row.push(finite(long_score / 100.0));
        row.push(finite(short_score / 100.0));
        row.push(finite((long_score - short_score) / 100.0));
        debug_assert_eq!(row.len(), JSON_CHANNELS);
        out.push(row);
    }
    out
}

/// 取最近 `SEQ_LEN` 根的 JSON packet 序列；历史不足时返回 `None`。
pub fn json_sequence_from_bars(bars: &[Bar], seq_len: usize) -> Option<Vec<Vec<f32>>> {
    if bars.len() < seq_len {
        return None;
    }
    let rows = json_channels(bars);
    Some(rows[rows.len() - seq_len..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = 100.0 + index as f64 * 0.2;
                Bar {
                    open_time: index as i64 * 3_600_000,
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: close - 0.1,
                    high: close + 0.6,
                    low: close - 0.6,
                    close,
                    volume: 10.0 + (index % 5) as f64,
                }
            })
            .collect()
    }

    #[test]
    fn json_channels_have_expected_shape_and_are_finite() {
        let rows = json_channels(&bars(400));
        assert_eq!(rows.len(), 400);
        assert!(rows.iter().all(|row| row.len() == JSON_CHANNELS));
        assert!(rows[200..].iter().flatten().all(|value| value.is_finite()));
    }

    #[test]
    fn json_sequence_requires_history() {
        assert!(json_sequence_from_bars(&bars(10), 128).is_none());
        assert_eq!(json_sequence_from_bars(&bars(200), 128).unwrap().len(), 128);
    }
}
