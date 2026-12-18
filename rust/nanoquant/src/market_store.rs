//! 行情留存：把引擎每轮已经拉到的收盘 K 线落库，供离线回放与复盘回看。
//!
//! 本模块只做存取，不含任何业务判断；取数频率由调用方决定。
use rusqlite::{params, Connection};

use crate::history::FundingPoint;
use crate::providers::{CandleSnapshot, MarketSnapshot};

pub(crate) const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS market_candles(\
    symbol TEXT NOT NULL,\
    interval TEXT NOT NULL,\
    close_time INTEGER NOT NULL,\
    open FLOAT NOT NULL,\
    high FLOAT NOT NULL,\
    low FLOAT NOT NULL,\
    close FLOAT NOT NULL,\
    volume FLOAT NOT NULL,\
    source_ts INTEGER,\
    received_at INTEGER,\
    available_at INTEGER,\
    PRIMARY KEY(symbol, interval, close_time)\
)";

/// 主动买卖量：来自 Binance K 线归档的 taker_buy_volume 列，供回测计算 flow 因子。
pub(crate) const CREATE_FLOW_TABLE: &str = "CREATE TABLE IF NOT EXISTS market_flow(\
    symbol TEXT NOT NULL,\
    interval TEXT NOT NULL,\
    close_time INTEGER NOT NULL,\
    taker_buy_volume FLOAT NOT NULL,\
    taker_sell_volume FLOAT NOT NULL,\
    source_ts INTEGER,\
    received_at INTEGER,\
    available_at INTEGER,\
    PRIMARY KEY(symbol, interval, close_time)\
)";

/// 资金费/OI/盘口快照：每轮引擎已经拿到的市场状态，供离线回放与复盘。
pub(crate) const CREATE_METRICS_TABLE: &str = "CREATE TABLE IF NOT EXISTS market_metrics(\
    symbol TEXT NOT NULL,\
    ts INTEGER NOT NULL,\
    funding_rate FLOAT NOT NULL,\
    open_interest FLOAT NOT NULL,\
    open_interest_change_pct FLOAT NOT NULL,\
    bid FLOAT NOT NULL,\
    ask FLOAT NOT NULL,\
    spread_bps FLOAT NOT NULL,\
    source_ts INTEGER,\
    received_at INTEGER,\
    available_at INTEGER,\
    PRIMARY KEY(symbol, ts)\
)";

/// O8：为行情/资金费/OI/flow/信号表补齐事件时间语义列（旧库可空兼容）。
pub(crate) fn ensure_time_columns(conn: &Connection) -> Result<(), String> {
    for table in [
        "market_candles",
        "market_metrics",
        "market_flow",
        "funding_history",
        "open_interest_history",
        "signals",
    ] {
        let exists: bool = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![table],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        if !exists {
            continue;
        }
        for column in ["source_ts", "received_at", "available_at"] {
            if crate::db::column_exists(conn, table, column) {
                continue;
            }
            conn.execute_batch(&format!(
                "ALTER TABLE \"{table}\" ADD COLUMN \"{column}\" INTEGER"
            ))
            .map_err(|e| format!("补列 {table}.{column} 失败: {e}"))?;
        }
    }
    Ok(())
}

pub(crate) fn ensure_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(CREATE_TABLE)
        .map_err(|e| format!("建表 market_candles 失败: {e}"))?;
    ensure_time_columns(conn)?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS ix_market_candles_symbol_interval \
         ON market_candles(symbol, interval, close_time)",
    )
    .map_err(|e| format!("建索引 market_candles 失败: {e}"))?;
    Ok(())
}

/// 主动买卖量表：旧库不存在时按需创建，不影响实时行情写入。
pub(crate) fn ensure_flow_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(CREATE_FLOW_TABLE)
        .map_err(|e| format!("建表 market_flow 失败: {e}"))?;
    ensure_time_columns(conn)?;
    Ok(())
}

/// 读回某个标的的主动买卖量，按 close_time 升序；表缺失时返回空。
pub(crate) fn load_flow(
    conn: &Connection,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
) -> Vec<(i64, f64, f64)> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT close_time, taker_buy_volume, taker_sell_volume FROM market_flow \
         WHERE symbol=?1 AND interval=?2 AND close_time>=?3 AND close_time<=?4 \
         ORDER BY close_time ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![symbol, interval, start_ms, end_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, f64>(1)?,
            row.get::<_, f64>(2)?,
        ))
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok)
        .filter(|(_, buy, sell)| buy.is_finite() && sell.is_finite() && *buy >= 0.0 && *sell >= 0.0)
        .collect()
}

