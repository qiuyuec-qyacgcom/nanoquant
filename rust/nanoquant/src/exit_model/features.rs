//! Exit feature builder (raw 120x36 sequence + position context) and normalization.
//! Mirrors the Python Phase 1 feature formulas for the locally available channels.

use nq_exit::{feature_schema, FEATURE_SCHEMA_HASH};
use std::collections::HashMap;

pub const FEATURE_CHANNELS: usize = 36;
pub const SEQ_LEN: usize = 120;
pub const MIN_HISTORY_BARS: usize = 180;

#[derive(Debug, Clone, Copy, Default)]
pub struct Bar {
    pub ts_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub quote_volume: f64,
    pub trade_count: f64,
    pub taker_buy_volume: f64,
}

#[derive(Debug, Clone)]
pub struct Normalizer {
    pub mean: Vec<f32>,
    pub std: Vec<f32>,
}

impl Normalizer {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let mean: Vec<f32> =
            serde_json::from_value(value["mean"].clone()).map_err(|e| format!("mean: {e}"))?;
        let std: Vec<f32> =
            serde_json::from_value(value["std"].clone()).map_err(|e| format!("std: {e}"))?;
        if mean.len() != FEATURE_CHANNELS || std.len() != FEATURE_CHANNELS {
            return Err("normalizer expect 36 channels".into());
        }
        Ok(Self { mean, std })
    }

    pub fn normalize_in_place(&self, seq: &mut [f32]) {
        let mut start = 0usize;
        while start + FEATURE_CHANNELS <= seq.len() {
            let row = &mut seq[start..start + FEATURE_CHANNELS];
            for ch in 0..FEATURE_CHANNELS {
                let sd = self.std[ch].max(1e-6);
                row[ch] = ((row[ch] - self.mean[ch]) / sd).clamp(-5.0, 5.0);
            }
            start += FEATURE_CHANNELS;
        }
    }
}

pub fn schema_hash() -> &'static str {
    FEATURE_SCHEMA_HASH
}

pub fn validate_schema_json(text: &str) -> Result<(), String> {
    let schema = feature_schema().map_err(|e| e.to_string())?;
    if schema.seq_len != SEQ_LEN || schema.channels.len() != FEATURE_CHANNELS {
        return Err("feature_schema seq_len/channels 与运行时不一致".into());
    }
    if nq_exit::unified::EVIDENCE_COUNT != 8 {
        return Err("evidence count mismatch".into());
    }
    let _ = text;
    Ok(())
}

fn logret(close: &[f64], t: usize, k: usize) -> f64 {
    if t < k || close[t - k] <= 0.0 || close[t] <= 0.0 {
        0.0
    } else {
        (close[t] / close[t - k]).ln()
    }
}

