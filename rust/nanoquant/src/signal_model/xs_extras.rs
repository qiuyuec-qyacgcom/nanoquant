//! Upstream producer for the 169-dim xs-rank model extras (`xs_metric_*`, `xs_funding_*`).
//!
//! The model consumes only `FeatureFrame`; this module derives the raw hourly-history blocks
//! from replay `Dataset` or live SQLite tables and writes them into `frame.extras`.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use nanoquant_model_sdk::FeatureFrame;
use rusqlite::Connection;

use crate::providers::MarketSnapshot;
use crate::signal_model::extras::FrameExtras;

const HOUR_MS: i64 = 3_600_000;

fn hour_floor(ts: i64) -> i64 { ts.div_euclid(HOUR_MS) * HOUR_MS }
fn finite(v: f64) -> bool { v.is_finite() }

fn put(extras: &mut FrameExtras, symbol: &str, key: &str, value: f64) {
    if finite(value) { extras.set_symbol(symbol, key, Some(value)); }
}

fn log_pos(v: f64) -> f64 {
    if finite(v) && v > 1e-12 { v.ln().clamp(-20.0, 40.0) } else { 0.0 }
}

fn roll_z(hist: &BTreeMap<i64, f64>, t0: i64, win: usize) -> f64 {
    let mut vals: Vec<f64> = vec![];
    for (_, v) in hist.range(..=t0).rev().take(win) { vals.push(*v); }
    if vals.len() < win || win < 2 { return 0.0; }
    let cur = vals[0];
    let mean = vals.iter().sum::<f64>() / vals.len() as f64;
    let var = vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / (vals.len() as f64 - 1.0);
    let sd = var.max(1e-12).sqrt();
    ((cur - mean) / sd).clamp(-5.0, 5.0)
}

fn compute_funding(points: &[(i64, f64)], t0: i64) -> Option<[f64; 4]> {
    let vals: Vec<f64> = points.iter().filter(|(ts, _)| *ts <= t0).map(|(_, r)| *r).filter(|r| finite(*r)).collect();
    if vals.is_empty() { return None; }
    let n = vals.len();
    let now = vals[n - 1] * 1e4;
    let k3 = n.min(3); let m3 = vals[n - k3..].iter().sum::<f64>() / k3 as f64 * 1e4;
    let k9 = n.min(9); let m9 = vals[n - k9..].iter().sum::<f64>() / k9 as f64 * 1e4;
    Some([now, m3, m9, now - m9])
}

fn compute_metrics(
    oi: &BTreeMap<i64, f64>,
    taker: &BTreeMap<i64, f64>,
    long_short: Option<f64>,
    top_position: Option<f64>,
    long_short_hist: &BTreeMap<i64, f64>,
    t0: i64,
) -> Option<[f64; 19]> {
    let level_at = |hist: &BTreeMap<i64, f64>, ts: i64| -> Option<f64> {
        hist.range(..=ts).next_back().map(|(_, v)| v.ln())
    };
    let oi_now = level_at(oi, t0)?;
    let mut out = [0.0f64; 19];
    out[0] = oi_now; out[1] = oi_now;
    if let Some(v) = top_position.filter(|v| finite(*v) && *v > 1e-9) {
        let lv = v.ln().clamp(-20.0, 20.0);
        out[2] = lv; // proxy: project has position ratio, not account count ratio
        out[3] = lv;
    }
    let ls_now = long_short.map(log_pos).filter(|v| *v != 0.0);
    if let Some(v) = ls_now { out[4] = v; } else if let Some(v) = level_at(long_short_hist, t0) { out[4] = v; }
    let tk_now = level_at(taker, t0).unwrap_or(0.0);
    out[5] = tk_now;
    let lag_diff = |hist: &BTreeMap<i64, f64>, lag_h: i64| -> f64 {
        let now = hist.range(..=t0).next_back().map(|(_, v)| *v);
        let prev = hist.get(&(t0 - lag_h * HOUR_MS)).copied();
        match (now, prev) { (Some(a), Some(b)) if a > 1e-12 && b > 1e-12 => (a.ln() - b.ln()).clamp(-20.0, 20.0), _ => 0.0 }
    };
    let mut idx = 6usize;
    for lag in [1i64, 4, 24] {
        let doi = lag_diff(oi, lag);
        out[idx] = doi; out[idx + 1] = doi; out[idx + 2] = lag_diff(taker, lag);
        idx += 3;
    }
    out[15] = roll_z(taker, t0, 24);
    out[16] = roll_z(taker, t0, 72);
    out[17] = roll_z(oi, t0, 24);
    out[18] = if long_short_hist.is_empty() { 0.0 } else { roll_z(long_short_hist, t0, 24) };
    Some(out)
}