pub(crate) fn ensure_metrics_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(CREATE_METRICS_TABLE)
        .map_err(|e| format!("建表 market_metrics 失败: {e}"))?;
    ensure_time_columns(conn)?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS ix_market_metrics_symbol_ts \
         ON market_metrics(symbol, ts)",
    )
    .map_err(|e| format!("建索引 market_metrics 失败: {e}"))?;
    Ok(())
}

/// 写入一轮资金费/OI/盘口快照；同一 (symbol, ts) 覆盖写，保持幂等。
pub(crate) fn upsert_metrics(
    conn: &Connection,
    markets: &[MarketSnapshot],
    ts_ms: i64,
) -> Result<usize, String> {
    ensure_metrics_table(conn)?;
    let now_ms = crate::now_millis();
    let mut stmt = conn
        .prepare(
            "INSERT INTO market_metrics(symbol, ts, funding_rate, open_interest, \
             open_interest_change_pct, bid, ask, spread_bps, source_ts, received_at, available_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?2,?9,?9) \
             ON CONFLICT(symbol, ts) DO UPDATE SET \
               funding_rate=excluded.funding_rate, open_interest=excluded.open_interest, \
               open_interest_change_pct=excluded.open_interest_change_pct, \
               bid=excluded.bid, ask=excluded.ask, spread_bps=excluded.spread_bps, \
               source_ts=excluded.source_ts, received_at=excluded.received_at, \
               available_at=excluded.available_at",
        )
        .map_err(|e| format!("准备写入资金费快照失败: {e}"))?;
    for market in markets {
        stmt.execute(params![
            market.symbol,
            ts_ms,
            market.funding_rate,
            market.open_interest,
            market.open_interest_change_pct,
            market.bid,
            market.ask,
            market.spread_bps,
            now_ms,
        ])
        .map_err(|e| format!("写入 {} 资金费快照失败: {e}", market.symbol))?;
    }
    Ok(markets.len())
}

/// 读回资金费率快照，转成回测引擎使用的结算点（按 ts 升序）。
///
/// 旧库没有该表时返回空，不影响回测；调用方会回退静态资金费率。
pub(crate) fn load_funding_points(
    conn: &Connection,
    symbol: &str,
    start_ms: i64,
    end_ms: i64,
) -> Vec<FundingPoint> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT ts, funding_rate FROM market_metrics \
         WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![symbol, start_ms, end_ms], |row| {
        Ok(FundingPoint {
            ts: row.get(0)?,
            rate: row.get(1)?,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok)
        .filter(|point| point.rate.is_finite())
        .collect()
}

/// 写入一轮快照里的新 K 线，返回新增行数。
///
/// 只插入 close_time 大于该标的已存最大值的 bar：盘中每轮重写 250 根历史
/// 会把写事务和 WAL 提交拖长，是 `persist` 尾延迟的主要来源。
pub(crate) fn upsert_candles(
    conn: &Connection,
    interval: &str,
    markets: &[MarketSnapshot],
) -> Result<usize, String> {
    // 幂等 DDL：测试夹具与迁移前的老库都不必额外改表结构。
    ensure_table(conn)?;
    let now_ms = crate::now_millis();
    let mut last_stmt = conn
        .prepare(
            "SELECT COALESCE(MAX(close_time), 0) FROM market_candles \
             WHERE symbol=?1 AND interval=?2",
        )
        .map_err(|e| format!("准备读取行情水位失败: {e}"))?;
    let mut stmt = conn
        .prepare(
            "INSERT INTO market_candles(symbol, interval, close_time, open, high, low, close, volume, \
             source_ts, received_at, available_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?3,?9,?9) \
             ON CONFLICT(symbol, interval, close_time) DO UPDATE SET \
               open=excluded.open, high=excluded.high, low=excluded.low, \
               close=excluded.close, volume=excluded.volume, \
               source_ts=excluded.source_ts, received_at=excluded.received_at, \
               available_at=excluded.available_at",
        )
        .map_err(|e| format!("准备写入行情失败: {e}"))?;
    let mut written = 0usize;
    for market in markets {
        let last_close: i64 = last_stmt
            .query_row(params![market.symbol, interval], |row| row.get(0))
            .map_err(|e| format!("读取 {} 行情水位失败: {e}", market.symbol))?;
        for candle in market
            .candles
            .iter()
            .filter(|candle| candle.close_time > last_close)
        {
            stmt.execute(params![
                market.symbol,
                interval,
                candle.close_time,
                candle.open,
                candle.high,
                candle.low,
                candle.close,
                candle.volume,
                now_ms,
            ])
            .map_err(|e| format!("写入 {} 行情失败: {e}", market.symbol))?;
            written += 1;
        }
    }
    Ok(written)
}

/// 读回某个标的某个周期的 K 线，按 close_time 升序，最多 `limit` 根。
pub(crate) fn load_candles(
    conn: &Connection,
    symbol: &str,
    interval: &str,
    limit: usize,
) -> Result<Vec<CandleSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT close_time, open, high, low, close, volume FROM market_candles \
             WHERE symbol=?1 AND interval=?2 ORDER BY close_time DESC LIMIT ?3",
        )
        .map_err(|e| format!("准备读取行情失败: {e}"))?;
    let rows = stmt
        .query_map(params![symbol, interval, limit as i64], |r| {
            Ok(CandleSnapshot {
                close_time: r.get(0)?,
                open: r.get(1)?,
                high: r.get(2)?,
                low: r.get(3)?,
                close: r.get(4)?,
                volume: r.get(5)?,
            })
        })
        .map_err(|e| format!("读取行情失败: {e}"))?;
    let mut out: Vec<CandleSnapshot> = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析行情失败: {e}"))?;
    out.reverse();
    Ok(out)
}

