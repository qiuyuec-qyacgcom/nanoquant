//! 169-dim feature pipeline for nq-xs-rank-v1 (model input frame + extras).
//!
//! Blocks (in artifact order):
//!   json63 + context14 (77) + metrics19 + mtf8 + funding4 + rank31 + spot6 + snap24.
//! The metrics/funding/spot/snapshot blocks are read from per-symbol `FeatureFrame.extras`
//! keys (`xs_metric_00..18`, `xs_funding_00..03`, `xs_spot_00..05`, `xs_snap_<column>`).
//! Missing extras are zero-filled (same as the Python training join for absent sources).

use nanoquant_model_sdk::SymbolFeatures;

pub const BASE_DIM: usize = 77;
pub const METRIC_DIM: usize = 19;
pub const MTF_DIM: usize = 8;
pub const FUNDING_DIM: usize = 4;
pub const RANK_DIM: usize = 31;
pub const SPOT_DIM: usize = 6;
pub const SNAP_DIM: usize = 24;
pub const FEATURE_DIM_169: usize = BASE_DIM + METRIC_DIM + MTF_DIM + FUNDING_DIM + RANK_DIM + SPOT_DIM + SNAP_DIM;

pub const SNAP_COLUMNS: [&str; SNAP_DIM] = [
    "sc_breakout", "sc_carry_funding", "sc_composite_factor", "sc_cross_section",
    "sc_daily_long", "sc_mean_reversion", "sc_news_event", "sc_regime_switch",
    "sc_trend", "sc_trend_pullback", "sc_tsmom", "sc_volatility_breakout",
    "sd_breakout", "sd_carry_funding", "sd_composite_factor", "sd_cross_section",
    "sd_daily_long", "sd_mean_reversion", "sd_news_event", "sd_regime_switch",
    "sd_trend", "sd_trend_pullback", "sd_tsmom", "sd_volatility_breakout",
];

pub fn feature_name(index: usize) -> String {
    if index < 63 { return format!("json_{index:02}"); }
    if index < 77 { return format!("ctx_{:02}", index - 63); }
    if index < 96 { return format!("metric_{:02}", index - 77); }
    if index < 104 { return format!("mtf_{:02}", index - 96); }
    if index < 108 { return format!("fund_{:02}", index - 104); }
    if index < 139 { return format!("rank_{:02}", index - 108); }
    if index < 145 { return format!("spot_{:02}", index - 139); }
    format!("snap_{}", SNAP_COLUMNS[index - 145])
}

pub fn expected_names() -> Vec<String> {
    (0..FEATURE_DIM_169).map(feature_name).collect()
}

#[derive(Debug, Clone)]
pub struct RawBlocks {
    pub base: Vec<f32>,
    pub metrics: [f32; METRIC_DIM],
    pub mtf: [f32; MTF_DIM],
    pub funding: [f32; FUNDING_DIM],
    pub spot: [f32; SPOT_DIM],
    pub snap: [f32; SNAP_DIM],
}

fn extra(extras: &std::collections::BTreeMap<String, f64>, key: &str) -> f32 {
    extras.get(key).copied().filter(|v| v.is_finite()).unwrap_or(0.0) as f32
}

/// Python `mtf_matrix` last-row replica on the 1h bars.
pub fn mtf8(symbol: &SymbolFeatures) -> [f32; MTF_DIM] {
    let bars = &symbol.candles_1h;
    let n = bars.len();
    let mut out = [0.0f32; MTF_DIM];
    if n == 0 { return out; }
    let closes: Vec<f64> = bars.iter().map(|b| b.close.max(1e-9)).collect();
    let last = n - 1;
    let logc = |i: usize| closes[i].ln();
    for (k, lag) in [4usize, 12, 24, 72].iter().enumerate() {
        if *lag < n {
            let prev = closes[last - *lag];
            out[k] = if prev > 0.0 { (logc(last) - prev.ln()) as f32 } else { 0.0 };
        }
    }
    // log returns with lr[0] = 0
    let mut lr = vec![0.0f64; n];
    for i in 1..n { lr[i] = logc(i) - logc(i - 1); }
    let mut cs = vec![0.0f64; n];
    let mut cs2 = vec![0.0f64; n];
    let mut a = 0.0; let mut b = 0.0;
    for i in 0..n { a += lr[i]; b += lr[i] * lr[i]; cs[i] = a; cs2[i] = b; }
    let wsum = |v: &Vec<f64>, win: usize| -> f64 {
        if win < v.len() && win > 0 { v[last] - v[last - win] } else { v[last] }
    };
    for (k, win) in [24usize, 96].iter().enumerate() {
        if last >= win - 1 {
            let s1 = wsum(&cs, *win); let s2 = wsum(&cs2, *win);
            let mean = s1 / *win as f64;
            let var = ((s2 - *win as f64 * mean * mean) / (*win as f64 - 1.0)).max(0.0);
            out[4 + k] = var.sqrt() as f32;
        }
    }
    if n >= 24 {
        let mut hi = f64::NEG_INFINITY; let mut lo = f64::INFINITY;
        for bar in &bars[n - 24..] { hi = hi.max(bar.high); lo = lo.min(bar.low); }
        let rng = (hi - lo).max(1e-9);
        out[6] = ((closes[last] - lo) / rng - 0.5) as f32;
    }
    if n >= 96 {
        let mut v24 = 0.0; let mut v96 = 0.0;
        for bar in &bars[n - 24..] { v24 += bar.volume; }
        for bar in &bars[n - 96..] { v96 += bar.volume; }
        out[7] = (((v24 / 24.0) + 1e-9) / ((v96 / 96.0) + 1e-9)).ln() as f32;
    }
    out
}