fn write_metrics(extras: &mut FrameExtras, symbol: &str, m: &[f64; 19]) {
    for (i, value) in m.iter().enumerate() {
        put(extras, symbol, &format!("xs_metric_{i:02}"), *value);
    }
}

fn write_funding(extras: &mut FrameExtras, symbol: &str, f: &[f64; 4]) {
    for (i, value) in f.iter().enumerate() {
        put(extras, symbol, &format!("xs_funding_{i:02}"), *value);
    }
}

const SNAP_NAMES: [&str; 12] = [
    "breakout", "carry_funding", "composite_factor", "cross_section", "daily_long",
    "mean_reversion", "news_event", "regime_switch", "trend", "trend_pullback",
    "tsmom", "volatility_breakout",
];

struct CsvCache {
    metrics: HashMap<String, Vec<(i64, [f64; 19])>>,
    spot: HashMap<String, Vec<(i64, f64, f64)>>,
}

static CSV_CACHE: OnceLock<Option<CsvCache>> = OnceLock::new();

fn csv_cache() -> Option<&'static CsvCache> {
    CSV_CACHE.get_or_init(|| {
        let root = std::env::var("NQ_XS_CSV_ROOT").unwrap_or_else(|_| "data/backtest/independent_data".to_string());
        let mdir = std::path::Path::new(&root).join("metrics_hourly");
        let sdir = std::path::Path::new(&root).join("spot_hourly");
        if !mdir.is_dir() { return None; }
        let mut metrics = HashMap::new();
        let mut spot = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&mdir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue; };
                let Some(sym) = name.strip_suffix("_metrics_1h.csv") else { continue; };
                if let Some(rows) = load_metrics_csv(&path) { metrics.insert(sym.to_string(), rows); }
            }
        }
        if sdir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&sdir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue; };
                    let Some(sym) = name.strip_suffix("_spot_1h.csv") else { continue; };
                    if let Some(rows) = load_spot_csv(&path) { spot.insert(sym.to_string(), rows); }
                }
            }
        }
        Some(CsvCache { metrics, spot })
    }).as_ref()
}

fn load_metrics_csv(path: &std::path::Path) -> Option<Vec<(i64, [f64; 19])>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut ts: Vec<i64> = vec![];
    let mut vals: Vec<[f64; 6]> = vec![];
    for line in text.lines().skip(1) {
        let p: Vec<&str> = line.split(',').collect();
        if p.len() < 7 { continue; }
        let t: i64 = p[0].trim().parse().ok()?;
        let mut v = [0.0f64; 6];
        for i in 0..6 { v[i] = p[i + 1].trim().parse::<f64>().ok()?.max(1e-9); }
        ts.push(t); vals.push(v);
    }
    if ts.is_empty() { return None; }
    let n = ts.len();
    let mut lv = vec![[0.0f64; 6]; n];
    for i in 0..n { for j in 0..6 { lv[i][j] = vals[i][j].ln(); } }
    let mut index: HashMap<i64, usize> = HashMap::with_capacity(n);
    for i in 0..n { index.insert(ts[i], i); }
    let roll_z = |col: usize, idx: usize, win: usize| -> f64 {
        if idx + 1 < win { return 0.0; }
        let start = idx + 1 - win;
        let mean = (start..=idx).map(|i| lv[i][col]).sum::<f64>() / win as f64;
        let var = (start..=idx).map(|i| { let d = lv[i][col] - mean; d * d }).sum::<f64>() / (win as f64 - 1.0);
        ((lv[idx][col] - mean) / var.max(1e-24).sqrt()).clamp(-5.0, 5.0)
    };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let mut f = [0.0f64; 19];
        for j in 0..6 { f[j] = lv[i][j]; }
        let mut k = 6usize;
        for lag in [1i64, 4, 24] {
            let prev = ts[i].checked_sub(lag * HOUR_MS).and_then(|t| index.get(&t).copied());
            if let Some(j) = prev {
                f[k] = (lv[i][0] - lv[j][0]).clamp(-20.0, 20.0);
                f[k + 1] = (lv[i][1] - lv[j][1]).clamp(-20.0, 20.0);
                f[k + 2] = (lv[i][5] - lv[j][5]).clamp(-20.0, 20.0);
            }
            k += 3;
        }
        f[15] = roll_z(5, i, 24); f[16] = roll_z(5, i, 72);
        f[17] = roll_z(0, i, 24); f[18] = roll_z(4, i, 24);
        out.push((ts[i], f));
    }
    Some(out)
}