/// 读回某个标的在指定区间内的 K 线，按 close_time 升序，最多 `limit` 根。
///
/// 与 `load_candles` 的区别：不是「最近 N 根」，而是严格按区间取，
/// 5m 这类高频周期跨 45 天会超过 20000 根，必须用区间查询。
pub(crate) fn load_candles_between(
    conn: &Connection,
    symbol: &str,
    interval: &str,
    start_ts: i64,
    end_ts: i64,
    limit: usize,
) -> Result<Vec<CandleSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT close_time, open, high, low, close, volume FROM market_candles \
             WHERE symbol=?1 AND interval=?2 AND close_time>=?3 AND close_time<=?4 \
             ORDER BY close_time ASC LIMIT ?5",
        )
        .map_err(|e| format!("准备读取行情失败: {e}"))?;
    let rows = stmt
        .query_map(
            params![symbol, interval, start_ts, end_ts, limit as i64],
            |r| {
                Ok(CandleSnapshot {
                    close_time: r.get(0)?,
                    open: r.get(1)?,
                    high: r.get(2)?,
                    low: r.get(3)?,
                    close: r.get(4)?,
                    volume: r.get(5)?,
                })
            },
        )
        .map_err(|e| format!("读取行情失败: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析行情失败: {e}"))
}

/// 读回某个标的后于指定收盘时间的 K 线，按 close_time 升序，最多 `limit` 根。
/// 影子回测必须从信号之后的第一根开始，不能只取“最新 N 根”，否则窗口会错位。
pub(crate) fn load_candles_after(
    conn: &Connection,
    symbol: &str,
    interval: &str,
    after_close_time: i64,
    limit: usize,
) -> Result<Vec<CandleSnapshot>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT close_time, open, high, low, close, volume FROM market_candles \
             WHERE symbol=?1 AND interval=?2 AND close_time>?3 \
             ORDER BY close_time ASC LIMIT ?4",
        )
        .map_err(|e| format!("准备读取后续行情失败: {e}"))?;
    let rows = stmt
        .query_map(
            params![symbol, interval, after_close_time, limit as i64],
            |r| {
                Ok(CandleSnapshot {
                    close_time: r.get(0)?,
                    open: r.get(1)?,
                    high: r.get(2)?,
                    low: r.get(3)?,
                    close: r.get(4)?,
                    volume: r.get(5)?,
                })
            },
        )
        .map_err(|e| format!("读取后续行情失败: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析后续行情失败: {e}"))
}

/// 删除早于 `cutoff_ms` 的行，返回删除行数（K 线与资金费快照合计）。
pub(crate) fn purge_before(conn: &Connection, cutoff_ms: i64) -> Result<usize, String> {
    ensure_table(conn)?;
    ensure_metrics_table(conn)?;
    conn.execute(
        "DELETE FROM market_candles WHERE close_time < ?1",
        params![cutoff_ms],
    )
    .map_err(|e| format!("清理过期行情失败: {e}"))?;
    let candles = conn.changes() as usize;
    conn.execute(
        "DELETE FROM market_metrics WHERE ts < ?1",
        params![cutoff_ms],
    )
    .map_err(|e| format!("清理过期资金费快照失败: {e}"))?;
    Ok(candles + conn.changes() as usize)
}

