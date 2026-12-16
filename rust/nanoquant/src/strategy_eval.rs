//! 策略与因子逐轮评估：每轮把标的池内每个标的送进信号模型的
//! 全部策略与内置因子，记录方向、分数、是否通过与原因，供
//! 「模型与分析 → 策略与因子」页面回看。
//!
//! `compute_factor_scores` 同时供实际交易的综合因子候选使用；
//! `record_round` 只记录展示数据，不改变真实开仓路径。

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::entry_strategies::{
    self, EnsembleConfig, FactorSignal, StrategyCfg, StrategyInput, StrategyKind,
};
use crate::providers::{CandleMetrics, CandleSnapshot, TradingSnapshot};

/// 每个模式保留的最近轮数。
pub const MAX_ROUNDS: i64 = 20;

/// 原始因子顺序与模型 `FACTOR_ORDER` 保持一致；它们只做诊断展示，
/// 实际竞争由 12 个策略 + `composite_factor` 综合因子候选参与。
pub const FACTOR_NAMES: [&str; 8] = [
    "trend",
    "mean_reversion",
    "cross_section",
    "breakout",
    "carry_funding",
    "flow",
    "reversal",
    "volume_vol",
];

const MODEL_NAME: &str = "nq-qxqy";

use crate::api_error::{internal, ApiError};

fn db_error(error: impl std::fmt::Display) -> ApiError {
    internal(error.to_string())
}

/// 幂等建表；由 `schema::migrate` 与每轮记录共同保证旧库可用。
pub fn ensure_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS strategy_eval_rounds(\
         id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, mode TEXT NOT NULL, \
         symbol_count INTEGER NOT NULL DEFAULT 0); \
         CREATE INDEX IF NOT EXISTS ix_strategy_eval_rounds_mode ON strategy_eval_rounds(mode, id); \
         CREATE TABLE IF NOT EXISTS strategy_eval_rows(\
         id INTEGER PRIMARY KEY, round_id INTEGER NOT NULL, symbol TEXT NOT NULL, \
         kind TEXT NOT NULL, name TEXT NOT NULL, side TEXT NOT NULL, score REAL NOT NULL, \
         passed INTEGER NOT NULL DEFAULT 0, winner INTEGER NOT NULL DEFAULT 0, \
         reason TEXT NOT NULL DEFAULT '', details TEXT NOT NULL DEFAULT '{}'); \
         CREATE UNIQUE INDEX IF NOT EXISTS ux_strategy_eval_rows_round_symbol_name \
         ON strategy_eval_rows(round_id, symbol, kind, name); \
         CREATE INDEX IF NOT EXISTS ix_strategy_eval_rows_round ON strategy_eval_rows(round_id);",
    )
    .map_err(|error| format!("建表 strategy_eval 失败: {error}"))
}

struct EvalRow {
    symbol: String,
    kind: &'static str,
    name: &'static str,
    side: &'static str,
    score: f64,
    passed: bool,
    winner: bool,
    reason: String,
    details: Value,
}

impl EvalRow {
    fn flat(symbol: &str, kind: &'static str, name: &'static str, reason: &str) -> Self {
        Self {
            symbol: symbol.to_string(),
            kind,
            name,
            side: "flat",
            score: 0.0,
            passed: false,
            winner: false,
            reason: reason.to_string(),
            details: Value::Null,
        }
    }
}

fn truncate(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let clipped: String = trimmed.chars().take(limit).collect();
    format!("{clipped}…")
}

/// 诊断配置：全部策略开启，拿到每个策略的原始判断；
/// `passed` 只反映策略是否启用（分数已不再作为开仓门槛），
/// 保证页面能区分「没触发」和「触发」。
fn diagnostic_config(real: &EnsembleConfig) -> EnsembleConfig {
    EnsembleConfig {
        enabled: true,
        params: real.params.clone(),
        // 诊断视图模拟「全部策略打开」，因此不继承 T8 的族停用列表。
        disabled_families: Vec::new(),
        // P3 的 regime 权重与 P3b 的条件权重不是停用，保留真实配置以便诊断与线上一致。
        family_regime_weights: real.family_regime_weights.clone(),
        family_condition_weights: real.family_condition_weights.clone(),
        strategies: real
            .strategies
            .iter()
            .map(|(kind, cfg)| {
                (
                    *kind,
                    StrategyCfg {
                        enabled: true,
                        params: cfg.params.clone(),
                    },
                )
            })
            .collect(),
    }
}

