//! AI 增量价值：否决组 vs 采纳组的多窗口反事实对比、置信度校准、成本/延迟。
//!
//! 只读 `signals` / `market_candles` / `trades` / `ai_call_logs`，
//! 不发请求、不写库，供 `/engine/ai-value` 与复盘使用。
//! 新口径已扣双边手续费与滑点，资金费按信号快照估算；旧 `counterfactual`
//! 字段保留毛收益口径，避免前端与历史报告在同一字段上跳变。

use std::collections::BTreeMap;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// 评估窗口：4h / 8h / 24h。只统计已经走满窗口的样本。
const HORIZONS: [(&str, i64); 3] = [("4h", 4 * 3600), ("8h", 8 * 3600), ("24h", 24 * 3600)];
const SCORE_BUCKETS: [&str; 4] = ["<0.4", "0.4-0.5", "0.5-0.6", "0.6+"];
const DEFAULT_SLIPPAGE_BPS: f64 = 2.0;

/// 置信度分箱：下界、上界（含上界）、标签。
const CONFIDENCE_BINS: [(f64, f64, &str); 4] = [
    (0.0, 0.5, "0.00-0.50"),
    (0.5, 0.7, "0.50-0.70"),
    (0.7, 0.85, "0.70-0.85"),
    (0.85, 1.000_001, "0.85-1.00"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Veto,
    Adopt,
}

impl Group {
    fn key(self) -> &'static str {
        match self {
            Group::Veto => "veto",
            Group::Adopt => "adopt",
        }
    }
}

#[derive(Debug, Clone)]
struct Sample {
    ts: i64,
    symbol: String,
    sign: f64,
    group: Group,
    score: f64,
    funding_rate: f64,
}

#[derive(Debug, Clone)]
struct Evaluated {
    sample: Sample,
    gross_pct: f64,
    net_pct: f64,
}

pub(crate) fn stats(conn: &Connection, mode: &str, now: i64, window_sec: i64) -> Value {
    let window = window_sec.max(0);
    let since = now.saturating_sub(window);
    let samples = collect_samples(conn, mode, since);
    let notional = average_notional(conn, mode, since);
    let (fee_rate, slippage_bps) = trading_costs(conn, mode, since);
    let cost_pct = (2.0 * fee_rate + slippage_bps / 10_000.0) * 100.0;
    let series = series_by_symbol(conn, &samples);

    let mut horizons = serde_json::Map::new();
    let mut buckets = Vec::new();
    let mut latest_evaluated = Vec::new();
    for (label, horizon_sec) in HORIZONS {
        let (evaluated, skipped) = evaluate(&samples, &series, horizon_sec, now, cost_pct);
        let veto = group_json(Group::Veto, &evaluated, notional);
        let adopt = group_json(Group::Adopt, &evaluated, notional);
        let veto_net = veto["avg_net_pct"].as_f64().unwrap_or(0.0);
        let adopt_net = adopt["avg_net_pct"].as_f64().unwrap_or(0.0);
        let veto_samples = veto["samples"].as_i64().unwrap_or(0);
        let adopt_samples = adopt["samples"].as_i64().unwrap_or(0);
        horizons.insert(
            label.to_string(),
            json!({
                "seconds": horizon_sec,
                "skipped": skipped,
                "cost_pct": round4(cost_pct),
                "veto": veto,
                "adopt": adopt,
                "adopt_advantage_pp": round4(adopt_net - veto_net),
                "meets_gate": veto_samples >= 20 && adopt_samples >= 20 && (adopt_net - veto_net) >= 1.0,
            }),
        );
        for bucket in SCORE_BUCKETS {
            let items: Vec<Evaluated> = evaluated
                .iter()
                .filter(|item| bucket_label(item.sample.score) == bucket)
                .cloned()
                .collect();
            let bucket_veto = group_json(Group::Veto, &items, notional);
            let bucket_adopt = group_json(Group::Adopt, &items, notional);
            if bucket_veto["samples"].as_i64().unwrap_or(0) == 0
                && bucket_adopt["samples"].as_i64().unwrap_or(0) == 0
            {
                continue;
            }
            let bucket_veto_net = bucket_veto["avg_net_pct"].as_f64().unwrap_or(0.0);
            let bucket_adopt_net = bucket_adopt["avg_net_pct"].as_f64().unwrap_or(0.0);
            buckets.push(json!({
                "horizon": label,
                "score": bucket,
                "veto": bucket_veto,
                "adopt": bucket_adopt,
                "adopt_advantage_pp": round4(bucket_adopt_net - bucket_veto_net),
            }));
        }
        latest_evaluated = evaluated;
    }

    let confidence = confidence_calibration(conn, mode, since);
    let cost = cost_stats(conn, mode, since);
    let cost_usd = cost["cost_usd"].as_f64().unwrap_or(0.0);
    let latest_horizon = horizons.get("24h").cloned().unwrap_or_else(|| json!({}));
    let veto_24 = &latest_horizon["veto"];
    let adopt_24 = &latest_horizon["adopt"];
    let avoided_usd = veto_24["avoided_loss_usd"].as_f64().unwrap_or(0.0);
    let adopted_gain_usd = adopt_24["gain_usd"].as_f64().unwrap_or(0.0);
    let net_usd = avoided_usd - cost_usd;
    let veto_signals = samples
        .iter()
        .filter(|sample| sample.group == Group::Veto)
        .count() as i64;
    let counterfactual = json!({
        "vetoed_signals": veto_signals,
        "samples": veto_24["samples"],
        "skipped": latest_horizon["skipped"],
        "horizon_sec": 24 * 3600,
        "avg_pnl_pct": veto_24["avg_gross_pct"],
        "net_avg_pnl_pct": veto_24["avg_net_pct"],
        "hit_rate_pct": veto_24["win_rate_pct"],
        "assumed_notional_usd": round2(notional),
        "avoided_loss_usd": veto_24["avoided_loss_gross_usd"],
        "net_avoided_loss_usd": veto_24["avoided_loss_usd"],
    });

    let _ = latest_evaluated;
    json!({
        "window_sec": window,
        "mode": mode,
        "counterfactual": counterfactual,
        "horizons": horizons,
        "buckets": buckets,
        "confidence": confidence,
        "cost": cost,
        "value": {
            "avoided_loss_usd": round2(avoided_usd),
            "adopted_gain_usd": round2(adopted_gain_usd),
            "ai_cost_usd": round2(cost_usd),
            "net_usd": round2(net_usd),
            "value_cost_ratio": if cost_usd > 0.0 {
                round2(avoided_usd / cost_usd)
            } else {
                0.0
            },
        },
        "disclaimer": "反事实 PnL 已扣双边手续费与滑点；资金费按信号快照的 funding_rate 估算；只统计真实 AI 复核样本。",
    })
}

