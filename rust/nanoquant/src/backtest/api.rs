//! 回测 HTTP API：运行、历史、导出、数据集摘要。
//!
//! 认证由外层 `require_token` 统一处理；这里只做参数校验、数据加载与异步执行。

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::backtest::costs::Costs;
use crate::backtest::data::{Bar, Dataset, FundingPoint, OiPoint};
use crate::backtest::grid::GridSpec;
use crate::backtest::walkforward::WalkForwardConfig;
use crate::backtest::{EntryMode, Execution, RunConfig};
use crate::db::Db;

type ApiError = (StatusCode, Json<Value>);

fn bad(message: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"detail": message.to_string()})),
    )
}

fn internal(message: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": message.to_string()})),
    )
}

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/backtest/run", post(run))
        .route("/backtest/walkforward", post(walkforward))
        .route("/backtest/grid", post(grid))
        .route("/backtest/runs", get(list))
        .route("/backtest/runs/{id}", get(get_one))
        .route("/backtest/runs/{id}/export", get(export))
        .route("/backtest/runs/{id}/cancel", post(cancel))
        .route("/backtest/datasets", get(datasets))
}

#[derive(Debug, Deserialize)]
struct RunRequest {
    #[serde(default)]
    symbols: Vec<String>,
    #[serde(default)]
    client_run_id: Option<String>,
    start_ts: i64,
    end_ts: i64,
    #[serde(default = "default_timeframe")]
    timeframe: String,
    #[serde(default = "default_equity")]
    initial_equity: f64,
    #[serde(default = "default_margin")]
    margin_pct: f64,
    #[serde(default = "default_leverage")]
    leverage: f64,
    #[serde(default = "default_positions")]
    max_positions: usize,
    #[serde(default = "default_same")]
    max_same_direction: usize,
    #[serde(default)]
    max_hold_bars: usize,
    #[serde(default)]
    global_stop_pct: f64,
    #[serde(default)]
    take_profit_pct: f64,
    #[serde(default)]
    take_profit_rr: f64,
    #[serde(default = "default_max_stop_margin_loss")]
    max_stop_margin_loss_pct: f64,
    #[serde(default)]
    max_trade_risk_pct: Option<f64>,
    #[serde(default)]
    max_portfolio_risk_pct: f64,
    #[serde(default)]
    max_daily_entries: usize,
    #[serde(default)]
    symbol_cooldown_bars: usize,
    #[serde(default)]
    min_signal_margin: f64,
    /// 预期净边际门槛（bps）：0 = 关闭。
    #[serde(default)]
    min_expected_net_edge_bps: f64,
    /// 冻结的策略族（与 settings.strategy.ensemble.disabled_families / CLI --disable-families 同口径）。
    #[serde(default)]
    disabled_families: Vec<String>,
    /// O8：严格 available_at 因果过滤（默认关）。
    #[serde(default)]
    strict_available_at: bool,
    #[serde(default)]
    btc_trend_filter: bool,
    #[serde(default)]
    costs: Option<Costs>,
    #[serde(default)]
    execution: Option<Execution>,
    #[serde(default = "default_model_version")]
    model_version: String,
    #[serde(default)]
    entry_mode: EntryMode,
    #[serde(default)]
    allow_partial_universe: bool,
    #[serde(default = "default_decision_interval")]
    decision_interval: usize,
    #[serde(default)]
    signal_shift_bars: usize,
    #[serde(default = "default_trials")]
    trials: usize,
    #[serde(default)]
    profit_hedge_enabled: bool,
    #[serde(default = "default_hedge_trigger")]
    profit_hedge_trigger_ratio: f64,
    #[serde(default = "default_hedge_ratio")]
    profit_hedge_ratio: f64,
    #[serde(default)]
    loss_hedge_enabled: bool,
    #[serde(default = "default_loss_hedge_trigger")]
    loss_hedge_trigger_ratio: f64,
    #[serde(default = "default_loss_hedge_ratio")]
    loss_hedge_ratio: f64,
    #[serde(default = "default_loss_hedge_stop_r")]
    loss_hedge_stop_r: f64,
}

fn default_hedge_trigger() -> f64 {
    0.2
}
fn default_hedge_ratio() -> f64 {
    0.5
}
fn default_loss_hedge_trigger() -> f64 {
    0.15
}
fn default_loss_hedge_ratio() -> f64 {
    0.5
}
fn default_loss_hedge_stop_r() -> f64 {
    0.5
}

fn default_timeframe() -> String {
    "1h".into()
}
fn default_equity() -> f64 {
    10_000.0
}
fn default_margin() -> f64 {
    20.0
}
fn default_leverage() -> f64 {
    3.0
}
fn default_positions() -> usize {
    3
}
fn default_same() -> usize {
    2
}
fn default_model_version() -> String {
    "nq-qxqy-1.0.0".into()
}
fn default_decision_interval() -> usize {
    1
}
fn default_trials() -> usize {
    1
}

fn allowed_timeframes() -> &'static [&'static str] {
    &["5m", "15m", "30m", "1h", "4h", "1d"]
}