fn active_meta_params(conn: &Connection) -> nq_qxqy::meta::MetaParams {
    let manifest: Option<String> = conn
        .query_row(
            "SELECT m.manifest_json FROM model_active a \
             JOIN model_versions m ON m.id=a.version_id WHERE a.model_name=?1",
            [MODEL_NAME],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    manifest
        .and_then(|raw| serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(&raw).ok())
        .map(|manifest| nq_qxqy::meta::MetaParams::from_map(&manifest.parameters))
        .unwrap_or_default()
}

fn model_signals(conn: &Connection, mode: &str) -> Option<Value> {
    conn.query_row(
        "SELECT value FROM engine_state WHERE key=?1",
        params![format!("model_signals.{mode}")],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
}

/// 计算本轮每个标的的 8 个内置因子，供综合因子候选与实际交易诊断共用。
pub(crate) fn compute_factor_scores(
    conn: &Connection,
    snapshot: &TradingSnapshot,
    timeframe: &str,
    candles_4h: &HashMap<String, Vec<CandleSnapshot>>,
    funding_percentiles: &HashMap<String, f64>,
) -> Result<HashMap<String, Vec<FactorSignal>>, String> {
    let extras = crate::signal_model::adapter::SymbolExtras {
        listing_age_days: HashMap::new(),
        depth_usd: HashMap::new(),
        funding_percentile: funding_percentiles.clone(),
    };
    let build = crate::signal_model::adapter::build_frame(
        crate::now_millis(),
        "live",
        &snapshot.markets,
        timeframe,
        &HashMap::new(),
        candles_4h,
        &HashMap::new(),
        "unknown",
        &extras,
    )
    .map_err(|error| format!("特征帧构建失败: {error}"))?;
    let params = active_meta_params(conn);
    let context =
        nq_qxqy::model::Context::build(&build.frame.symbols, build.frame.market.btc_return_24h);
    let mut out = HashMap::with_capacity(build.frame.symbols.len());
    for symbol in &build.frame.symbols {
        let factors = nq_qxqy::model::evaluate_factors_with_params(symbol, &context, &params);
        let signals: Vec<FactorSignal> = factors
            .into_iter()
            .map(|factor| FactorSignal {
                name: factor.name,
                score: factor.score,
            })
            .collect();
        out.insert(symbol.symbol.clone(), signals);
    }
    Ok(out)
}

/// 记录一轮评估。失败只由调用方告警，不阻断交易周期。
#[allow(clippy::too_many_arguments)]
pub fn record_round(
    tx: &Transaction<'_>,
    mode: &str,
    snapshot: &TradingSnapshot,
    metrics: &BTreeMap<&str, CandleMetrics>,
    candles_4h: &HashMap<String, Vec<CandleSnapshot>>,
    funding_percentiles: &HashMap<String, f64>,
    factor_signals: &HashMap<String, Vec<FactorSignal>>,
    strategy: &Value,
) -> Result<(), String> {
    if snapshot.markets.is_empty() {
        return Ok(());
    }
    ensure_tables(tx)?;
    let real = EnsembleConfig::from_strategy(strategy);
    let diagnostic = diagnostic_config(&real);
    let timeframe = strategy["timeframe"].as_str().unwrap_or("15m").to_string();
    let interval_ms = crate::history::interval_ms(&timeframe)
        .unwrap_or(3_600_000)
        .max(1);
    let lookback = ((24 * 3_600_000) / interval_ms).max(2) as usize;

    // 全池截面与相关性上下文，口径与 collect_entries 一致。
    let crate::market_context::CrossSectionContext {
        returns_24h,
        cross_ranks,
        cross_zscores,
        btc_return_24h,
        breadth_pct,
        market_regime,
    } = crate::market_context::snapshot_cross_section(snapshot, lookback);
    let cs_cfg = real.cfg(StrategyKind::CrossSection);
    let reversal_bars = cs_cfg.i64_of("reversal_bars", 3).clamp(1, 12) as usize;
    let momentum_hours = cs_cfg.f64_of("momentum_hours", 336.0).clamp(24.0, 1000.0);
    let mut reversal_raw = std::collections::BTreeMap::new();
    let mut momentum_raw = std::collections::BTreeMap::new();
    for market in &snapshot.markets {
        let closes = entry_strategies::closes(&market.candles);
        if let Some(value) =
            entry_strategies::short_reversal_return_pct(&closes, reversal_bars)
        {
            reversal_raw.insert(market.symbol.clone(), value);
        }
        let bars_4h = candles_4h
            .get(&market.symbol)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(value) = entry_strategies::slow_momentum_return_pct(bars_4h, momentum_hours) {
            momentum_raw.insert(market.symbol.clone(), value);
        }
    }
    let reversal_zscores = crate::signal_model::features::cross_section_zscore(&reversal_raw);
    let momentum_zscores = crate::signal_model::features::cross_section_zscore(&momentum_raw);
    let mut funding_rates_raw = std::collections::BTreeMap::new();
    for market in &snapshot.markets {
        if market.funding_rate.is_finite() {
            funding_rates_raw.insert(market.symbol.clone(), market.funding_rate);
        }
    }
    let funding_cross_ranks =
        crate::signal_model::features::cross_section_rank(&funding_rates_raw);
    let return_series: HashMap<String, Vec<f64>> = snapshot
        .markets
        .iter()
        .map(|market| {
            (
                market.symbol.clone(),
                crate::market_context::log_returns(&market.candles, 48),
            )
        })
        .filter(|(_, series)| series.len() >= 12)
        .collect();
    let correlation_series: Vec<Vec<f64>> = return_series.values().cloned().collect();
    let average_correlation =
        crate::market_context::average_pairwise_correlation(&correlation_series);
    let now_ms = crate::now_millis();
    let fear_greed = crate::market_context::fear_greed(now_ms).map(|value| value.value);
    let liquidation_ready = crate::market_context::liquidation_ready();
    let macro_context = crate::market_context::macro_snapshot(now_ms).unwrap_or_default();
    let atr_24h_scale = 24.0 * 3_600_000.0 / interval_ms as f64;
    let mut atr_sorted: Vec<(&str, f64)> = metrics
        .iter()
        .map(|(symbol, metric)| (*symbol, metric.atr_pct))
        .collect();
    atr_sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
    let atr_ranks: HashMap<&str, f64> = atr_sorted
        .iter()
        .enumerate()
        .map(|(index, (symbol, _))| {
            (
                *symbol,
                if atr_sorted.len() <= 1 {
                    0.5
                } else {
                    index as f64 / (atr_sorted.len() - 1) as f64
                },
            )
        })
        .collect();

    let model_state = model_signals(tx, mode);
    let model_available = model_state
        .as_ref()
        .and_then(|state| state["available"].as_bool())
        .unwrap_or(false);
    let model_rows = model_state
        .as_ref()
        .and_then(|state| state["signals"].as_array())
        .cloned()
        .unwrap_or_default();
    let news_cfg = real.cfg(StrategyKind::NewsEvent);
    let mut rows: Vec<EvalRow> = Vec::with_capacity(snapshot.markets.len() * 24);

    for market in &snapshot.markets {
        let symbol = market.symbol.as_str();
        let Some(metric) = metrics.get(symbol) else {
            for kind in StrategyKind::ALL {
                rows.push(EvalRow::flat(
                    symbol,
                    "strategy",
                    kind.name(),
                    "缺少 ATR 指标",
                ));
            }
            for name in FACTOR_NAMES {
                rows.push(EvalRow::flat(symbol, "factor", name, "缺少 ATR 指标"));
            }
            continue;
        };
        if market.candles.len() < 5 {
            for kind in StrategyKind::ALL {
                rows.push(EvalRow::flat(symbol, "strategy", kind.name(), "K 线不足"));
            }
            for name in FACTOR_NAMES {
                rows.push(EvalRow::flat(symbol, "factor", name, "K 线不足"));
            }
            continue;
        }
        let price = market.mark_price;
        // 前 24h 区间位置与趋势。
        let (_, _, range_pos, prior_trend_pct) =
            crate::market_context::range_and_trend(&market.candles, lookback, price);
        let (flow, news, context) = crate::market_context::strategy_market_inputs(
            tx,
            symbol,
            now_ms,
            price,
            news_cfg,
            fear_greed,
            liquidation_ready,
            &macro_context,
            average_correlation,
            &return_series,
        );
        let model_view = model_available
            .then(|| {
                model_rows
                    .iter()
                    .find(|signal| signal["symbol"].as_str() == Some(symbol))
            })
            .flatten()
            .filter(|signal| matches!(signal["action"].as_str(), Some("long" | "short")))
            .map(|signal| entry_strategies::ModelSignalInput {
                side: if signal["action"].as_str() == Some("long") {
                    "long"
                } else {
                    "short"
                },
                score: signal["score"].as_f64().unwrap_or(0.0),
            });
        let input = StrategyInput {
            candles: &market.candles,
            candles_4h: candles_4h.get(symbol).map(Vec::as_slice).unwrap_or(&[]),
            atr_pct: metric.atr_pct,
            vol_ratio: metric.vol_ratio,
            spread_bps: market.spread_bps,
            quote_volume: market.quote_volume,
            oi_change_pct: market.open_interest_change_pct,
            oi_change_4h_pct: market.open_interest_change_4h_pct,
            range_pos_24h: range_pos,
            prior_24h_trend_pct: prior_trend_pct,
            return_24h_pct: returns_24h.get(symbol).copied(),
            atr_pct_24h: Some(metric.atr_pct * atr_24h_scale),
            btc_return_24h,
            cross_section_rank: cross_ranks.get(symbol).copied(),
            cross_section_zscore: cross_zscores.get(symbol).copied(),
            reversal_zscore: reversal_zscores.get(symbol).copied(),
            slow_momentum_zscore: momentum_zscores.get(symbol).copied(),
            universe_size: snapshot.markets.len(),
            vol_rank: atr_ranks.get(symbol).copied(),
            funding_rate: Some(market.funding_rate),
            funding_percentile: funding_percentiles.get(symbol).copied(),
            funding_cross_rank: funding_cross_ranks.get(symbol).copied(),
            interval_hours: interval_ms as f64 / 3_600_000.0,
            now_sec: crate::now(),
            atr_percentile: entry_strategies::atr_percentile(&market.candles, 14, 100),
            bb_width_percentile: entry_strategies::bb_width_percentile(&market.candles, 20, 100),
            breadth_pct,
            market_regime,
            flow,
            news,
            model_signal: model_view,
            context,
            factor_signals: factor_signals.get(symbol).map(Vec::as_slice).unwrap_or(&[]),
            closing: entry_strategies::closes(&market.candles),
            emit_market_context: true,
        };
        let signals = entry_strategies::evaluate(&input, &diagnostic);
        let by_kind: HashMap<StrategyKind, &entry_strategies::StrategySignal> = signals
            .iter()
            .map(|signal| (signal.strategy, signal))
            .collect();
        let mut symbol_rows = Vec::with_capacity(15);
        for kind in StrategyKind::ALL {
            let active = real.active(kind);
            let row = match by_kind.get(&kind).copied() {
                Some(signal) => {
                    // 分数已不再作为开仓门槛：只要策略启用且触发，就是候选。
                    let passed = active;
                    let reason = if !active {
                        format!(
                            "策略未启用；诊断方向 {} 分数 {:.2}",
                            signal.side, signal.score
                        )
                    } else {
                        signal.reason.clone()
                    };
                    EvalRow {
                        symbol: symbol.to_string(),
                        kind: "strategy",
                        name: kind.name(),
                        side: signal.side,
                        score: signal.score,
                        passed,
                        winner: false,
                        reason: truncate(&reason, 400),
                        details: json!({
                            "enabled": active,
                        }),
                    }
                }
                None => EvalRow {
                    symbol: symbol.to_string(),
                    kind: "strategy",
                    name: kind.name(),
                    side: "flat",
                    score: 0.0,
                    passed: false,
                    winner: false,
                    reason: "未触发".to_string(),
                    details: json!({
                        "enabled": active,
                    }),
                },
            };
            symbol_rows.push(row);
        }
        // 同轮同标的：12 个策略 + 综合因子候选中分数最高者胜出。
        let mut winner: Option<usize> = None;
        for (index, row) in symbol_rows.iter().enumerate() {
            if row.side == "flat" || row.score <= 0.0 {
                continue;
            }
            match winner {
                Some(current) if symbol_rows[current].score >= row.score => {}
                _ => winner = Some(index),
            }
        }
        if let Some(index) = winner {
            symbol_rows[index].winner = true;
        }
        // 原始因子只做诊断展示，不参与实际竞争，也不打最高分标记。
        let factors = factor_signals.get(symbol).map(Vec::as_slice).unwrap_or(&[]);
        for name in FACTOR_NAMES {
            let row = match factors.iter().find(|factor| factor.name == name) {
                Some(factor) => EvalRow {
                    symbol: symbol.to_string(),
                    kind: "factor",
                    name,
                    side: if factor.score >= 0.0 { "long" } else { "short" },
                    score: factor.score.abs(),
                    passed: true,
                    winner: false,
                    reason: format!("因子触发（原始分 {:+.2}）", factor.score),
                    details: json!({"signed_score": factor.score}),
                },
                None => EvalRow {
                    symbol: symbol.to_string(),
                    kind: "factor",
                    name,
                    side: "flat",
                    score: 0.0,
                    passed: false,
                    winner: false,
                    reason: "未触发（历史不足或未达阈值）".to_string(),
                    details: Value::Null,
                },
            };
            symbol_rows.push(row);
        }
        rows.extend(symbol_rows);
    }

    tx.execute(
        "INSERT INTO strategy_eval_rounds(ts, mode, symbol_count) VALUES(?1,?2,?3)",
        params![crate::now(), mode, snapshot.markets.len()],
    )
    .map_err(|error| format!("写入策略评估轮次失败: {error}"))?;
    let round_id = tx.last_insert_rowid();
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO strategy_eval_rows(\
                 round_id, symbol, kind, name, side, score, passed, winner, reason, details) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            )
            .map_err(|error| format!("准备策略评估写入失败: {error}"))?;
        for row in &rows {
            stmt.execute(params![
                round_id,
                row.symbol,
                row.kind,
                row.name,
                row.side,
                row.score,
                if row.passed { 1 } else { 0 },
                if row.winner { 1 } else { 0 },
                row.reason,
                row.details.to_string(),
            ])
            .map_err(|error| format!("写入策略评估行失败: {error}"))?;
        }
    }
    // 每个模式只保留最近 MAX_ROUNDS 轮，先删行再删轮次。
    tx.execute(
        "DELETE FROM strategy_eval_rows WHERE round_id IN (\
         SELECT id FROM strategy_eval_rounds WHERE mode=?1 AND id NOT IN (\
         SELECT id FROM strategy_eval_rounds WHERE mode=?1 ORDER BY id DESC LIMIT ?2))",
        params![mode, MAX_ROUNDS],
    )
    .map_err(|error| format!("清理策略评估行失败: {error}"))?;
    tx.execute(
        "DELETE FROM strategy_eval_rounds WHERE mode=?1 AND id NOT IN (\
         SELECT id FROM strategy_eval_rounds WHERE mode=?1 ORDER BY id DESC LIMIT ?2)",
        params![mode, MAX_ROUNDS],
    )
    .map_err(|error| format!("清理策略评估轮次失败: {error}"))?;
    Ok(())
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    mode: Option<String>,
}

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/strategy-factors", get(list))
        .route("/strategy-scoreboard", get(scoreboard))
}