fn collect_samples(conn: &Connection, mode: &str, since: i64) -> Vec<Sample> {
    let mut samples = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT ts, symbol, direction, decision, ai_action, ai_confidence, score, ai_reason, features \
         FROM signals WHERE mode=?1 AND ts>=?2 ORDER BY ts",
    ) else {
        return samples;
    };
    let Ok(rows) = stmt.query_map(params![mode, since], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, f64>(6).unwrap_or(0.0),
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
        ))
    }) else {
        return samples;
    };
    for (ts, symbol, direction, decision, ai_action, confidence, score, ai_reason, features) in
        rows.flatten()
    {
        let sign = match direction.as_str() {
            "long" => 1.0,
            "short" => -1.0,
            _ => continue,
        };
        let Some(group) = classify(
            &decision,
            &ai_action,
            confidence,
            ai_reason.as_deref(),
            features.as_deref(),
        ) else {
            continue;
        };
        let value: Value = features
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(Value::Null);
        let funding_rate = value["funding_rate"]
            .as_f64()
            .or_else(|| value["funding"].as_f64())
            .unwrap_or(0.0);
        samples.push(Sample {
            ts,
            symbol,
            sign,
            group,
            score: score.abs(),
            funding_rate,
        });
    }
    samples
}

/// 只认「真实 AI 复核」：低分量化拒绝、资金费否决、fail-open 都不算。
fn classify(
    decision: &str,
    ai_action: &str,
    confidence: f64,
    ai_reason: Option<&str>,
    features: Option<&str>,
) -> Option<Group> {
    let value: Value = features
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null);
    let review = &value["ai_review"];
    let has_review_block = review.is_object();
    let reviewed = review["reviewed"].as_bool().unwrap_or(false);
    if has_review_block {
        if !reviewed {
            return None;
        }
        if decision == "opened" {
            return Some(Group::Adopt);
        }
        let vetoed_by = value["insight"]["vetoed_by"].as_str();
        if vetoed_by == Some("ai_veto") || matches!(ai_action.trim(), "hold" | "reject") {
            return Some(Group::Veto);
        }
        return None;
    }
    // 旧数据没有 ai_review 块：用 signal_audit 的 ai_action/ai_reason 还原。
    let reason = ai_reason.unwrap_or("").to_ascii_lowercase();
    let fail_open = reason.contains("fail-open")
        || reason.contains("复核未启用")
        || reason.contains("复核失败")
        || reason.contains("预算");
    if decision == "rejected"
        && value["insight"]["vetoed_by"].as_str() == Some("ai_veto")
        && matches!(ai_action.trim(), "hold" | "reject")
    {
        return Some(Group::Veto);
    }
    if decision == "opened"
        && matches!(ai_action.trim(), "open_long" | "open_short")
        && confidence > 0.0
        && !fail_open
    {
        return Some(Group::Adopt);
    }
    None
}