fn sample_mean_std(values: &[f64]) -> (f64, f64) {
    let n = values.len();
    if n < 2 {
        return (0.0, 0.0);
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    let var = values
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / (n as f64 - 1.0);
    (mean, var.max(1e-18).sqrt())
}

fn ema_series(close: &[f64], span: usize) -> Vec<f64> {
    let alpha = 2.0 / (span as f64 + 1.0);
    let mut out = vec![0.0f64; close.len()];
    let mut e = close.first().copied().unwrap_or(0.0);
    for (i, value) in close.iter().enumerate() {
        e = if i == 0 {
            *value
        } else {
            alpha * value + (1.0 - alpha) * e
        };
        out[i] = e;
    }
    out
}

fn rsi(close: &[f64], i: usize, n: usize) -> f64 {
    if i < n {
        return 50.0;
    }
    let mut gain = 0.0f64;
    let mut loss = 0.0f64;
    for k in (i - n + 1)..=i {
        let d = close[k] - close[k - 1];
        if d > 0.0 {
            gain += d;
        } else {
            loss -= d;
        }
    }
    if loss <= 1e-12 {
        100.0
    } else {
        100.0 - 100.0 / (1.0 + gain / loss)
    }
}

/// BTC (15m, 1h) log returns keyed by bar timestamp.
pub fn btc_returns(bars: &[Bar]) -> HashMap<i64, (f64, f64)> {
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let mut out = HashMap::new();
    for (i, b) in bars.iter().enumerate() {
        out.insert(b.ts_ms, (logret(&close, i, 15), logret(&close, i, 60)));
    }
    out
}

/// Build the last 120 raw feature rows. Mirrors `build_phase1_real.py::get_feats`.
pub fn raw_sequence(
    bars: &[Bar],
    btc: Option<&HashMap<i64, (f64, f64)>>,
) -> Result<Vec<f32>, String> {
    raw_sequence_with_enrich(bars, btc, None)
}

/// Same as `raw_sequence`, with optional per-bar enrichment
/// `[oi_change_5m, oi_change_1h, basis_pct, book_imbalance, depth_imbalance]`.
pub fn raw_sequence_with_enrich(
    bars: &[Bar],
    btc: Option<&HashMap<i64, (f64, f64)>>,
    enrich: Option<&HashMap<i64, [f32; 5]>>,
) -> Result<Vec<f32>, String> {
    let n = bars.len();
    if n < MIN_HISTORY_BARS {
        return Err(format!(
            "exit feature warmup 不足: 需要 {MIN_HISTORY_BARS} 根，实际 {n}"
        ));
    }
    let open: Vec<f64> = bars.iter().map(|b| b.open).collect();
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let volume: Vec<f64> = bars.iter().map(|b| b.volume).collect();
    let quote_volume: Vec<f64> = bars.iter().map(|b| b.quote_volume).collect();
    let count: Vec<f64> = bars.iter().map(|b| b.trade_count).collect();
    let taker: Vec<f64> = bars.iter().map(|b| b.taker_buy_volume).collect();
    let ema12 = ema_series(&close, 12);
    let ema48 = ema_series(&close, 48);
    let tr14: Vec<f64> = (0..n)
        .map(|i| {
            if i == 0 {
                high[i] - low[i]
            } else {
                (high[i] - low[i])
                    .max((high[i] - close[i - 1]).abs())
                    .max((low[i] - close[i - 1]).abs())
            }
        })
        .collect();
    let start = n - SEQ_LEN;
    let mut out = vec![0.0f32; SEQ_LEN * FEATURE_CHANNELS];
    for t in start..n {
        if t < 60 {
            return Err("feature window overlaps warmup boundary".into());
        }
        let mut sv60 = 0.0f64;
        let mut sqv60 = 0.0f64;
        let mut sqv2 = 0.0f64;
        for k in (t - 59)..=t {
            sv60 += volume[k];
            sqv60 += quote_volume[k];
            sqv2 += volume[k] * volume[k];
        }
        let m60 = sv60 / 60.0;
        let var60 = (sqv2 / 60.0 - m60 * m60).max(0.0);
        let s60 = var60.max(1e-18).sqrt();
        let atr14 = tr14[(t - 13)..=t].iter().sum::<f64>() / 14.0;
        let atr_pct = atr14 / close[t].max(1e-9);
        let closes20 = &close[(t - 19)..=t];
        let m20 = closes20.iter().sum::<f64>() / 20.0;
        let (_, s20) = sample_mean_std(closes20);
        let hi20 = high[(t - 19)..=t].iter().copied().fold(f64::MIN, f64::max);
        let lo20 = low[(t - 19)..=t].iter().copied().fold(f64::MAX, f64::min);
        let rv15 = sample_mean_std(
            &((t - 14)..=t)
                .map(|j| logret(&close, j, 1))
                .collect::<Vec<_>>(),
        )
        .1;
        let vwap = sqv60 / sv60.max(1e-12);
        let btc_ret = btc
            .and_then(|map| map.get(&bars[t].ts_ms))
            .copied()
            .unwrap_or((0.0, 0.0));
        let wick_range = (high[t] - low[t]).max(1e-9);
        let enr = enrich
            .and_then(|map| map.get(&bars[t].ts_ms))
            .copied()
            .unwrap_or([0.0; 5]);
        let row = [
            logret(&close, t, 1),
            logret(&close, t, 3),
            logret(&close, t, 5),
            logret(&close, t, 15),
            logret(&close, t, 60),
            (high[t] - low[t]) / close[t].max(1e-9) * 100.0,
            (close[t] - open[t]) / open[t].max(1e-9) * 100.0,
            (high[t] - open[t].max(close[t])) / wick_range,
            (open[t].min(close[t]) - low[t]) / wick_range,
            (volume[t] - m60) / s60.max(1e-9),
            if volume[t] > 0.0 {
                taker[t] / volume[t]
            } else {
                0.5
            },
            (2.0 * taker[t] - volume[t]) / m60.max(1e-9),
            (count[t] - m60) / s60.max(1e-9),
            atr_pct * 100.0,
            rv15,
            (close[t] - ema12[t]) / atr14.max(1e-9),
            (close[t] - ema48[t]) / atr14.max(1e-9),
            (rsi(&close, t, 14) - 50.0) / 50.0,
            0.0,
            (close[t] - m20) / (2.0 * s20).max(1e-9),
            (close[t] - lo20) / (hi20 - lo20).max(1e-9) - 0.5,
            (close[t] - vwap) / atr14.max(1e-9),
            0.0,
            enr[3] as f64,
            enr[4] as f64,
            0.0,
            0.0,
            enr[0] as f64,
            enr[1] as f64,
            enr[2] as f64,
            0.0,
            btc_ret.0,
            btc_ret.1,
            0.0,
            if ema12[t] > ema48[t] { 1.0 } else { 0.0 },
            if rv15 > 0.001 { 1.0 } else { 0.0 },
        ];
        let offset = (t - start) * FEATURE_CHANNELS;
        for ch in 0..FEATURE_CHANNELS {
            out[offset + ch] = row[ch] as f32;
        }
    }
    Ok(out)
}

/// Build the 36-dim position/account/market context in training order.
pub fn position_context(side: &str, values: &ContextValues) -> [f32; 36] {
    let sign = if side == "long" { 1.0 } else { -1.0 };
    let mut c = [0.0f32; 36];
    c[0] = sign;
    c[1] = values.entry_price;
    c[2] = values.mark_price;
    c[3] = values.qty;
    c[4] = values.leverage;
    c[5] = values.unrealized_pnl_pct;
    c[6] = values.r_multiple;
    c[7] = values.mfe_r;
    c[8] = values.mae_r;
    c[9] = values.giveback_r;
    c[10] = values.holding_minutes;
    c[11] = values.entry_atr_pct;
    c[12] = values.entry_risk_price;
    c[13] = values.funding_paid;
    c[14] = values.entry_score;
    c[15] = values.entry_regime;
    c[16] = values.reduced_fraction;
    c[17] = values.liquidation_distance_pct;
    c[18] = values.equity;
    c[19] = values.margin_ratio;
    c[20] = values.gross_exposure;
    c[21] = values.net_exposure;
    c[22] = values.open_positions;
    c[23] = values.daily_pnl_pct;
    c[24] = values.drawdown_pct;
    c[25] = values.risk_budget_used;
    c[26] = values.mode;
    c[27] = values.btc_regime;
    c[28] = values.vol_percentile;
    c[29] = values.funding_percentile;
    c[30] = values.oi_percentile;
    c[31] = values.breadth;
    let hour = values.hour_utc;
    c[32] = (std::f64::consts::TAU * hour / 24.0).sin() as f32;
    c[33] = (std::f64::consts::TAU * hour / 24.0).cos() as f32;
    let wd = values.weekday;
    c[34] = (std::f64::consts::TAU * wd / 7.0).sin() as f32;
    c[35] = (std::f64::consts::TAU * wd / 7.0).cos() as f32;
    c
}

#[derive(Debug, Clone, Default)]
pub struct ContextValues {
    pub entry_price: f32,
    pub mark_price: f32,
    pub qty: f32,
    pub leverage: f32,
    pub unrealized_pnl_pct: f32,
    pub r_multiple: f32,
    pub mfe_r: f32,
    pub mae_r: f32,
    pub giveback_r: f32,
    pub holding_minutes: f32,
    pub entry_atr_pct: f32,
    pub entry_risk_price: f32,
    pub funding_paid: f32,
    pub entry_score: f32,
    pub entry_regime: f32,
    pub reduced_fraction: f32,
    pub liquidation_distance_pct: f32,
    pub equity: f32,
    pub margin_ratio: f32,
    pub gross_exposure: f32,
    pub net_exposure: f32,
    pub open_positions: f32,
    pub daily_pnl_pct: f32,
    pub drawdown_pct: f32,
    pub risk_budget_used: f32,
    pub mode: f32,
    pub btc_regime: f32,
    pub vol_percentile: f32,
    pub funding_percentile: f32,
    pub oi_percentile: f32,
    pub breadth: f32,
    pub hour_utc: f64,
    pub weekday: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let base = 100.0 + (i as f64 * 0.13).sin() * 2.0 + i as f64 * 0.01;
                Bar {
                    ts_ms: 1_700_000_000_000 + i as i64 * 60_000,
                    open: base - 0.1,
                    high: base + 0.4,
                    low: base - 0.5,
                    close: base,
                    volume: 1000.0 + (i % 17) as f64 * 10.0,
                    quote_volume: base * (1000.0 + (i % 17) as f64 * 10.0),
                    trade_count: 50.0 + (i % 7) as f64,
                    taker_buy_volume: 520.0 + (i % 5) as f64 * 5.0,
                }
            })
            .collect()
    }

    #[derive(serde::Deserialize)]
    struct FixtureBar {
        ts_ms: i64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
        quote_volume: f64,
        trade_count: f64,
        taker_buy_volume: f64,
    }

    #[derive(serde::Deserialize)]
    struct FeatureFixture {
        bars: Vec<FixtureBar>,
        #[serde(default)]
        enrich: Vec<Vec<f32>>,
        features: Vec<Vec<f32>>,
    }

    #[test]
    fn raw_sequence_matches_python_phase1_builder() {
        let fixture: FeatureFixture = serde_json::from_str(include_str!(
            "../../../models/nq-exit/1.0.0/parity/features_fixture.json"
        ))
        .unwrap();
        let bars: Vec<Bar> = fixture
            .bars
            .iter()
            .map(|b| Bar {
                ts_ms: b.ts_ms,
                open: b.open,
                high: b.high,
                low: b.low,
                close: b.close,
                volume: b.volume,
                quote_volume: b.quote_volume,
                trade_count: b.trade_count,
                taker_buy_volume: b.taker_buy_volume,
            })
            .collect();
        let btc = btc_returns(&bars);
        let mut enrich_map = std::collections::HashMap::new();
        for (b, e) in bars.iter().zip(fixture.enrich.iter()) {
            if e.len() == 5 {
                enrich_map.insert(b.ts_ms, [e[0], e[1], e[2], e[3], e[4]]);
            }
        }
        let got = raw_sequence_with_enrich(&bars, Some(&btc), Some(&enrich_map)).unwrap();
        let mut max_diff = 0.0f32;
        for (t, row) in fixture.features.iter().enumerate() {
            for (ch, expect) in row.iter().enumerate() {
                let diff = (got[t * FEATURE_CHANNELS + ch] - expect).abs();
                if diff > max_diff {
                    max_diff = diff;
                }
            }
        }
        assert!(max_diff <= 1e-5, "feature parity max diff {max_diff}");
    }

    #[test]
    fn raw_sequence_shape_and_finite_and_normalizer() {
        let bars = synthetic_bars(200);
        let btc = btc_returns(&bars);
        let seq = raw_sequence(&bars, Some(&btc)).unwrap();
        assert_eq!(seq.len(), 120 * 36);
        assert!(seq.iter().all(|v| v.is_finite()));
        let norm = Normalizer {
            mean: vec![0.0; 36],
            std: vec![1.0; 36],
        };
        let mut copy = seq.clone();
        norm.normalize_in_place(&mut copy);
        assert!(copy.iter().all(|v| *v >= -5.0 && *v <= 5.0));
        assert!(raw_sequence(&bars[..100], Some(&btc)).is_err());
        let schema = nq_exit::feature_schema().unwrap();
        assert_eq!(schema.channels.len(), FEATURE_CHANNELS);
        assert_eq!(validate_schema_json(nq_exit::FEATURE_SCHEMA_JSON), Ok(()));
    }
}