/// 区间查询时在 `start_ts` 之前多取的 K 线根数：策略与模型最多回看 240 根，留 60 根余量。
const PRELOAD_BARS: usize = 300;

/// O8：读取某表区间内事件的可用时间映射（event_time -> available_at）。
/// 兼容旧库：三列都不存在返回空；旧行三列全 NULL 时跳过，回测按事件时间本身处理。
fn load_available_map(
    conn: &rusqlite::Connection,
    table: &str,
    time_col: &str,
    interval: Option<&str>,
    symbol: &str,
    start_ts: i64,
    end_ts: i64,
) -> BTreeMap<i64, i64> {
    let has_available = crate::db::column_exists(conn, table, "available_at");
    let has_received = crate::db::column_exists(conn, table, "received_at");
    let has_source = crate::db::column_exists(conn, table, "source_ts");
    if !has_available && !has_received && !has_source {
        return BTreeMap::new();
    }
    let col = |exists: bool, name: &'static str| -> &'static str {
        if exists {
            name
        } else {
            "NULL"
        }
    };
    let sql = match interval {
        Some(_) => format!(
            "SELECT {time_col}, {}, {}, {} FROM {table} \
             WHERE symbol=?1 AND interval=?2 AND {time_col}>=?3 AND {time_col}<=?4",
            col(has_available, "available_at"),
            col(has_received, "received_at"),
            col(has_source, "source_ts"),
        ),
        None => format!(
            "SELECT {time_col}, {}, {}, {} FROM {table} \
             WHERE symbol=?1 AND {time_col}>=?2 AND {time_col}<=?3",
            col(has_available, "available_at"),
            col(has_received, "received_at"),
            col(has_source, "source_ts"),
        ),
    };
    let mut map = BTreeMap::new();
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return map;
    };
    fn collect_rows(
        mut rows: rusqlite::Rows<'_>,
    ) -> BTreeMap<i64, i64> {
        let mut out = BTreeMap::new();
        while let Ok(Some(row)) = rows.next() {
            let Ok(event_ts) = row.get::<_, i64>(0) else {
                continue;
            };
            let available = row.get::<_, Option<i64>>(1).unwrap_or(None);
            let received = row.get::<_, Option<i64>>(2).unwrap_or(None);
            let source = row.get::<_, Option<i64>>(3).unwrap_or(None);
            if let Some(value) = available.or(received).or(source) {
                out.insert(event_ts, value);
            }
        }
        out
    }
    if let Some(interval_name) = interval {
        if let Ok(rows) =
            stmt.query(rusqlite::params![symbol, interval_name, start_ts, end_ts])
        {
            map = collect_rows(rows);
        }
    } else if let Ok(rows) = stmt.query(rusqlite::params![symbol, start_ts, end_ts]) {
        map = collect_rows(rows);
    }
    map
}

pub(crate) fn load_dataset(
    conn: &rusqlite::Connection,
    symbols: &[String],
    timeframe: &str,
    start_ts: i64,
    end_ts: i64,
) -> Result<Dataset, String> {
    load_dataset_with_causality(conn, symbols, timeframe, start_ts, end_ts, false)
}