fn series_by_symbol(conn: &Connection, samples: &[Sample]) -> BTreeMap<String, Vec<(i64, f64)>> {
    let mut by_symbol: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for sample in samples {
        by_symbol
            .entry(sample.symbol.clone())
            .or_default()
            .push(sample.ts);
    }
    let max_horizon = HORIZONS.iter().map(|(_, sec)| *sec).max().unwrap_or(0);
    let mut series = BTreeMap::new();
    for (symbol, stamps) in by_symbol {
        let first = stamps.iter().copied().min().unwrap_or(0);
        let last = stamps.iter().copied().max().unwrap_or(0);
        let first_ms = first.saturating_mul(1000);
        let last_ms = last.saturating_add(max_horizon).saturating_mul(1000);
        series.insert(
            symbol.clone(),
            load_price_window(conn, &symbol, first_ms, last_ms),
        );
    }
    series
}

fn evaluate(
    samples: &[Sample],
    series: &BTreeMap<String, Vec<(i64, f64)>>,
    horizon_sec: i64,
    now: i64,
    cost_pct: f64,
) -> (Vec<Evaluated>, i64) {
    let mut evaluated = Vec::new();
    let mut skipped = 0;
    for sample in samples {
        if now < sample.ts.saturating_add(horizon_sec) {
            skipped += 1;
            continue;
        }
        let Some(series) = series.get(&sample.symbol) else {
            skipped += 1;
            continue;
        };
        let entry_ms = sample.ts.saturating_mul(1000);
        let exit_ms = sample.ts.saturating_add(horizon_sec).saturating_mul(1000);
        let (Some(entry), Some(exit)) = (price_at(series, entry_ms), price_at(series, exit_ms))
        else {
            skipped += 1;
            continue;
        };
        let gross_pct = (exit / entry - 1.0) * 100.0 * sample.sign;
        let funding_pct =
            sample.funding_rate * 100.0 * (horizon_sec as f64 / 28_800.0) * sample.sign;
        let net_pct = gross_pct - cost_pct - funding_pct;
        if !gross_pct.is_finite() || !net_pct.is_finite() {
            skipped += 1;
            continue;
        }
        evaluated.push(Evaluated {
            sample: sample.clone(),
            gross_pct,
            net_pct,
        });
    }
    (evaluated, skipped)
}

fn group_json(group: Group, items: &[Evaluated], notional: f64) -> Value {
    let mut samples = 0_i64;
    let mut sum_gross = 0.0_f64;
    let mut sum_net = 0.0_f64;
    let mut wins = 0_i64;
    let mut avoided_net = 0.0_f64;
    let mut gain_net = 0.0_f64;
    let mut avoided_gross = 0.0_f64;
    for item in items.iter().filter(|item| item.sample.group == group) {
        samples += 1;
        sum_gross += item.gross_pct;
        sum_net += item.net_pct;
        if item.net_pct < 0.0 {
            avoided_net += -item.net_pct;
        } else {
            gain_net += item.net_pct;
        }
        if item.gross_pct < 0.0 {
            avoided_gross += -item.gross_pct;
        }
        let win = match group {
            Group::Veto => item.net_pct < 0.0,
            Group::Adopt => item.net_pct > 0.0,
        };
        if win {
            wins += 1;
        }
    }
    let divisor = samples.max(1) as f64;
    json!({
        "group": group.key(),
        "samples": samples,
        "avg_gross_pct": round4(sum_gross / divisor),
        "avg_net_pct": round4(sum_net / divisor),
        "win_rate_pct": if samples == 0 { 0.0 } else { round2(wins as f64 / divisor * 100.0) },
        "avoided_loss_pct": round4(avoided_net),
        "avoided_loss_usd": round2(avoided_net / 100.0 * notional),
        "gain_pct": round4(gain_net),
        "gain_usd": round2(gain_net / 100.0 * notional),
        "avoided_loss_gross_usd": round2(avoided_gross / 100.0 * notional),
    })
}