pub fn raw_blocks(symbol: &SymbolFeatures, last63: &[f32], ctx14: &[f32], extras: Option<&std::collections::BTreeMap<String, f64>>) -> RawBlocks {
    let empty = std::collections::BTreeMap::new();
    let ex = extras.unwrap_or(&empty);
    let mut base = Vec::with_capacity(BASE_DIM);
    for v in last63.iter().take(63) { base.push(if v.is_finite() { *v } else { 0.0 }); }
    for v in ctx14.iter().take(14) { base.push(if v.is_finite() { *v } else { 0.0 }); }
    let mut metrics = [0.0f32; METRIC_DIM];
    let has_xs_metrics = (0..METRIC_DIM).any(|i| ex.contains_key(&format!("xs_metric_{i:02}")));
    for i in 0..METRIC_DIM { metrics[i] = extra(ex, &format!("xs_metric_{i:02}")); }
    if !has_xs_metrics {
        // Best-effort live fallback from fields already present on FeatureFrame/extras
        // (OI level, global long/short ratio, taker buy/sell ratio, 24h OI change).
        if let Some(oi) = symbol.open_interest.filter(|v| v.is_finite() && *v > 1e-9) {
            metrics[0] = (oi.ln().clamp(-20.0, 40.0)) as f32;
        }
        let ls = ex.get("global_long_short_ratio").copied().filter(|v| v.is_finite() && *v > 1e-9);
        if let Some(v) = ls { metrics[4] = v.ln().clamp(-20.0, 20.0) as f32; }
        let tk = ex.get("taker_buy_sell_ratio").copied().filter(|v| v.is_finite() && *v > 1e-9);
        if let Some(v) = tk { metrics[5] = v.ln().clamp(-20.0, 20.0) as f32; }
        if let Some(ch) = symbol.oi_change_pct.filter(|v| v.is_finite()) {
            metrics[12] = (1.0 + ch / 100.0).max(1e-9).ln().clamp(-20.0, 20.0) as f32;
        }
    }
    let mut funding = [0.0f32; FUNDING_DIM];
    let has_xs_funding = (0..FUNDING_DIM).any(|i| ex.contains_key(&format!("xs_funding_{i:02}")));
    for i in 0..FUNDING_DIM { funding[i] = extra(ex, &format!("xs_funding_{i:02}")); }
    if !has_xs_funding {
        if let Some(rate) = symbol.funding_rate.filter(|v| v.is_finite()) {
            let r = (rate * 1e4) as f32;
            funding = [r, r, r, 0.0];
        }
    }
    let mut spot = [0.0f32; SPOT_DIM];
    for i in 0..SPOT_DIM { spot[i] = extra(ex, &format!("xs_spot_{i:02}")); }
    let mut snap = [0.0f32; SNAP_DIM];
    for (i, col) in SNAP_COLUMNS.iter().enumerate() { snap[i] = extra(ex, &format!("xs_snap_{col}")); }
    RawBlocks { base, metrics, mtf: mtf8(symbol), funding, spot, snap }
}

/// Cross-sectional z-score over rows with sample variance (n-1) to match Python cs_zscore.
pub fn zscore_rows(rows: &[Vec<f32>], dim: usize, sample_variance: bool) -> Vec<Vec<f32>> {
    let n = rows.len();
    if n == 0 { return Vec::new(); }
    let mut out = vec![vec![0.0f32; dim]; n];
    let denom = if sample_variance { (n as f64 - 1.0).max(1.0) } else { n as f64 };
    for j in 0..dim {
        let mean = rows.iter().map(|r| r[j] as f64).sum::<f64>() / n as f64;
        let var = rows.iter().map(|r| { let d = r[j] as f64 - mean; d * d }).sum::<f64>() / denom;
        let std = var.max(1e-24).sqrt();
        for i in 0..n {
            let z = (rows[i][j] as f64 - mean) / std;
            out[i][j] = if z.is_finite() { (z as f32).clamp(-5.0, 5.0) } else { 0.0 };
        }
    }
    out
}

/// Per-column percentile rank in [-0.5, 0.5], matching Python cs_rank_pct (argsort rank/(n-1)-0.5).
pub fn rank_rows(z: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let n = z.len();
    if n == 0 { return Vec::new(); }
    let d = z[0].len();
    let mut out = vec![vec![0.0f32; d]; n];
    if n < 2 { return out; }
    for j in 0..d {
        let mut idx: Vec<usize> = (0..n).collect();
        idx.sort_by(|&a, &b| z[a][j].partial_cmp(&z[b][j]).unwrap_or(std::cmp::Ordering::Equal));
        for (rank, &i) in idx.iter().enumerate() {
            out[i][j] = (rank as f32 / (n as f32 - 1.0) - 0.5).clamp(-0.5, 0.5);
        }
    }
    out
}