/// O8：`strict_available_at=true` 时加载每类事件显式写入的
/// `available_at / received_at / source_ts`，回测查询按 `available_at <= as_of` 过滤；
/// 关闭时完全不读这些列，保证既有结果与 data_hash 不变。
pub(crate) fn load_dataset_with_causality(
    conn: &rusqlite::Connection,
    symbols: &[String],
    timeframe: &str,
    start_ts: i64,
    end_ts: i64,
    strict_available_at: bool,
) -> Result<Dataset, String> {
    let step = crate::history::interval_ms(timeframe)
        .ok_or_else(|| format!("不支持的周期: {timeframe}"))?;
    // 预加载窗口：策略与模型最多回看 240 根（`strategy::MAIN_LOOKBACK`），
    // ensemble 回放另需 `runtime_replay::WARMUP_MS` 的预热。
    //
    // 必须按区间查询：「取最近 N 根再按 end_ts 过滤」会让数据集依赖 end_ts 之后的数据——
    // 同一窗口在不同时间跑出来的 data_hash 与结果都不一样，窗口越旧剩下的 K 线越少，
    // 早于 N 根覆盖范围时甚至一根都不剩。
    let preload = (PRELOAD_BARS as i64 * step).max(crate::backtest::runtime_replay::WARMUP_MS);
    let load_start = start_ts.saturating_sub(preload);
    let range_bars = ((end_ts - load_start) / step).max(1) as usize + 8;
    let mut bars = BTreeMap::new();
    let mut bars_4h = BTreeMap::new();
    let mut bars_1d = BTreeMap::new();
    let mut funding = BTreeMap::new();
    let mut bar_available = BTreeMap::new();
    let mut bar_4h_available = BTreeMap::new();
    let mut bar_1d_available = BTreeMap::new();
    let mut funding_available = BTreeMap::new();
    let mut open_interest_available = BTreeMap::new();
    let mut flow_available = BTreeMap::new();
    for symbol in symbols {
        let candles = crate::market_store::load_candles_between(
            conn,
            symbol,
            timeframe,
            load_start,
            end_ts,
            range_bars.max(64),
        )?;
        let converted: Vec<Bar> = candles
            .into_iter()
            .map(|candle| Bar {
                open_time: candle.close_time - step + 1,
                close_time: candle.close_time,
                open: candle.open,
                high: candle.high,
                low: candle.low,
                close: candle.close,
                volume: candle.volume,
            })
            .collect();
        if converted.is_empty() {
            return Err(format!("{symbol} 在所选区间没有 {timeframe} K 线"));
        }
        if strict_available_at {
            let map = load_available_map(
                conn,
                "market_candles",
                "close_time",
                Some(timeframe),
                symbol,
                load_start,
                end_ts,
            );
            if !map.is_empty() {
                bar_available.insert(symbol.clone(), map);
            }
        }
        bars.insert(symbol.clone(), converted);
        for (target, map) in [("4h", &mut bars_4h), ("1d", &mut bars_1d)] {
            if target == timeframe {
                continue;
            }
            let period = crate::history::interval_ms(target).unwrap_or(step);
            let target_preload =
                (PRELOAD_BARS as i64 * period).max(crate::backtest::runtime_replay::WARMUP_MS);
            let target_start = start_ts.saturating_sub(target_preload);
            let target_bars = ((end_ts - target_start) / period).max(1) as usize + 8;
            if let Ok(candles) = crate::market_store::load_candles_between(
                conn,
                symbol,
                target,
                target_start,
                end_ts,
                target_bars.max(64),
            ) {
                let converted: Vec<Bar> = candles
                    .into_iter()
                    .map(|candle| Bar {
                        open_time: candle.close_time - period + 1,
                        close_time: candle.close_time,
                        open: candle.open,
                        high: candle.high,
                        low: candle.low,
                        close: candle.close,
                        volume: candle.volume,
                    })
                    .collect();
                if !converted.is_empty() {
                    if strict_available_at {
                        let map = load_available_map(
                            conn,
                            "market_candles",
                            "close_time",
                            Some(target),
                            symbol,
                            target_start,
                            end_ts,
                        );
                        if !map.is_empty() {
                            if target == "4h" {
                                bar_4h_available.insert(symbol.clone(), map);
                            } else if target == "1d" {
                                bar_1d_available.insert(symbol.clone(), map);
                            }
                        }
                    }
                    map.insert(symbol.clone(), converted);
                }
            }
        }
        let mut points: Vec<FundingPoint> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT ts, rate FROM funding_history WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts",
        ) {
            if let Ok(rows) = stmt.query_map((symbol.as_str(), start_ts, end_ts), |row| {
                Ok(FundingPoint {
                    ts: row.get(0)?,
                    rate: row.get(1)?,
                })
            }) {
                points = rows.filter_map(Result::ok).collect();
            }
        }
        let funding_from_history = !points.is_empty();
        if points.is_empty() {
            points = crate::market_store::load_funding_points(conn, symbol, start_ts, end_ts)
                .into_iter()
                .map(|point| FundingPoint {
                    ts: point.ts,
                    rate: point.rate,
                })
                .collect();
        }
        if !points.is_empty() {
            if strict_available_at {
                let table = if funding_from_history {
                    "funding_history"
                } else {
                    "market_metrics"
                };
                let map = load_available_map(conn, table, "ts", None, symbol, start_ts, end_ts);
                if !map.is_empty() {
                    funding_available.insert(symbol.clone(), map);
                }
            }
            funding.insert(symbol.clone(), points);
        }
    }
    let mut open_interest: BTreeMap<String, Vec<OiPoint>> = BTreeMap::new();
    for symbol in symbols {
        let mut points: Vec<OiPoint> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT ts, value, change_pct FROM open_interest_history \
             WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts",
        ) {
            if let Ok(rows) = stmt.query_map((symbol.as_str(), start_ts, end_ts), |row| {
                Ok(OiPoint {
                    ts: row.get(0)?,
                    value: row.get(1)?,
                    change_pct: row.get(2)?,
                })
            }) {
                points = rows.filter_map(Result::ok).collect();
            }
        }
        if points.is_empty() {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT ts, open_interest, open_interest_change_pct FROM market_metrics \
                 WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts",
            ) {
                if let Ok(rows) = stmt.query_map((symbol.as_str(), start_ts, end_ts), |row| {
                    Ok(OiPoint {
                        ts: row.get(0)?,
                        value: row.get(1)?,
                        change_pct: row.get(2)?,
                    })
                }) {
                    points = rows.filter_map(Result::ok).collect();
                }
            }
        }
        let oi_from_history: bool = conn
            .query_row(
                "SELECT count(*) FROM open_interest_history WHERE symbol=?1 AND ts>=?2 AND ts<=?3",
                rusqlite::params![symbol.as_str(), start_ts, end_ts],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        points.retain(|point| point.value.is_finite() && point.value > 0.0);
        if !points.is_empty() {
            if strict_available_at {
                let table = if oi_from_history {
                    "open_interest_history"
                } else {
                    "market_metrics"
                };
                let map = load_available_map(conn, table, "ts", None, symbol, start_ts, end_ts);
                if !map.is_empty() {
                    open_interest_available.insert(symbol.clone(), map);
                }
            }
            open_interest.insert(symbol.clone(), points);
        }
    }
    let mut flow: BTreeMap<String, Vec<crate::backtest::data::FlowPoint>> = BTreeMap::new();
    for symbol in symbols {
        let points: Vec<crate::backtest::data::FlowPoint> =
            crate::market_store::load_flow(conn, symbol, timeframe, start_ts, end_ts)
                .into_iter()
                .map(
                    |(ts, buy_volume, sell_volume)| crate::backtest::data::FlowPoint {
                        ts,
                        buy_volume,
                        sell_volume,
                    },
                )
                .collect();
        if !points.is_empty() {
            if strict_available_at {
                let map = load_available_map(
                    conn,
                    "market_flow",
                    "close_time",
                    Some(timeframe),
                    symbol,
                    start_ts,
                    end_ts,
                );
                if !map.is_empty() {
                    flow_available.insert(symbol.clone(), map);
                }
            }
            flow.insert(symbol.clone(), points);
        }
    }
    let mut universe: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT as_of, symbol FROM universe_snapshots WHERE admitted=1 ORDER BY as_of, symbol",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }) {
            for (as_of, symbol) in rows.flatten() {
                // 表里 as_of 是秒（`signal_model::universe` 用 `crate::now()` 落库），Dataset 内部一律毫秒。
                // 不换算的话 `universe_at(as_of_ms)` 的区间查询永远命中最后一条：回测每根 bar 都在用
                // 「未来」的标的池（前视偏差），`validate` 里「历史 universe 是否覆盖回测起点」的守卫也恒为真。
                let as_of_ms = if as_of.abs() < 1_000_000_000_000 {
                    as_of * 1_000
                } else {
                    as_of
                };
                universe.entry(as_of_ms).or_default().push(symbol);
            }
        }
    }
    let meta = Dataset::build_meta("binance", timeframe, start_ts, end_ts, "market_candles");
    let mut dataset = Dataset::new(meta, bars)
        .with_periods(bars_4h, bars_1d)
        .with_funding(funding)
        .with_open_interest(open_interest)
        .with_flow(flow)
        .with_universe(universe);
    if strict_available_at {
        dataset = dataset.with_availability(
            bar_available,
            bar_4h_available,
            bar_1d_available,
            funding_available,
            open_interest_available,
            flow_available,
        );
    }
    Ok(dataset)
}