fn bucket_label(score: f64) -> &'static str {
    if score < 0.4 {
        "<0.4"
    } else if score < 0.5 {
        "0.4-0.5"
    } else if score < 0.6 {
        "0.5-0.6"
    } else {
        "0.6+"
    }
}

fn trading_costs(conn: &Connection, mode: &str, since: i64) -> (f64, f64) {
    let fee_rate = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='risk'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|risk| risk["fee_rate_taker"].as_f64())
        .filter(|rate| rate.is_finite() && (0.0..=0.01).contains(rate))
        .unwrap_or(0.0005);
    let average_slippage = conn
        .query_row(
            "SELECT COALESCE(AVG(slippage_bps),0) FROM trades \
             WHERE mode=?1 AND closed_at>=?2 AND slippage_bps>0",
            params![mode, since],
            |row| row.get::<_, f64>(0),
        )
        .unwrap_or(0.0);
    let slippage_bps = if average_slippage.is_finite() && average_slippage > 0.0 {
        average_slippage
    } else {
        DEFAULT_SLIPPAGE_BPS
    };
    (fee_rate, slippage_bps)
}

/// 一个标的在 `[first_ms, last_ms]` 内的收盘价序列。
///
/// 额外取 `first_ms` 之前最近的一根作为入场价哨兵；区间最多保留 6000 根，
/// 避免一次把整段历史拉进内存。
fn load_price_window(
    conn: &Connection,
    symbol: &str,
    first_ms: i64,
    last_ms: i64,
) -> Vec<(i64, f64)> {
    let mut series = Vec::new();
    if let Ok(close) = conn.query_row(
        "SELECT close FROM market_candles WHERE symbol=?1 AND close_time<=?2 \
         ORDER BY close_time DESC LIMIT 1",
        params![symbol, first_ms],
        |row| row.get::<_, f64>(0),
    ) {
        if close.is_finite() && close > 0.0 {
            series.push((first_ms, close));
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT close_time, close FROM market_candles \
         WHERE symbol=?1 AND close_time>?2 AND close_time<=?3 \
         ORDER BY close_time ASC LIMIT 6000",
    ) {
        if let Ok(rows) = stmt.query_map(params![symbol, first_ms, last_ms], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        }) {
            series.extend(
                rows.flatten()
                    .filter(|(_, close)| close.is_finite() && *close > 0.0),
            );
        }
    }
    series
}

/// 最后一个不晚于 `ts_ms` 的收盘价。
fn price_at(series: &[(i64, f64)], ts_ms: i64) -> Option<f64> {
    let index = series.partition_point(|(close_time, _)| *close_time <= ts_ms);
    index.checked_sub(1).map(|index| series[index].1)
}

fn average_notional(conn: &Connection, mode: &str, since: i64) -> f64 {
    conn.query_row(
        "SELECT COALESCE(AVG(notional), 0) FROM trades \
         WHERE mode=?1 AND closed_at>=?2 AND notional>0",
        params![mode, since],
        |row| row.get::<_, f64>(0),
    )
    .unwrap_or(0.0)
}

