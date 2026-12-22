//! 1m Kline + tick evaluator for NQ-Exit shadow/model modes.
//!
//! Reads closed bars maintained by `market_stream` (which subscribes the configured exit
//! interval, default 1m, on its combined WS), overlays the current fresh mark tick as the
//! unclosed bar, and evaluates each open position at `eval_hz` with a single in-flight lock.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::db::Db;
use crate::exit_model::config::{ExitMode, ExitModelConfig};
use crate::exit_model::monitor::decide_from_output;
use crate::exit_model::policy::ExitModelAction;
use crate::exit_model::runner::{
    bars_from_candles, default_model_root, position_features_with_enrich, ExitModelRuntime,
};
use crate::manage::ManagedPosition;
use crate::providers::MarketSnapshot;

pub const DEFAULT_TICK_MS: u64 = 250;
pub const NON_HOLD_COOLDOWN_MS: i64 = 60_000;

pub struct TickDeps {
    pub db: Db,
    pub control: crate::runtime::EngineControl,
    pub events: crate::events::EventBus,
}

#[derive(Debug, Clone)]
struct OpenRow {
    id: i64,
    symbol: String,
    side: String,
    qty: f64,
    entry_price: f64,
    mark_price: f64,
    leverage: f64,
    opened_at: i64,
    peak_price: f64,
    sl_price: f64,
    initial_sl: f64,
    tp_price: f64,
    partial_taken: bool,
    score: f64,
    mode: String,
}

fn open_positions(db: &Db) -> Vec<OpenRow> {
    let Ok(conn) = db.conn.lock() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT id,symbol,side,qty,entry_price,COALESCE(mark_price,0),COALESCE(leverage,1),\
         opened_at,COALESCE(peak_price,0),COALESCE(sl_price,0),COALESCE(initial_sl_price,0),\
         COALESCE(tp_price,0),COALESCE(partial_taken_at,0),COALESCE(signal_score,0),mode \
         FROM positions WHERE status='open' AND qty>0",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok(OpenRow {
            id: row.get(0)?,
            symbol: row.get(1)?,
            side: row.get(2)?,
            qty: row.get(3)?,
            entry_price: row.get(4)?,
            mark_price: row.get(5)?,
            leverage: row.get(6)?,
            opened_at: row.get(7)?,
            peak_price: row.get(8)?,
            sl_price: row.get(9)?,
            initial_sl: row.get(10)?,
            tp_price: row.get(11)?,
            partial_taken: row.get::<_, i64>(12)? != 0,
            score: row.get(13)?,
            mode: row.get(14)?,
        })
    });
    match rows {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

fn last_non_hold_recent(db: &Db, position_id: i64, now_ms: i64) -> bool {
    let Ok(conn) = db.conn.lock() else {
        return false;
    };
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM exit_model_decisions WHERE position_id=?1 AND action<>'hold' \
             AND ts_ms>=?2",
            (position_id, now_ms - NON_HOLD_COOLDOWN_MS),
            |row| row.get(0),
        )
        .unwrap_or(0);
    count > 0
}

fn record_event(deps: &TickDeps, level: &str, message: String, payload: serde_json::Value) {
    deps.events
        .record(level, "exit_model", &message, payload.clone());
    let db = &deps.db;
    if let Ok(conn) = db.conn.lock() {
        let _ = conn.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) VALUES(?1,?2,'exit_model',?3,?4)",
            (
                crate::now(),
                level,
                message,
                payload.to_string(),
            ),
        );
    }
}

/// Build a synthetic market snapshot from cached exit-interval candles + current tick mark.
fn market_snapshot(symbol: &str, interval: &str, now_ms: i64) -> Option<MarketSnapshot> {
    // Real closed bars + the live unclosed WS bar (true OHLCV from market_stream).
    let candles = crate::market_stream::cached_candles_with_live(symbol, interval, 250)?;
    let mark = crate::market_stream::fresh_mark(symbol, 5_000, now_ms)
        .map(|state| state.mark_price)
        .unwrap_or_else(|| candles.last().map(|c| c.close).unwrap_or(0.0));
    if mark <= 0.0 || !mark.is_finite() {
        return None;
    }
    let mark_state = crate::market_stream::mark(symbol);
    Some(MarketSnapshot {
        symbol: symbol.to_string(),
        mark_price: mark,
        timestamp: now_ms,
        quote_volume: 0.0,
        funding_rate: mark_state.as_ref().map(|s| s.funding_rate).unwrap_or(0.0),
        next_funding_time_ms: mark_state
            .as_ref()
            .map(|s| s.next_funding_time)
            .unwrap_or(0),
        funding_interval_ms: 0,
        open_interest: 0.0,
        open_interest_change_pct: 0.0,
        open_interest_change_4h_pct: None,
        top_position_ratio: None,
        top_position_ratio_pct: None,
        bid: mark,
        ask: mark,
        spread_pct: 0.0,
        candles,
    })
}