/// 本地 K 线至少保留一个 regime 分析窗口；1d 周期下 `keep_days=30` 只有 30 根，
/// 低于 `MIN_BARS_FOR_REGIME + 1`，会把 regime 分析饿死。用户配置的保留期只增不减。
pub(crate) fn effective_keep_days(keep_days: i64, timeframe: &str) -> i64 {
    if keep_days <= 0 {
        return keep_days;
    }
    let interval_ms = crate::history::interval_ms(timeframe).unwrap_or(3_600_000) as f64;
    let min_bars = (crate::regime::MIN_BARS_FOR_REGIME + 1) as f64;
    let required_days = (min_bars * interval_ms / 86_400_000.0).ceil() as i64 + 1;
    keep_days.max(required_days.max(1))
}

/// 行情保留期清理任务：每 6 小时一次，删掉超过 `data.keep_days` 的行。
pub(crate) fn spawn_retention_task(
    db: crate::db::Db,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.changed() => return,
                _ = tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)) => {}
            }
            let keep_days = db
                .setting("data")
                .ok()
                .flatten()
                .and_then(|value| value["keep_days"].as_i64())
                .unwrap_or(30);
            let timeframe = db
                .setting("strategy")
                .ok()
                .flatten()
                .and_then(|value| value["timeframe"].as_str().map(str::to_string))
                .unwrap_or_else(|| "1h".to_string());
            let keep_days = effective_keep_days(keep_days, &timeframe);
            if keep_days <= 0 {
                continue;
            }
            let cutoff = crate::now() * 1000 - keep_days * 24 * 3600 * 1000;
            if let Ok(conn) = db.conn.lock() {
                if let Err(error) = purge_before(&conn, cutoff) {
                    tracing::warn!(%error, "清理过期行情失败");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{CandleSnapshot, MarketSnapshot};

    fn conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_table(&conn).unwrap();
        conn
    }

    fn candle(close_time: i64, close: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time,
            open: close - 0.5,
            high: close + 0.5,
            low: close - 1.0,
            close,
            volume: 10.0,
        }
    }

    fn market(symbol: &str, candles: Vec<CandleSnapshot>) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.to_string(),
            mark_price: 100.0,
            timestamp: 1_700_000_000,
            quote_volume: 1_000_000.0,
            funding_rate: 0.0,
            open_interest: 0.0,
            open_interest_change_pct: 0.0,
            bid: 100.0,
            ask: 100.01,
            spread_bps: 1.0,
            candles,
            ..Default::default()
        }
    }

    #[test]
    fn upsert_candles_is_idempotent_by_close_time() {
        let conn = conn();
        let market = market("BTCUSDT", vec![candle(1_700_000_059_999, 100.0)]);
        upsert_candles(&conn, "15m", std::slice::from_ref(&market)).unwrap();
        upsert_candles(&conn, "15m", std::slice::from_ref(&market)).unwrap();
        let (rows, close): (i64, f64) = conn
            .query_row(
                "SELECT COUNT(*), MAX(close) FROM market_candles WHERE symbol='BTCUSDT'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rows, 1, "同一根 K 线重复写入必须幂等");
        assert_eq!(close, 100.0);
    }

    #[test]
    fn upsert_candles_skips_bars_already_on_disk() {
        let conn = conn();
        let first = market("BTCUSDT", vec![candle(1_000, 100.0)]);
        assert_eq!(
            upsert_candles(&conn, "15m", std::slice::from_ref(&first)).unwrap(),
            1
        );
        assert_eq!(
            upsert_candles(&conn, "15m", std::slice::from_ref(&first)).unwrap(),
            0,
            "已存在的 bar 不应每轮重写"
        );

        let newer = market("BTCUSDT", vec![candle(2_000, 101.0), candle(3_000, 102.0)]);
        assert_eq!(
            upsert_candles(&conn, "15m", &[newer]).unwrap(),
            2,
            "只写入新增的收盘 bar"
        );
    }

    #[test]
    fn load_candles_returns_ascending_close_time() {
        let conn = conn();
        let bars = vec![
            candle(1_700_000_059_999, 101.0),
            candle(1_700_000_119_999, 100.0),
        ];
        upsert_candles(&conn, "15m", std::slice::from_ref(&market("ETHUSDT", bars))).unwrap();
        let loaded = load_candles(&conn, "ETHUSDT", "15m", 10).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(
            loaded[0].close_time < loaded[1].close_time,
            "必须按时间升序"
        );
    }

    #[test]
    fn load_candles_after_starts_at_first_bar_after_timestamp() {
        let conn = conn();
        let bars = vec![
            candle(1_000, 100.0),
            candle(2_000, 101.0),
            candle(3_000, 102.0),
            candle(4_000, 103.0),
        ];
        upsert_candles(&conn, "1h", std::slice::from_ref(&market("BTCUSDT", bars))).unwrap();
        let loaded = load_candles_after(&conn, "BTCUSDT", "1h", 1_500, 2).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].close_time, 2_000, "必须从信号后的第一根开始");
        assert_eq!(loaded[1].close_time, 3_000);
    }

    #[test]
    fn purge_before_removes_only_expired_rows() {
        let conn = conn();
        let old = market("BTCUSDT", vec![candle(1_000, 100.0)]);
        let fresh = market("BTCUSDT", vec![candle(2_000_000_000_000, 101.0)]);
        upsert_candles(&conn, "15m", &[old, fresh]).unwrap();
        let removed = purge_before(&conn, 1_000_000_000_000).unwrap();
        assert_eq!(removed, 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM market_candles", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1, "未过期的行必须留下");
    }

    #[test]
    fn one_day_timeframe_keeps_at_least_one_regime_window() {
        assert_eq!(
            effective_keep_days(30, "1d"),
            32,
            "30 根日线不够 regime 所需的 31 根，必须自动兜底到 32 天"
        );
        assert_eq!(effective_keep_days(30, "1h"), 30, "短周期不放大保留期");
        assert_eq!(
            effective_keep_days(0, "1d"),
            0,
            "0 表示永久保留，不能被改写"
        );
        assert_eq!(
            effective_keep_days(90, "1d"),
            90,
            "用户配置大于兜底值时保留"
        );
    }

    #[test]
    fn purge_before_respects_keep_days_cutoff() {
        let conn = conn();
        let market = market("BTCUSDT", vec![candle(1_000, 100.0)]);
        upsert_candles(&conn, "15m", std::slice::from_ref(&market)).unwrap();
        let cutoff = crate::now() * 1000 - 3 * 24 * 3600 * 1000;
        assert_eq!(
            purge_before(&conn, cutoff).unwrap(),
            1,
            "超期数据必须被清掉"
        );
    }

    #[test]
    fn upsert_metrics_is_idempotent_by_timestamp() {
        let conn = conn();
        let mut market = market("BTCUSDT", Vec::new());
        market.funding_rate = 0.0002;
        market.open_interest = 123_456.0;
        market.spread_bps = 1.5;
        upsert_metrics(&conn, std::slice::from_ref(&market), 1_700_000_000_000).unwrap();
        upsert_metrics(&conn, std::slice::from_ref(&market), 1_700_000_000_000).unwrap();

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM market_metrics", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "同一时点重复写入必须幂等");
        let points = load_funding_points(&conn, "BTCUSDT", 0, i64::MAX);
        assert_eq!(points.len(), 1);
        assert!((points[0].rate - 0.0002).abs() < 1e-12);
    }

    #[test]
    fn load_funding_points_filters_window_and_orders_ascending() {
        let conn = conn();
        let mut market = market("ETHUSDT", Vec::new());
        for (ts, rate) in [(3_000_i64, 0.0003), (1_000, 0.0001), (2_000, 0.0002)] {
            market.funding_rate = rate;
            upsert_metrics(&conn, std::slice::from_ref(&market), ts).unwrap();
        }

        let points = load_funding_points(&conn, "ETHUSDT", 1_000, 2_000);
        assert_eq!(
            points.iter().map(|point| point.ts).collect::<Vec<_>>(),
            vec![1_000, 2_000],
            "必须按时间升序且只保留窗口内"
        );
        assert!((points[1].rate - 0.0002).abs() < 1e-12);
    }

    #[test]
    fn purge_before_removes_expired_metrics_too() {
        let conn = conn();
        let market = market("BTCUSDT", Vec::new());
        upsert_metrics(&conn, std::slice::from_ref(&market), 1_000).unwrap();
        upsert_metrics(&conn, std::slice::from_ref(&market), 2_000_000_000_000).unwrap();

        assert_eq!(purge_before(&conn, 1_000_000_000_000).unwrap(), 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM market_metrics", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1, "未过期的资金费快照必须留下");
    }
}