/// AI 置信度校准：按置信度分箱比较「声称的胜率」与「实际胜率」。
fn confidence_calibration(conn: &Connection, mode: &str, since: i64) -> Value {
    // [samples, sum_confidence, wins, sum_pnl_pct]
    let mut bins = vec![[0.0_f64; 4]; CONFIDENCE_BINS.len()];
    let mut samples = 0_i64;
    let mut brier_sum = 0.0_f64;

    if let Ok(mut stmt) = conn.prepare(
        "SELECT ai_confidence, pnl, pnl_pct FROM trades \
         WHERE mode=?1 AND closed_at>=?2 AND ai_confidence>0",
    ) {
        if let Ok(rows) = stmt.query_map(params![mode, since], |row| {
            Ok((
                row.get::<_, f64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, Option<f64>>(2)?,
            ))
        }) {
            for (confidence, pnl, pnl_pct) in rows.flatten() {
                if !(0.0..=1.0).contains(&confidence) {
                    continue;
                }
                let index = bin_index(confidence);
                let win = i64::from(pnl > 0.0);
                bins[index][0] += 1.0;
                bins[index][1] += confidence;
                bins[index][2] += win as f64;
                bins[index][3] += pnl_pct.unwrap_or(0.0);
                samples += 1;
                let outcome = win as f64;
                brier_sum += (confidence - outcome).powi(2);
            }
        }
    }

    let mut bin_rows = Vec::new();
    let mut weighted_gap = 0.0_f64;
    for (index, (_, _, label)) in CONFIDENCE_BINS.iter().enumerate() {
        let [count, sum_confidence, wins, sum_pnl_pct] = bins[index];
        if count == 0.0 {
            bin_rows.push(json!({
                "label": label,
                "samples": 0,
                "mean_confidence": 0.0,
                "win_rate_pct": 0.0,
                "avg_pnl_pct": 0.0,
                "gap_pp": 0.0,
            }));
            continue;
        }
        let mean_confidence = sum_confidence / count;
        let win_rate = wins / count * 100.0;
        let gap_pp = mean_confidence * 100.0 - win_rate;
        weighted_gap += gap_pp.abs() * count;
        bin_rows.push(json!({
            "label": label,
            "samples": count as i64,
            "mean_confidence": round4(mean_confidence),
            "win_rate_pct": round2(win_rate),
            "avg_pnl_pct": round4(sum_pnl_pct / count),
            "gap_pp": round2(gap_pp),
        }));
    }

    json!({
        "samples": samples,
        "bins": bin_rows,
        "expected_calibration_error_pp": if samples == 0 {
            0.0
        } else {
            round2(weighted_gap / samples as f64)
        },
        "brier_score": if samples == 0 {
            0.0
        } else {
            round4(brier_sum / samples as f64)
        },
    })
}

fn bin_index(confidence: f64) -> usize {
    CONFIDENCE_BINS
        .iter()
        .position(|(low, high, _)| confidence >= *low && confidence < *high)
        .unwrap_or(CONFIDENCE_BINS.len() - 1)
}