/// 按显式区间加载某个周期的 K 线，供路径模拟等需要跨月高频数据的场景使用。
///
/// 与 `load_dataset` 不同：不做「最近 N 根」截断，也不构造 4h/1d/资金费，
/// 只返回区间内的原始 bar。
pub(crate) fn load_bars_window(
    conn: &rusqlite::Connection,
    symbols: &[String],
    timeframe: &str,
    start_ts: i64,
    end_ts: i64,
) -> Result<Dataset, String> {
    let step = crate::history::interval_ms(timeframe)
        .ok_or_else(|| format!("不支持的周期: {timeframe}"))?;
    let mut bars = BTreeMap::new();
    for symbol in symbols {
        let expected = ((end_ts - start_ts) / step).max(1) as usize + 8;
        let candles = crate::market_store::load_candles_between(
            conn,
            symbol,
            timeframe,
            start_ts,
            end_ts,
            expected.max(64),
        )?;
        if candles.is_empty() {
            continue;
        }
        let converted: Vec<Bar> = candles
            .into_iter()
            .map(|candle| Bar {
                open_time: candle.close_time - step + 1,
                close_time: candle.close_time,
                open: candle.open,
                high: candle.high,
                low: candle.low,
                close: candle.close,
                volume: candle.volume,
            })
            .collect();
        bars.insert(symbol.clone(), converted);
    }
    if bars.is_empty() {
        return Err("所选区间没有任何 K 线".into());
    }
    Ok(Dataset::new(
        Dataset::build_meta("binance", timeframe, start_ts, end_ts, "market_candles"),
        bars,
    ))
}

fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn run_id_for(client: Option<&str>, prefix: &str, data_hash: &str) -> Result<String, ApiError> {
    if let Some(id) = client {
        if !valid_run_id(id) {
            return Err(bad("client_run_id 只能包含字母数字、短横线与下划线"));
        }
        return Ok(id.to_string());
    }
    Ok(format!(
        "{prefix}-{}-{}",
        crate::now_millis(),
        &data_hash[..8]
    ))
}

fn cancel_registry() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static CANCELLATIONS: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    CANCELLATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_cancel(id: &str) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = cancel_registry().lock() {
        map.insert(id.to_string(), flag.clone());
    }
    flag
}