async fn list(
    State(db): State<Db>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    ensure_tables(&conn).map_err(db_error)?;
    let limit = query.limit.unwrap_or(MAX_ROUNDS).clamp(1, MAX_ROUNDS);
    let mode = match query.mode.as_deref() {
        Some("live") => "live".to_string(),
        Some("demo") => "demo".to_string(),
        _ => conn
            .query_row(
                "SELECT mode FROM strategy_eval_rounds ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)?
            .unwrap_or_else(|| "demo".to_string()),
    };
    let rounds: Vec<Value> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, ts, symbol_count FROM strategy_eval_rounds \
                 WHERE mode=?1 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![mode, limit], |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "ts": row.get::<_, i64>(1)?,
                    "symbol_count": row.get::<_, i64>(2)?,
                }))
            })
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?
    };
    let rows: Vec<(i64, String, String, String, String, f64, bool, bool, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT r.round_id, r.symbol, r.kind, r.name, r.side, r.score, \
                 r.passed, r.winner, r.reason FROM strategy_eval_rows r \
                 JOIN strategy_eval_rounds e ON e.id=r.round_id \
                 WHERE e.mode=?1 AND e.id IN (\
                 SELECT id FROM strategy_eval_rounds WHERE mode=?1 ORDER BY id DESC LIMIT ?2) \
                 ORDER BY r.round_id DESC, r.symbol ASC",
            )
            .map_err(db_error)?;
        let mapped = stmt
            .query_map(params![mode, limit], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, i64>(6)? != 0,
                    row.get::<_, i64>(7)? != 0,
                    row.get::<_, String>(8)?,
                ))
            })
            .map_err(db_error)?;
        mapped.collect::<Result<Vec<_>, _>>().map_err(db_error)?
    };
    let mut symbols: Vec<String> = rows.iter().map(|row| row.1.clone()).collect();
    symbols.sort();
    symbols.dedup();
    // 策略按 StrategyKind::ALL 顺序，因子按 FACTOR_NAMES 顺序。
    let mut modules: Vec<Value> = Vec::new();
    let mut push_module = |kind: &str, name: &str| {
        let module_rows: Vec<Value> = rows
            .iter()
            .filter(|row| row.2 == kind && row.3 == name)
            .map(|row| {
                json!({
                    "round_id": row.0,
                    "symbol": row.1,
                    "side": row.4,
                    "score": row.5,
                    "passed": row.6,
                    // 原始因子不参与竞争；旧轮次里即使带过 winner 标记也不展示。
                    "winner": row.7 && row.2 == "strategy",
                    "reason": row.8,
                })
            })
            .collect();
        modules.push(json!({
            "kind": kind,
            "name": name,
            "rows": module_rows,
        }));
    };
    for kind in StrategyKind::ALL {
        push_module("strategy", kind.name());
    }
    for name in FACTOR_NAMES {
        push_module("factor", name);
    }
    // 综合因子的有效权重：主进程固定权重 + 配置覆盖，与模型权重文件无关。
    let strategy = crate::settings_api::group_value_public(&conn, "strategy");
    let ensemble = EnsembleConfig::from_strategy(&strategy);
    let composite_weights: Vec<Value> =
        entry_strategies::composite_factor_weights(ensemble.cfg(StrategyKind::CompositeFactor))
            .into_iter()
            .map(|(factor, weight)| json!({"factor": factor, "weight": weight}))
            .collect();
    Ok(Json(json!({
        "mode": mode,
        "limit": limit,
        "rounds": rounds,
        "symbols": symbols,
        "modules": modules,
        "composite_weights": composite_weights,
    })))
}