/// AI 调用成本与延迟；优先按 mode 过滤，老库缺 mode 列时回退全环境。
fn cost_stats(conn: &Connection, mode: &str, since: i64) -> Value {
    let mut calls = 0_i64;
    let mut ok_calls = 0_i64;
    let mut cost_usd = 0.0_f64;
    let mut latencies = Vec::new();
    let mapper = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, f64>(2)?,
        ))
    };
    let mut scoped = false;
    if let Ok(mut stmt) =
        conn.prepare("SELECT ok, latency_ms, cost_usd FROM ai_call_logs WHERE ts>=?1 AND mode=?2")
    {
        if let Ok(rows) = stmt.query_map(params![since, mode], mapper) {
            for (ok, latency_ms, cost) in rows.flatten() {
                calls += 1;
                if ok != 0 {
                    ok_calls += 1;
                }
                if cost.is_finite() {
                    cost_usd += cost;
                }
                if latency_ms > 0 {
                    latencies.push(latency_ms as f64);
                }
            }
            scoped = true;
        }
    }
    if !scoped {
        if let Ok(mut stmt) =
            conn.prepare("SELECT ok, latency_ms, cost_usd FROM ai_call_logs WHERE ts>=?1")
        {
            if let Ok(rows) = stmt.query_map([since], mapper) {
                for (ok, latency_ms, cost) in rows.flatten() {
                    calls += 1;
                    if ok != 0 {
                        ok_calls += 1;
                    }
                    if cost.is_finite() {
                        cost_usd += cost;
                    }
                    if latency_ms > 0 {
                        latencies.push(latency_ms as f64);
                    }
                }
            }
        }
    }
    latencies.sort_by(f64::total_cmp);
    let percentile = |ratio: f64| {
        if latencies.is_empty() {
            0.0
        } else {
            let index = ((latencies.len() as f64 - 1.0) * ratio).round() as usize;
            latencies[index.min(latencies.len() - 1)]
        }
    };
    let avg = if latencies.is_empty() {
        0.0
    } else {
        latencies.iter().sum::<f64>() / latencies.len() as f64
    };
    json!({
        "calls": calls,
        "ok_calls": ok_calls,
        "cost_usd": round4(cost_usd),
        "avg_latency_ms": round2(avg),
        "p50_latency_ms": round2(percentile(0.50)),
        "p95_latency_ms": round2(percentile(0.95)),
        "p99_latency_ms": round2(percentile(0.99)),
        "scope": if scoped { "mode" } else { "all_modes" },
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE signals(ts INTEGER NOT NULL, symbol TEXT NOT NULL, direction TEXT NOT NULL, \
               decision TEXT NOT NULL, ai_action TEXT NOT NULL, ai_confidence REAL NOT NULL DEFAULT 0, \
               ai_reason TEXT, score REAL NOT NULL DEFAULT 0, features TEXT, mode TEXT NOT NULL); \
             CREATE TABLE market_candles(symbol TEXT NOT NULL, close_time INTEGER NOT NULL, close REAL NOT NULL); \
             CREATE TABLE trades(pnl REAL NOT NULL, pnl_pct REAL, ai_confidence REAL NOT NULL, \
               notional REAL, closed_at INTEGER NOT NULL, mode TEXT NOT NULL, slippage_bps REAL NOT NULL DEFAULT 0); \
             CREATE TABLE ai_call_logs(ts INTEGER NOT NULL, ok INTEGER NOT NULL, latency_ms INTEGER NOT NULL, cost_usd REAL NOT NULL);",
        )
        .unwrap();
        conn
    }

    fn signal(
        conn: &Connection,
        ts: i64,
        symbol: &str,
        direction: &str,
        decision: &str,
        ai_action: &str,
        confidence: f64,
        score: f64,
        ai_reason: &str,
        features: &str,
    ) {
        conn.execute(
            "INSERT INTO signals(ts,symbol,direction,decision,ai_action,ai_confidence,ai_reason,score,features,mode) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'demo')",
            params![ts, symbol, direction, decision, ai_action, confidence, ai_reason, score, features],
        )
        .unwrap();
    }

    fn vetoed_signal(conn: &Connection, ts: i64, direction: &str, features: &str) {
        signal(
            conn,
            ts,
            "BTCUSDT",
            direction,
            "rejected",
            "hold",
            0.8,
            0.45,
            "AI 否决",
            features,
        );
    }

    fn reviewed_veto(ts: i64, symbol: &str, score: f64) -> String {
        serde_json::json!({
            "ai_review": {"reviewed": true, "action": "hold", "confidence": 0.8, "reason": "事件风险"},
            "insight": {"vetoed_by": "ai_veto"},
            "funding_rate": 0.0,
            "_test": {"ts": ts, "symbol": symbol, "score": score}
        })
        .to_string()
    }

    fn reviewed_adopt(symbol: &str) -> String {
        serde_json::json!({
            "ai_review": {"reviewed": true, "action": "open_long", "confidence": 0.8, "reason": "同意"},
            "funding_rate": 0.0,
            "_test": {"symbol": symbol}
        })
        .to_string()
    }

    #[test]
    fn cost_stats_scopes_by_mode_when_the_column_exists() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ai_call_logs(ts INTEGER, ok INTEGER, latency_ms INTEGER, cost_usd REAL, mode TEXT); \
             INSERT INTO ai_call_logs VALUES(100, 1, 120, 0.01, 'demo'); \
             INSERT INTO ai_call_logs VALUES(100, 1, 480, 0.03, 'live');",
        )
        .unwrap();

        let demo = cost_stats(&conn, "demo", 0);
        assert_eq!(demo["scope"], "mode");
        assert_eq!(demo["calls"], 1);
        assert_eq!(demo["cost_usd"], 0.01);
        assert_eq!(demo["p95_latency_ms"], 120.0);
    }

    #[test]
    fn counterfactual_pnl_uses_direction_and_marks_avoided_loss() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO market_candles VALUES('BTCUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',87000000,95.0); \
             INSERT INTO trades VALUES(10.0,2.0,0.9,500.0,50000,'demo',0);",
        )
        .unwrap();
        vetoed_signal(
            &conn,
            1_000,
            "long",
            r#"{"insight":{"vetoed_by":"ai_veto"}}"#,
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);

        assert_eq!(value["counterfactual"]["vetoed_signals"], 1);
        assert_eq!(value["counterfactual"]["samples"], 1);
        assert_eq!(value["counterfactual"]["skipped"], 0);
        assert!(
            (value["counterfactual"]["avg_pnl_pct"].as_f64().unwrap() + 5.0).abs() < 1e-9,
            "做多被否决后跌 5%%，反事实收益应为 -5%%: {value}"
        );
        assert_eq!(value["counterfactual"]["hit_rate_pct"], 100.0);
        assert!(
            (value["counterfactual"]["avoided_loss_usd"]
                .as_f64()
                .unwrap()
                - 25.0)
                .abs()
                < 1e-9,
            "5%% × 500 名义本金 = 25 USD: {value}"
        );
        assert!(
            value["counterfactual"]["net_avg_pnl_pct"].as_f64().unwrap()
                < value["counterfactual"]["avg_pnl_pct"].as_f64().unwrap(),
            "净收益必须扣手续费与滑点: {value}"
        );
    }

    #[test]
    fn short_veto_wins_when_price_rises() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO market_candles VALUES('BTCUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',87000000,104.0);",
        )
        .unwrap();
        vetoed_signal(
            &conn,
            1_000,
            "short",
            r#"{"insight":{"vetoed_by":"ai_veto"}}"#,
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);

        assert!(
            (value["counterfactual"]["avg_pnl_pct"].as_f64().unwrap() + 4.0).abs() < 1e-9,
            "做空被否决后涨 4%%，反事实收益应为 -4%%: {value}"
        );
        assert_eq!(value["counterfactual"]["hit_rate_pct"], 100.0);
    }

    #[test]
    fn missing_candles_are_skipped_instead_of_zeroed() {
        let conn = conn();
        vetoed_signal(
            &conn,
            1_000,
            "long",
            r#"{"insight":{"vetoed_by":"ai_veto"}}"#,
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);

        assert_eq!(value["counterfactual"]["vetoed_signals"], 1);
        assert_eq!(value["counterfactual"]["samples"], 0);
        assert_eq!(value["counterfactual"]["skipped"], 1);
        assert_eq!(value["counterfactual"]["avg_pnl_pct"], 0.0);
    }

    #[test]
    fn opened_or_non_ai_rejections_are_not_counted() {
        let conn = conn();
        signal(
            &conn,
            1000,
            "BTCUSDT",
            "long",
            "opened",
            "open_long",
            0.9,
            0.5,
            "",
            "{}",
        );
        signal(
            &conn,
            1001,
            "BTCUSDT",
            "long",
            "rejected",
            "none",
            0.0,
            0.2,
            "",
            &json!({"insight": {"vetoed_by": "funding_veto"}}).to_string(),
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);

        assert_eq!(value["counterfactual"]["vetoed_signals"], 0);
    }

    #[test]
    fn confidence_calibration_reports_bins_and_errors() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO trades VALUES(10.0,2.0,0.9,500.0,50000,'demo',0); \
             INSERT INTO trades VALUES(-5.0,-1.0,0.9,500.0,50000,'demo',0); \
             INSERT INTO trades VALUES(8.0,1.5,0.55,500.0,50000,'demo',0); \
             INSERT INTO trades VALUES(-6.0,-1.2,0.55,500.0,50000,'demo',0);",
        )
        .unwrap();

        let value = stats(&conn, "demo", 100_000, 1_000_000);
        let confidence = &value["confidence"];

        assert_eq!(confidence["samples"], 4);
        assert_eq!(confidence["bins"][1]["samples"], 2);
        assert_eq!(confidence["bins"][1]["win_rate_pct"], 50.0);
        assert_eq!(confidence["bins"][3]["samples"], 2);
        assert_eq!(confidence["bins"][3]["gap_pp"], 40.0);
        assert!(
            (confidence["expected_calibration_error_pp"]
                .as_f64()
                .unwrap()
                - 22.5)
                .abs()
                < 1e-9,
            "ECE 应为 (40+5)/2 = 22.5pp: {confidence}"
        );
        assert!(
            (confidence["brier_score"].as_f64().unwrap() - 0.3313).abs() < 1e-3,
            "Brier 分数必须反映置信度偏离: {confidence}"
        );
    }

    #[test]
    fn cost_stats_sums_calls_cost_and_latency() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO ai_call_logs VALUES(90000,1,500,0.01); \
             INSERT INTO ai_call_logs VALUES(91000,1,1500,0.02); \
             INSERT INTO ai_call_logs VALUES(92000,0,0,0.0);",
        )
        .unwrap();

        let value = stats(&conn, "demo", 100_000, 86_400);
        let cost = &value["cost"];

        assert_eq!(cost["calls"], 3);
        assert_eq!(cost["ok_calls"], 2);
        assert_eq!(cost["cost_usd"], 0.03);
        assert_eq!(cost["p95_latency_ms"], 1500.0);
        assert_eq!(cost["scope"], "all_modes");
    }

    #[test]
    fn horizons_compare_veto_and_adopt_after_costs() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO market_candles VALUES('BTCUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',15400000,96.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',29800000,94.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',87400000,90.0); \
             INSERT INTO market_candles VALUES('ETHUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('ETHUSDT',15400000,104.0); \
             INSERT INTO market_candles VALUES('ETHUSDT',29800000,108.0); \
             INSERT INTO market_candles VALUES('ETHUSDT',87400000,110.0);",
        )
        .unwrap();
        signal(
            &conn,
            1000,
            "BTCUSDT",
            "long",
            "rejected",
            "hold",
            0.8,
            0.45,
            "AI 否决",
            &reviewed_veto(1000, "BTCUSDT", 0.45),
        );
        signal(
            &conn,
            2000,
            "ETHUSDT",
            "long",
            "opened",
            "open_long",
            0.8,
            0.55,
            "AI 同意",
            &reviewed_adopt("ETHUSDT"),
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);
        let horizon = &value["horizons"]["4h"];
        assert_eq!(horizon["veto"]["samples"], 1, "{value}");
        assert_eq!(horizon["adopt"]["samples"], 1, "{value}");
        let veto = horizon["veto"]["avg_net_pct"].as_f64().unwrap();
        let adopt = horizon["adopt"]["avg_net_pct"].as_f64().unwrap();
        assert!(adopt > veto, "采纳组净收益应高于否决组: {value}");
        assert!(
            (horizon["adopt_advantage_pp"].as_f64().unwrap() - (adopt - veto)).abs() < 1e-3,
            "差值口径必须与净收益一致: {value}"
        );
    }

    #[test]
    fn fail_open_and_low_score_rejections_are_excluded_from_both_groups() {
        let conn = conn();
        signal(
            &conn,
            1000,
            "BTCUSDT",
            "long",
            "opened",
            "open_long",
            0.0,
            0.4,
            "AI 复核未启用",
            &json!({"ai_review": {"reviewed": false}}).to_string(),
        );
        signal(
            &conn,
            1100,
            "BTCUSDT",
            "long",
            "rejected",
            "reject",
            0.0,
            0.3,
            "评分低于 AI 分流下限",
            &json!({"insight": {"vetoed_by": "score_split_low"}}).to_string(),
        );

        let value = stats(&conn, "demo", 100_000, 1_000_000);
        assert_eq!(value["counterfactual"]["vetoed_signals"], 0);
        let horizon = &value["horizons"]["4h"];
        assert_eq!(horizon["veto"]["samples"], 0);
        assert_eq!(horizon["adopt"]["samples"], 0);
    }

    #[test]
    fn not_full_horizon_is_skipped() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO market_candles VALUES('BTCUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',87400000,90.0);",
        )
        .unwrap();
        signal(
            &conn,
            100_000 - 4 * 3600 + 1,
            "BTCUSDT",
            "long",
            "rejected",
            "hold",
            0.8,
            0.45,
            "AI 否决",
            &reviewed_veto(100_000 - 4 * 3600 + 1, "BTCUSDT", 0.45),
        );
        let value = stats(&conn, "demo", 100_000, 1_000_000);
        assert_eq!(value["horizons"]["4h"]["veto"]["samples"], 0);
        assert!(value["horizons"]["4h"]["skipped"].as_i64().unwrap() >= 1);
    }

    #[test]
    fn buckets_split_veto_and_adopt_by_score() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO market_candles VALUES('BTCUSDT',900000,100.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',15400000,96.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',29800000,94.0); \
             INSERT INTO market_candles VALUES('BTCUSDT',87400000,90.0);",
        )
        .unwrap();
        for (ts, score) in [(1_000_i64, 0.45_f64), (2_000, 0.65)] {
            signal(
                &conn,
                ts,
                "BTCUSDT",
                "long",
                "rejected",
                "hold",
                0.8,
                score,
                "AI 否决",
                &reviewed_veto(ts, "BTCUSDT", score),
            );
        }
        let value = stats(&conn, "demo", 100_000, 1_000_000);
        let buckets = value["buckets"].as_array().unwrap();
        let mid = buckets
            .iter()
            .find(|row| row["horizon"] == "4h" && row["score"] == "0.4-0.5")
            .expect("0.4-0.5 分桶必须存在");
        let high = buckets
            .iter()
            .find(|row| row["horizon"] == "4h" && row["score"] == "0.6+")
            .expect("0.6+ 分桶必须存在");
        assert_eq!(mid["veto"]["samples"], 1);
        assert_eq!(high["veto"]["samples"], 1);
    }
}