fn unregister_cancel(id: &str) {
    if let Ok(mut map) = cancel_registry().lock() {
        map.remove(id);
    }
}

fn resolve_symbols(db: &Db, requested: &[String]) -> Result<Vec<String>, ApiError> {
    if !requested.is_empty() {
        return Ok(requested.to_vec());
    }
    let conn = db.lock();
    let mut stmt = conn
        .prepare("SELECT symbol FROM trading_symbols WHERE enabled=1 ORDER BY sort_order LIMIT 30")
        .map_err(internal)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(internal)?;
    let values: Vec<String> = rows.filter_map(Result::ok).collect();
    if values.is_empty() {
        return Err(bad("未提供 symbols，且默认标的池为空"));
    }
    Ok(values)
}

fn default_max_stop_margin_loss() -> f64 {
    100.0
}

fn config_from(request: &RunRequest, symbols: Vec<String>, risk_cfg: &Value) -> RunConfig {
    RunConfig {
        symbols,
        start_ts: request.start_ts,
        end_ts: request.end_ts,
        timeframe: request.timeframe.clone(),
        initial_equity: request.initial_equity,
        margin_pct: request.margin_pct,
        leverage: request.leverage,
        max_positions: request.max_positions,
        max_same_direction: request.max_same_direction,
        max_hold_bars: request.max_hold_bars,
        global_stop_pct: request.global_stop_pct,
        take_profit_pct: request.take_profit_pct,
        take_profit_rr: request.take_profit_rr,
        max_stop_margin_loss_pct: request.max_stop_margin_loss_pct,
        max_trade_risk_pct: request.max_trade_risk_pct.unwrap_or_else(|| {
            risk_cfg["max_trade_risk_pct"].as_f64().unwrap_or(0.0)
        }),
        max_portfolio_risk_pct: request.max_portfolio_risk_pct,
        max_daily_entries: request.max_daily_entries,
        liquidation_risk: crate::liquidation_risk::LiquidationRiskCfg::default(),
        symbol_cooldown_bars: request.symbol_cooldown_bars,
        min_signal_margin: request.min_signal_margin,
        min_expected_net_edge_bps: request.min_expected_net_edge_bps,
        trading_windows: Vec::new(),
        timezone_offset: 0,
        btc_trend_filter: request.btc_trend_filter,
        model_veto_threshold: 0.0,
        model_flat_veto: 0.0,
        flat_prob_path: None,
        meta_prob_path: None,
        meta_min_prob: 0.0,
        flat_size_alpha: 0.0,
        disabled_families: request.disabled_families.clone(),
        strict_available_at: request.strict_available_at,
        family_regime_weights: BTreeMap::new(),
        family_condition_weights: BTreeMap::new(),
        signal_snapshot_path: None,
        costs: request.costs.clone().unwrap_or_default(),
        execution: request.execution.clone().unwrap_or_default(),
        model_version: request.model_version.clone(),
        model_params: Default::default(),
        model_weights_path: None,
        entry_mode: request.entry_mode,
        allow_partial_universe: request.allow_partial_universe,
        decision_interval: request.decision_interval.max(1),
        signal_shift_bars: request.signal_shift_bars,
        exit: Default::default(),
        strategy: Default::default(),
        random_entry_runs: 0,
        random_entry_seed: 0,
        trials: request.trials.max(1),
        profit_hedge_enabled: request.profit_hedge_enabled,
        profit_hedge_trigger_ratio: request.profit_hedge_trigger_ratio,
        profit_hedge_ratio: request.profit_hedge_ratio,
        loss_hedge_enabled: request.loss_hedge_enabled,
        loss_hedge_trigger_ratio: request.loss_hedge_trigger_ratio,
        loss_hedge_ratio: request.loss_hedge_ratio,
        loss_hedge_stop_r: request.loss_hedge_stop_r,
    }
}

fn prepare(db: &Db, request: &RunRequest) -> Result<(Dataset, RunConfig), ApiError> {
    if request.end_ts <= request.start_ts {
        return Err(bad("end_ts 必须大于 start_ts"));
    }
    if !allowed_timeframes().contains(&request.timeframe.as_str()) {
        return Err(bad(format!("不支持的周期: {}", request.timeframe)));
    }
    if request.model_version != "nq-qxqy-1.0.0" {
        return Err(bad(format!(
            "当前只支持内置模型 nq-qxqy-1.0.0，收到 {}",
            request.model_version
        )));
    }
    for family in &request.disabled_families {
        if crate::entry_strategies::StrategyFamily::from_name(family).is_none() {
            return Err(bad(format!(
                "不支持的策略族: {family}（可选 momentum/breakout/mean_reversion/relative_value/carry/flow）"
            )));
        }
    }
    let symbols = resolve_symbols(db, &request.symbols)?;
    let risk_cfg = {
        let conn = db.lock();
        crate::settings_api::group_value_public(&conn, "risk")
    };
    let config = config_from(request, symbols.clone(), &risk_cfg);
    let mut dataset = {
        let conn = db.lock();
        load_dataset_with_causality(
            &conn,
            &symbols,
            &config.timeframe,
            config.start_ts,
            config.end_ts,
            config.strict_available_at,
        )
        .map_err(bad)?
    };
    attach_context(&mut dataset, db);
    Ok((dataset, config))
}