/// Build the 169-dim standardized vector for every row.
pub fn build_169(rows: &[RawBlocks]) -> Vec<Vec<f32>> {
    let n = rows.len();
    if n == 0 { return Vec::new(); }
    let base: Vec<Vec<f32>> = rows.iter().map(|r| r.base.clone()).collect();
    let metrics: Vec<Vec<f32>> = rows.iter().map(|r| r.metrics.to_vec()).collect();
    let mtf: Vec<Vec<f32>> = rows.iter().map(|r| r.mtf.to_vec()).collect();
    let funding: Vec<Vec<f32>> = rows.iter().map(|r| r.funding.to_vec()).collect();
    let spot: Vec<Vec<f32>> = rows.iter().map(|r| r.spot.to_vec()).collect();
    let snap: Vec<Vec<f32>> = rows.iter().map(|r| r.snap.to_vec()).collect();
    let zb = zscore_rows(&base, BASE_DIM, true);
    let zm = zscore_rows(&metrics, METRIC_DIM, true);
    let zt = zscore_rows(&mtf, MTF_DIM, true);
    let zf = zscore_rows(&funding, FUNDING_DIM, true);
    let zs = zscore_rows(&spot, SPOT_DIM, true);
    let zn = zscore_rows(&snap, SNAP_DIM, true);
    let mut zmtf_f = Vec::with_capacity(n);
    for i in 0..n {
        let mut v = Vec::with_capacity(RANK_DIM);
        v.extend_from_slice(&zm[i]); v.extend_from_slice(&zt[i]); v.extend_from_slice(&zf[i]);
        zmtf_f.push(v);
    }
    let rank = rank_rows(&zmtf_f);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let mut v = Vec::with_capacity(FEATURE_DIM_169);
        v.extend_from_slice(&zb[i]); v.extend_from_slice(&zm[i]); v.extend_from_slice(&zt[i]);
        v.extend_from_slice(&zf[i]); v.extend_from_slice(&rank[i]); v.extend_from_slice(&zs[i]);
        v.extend_from_slice(&zn[i]);
        out.push(v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_count_matches_dim() {
        assert_eq!(expected_names().len(), FEATURE_DIM_169);
        assert_eq!(feature_name(0), "json_00");
        assert_eq!(feature_name(63), "ctx_00");
        assert_eq!(feature_name(77), "metric_00");
        assert_eq!(feature_name(96), "mtf_00");
        assert_eq!(feature_name(104), "fund_00");
        assert_eq!(feature_name(108), "rank_00");
        assert_eq!(feature_name(139), "spot_00");
        assert_eq!(feature_name(145), "snap_sc_breakout");
        assert_eq!(feature_name(168), "snap_sd_volatility_breakout");
    }
    #[test]
    fn raw_blocks_read_all_extra_contracts() {
        let mut ex = std::collections::BTreeMap::new();
        ex.insert("xs_metric_03".to_string(), 1.25);
        ex.insert("xs_funding_02".to_string(), 3.5);
        ex.insert("xs_spot_05".to_string(), -2.0);
        ex.insert("xs_snap_sc_breakout".to_string(), 0.75);
        ex.insert("xs_snap_sd_trend".to_string(), -1.0);
        let sym = SymbolFeatures { symbol: "BTCUSDT".into(), ..Default::default() };
        let b = raw_blocks(&sym, &[0.0; 63], &[0.0; 14], Some(&ex));
        assert_eq!(b.base.len(), BASE_DIM);
        assert!((b.metrics[3] - 1.25).abs() < 1e-6);
        assert!((b.funding[2] - 3.5).abs() < 1e-6);
        assert!((b.spot[5] + 2.0).abs() < 1e-6);
        assert!((b.snap[0] - 0.75).abs() < 1e-6);
        assert!((b.snap[12 + 8] + 1.0).abs() < 1e-6);
        let rows = vec![b.clone(), b.clone(), b.clone(), b.clone(), b];
        let built = build_169(&rows);
        assert_eq!(built.len(), 5);
        assert_eq!(built[0].len(), FEATURE_DIM_169);
        assert!(built[0].iter().all(|v| v.is_finite()));
    }

    #[test]
    fn rank_and_zscore_are_finite() {
        let rows = vec![vec![0.0f32, 1.0], vec![1.0, 1.0], vec![2.0, 1.0], vec![3.0, 1.0]];
        let z = zscore_rows(&rows, 2, true);
        let r = rank_rows(&z);
        for v in r.iter().flatten() { assert!(v.is_finite()); }
        assert!((r[0][0] + 0.5).abs() < 1e-5);
        assert!((r[3][0] - 0.5).abs() < 1e-5);
    }
}