#[derive(Deserialize, Default)]
struct ScoreboardQuery {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    lookback: Option<usize>,
}

/// 策略记分牌：按 `trades.strategy_type` 汇总滚动表现与当前动态权重，
/// 供前端面板与实盘奖罚规则共用同一口径。
async fn scoreboard(
    State(db): State<Db>,
    Query(query): Query<ScoreboardQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let mode = match query.mode.as_deref() {
        Some("live") => "live".to_string(),
        Some("demo") => "demo".to_string(),
        _ => conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)?
            .unwrap_or_else(|| "demo".to_string()),
    };
    let strategy = crate::settings_api::group_value_public(&conn, "strategy");
    let mut cfg = crate::strategy_scoreboard::PerformanceCfg::from_strategy(&strategy);
    if let Some(lookback) = query.lookback {
        cfg.lookback = lookback.clamp(5, 500);
    }
    let items = crate::strategy_scoreboard::load_stats(&conn, &mode, crate::now(), &cfg)
        .map_err(db_error)?;
    Ok(Json(json!({
        "mode": mode,
        "lookback": cfg.lookback,
        "weighting_enabled": cfg.enabled,
        "items": items,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_tables_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        ensure_tables(&conn).unwrap();
    }

    #[test]
    fn diagnostic_config_keeps_every_strategy_enabled() {
        let real = EnsembleConfig::from_strategy(&json!({
            "ensemble": {
                "enabled": true,
                "trend": {"enabled": false, "min_score": 0.9}
            }
        }));
        let diagnostic = diagnostic_config(&real);
        for (_, cfg) in &diagnostic.strategies {
            assert!(cfg.enabled);
        }
        assert!(diagnostic.active(StrategyKind::Trend));
    }

    #[test]
    fn truncate_keeps_short_text_and_limits_long_text() {
        assert_eq!(truncate("abc", 10), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
    }

    #[test]
    fn record_round_writes_strategy_and_factor_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let candles: Vec<CandleSnapshot> = (0..120)
            .map(|index| {
                let price = 100.0 + index as f64 * 0.5;
                CandleSnapshot {
                    close_time: (index as i64 + 1) * 3_600_000,
                    open: price,
                    high: price + 0.4,
                    low: price - 0.4,
                    close: price,
                    volume: 10.0 + index as f64,
                }
            })
            .collect();
        let snapshot = TradingSnapshot {
            markets: vec![crate::providers::MarketSnapshot {
                symbol: "BTCUSDT".to_string(),
                mark_price: candles.last().unwrap().close,
                timestamp: 120 * 3_600_000,
                quote_volume: 1_000_000_000.0,
                funding_rate: 0.0001,
                next_funding_time_ms: 0,
                funding_interval_ms: 0,
                open_interest: 1_000_000.0,
                open_interest_change_pct: 1.0,
                open_interest_change_4h_pct: None,
                top_position_ratio: None,
                top_position_ratio_pct: None,
                bid: 159.4,
                ask: 159.6,
                spread_bps: 2.0,
                candles,
            }],
            account: crate::providers::AccountSnapshot {
                equity: 10_000.0,
                wallet: 10_000.0,
                available_balance: 10_000.0,
            },
            positions: Vec::new(),
            open_orders: Vec::new(),
        };
        let metrics = BTreeMap::from([(
            "BTCUSDT",
            CandleMetrics {
                atr: 1.0,
                atr_pct: 0.6,
                vol_ratio: 1.1,
            },
        )]);
        let factors =
            compute_factor_scores(&conn, &snapshot, "1h", &HashMap::new(), &HashMap::new())
                .unwrap();
        assert!(
            !factors.get("BTCUSDT").unwrap().is_empty(),
            "120 根上涨 K 线应至少产出一个因子"
        );
        let tx = conn.transaction().unwrap();
        record_round(
            &tx,
            "demo",
            &snapshot,
            &metrics,
            &HashMap::new(),
            &HashMap::new(),
            &factors,
            &json!({"timeframe": "1h"}),
        )
        .unwrap();
        tx.commit().unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM strategy_eval_rows", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 21, "13 个候选（12 策略 + 综合因子）+ 8 个原始因子");
        let factor_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM strategy_eval_rows WHERE kind='factor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(factor_rows, 8, "8 个原始因子单独成行，用于诊断展示");
        let winners: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM strategy_eval_rows WHERE winner=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(winners <= 1, "同轮同标的只能有一个最高分");
    }
}