fn spawn_backtest<T, F>(db: Db, run_id: String, cancel: Arc<AtomicBool>, work: F)
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(&AtomicBool) -> Result<T, String> + Send + 'static,
{
    tokio::spawn(async move {
        let outcome = tokio::task::spawn_blocking(move || work(&cancel)).await;
        unregister_cancel(&run_id);
        let conn = db.lock();
        match outcome {
            Ok(Ok(value)) => match serde_json::to_string(&value) {
                Ok(json) => {
                    let _ = crate::backtest::store::finish(&conn, &run_id, &json);
                }
                Err(error) => {
                    let _ = crate::backtest::store::fail(
                        &conn,
                        &run_id,
                        &format!("回测结果序列化失败: {error}"),
                    );
                }
            },
            Ok(Err(error)) => {
                let _ = crate::backtest::store::fail(&conn, &run_id, &error);
            }
            Err(error) => {
                let _ = crate::backtest::store::fail(
                    &conn,
                    &run_id,
                    &format!("回测后台任务异常: {error}"),
                );
            }
        }
    });
}

async fn run(
    State(db): State<Db>,
    Json(request): Json<RunRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (dataset, config) = prepare(&db, &request)?;
    let data_hash = dataset.hash();
    let run_id = run_id_for(request.client_run_id.as_deref(), "bt", &data_hash)?;
    let config_json = serde_json::to_string(&config).map_err(internal)?;
    {
        let conn = db.lock();
        crate::backtest::store::insert_running(
            &conn,
            &run_id,
            &config_json,
            &data_hash,
            &config.model_version,
        )
        .map_err(internal)?;
    }
    let cancel = register_cancel(&run_id);
    spawn_backtest(db.clone(), run_id.clone(), cancel, move |cancel| {
        crate::backtest::run_with_cancel(&dataset, &config, cancel)
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"run_id": run_id, "status": "running"})),
    ))
}

#[derive(Debug, Deserialize)]
struct WalkForwardRequest {
    #[serde(flatten)]
    base: RunRequest,
    train_bars: usize,
    test_bars: usize,
    #[serde(default)]
    step_bars: Option<usize>,
    #[serde(default)]
    embargo_bars: usize,
    #[serde(default)]
    max_folds: Option<usize>,
    /// 训练段外层风控/成本参数选择（Walk-forward B）。
    #[serde(default)]
    select: Option<GridSpec>,
}

async fn walkforward(
    State(db): State<Db>,
    Json(request): Json<WalkForwardRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (dataset, config) = prepare(&db, &request.base)?;
    let wf = WalkForwardConfig {
        train_bars: request.train_bars,
        test_bars: request.test_bars,
        step_bars: request.step_bars,
        embargo_bars: request.embargo_bars,
        max_folds: request.max_folds,
        select: request.select,
    };
    let data_hash = dataset.hash();
    let run_id = run_id_for(request.base.client_run_id.as_deref(), "wf", &data_hash)?;
    let config_json =
        serde_json::to_string(&json!({"run": config, "walkforward": wf})).map_err(internal)?;
    {
        let conn = db.lock();
        crate::backtest::store::insert_running(
            &conn,
            &run_id,
            &config_json,
            &data_hash,
            &config.model_version,
        )
        .map_err(internal)?;
    }
    let cancel = register_cancel(&run_id);
    spawn_backtest(db.clone(), run_id.clone(), cancel, move |cancel| {
        crate::backtest::walkforward::run(&dataset, &config, &wf, cancel)
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"run_id": run_id, "status": "running"})),
    ))
}

#[derive(Debug, Deserialize)]
struct GridRequest {
    #[serde(flatten)]
    base: RunRequest,
    #[serde(default)]
    grid: GridSpec,
    #[serde(default = "default_max_combos")]
    max_combos: usize,
}

fn default_max_combos() -> usize {
    64
}

async fn grid(
    State(db): State<Db>,
    Json(request): Json<GridRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (dataset, config) = prepare(&db, &request.base)?;
    let data_hash = dataset.hash();
    let run_id = run_id_for(request.base.client_run_id.as_deref(), "grid", &data_hash)?;
    let grid_spec = request.grid;
    let max_combos = request.max_combos;
    let config_json =
        serde_json::to_string(&json!({"run": config, "grid": &grid_spec})).map_err(internal)?;
    {
        let conn = db.lock();
        crate::backtest::store::insert_running(
            &conn,
            &run_id,
            &config_json,
            &data_hash,
            &config.model_version,
        )
        .map_err(internal)?;
    }
    let cancel = register_cancel(&run_id);
    spawn_backtest(db.clone(), run_id.clone(), cancel, move |cancel| {
        crate::backtest::grid::run(&dataset, &config, &grid_spec, cancel, max_combos)
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"run_id": run_id, "status": "running"})),
    ))
}