fn load_spot_csv(path: &std::path::Path) -> Option<Vec<(i64, f64, f64)>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut rows = vec![];
    for line in text.lines().skip(1) {
        let p: Vec<&str> = line.split(',').collect();
        if p.len() < 3 { continue; }
        let mut t: i64 = p[0].trim().parse().ok()?;
        if t > 100_000_000_000_000 { t /= 1000; }
        let close: f64 = p[1].trim().parse().ok()?;
        let volume: f64 = p[2].trim().parse().ok()?;
        rows.push((t, close.max(1e-9), volume.max(0.0)));
    }
    Some(rows)
}

fn write_spot_from_csv(symbol: &str, as_of: i64, fut_close: f64, extras: &mut FrameExtras) {
    let Some(cache) = csv_cache() else { return; };
    let Some(rows) = cache.spot.get(symbol) else { return; };
    let find = |target: i64| -> Option<usize> { rows.binary_search_by_key(&target, |r| r.0).ok() };
    let Some(i_now) = find(as_of) else { return; };
    let (Some(i4), Some(i24)) = (find(as_of - 4 * HOUR_MS), find(as_of - 24 * HOUR_MS)) else { return; };
    if i_now == 0 || i_now < 24 { return; }
    let c_now = rows[i_now].1;
    let c4 = rows[i4].1; let c24 = rows[i24].1;
    let mut sum = 0.0; for i in i_now - 24..=i_now { sum += rows[i].2; }
    let avg = (sum / 25.0).max(1e-9);
    let vol_now = rows[i_now].2;
    let feats = [
        (fut_close / c_now - 1.0) * 1e4,
        (c_now / c4.max(1e-9) - 1.0) * 100.0,
        (c_now / c24.max(1e-9) - 1.0) * 100.0,
        (1.0 + (vol_now / avg).max(0.0)).ln(),
        (1.0 + vol_now).ln(),
        (c_now / rows[i_now - 1].1.max(1e-9) - 1.0) * 100.0,
    ];
    for (i, v) in feats.iter().enumerate() { put(extras, symbol, &format!("xs_spot_{i:02}"), *v); }
}

fn write_snapshot_from_eval(conn: &Connection, mode: &str, frame: &mut FeatureFrame, extras: &mut FrameExtras, markets: &[MarketSnapshot]) {
    // Reject stale rounds (older than 6h) and rounds from another runtime mode.
    let min_ts = frame.as_of / 1000 - 6 * 3600;
    let Ok(Some(round_id)) = conn.query_row(
        "SELECT MAX(id) FROM strategy_eval_rounds WHERE ts>=?1 AND mode=?2",
        rusqlite::params![min_ts, mode],
        |r| r.get::<_, Option<i64>>(0),
    ) else { return; };
    let mut rows: BTreeMap<String, BTreeMap<String, (f64, String)>> = BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT symbol, name, side, score FROM strategy_eval_rows WHERE round_id=?1") {
        if let Ok(iter) = stmt.query_map(rusqlite::params![round_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, f64>(3)?))) {
            for (symbol, name, side, score) in iter.flatten() {
                rows.entry(symbol).or_default().insert(name, (score, side));
            }
        }
    }
    for market in markets {
        let symbol = market.symbol.as_str();
        let existing = frame.extras.get(symbol);
        if existing.is_some_and(|m| m.contains_key("xs_snap_sc_breakout")) { continue; }
        if let Some(map) = rows.get(symbol) {
            for name in SNAP_NAMES {
                let (score, side) = map.get(name).cloned().unwrap_or((0.0, "flat".into()));
                put(extras, symbol, &format!("xs_snap_sc_{name}"), if finite(score) { score } else { 0.0 });
                let code = if side == "long" { 1.0 } else if side == "short" { -1.0 } else { 0.0 };
                put(extras, symbol, &format!("xs_snap_sd_{name}"), code);
            }
        }
    }
}