/// Build per-bar enrichment from persisted `market_metrics` OI history + live basis/book.
fn enrichment_from_db(
    db: &Db,
    symbol: &str,
    candles: &[crate::providers::CandleSnapshot],
    market: &MarketSnapshot,
) -> std::collections::HashMap<i64, [f32; 5]> {
    let bars = bars_from_candles(candles);
    let now_ms = crate::now_millis();
    let basis = crate::market_context::symbol_snapshot(symbol, now_ms)
        .basis_pct
        .unwrap_or(0.0) as f32;
    let book = crate::book_stream::imbalance(symbol).unwrap_or(0.0) as f32;
    let fallback_oi = market.open_interest_change_pct as f32;
    let mut metrics: Vec<(i64, f64)> = Vec::new();
    if let (Some(first), Some(last)) = (bars.first(), bars.last()) {
        if let Ok(conn) = db.conn.lock() {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT ts, open_interest FROM market_metrics WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts ASC",
            ) {
                if let Ok(rows) = stmt.query_map(
                    (symbol, first.ts_ms.saturating_sub(3_600_000), last.ts_ms + 60_000),
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)),
                ) {
                    metrics = rows
                        .filter_map(Result::ok)
                        .filter(|(_, oi)| oi.is_finite() && *oi > 0.0)
                        .collect();
                }
            }
        }
    }
    let oi_at = |ts: i64| -> Option<f64> {
        let idx = metrics.partition_point(|(t, _)| *t <= ts);
        if idx == 0 {
            None
        } else {
            Some(metrics[idx - 1].1)
        }
    };
    let mut out = std::collections::HashMap::with_capacity(bars.len());
    for b in &bars {
        let oi1 = match (oi_at(b.ts_ms), oi_at(b.ts_ms.saturating_sub(3_600_000))) {
            (Some(cur), Some(prev)) if prev > 0.0 => ((cur - prev) / prev * 100.0) as f32,
            _ => fallback_oi,
        };
        out.insert(b.ts_ms, [oi1 / 12.0, oi1, basis, book, book]);
    }
    out
}