#[derive(Debug, Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    limit: Option<usize>,
}

async fn list(
    State(db): State<Db>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let runs = crate::backtest::store::list(&conn, query.limit.unwrap_or(30)).map_err(internal)?;
    Ok(Json(json!({"runs": runs})))
}

async fn get_one(State(db): State<Db>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let run = crate::backtest::store::get(&conn, &id).map_err(internal)?;
    run.map(Json).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("回测 {id} 不存在")})),
        )
    })
}

async fn export(State(db): State<Db>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let conn = db.lock();
    let run = crate::backtest::store::get(&conn, &id).map_err(internal)?;
    let run = run.ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"detail": "回测不存在"}))))?;
    let trades = run["result"]["trades"]
        .as_array()
        .or_else(|| run["result"]["result"]["trades"].as_array())
        .cloned()
        .unwrap_or_default();
    let mut csv = String::from("symbol,side,entry_ts,exit_ts,entry,exit,qty,pnl,pnl_pct,roi_pct,fees,funding,bars,exit_reason,model_version\n");
    for trade in trades {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
            trade["symbol"].as_str().unwrap_or(""),
            trade["side"].as_str().unwrap_or(""),
            trade["entry_ts"].as_i64().unwrap_or(0),
            trade["exit_ts"].as_i64().unwrap_or(0),
            trade["entry"].as_f64().unwrap_or(0.0),
            trade["exit"].as_f64().unwrap_or(0.0),
            trade["qty"].as_f64().unwrap_or(0.0),
            trade["pnl"].as_f64().unwrap_or(0.0),
            trade["pnl_pct"].as_f64().unwrap_or(0.0),
            trade["roi_pct"].as_f64().unwrap_or(0.0),
            trade["fees"].as_f64().unwrap_or(0.0),
            trade["funding"].as_f64().unwrap_or(0.0),
            trade["bars"].as_u64().unwrap_or(0),
            trade["exit_reason"].as_str().unwrap_or(""),
            trade["model_version"].as_str().unwrap_or(""),
        ));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"backtest-{id}.csv\""),
        )
        .body(Body::from(csv))
        .map_err(|error| internal(error.to_string()))
}

async fn cancel(State(_db): State<Db>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let flag = {
        let map = cancel_registry()
            .lock()
            .map_err(|_| internal("取消注册表锁不可用"))?;
        map.get(&id).cloned()
    };
    let flag = flag.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("回测 {id} 不在运行中")})),
        )
    })?;
    flag.store(true, Ordering::Relaxed);
    Ok(Json(json!({"cancelled": true, "id": id})))
}

async fn datasets(State(db): State<Db>) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT interval, COUNT(DISTINCT symbol), MIN(close_time), MAX(close_time), COUNT(*) \
             FROM market_candles GROUP BY interval ORDER BY interval",
        )
        .map_err(internal)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(json!({
                "timeframe": row.get::<_, String>(0)?,
                "symbols": row.get::<_, i64>(1)?,
                "start_ts": row.get::<_, i64>(2)?,
                "end_ts": row.get::<_, i64>(3)?,
                "bars": row.get::<_, i64>(4)?,
            }))
        })
        .map_err(internal)?;
    let items: Vec<Value> = rows.filter_map(Result::ok).collect();
    Ok(Json(
        json!({"datasets": items, "model_versions": ["nq-qxqy-1.0.0"]}),
    ))
}

/// 让 clippy 知道时间单位常量被有意保留给后续 walk-forward。
const _: Duration = Duration::from_secs(1);

/// 给数据集挂上上下文历史读取器：回测帧按 `as_of` 取扩展输入（上下文历史 + 新闻）。
///
/// 一次性预取进内存：回测数据集在一次运行内不变，逐帧点查是每帧 `3 + 5 × 标的数`
/// 次 SQL，并行生成信号时还会争抢主连接锁。预取后逐帧零 SQL。
pub(crate) fn attach_context(dataset: &mut Dataset, db: &crate::db::Db) {
    let loader = crate::signal_model::context_history::DbContextLoader::new(db.conn.clone());
    // 只需回测窗口起点之前一个最大 TTL 的数据（macro 48h），再早的行 prune 已删、TTL 也不接受。
    let symbols: Vec<String> = dataset.bars.keys().cloned().collect();
    let prefetched = loader.prefetch(&symbols, dataset.meta.start_ts - 48 * 3_600_000);
    dataset.context_loader = Some(crate::backtest::data::ContextLoaderHandle::new(
        std::sync::Arc::new(prefetched),
    ));
}

#[cfg(test)]
mod causal_time_tests {
    use super::*;