/// Populate metrics19 + funding4 for a replay frame from `Dataset` histories.
pub fn apply_replay(frame: &mut FeatureFrame, symbols: &[String], funding: &BTreeMap<String, Vec<crate::funding::FundingPoint>>, open_interest: &BTreeMap<String, Vec<crate::backtest::data::OiPoint>>, flow: &BTreeMap<String, Vec<crate::backtest::data::FlowPoint>>) {
    static WARNED: OnceLock<()> = OnceLock::new();
    if csv_cache().is_none() && WARNED.set(()).is_ok() {
        tracing::warn!("xs_extras: metrics/spot CSV dir missing (set NQ_XS_CSV_ROOT); replay falls back to DB approximation and spot6=0");
    }
    let mut extras = FrameExtras::new();
    for symbol in symbols {
        let existing = frame.extras.get(symbol);
        let t0 = hour_floor(frame.as_of);
        if !existing.is_some_and(|m| m.contains_key("xs_funding_00")) {
            if let Some(points) = funding.get(symbol) {
                let pairs: Vec<(i64, f64)> = points.iter().map(|p| (p.ts, p.rate)).collect();
                if let Some(f) = compute_funding(&pairs, t0) { write_funding(&mut extras, symbol, &f); }
            }
        }
        if existing.is_some_and(|m| m.contains_key("xs_metric_00")) { continue; }
        if let Some(cache) = csv_cache() {
            if let Some(rows) = cache.metrics.get(symbol) {
                if let Ok(i) = rows.binary_search_by_key(&t0, |r| r.0) {
                    write_metrics(&mut extras, symbol, &rows[i].1);
                    continue;
                }
            }
        }
        let oi_hist: BTreeMap<i64, f64> = open_interest.get(symbol).map(|pts| {
            let mut m = BTreeMap::new();
            for p in pts { if p.ts <= frame.as_of && finite(p.value) && p.value > 1e-12 { m.insert(hour_floor(p.ts), p.value); } }
            m
        }).unwrap_or_default();
        let tk_hist: BTreeMap<i64, f64> = flow.get(symbol).map(|pts| {
            let mut m = BTreeMap::new();
            for p in pts {
                if p.ts <= frame.as_of && finite(p.buy_volume) && finite(p.sell_volume) && p.sell_volume > 1e-12 {
                    m.insert(hour_floor(p.ts), (p.buy_volume / p.sell_volume).max(1e-9));
                }
            }
            m
        }).unwrap_or_default();
        let long_short = existing.and_then(|m| m.get("global_long_short_ratio").copied()).filter(|v| finite(*v) && *v > 1e-9);
        if let Some(m) = compute_metrics(&oi_hist, &tk_hist, long_short, None, &BTreeMap::new(), t0) {
            write_metrics(&mut extras, symbol, &m);
        }
    }
    if let Some(cache) = csv_cache() {
        for symbol in &frame.symbols {
            if let Some(rows) = cache.spot.get(&symbol.symbol) {
                if let Some(last) = symbol.candles_1h.last() {
                    if !rows.is_empty() { write_spot_from_csv(&symbol.symbol, frame.as_of, last.close, &mut extras); }
                }
            }
        }
    }
    if !extras.is_empty() { extras.apply(frame); }
}