/// One evaluation pass over all open positions.
pub async fn evaluate_once(
    deps: &TickDeps,
    cfg: &ExitModelConfig,
    cache: &mut Option<(String, Arc<ExitModelRuntime>)>,
    last_eval: &mut HashMap<i64, i64>,
    last_error: &mut String,
) {
    if cfg.mode == ExitMode::Rules {
        return;
    }
    let now_ms = crate::now_millis();
    if cache
        .as_ref()
        .is_none_or(|(version, _)| version != &cfg.version)
    {
        let root = default_model_root();
        match ExitModelRuntime::load(&root, &cfg.version) {
            Ok(runtime) => {
                *cache = Some((cfg.version.clone(), Arc::new(runtime)));
                last_error.clear();
            }
            Err(error) => {
                if *last_error != error {
                    record_event(
                        deps,
                        "error",
                        format!("NQ-Exit 模型加载失败: {error}"),
                        serde_json::json!({"version": cfg.version, "error": error}),
                    );
                    *last_error = error;
                }
                return;
            }
        }
    }
    let runtime = cache.as_ref().unwrap().1.clone();
    if cfg.is_model() && !runtime.verified.manifest.approved {
        if *last_error != "unapproved" {
            record_event(
                deps,
                "error",
                "NQ-Exit 模型未人工审批，model 模式拒绝执行".to_string(),
                serde_json::json!({"version": cfg.version, "approved": false}),
            );
            *last_error = "unapproved".to_string();
        }
        return;
    }
    let price_mode = {
        let Ok(conn) = deps.db.conn.lock() else {
            return;
        };
        conn.query_row(
            "SELECT json_extract(value,'$.mode') FROM app_settings WHERE key='engine'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| "demo".to_string())
    };
    let positions = open_positions(&deps.db);
    let open_ids: std::collections::HashSet<i64> = positions.iter().map(|p| p.id).collect();
    last_eval.retain(|id, _| open_ids.contains(id));
    let interval = cfg.interval.clone();
    let mut processed = 0usize;
    let mut errors = 0usize;
    let mut last_latency = 0.0f64;
    let mut pending: Vec<(String, i64, String, ExitModelAction, f64, String)> = Vec::new();
    for p in positions {
        if p.mode != price_mode {
            continue;
        }
        let eval_gap = cfg.eval_interval_ms();
        if now_ms.saturating_sub(*last_eval.get(&p.id).unwrap_or(&0)) < eval_gap {
            continue;
        }
        last_eval.insert(p.id, now_ms);
        let Some(market) = market_snapshot(&p.symbol, &interval, now_ms) else {
            continue;
        };
        if market.candles.len() < crate::exit_model::features::MIN_HISTORY_BARS {
            continue;
        }
        let btc = crate::market_stream::cached_candles("BTCUSDT", &interval, 250)
            .map(|c| {
                crate::exit_model::features::btc_returns(
                    &crate::exit_model::runner::bars_from_candles(&c),
                )
            })
            .unwrap_or_default();
        let enrich = enrichment_from_db(&deps.db, &p.symbol, &market.candles, &market);
        let managed = ManagedPosition {
            side: p.side.clone(),
            entry_price: p.entry_price,
            mark_price: market.mark_price,
            peak_price: if p.peak_price > 0.0 {
                p.peak_price
            } else {
                p.entry_price
            },
            sl_price: p.sl_price,
            initial_sl: if p.initial_sl > 0.0 {
                p.initial_sl
            } else {
                p.sl_price
            },
            tp_price: p.tp_price,
            qty: p.qty,
            partial_taken: p.partial_taken,
            score: p.score,
            age_sec: crate::now().saturating_sub(p.opened_at),
            leverage: p.leverage,
            held_minutes: crate::now().saturating_sub(p.opened_at) as f64 / 60.0,
        };
        let (seq, ctx) = match position_features_with_enrich(
            &market,
            &managed,
            p.qty,
            &btc,
            open_ids.len(),
            Some(&enrich),
        ) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let t0 = std::time::Instant::now();
        let output = match runtime.infer(&seq, &ctx) {
            Ok(out) => out,
            Err(error) => {
                errors += 1;
                if *last_error != error {
                    record_event(
                        deps,
                        "error",
                        format!("{} NQ-Exit tick 推理失败: {error}", p.symbol),
                        serde_json::json!({"position_id": p.id, "error": error}),
                    );
                    *last_error = error;
                }
                continue;
            }
        };
        let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let decision = decide_from_output(&output, &runtime.thresholds, p.qty);
        let now_ms2 = crate::now_millis();
        let decision_id = format!("{}-tick-{}-{now_ms2}", p.mode, p.id);
        let mut record = crate::exit_model::audit::ExitDecisionRecord::new(
            &decision_id,
            now_ms2,
            &p.mode,
            p.id,
            &p.symbol,
            &p.side,
            runtime.version(),
            runtime.schema_hash(),
        );
        record.price = market.mark_price;
        record.qty = p.qty;
        record.p_hold = output.p_hold;
        record.p_reduce = output.p_reduce;
        record.p_close = output.p_close;
        record.tail_risk = output.tail_risk;
        record.adverse_hazard_30 = output.adverse_hazard_30;
        record.adverse_hazard_60 = output.adverse_hazard_60;
        record.consensus = output.consensus;
        record.dispersion = output.dispersion;
        record.action = decision.action.as_str().to_string();
        record.reduce_fraction = decision.reduce_fraction;
        record.thresholds_json = serde_json::json!({
            "hold": runtime.thresholds.hold,
            "reduce": runtime.thresholds.reduce,
            "reduce_fraction": runtime.thresholds.reduce_fraction,
        });
        record.inputs_hash = crate::exit_model::registry::sha256_bytes(
            serde_json::to_string(&ctx.to_vec())
                .unwrap_or_default()
                .as_bytes(),
        );
        record.inputs_json = serde_json::json!({
            "seq_len": 120, "channels": 36, "interval": interval,
            "candles": market.candles.len(), "tick": true,
        })
        .to_string();
        record.latency_ms = latency_ms;
        if let Err(error) = crate::exit_model::audit::insert_decision(
            &deps.db.conn.lock().unwrap_or_else(|e| e.into_inner()),
            &record,
        ) {
            tracing::warn!(%error, "NQ-Exit tick 审计写入失败");
            continue;
        }
        if decision.action == ExitModelAction::Hold || cfg.mode != ExitMode::Model {
            continue;
        }
        if last_non_hold_recent(&deps.db, p.id, now_ms2) {
            continue;
        }
        processed += 1;
        last_latency = latency_ms;
        let reason = decision
            .action
            .exit_reason()
            .unwrap_or("model_exit")
            .to_string();
        pending.push((
            decision_id,
            p.id,
            p.symbol.clone(),
            decision.action,
            decision.qty,
            reason,
        ));
    }
    // Execute live orders concurrently so one slow exchange call cannot block other positions.
    let results = futures_util::future::join_all(pending.into_iter().map(
        |(decision_id, pid, symbol, action, qty, reason)| {
            let control = deps.control.clone();
            async move {
                let outcome = match action {
                    ExitModelAction::Close => control
                        .close_position(pid, &reason)
                        .await
                        .map(|_| "filled")
                        .map_err(|e| format!("{e:?}")),
                    ExitModelAction::Reduce => control
                        .reduce_position(pid, qty, &reason)
                        .await
                        .map(|_| "filled")
                        .map_err(|e| format!("{e:?}")),
                    ExitModelAction::Hold => Ok("recorded"),
                };
                (decision_id, pid, symbol, action, outcome)
            }
        },
    ))
    .await;
    for (decision_id, pid, symbol, action, outcome) in results {
        match outcome {
            Ok(status) => {
                if let Ok(conn) = deps.db.conn.lock() {
                    let _ = crate::exit_model::audit::update_execution(
                        &conn,
                        &decision_id,
                        status,
                        "",
                        "",
                    );
                }
            }
            Err(error) => {
                errors += 1;
                if let Ok(conn) = deps.db.conn.lock() {
                    let _ = crate::exit_model::audit::update_execution(
                        &conn,
                        &decision_id,
                        "failed",
                        "",
                        &error,
                    );
                }
                record_event(
                    deps,
                    "error",
                    format!("{symbol} NQ-Exit 平仓失败: {error}"),
                    serde_json::json!({"position_id": pid, "action": action.as_str(), "error": error}),
                );
            }
        }
    }
    let health = serde_json::json!({
        "ts_ms": now_ms,
        "version": runtime.version(),
        "model_loaded": true,
        "processed": processed,
        "errors": errors,
        "last_latency_ms": last_latency,
        "last_market_ts_ms": if processed > 0 { now_ms } else { 0 },
        "last_error": last_error.clone(),
    });
    if let Ok(conn) = deps.db.conn.lock() {
        let _ = conn.execute(
            "INSERT INTO engine_state(key,value,updated_at) VALUES('exit_model.health',?1,?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            (health.to_string(), crate::now()),
        );
    }
}

pub async fn run(deps: TickDeps, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut cache: Option<(String, Arc<ExitModelRuntime>)> = None;
    let mut last_eval: HashMap<i64, i64> = HashMap::new();
    let mut last_error = String::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(DEFAULT_TICK_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = ticker.tick() => {
                let cfg = {
                    let Ok(conn) = deps.db.conn.lock() else { continue; };
                    ExitModelConfig::load(&conn)
                };
                evaluate_once(&deps, &cfg, &mut cache, &mut last_eval, &mut last_error).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_hold_cooldown_constant_is_positive() {
        assert_eq!(NON_HOLD_COOLDOWN_MS, 60_000);
        assert_eq!(DEFAULT_TICK_MS, 250);
    }
}