    #[test]
    fn strict_available_at_blocks_future_published_events_loaded_from_db() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        crate::market_store::ensure_flow_table(&conn).unwrap();
        crate::backtest::import::ensure_metrics_tables(&conn).unwrap();
        let step = 3_600_000_i64;
        let start = 1_700_000_000_000_i64;
        let end = start + 4 * step;
        let symbol = "BTCUSDT";
        let insert_candle = |close_time: i64, close: f64, available_at: i64| {
            conn.execute(
                "INSERT INTO market_candles(symbol, interval, close_time, open, high, low, close, volume, \
                 source_ts, received_at, available_at) VALUES(?1,'1h',?2,?3,?3,?3,?3,10.0,?2,?4,?4)",
                rusqlite::params![symbol, close_time, close, available_at],
            )
            .unwrap();
        };
        let insert_flow = |close_time: i64, buy: f64, available_at: i64| {
            conn.execute(
                "INSERT INTO market_flow(symbol, interval, close_time, taker_buy_volume, taker_sell_volume, \
                 source_ts, received_at, available_at) VALUES(?1,'1h',?2,?3,1.0,?2,?4,?4)",
                rusqlite::params![symbol, close_time, buy, available_at],
            )
            .unwrap();
        };
        for index in 0..5 {
            let close_time = start + index * step;
            insert_candle(close_time, 100.0 + index as f64, close_time);
            insert_flow(close_time, 1.0 + index as f64, close_time);
            conn.execute(
                "INSERT INTO funding_history(symbol, ts, rate, source_ts, received_at, available_at) \
                 VALUES(?1, ?2, ?3, ?2, ?2, ?2)",
                rusqlite::params![symbol, close_time, 0.001 * (index + 1) as f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO open_interest_history(symbol, ts, value, change_pct, source_ts, received_at, available_at) \
                 VALUES(?1, ?2, ?3, 0.0, ?2, ?2, ?2)",
                rusqlite::params![symbol, close_time, 10.0 + index as f64],
            )
            .unwrap();
        }
        // 最后一根 K 线/funding/OI/flow 在 end 时点已存在，但到 end+step 才发布/可用。
        let future_available = end + step;
        let future_polluted_time = end;
        conn.execute(
            "UPDATE market_candles SET available_at=?1 WHERE symbol=?2 AND close_time=?3",
            rusqlite::params![future_available, symbol, future_polluted_time],
        )
        .unwrap();
        conn.execute(
            "UPDATE market_flow SET available_at=?1 WHERE symbol=?2 AND close_time=?3",
            rusqlite::params![future_available, symbol, future_polluted_time],
        )
        .unwrap();
        conn.execute(
            "UPDATE funding_history SET available_at=?1 WHERE symbol=?2 AND ts=?3",
            rusqlite::params![future_available, symbol, future_polluted_time],
        )
        .unwrap();
        conn.execute(
            "UPDATE open_interest_history SET available_at=?1 WHERE symbol=?2 AND ts=?3",
            rusqlite::params![future_available, symbol, future_polluted_time],
        )
        .unwrap();

        let symbols = vec![symbol.to_string()];
        let legacy = load_dataset_with_causality(&conn, &symbols, "1h", start, end, false).unwrap();
        assert!(legacy.bar_available_at.is_empty(), "关闭新字段时不得污染默认 dataset");
        let legacy_window = legacy.window(symbol, end, 10).unwrap();
        assert_eq!(legacy_window.len(), 5, "非严格模式保持既有的 5 根窗口");
        assert!(legacy.bar_at(symbol, end).is_some());
        assert!((legacy.funding_rate_at(symbol, end).unwrap() - 0.04).abs() < 1e-12);

        let strict = load_dataset_with_causality(&conn, &symbols, "1h", start, end, true).unwrap();
        assert!(!strict.bar_available_at.is_empty());
        let strict_window = strict.window(symbol, end, 10).unwrap();
        assert_eq!(
            strict_window.iter().map(|bar| bar.close_time).collect::<Vec<_>>(),
            vec![start, start + step, start + 2 * step, start + 3 * step],
            "未来 available_at 的 K 线不能进入 as_of=end 的特征窗口"
        );
        assert!(
            strict.bar_at(symbol, end).is_none(),
            "未来可用的 K 线不能在 as_of=end 时成交/计价"
        );
        assert!(
            (strict.funding_rate_at(symbol, end).unwrap() - 0.032).abs() < 1e-12,
            "未来可用的 funding 点不得被采用"
        );
        assert_eq!(
            strict.open_interest_at(symbol, end).unwrap().value,
            13.0,
            "未来可用的 OI 点不得被采用"
        );
        assert_eq!(
            strict.flow_point_at(symbol, end).unwrap().buy_volume,
            4.0,
            "未来可用的 flow 点不得被采用"
        );
        // 到达 available_at 之后恢复可用。
        let later_window = strict.window(symbol, future_available, 10).unwrap();
        assert_eq!(later_window.len(), 5);
        assert!(strict.bar_at(symbol, end).is_none(), "事件自身时间点仍不可成交");
        assert!((strict.funding_rate_at(symbol, future_available).unwrap() - 0.04).abs() < 1e-12);
        assert_eq!(strict.open_interest_at(symbol, future_available).unwrap().value, 14.0);
    }
}