/// Populate metrics19 + funding4 for a live frame from SQLite histories.
pub fn apply_live(conn: &Connection, mode: &str, frame: &mut FeatureFrame, markets: &[MarketSnapshot], as_of_ms: i64) {
    let mut extras = FrameExtras::new();
    let t0 = hour_floor(as_of_ms);
    let since = t0 - 10 * 24 * HOUR_MS;
    for market in markets {
        let symbol = market.symbol.as_str();
        let existing = frame.extras.get(symbol);
        if !existing.is_some_and(|m| m.contains_key("xs_funding_00")) {
            let mut pairs: Vec<(i64, f64)> = vec![];
            if let Ok(mut stmt) = conn.prepare("SELECT ts, rate FROM funding_history WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts") {
                if let Ok(rows) = stmt.query_map(rusqlite::params![symbol, since, t0], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))) {
                    for row in rows.flatten() { pairs.push(row); }
                }
            }
            if let Some(f) = compute_funding(&pairs, t0) { write_funding(&mut extras, symbol, &f); }
        }
        if existing.is_some_and(|m| m.contains_key("xs_metric_00")) { continue; }
        if let Some(cache) = csv_cache() {
            if let Some(rows) = cache.metrics.get(symbol) {
                if let Ok(i) = rows.binary_search_by_key(&t0, |r| r.0) {
                    write_metrics(&mut extras, symbol, &rows[i].1);
                    continue;
                }
            }
        }
        let mut oi_hist: BTreeMap<i64, f64> = BTreeMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT ts, value FROM open_interest_history WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts") {
            if let Ok(rows) = stmt.query_map(rusqlite::params![symbol, since, as_of_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))) {
                for (ts, value) in rows.flatten() { if value.is_finite() && value > 1e-12 { oi_hist.insert(hour_floor(ts), value); } }
            }
        }
        let mut tk_hist: BTreeMap<i64, f64> = BTreeMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT close_time, taker_buy_volume, taker_sell_volume FROM market_flow WHERE symbol=?1 AND interval='1h' AND close_time>=?2 AND close_time<=?3 ORDER BY close_time") {
            if let Ok(rows) = stmt.query_map(rusqlite::params![symbol, since, as_of_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))) {
                for (ts, buy, sell) in rows.flatten() {
                    if buy.is_finite() && sell.is_finite() && sell > 1e-12 { tk_hist.insert(hour_floor(ts), (buy / sell).max(1e-9)); }
                }
            }
        }
        let long_short = existing.and_then(|m| m.get("global_long_short_ratio").copied()).filter(|v| finite(*v) && *v > 1e-9);
        let mut ls_hist: BTreeMap<i64, f64> = BTreeMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT as_of_ms, payload FROM context_history WHERE kind='symbol_context' AND symbol=?1 AND as_of_ms>=?2 AND as_of_ms<=?3 ORDER BY as_of_ms") {
            if let Ok(rows) = stmt.query_map(rusqlite::params![symbol, since, as_of_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for (ts, payload) in rows.flatten() {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) {
                        if let Some(v) = value.get("global_long_short_ratio").and_then(|v| v.as_f64()).filter(|v| finite(*v) && *v > 1e-9) {
                            ls_hist.insert(hour_floor(ts), v);
                        }
                    }
                }
            }
        }
        let top_position = market.top_position_ratio.filter(|v| finite(*v) && *v > 1e-9);
        if let Some(m) = compute_metrics(&oi_hist, &tk_hist, long_short, top_position, &ls_hist, t0) {
            write_metrics(&mut extras, symbol, &m);
        }
    }
    if let Some(cache) = csv_cache() {
        for symbol in &frame.symbols {
            if let (Some(rows), Some(last)) = (cache.spot.get(&symbol.symbol), symbol.candles_1h.last()) {
                if !rows.is_empty() { write_spot_from_csv(&symbol.symbol, last.close_time, last.close, &mut extras); }
            }
        }
    }
    write_snapshot_from_eval(conn, mode, frame, &mut extras, markets);
    if !extras.is_empty() { extras.apply(frame); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn funding_and_metrics_are_computed() {
        let pts: Vec<(i64, f64)> = (1..=10).map(|i| (i * HOUR_MS, i as f64 * 1e-4)).collect();
        let f = compute_funding(&pts, 10 * HOUR_MS).unwrap();
        assert!((f[0] - 10.0).abs() < 1e-9);
        let mut oi = BTreeMap::new(); let mut tk = BTreeMap::new();
        for i in 1..=80 { oi.insert(i * HOUR_MS, 1000.0 + i as f64); tk.insert(i * HOUR_MS, 1.0 + 0.01 * (i as f64 % 7.0)); }
        let m = compute_metrics(&oi, &tk, Some(2.0), None, &BTreeMap::new(), 80 * HOUR_MS).unwrap();
        assert!(m[0] > 0.0 && m[5] > 0.0 && m[15].is_finite() && m[17].is_finite());
    }
}
