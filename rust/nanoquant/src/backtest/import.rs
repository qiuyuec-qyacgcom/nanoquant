//! Binance 历史归档导入：CSV / GZip / Zip。
//!
//! 支持 Binance Data Vision 的 klines 月包（Zip 内 CSV），
//! 只导入标准前 7 列：open_time, open, high, low, close, volume, close_time。
//! 非标准/损坏行直接跳过并计数，不把无效行写库。

use std::io::Read;
use std::path::Path;

use rusqlite::Connection;

use crate::backtest::data::Bar;

/// 解析 CSV 文本；表头与非数字行跳过。
pub fn parse_klines_csv(text: &str) -> Result<Vec<Bar>, String> {
    Ok(parse_klines_csv_with_flow(text)?
        .into_iter()
        .map(|(bar, _)| bar)
        .collect())
}

/// 解析 K 线 CSV，并附带主动买卖量 `(taker_buy_volume, taker_sell_volume)`。
///
/// Binance Data Vision 的 K 线归档带 `taker_buy_volume` 列（第 10 列）；
/// 缺失该列时 flow 为 None，不影响旧文件导入。
pub fn parse_klines_csv_with_flow(text: &str) -> Result<Vec<(Bar, Option<(f64, f64)>)>, String> {
    let mut bars = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("open_time") || line.starts_with("openTime") {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() < 7 {
            continue;
        }
        let (Ok(open_time), Ok(close_time)) = (fields[0].parse::<i64>(), fields[6].parse::<i64>())
        else {
            continue;
        };
        let (Ok(open), Ok(high), Ok(low), Ok(close), Ok(volume)) = (
            fields[1].parse::<f64>(),
            fields[2].parse::<f64>(),
            fields[3].parse::<f64>(),
            fields[4].parse::<f64>(),
            fields[5].parse::<f64>(),
        ) else {
            continue;
        };
        if close_time <= open_time
            || open <= 0.0
            || close <= 0.0
            || high < low
            || !(open.is_finite() && high.is_finite() && low.is_finite() && close.is_finite())
            || !volume.is_finite()
            || volume < 0.0
        {
            continue;
        }
        let flow = fields
            .get(9)
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|buy| buy.is_finite() && *buy >= 0.0 && volume > 0.0)
            .map(|buy| {
                let buy = buy.min(volume);
                (buy, (volume - buy).max(0.0))
            });
        bars.push((
            Bar {
                open_time,
                close_time,
                open,
                high,
                low,
                close,
                volume,
            },
            flow,
        ));
    }
    if bars.is_empty() {
        return Err("CSV 中没有可导入的 K 线".into());
    }
    Ok(bars)
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    let name = path.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".gz") {
        let mut decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(bytes));
        let mut text = String::new();
        decoder
            .read_to_string(&mut text)
            .map_err(|error| format!("解压 gzip 失败: {error}"))?;
        return Ok(text);
    }
    if name.ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|error| format!("打开 zip 失败: {error}"))?;
        for index in 0..archive.len() {
            let mut file = archive
                .by_index(index)
                .map_err(|error| format!("读取 zip 条目失败: {error}"))?;
            if !file.name().to_ascii_lowercase().ends_with(".csv") {
                continue;
            }
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|error| format!("读取 zip CSV 失败: {error}"))?;
            return Ok(text);
        }
        return Err("zip 中没有 CSV".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 导入到 `market_candles`；返回写入行数。
pub fn import_klines(
    conn: &Connection,
    symbol: &str,
    interval: &str,
    path: &Path,
) -> Result<usize, String> {
    if crate::history::interval_ms(interval).is_none() {
        return Err(format!("不支持的周期: {interval}"));
    }
    crate::market_store::ensure_table(conn)?;
    crate::market_store::ensure_flow_table(conn)?;
    let now_ms = crate::now_millis();
    let text = read_text(path)?;
    let bars = parse_klines_csv_with_flow(&text)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启导入事务失败: {error}"))?;
    let mut written = 0;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO market_candles(symbol, interval, close_time, open, high, low, close, volume, \
                 source_ts, received_at, available_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?3, ?9, ?3)",
            )
            .map_err(|error| format!("准备导入失败: {error}"))?;
        let mut flow_stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO market_flow(symbol, interval, close_time, taker_buy_volume, taker_sell_volume, \
                 source_ts, received_at, available_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?3, ?6, ?3)",
            )
            .map_err(|error| format!("准备导入主动买卖量失败: {error}"))?;
        for (bar, flow) in bars {
            stmt.execute(rusqlite::params![
                symbol,
                interval,
                bar.close_time,
                bar.open,
                bar.high,
                bar.low,
                bar.close,
                bar.volume,
                now_ms
            ])
            .map_err(|error| format!("写入导入行失败: {error}"))?;
            if let Some((buy, sell)) = flow {
                flow_stmt
                    .execute(rusqlite::params![
                        symbol,
                        interval,
                        bar.close_time,
                        buy,
                        sell,
                        now_ms
                    ])
                    .map_err(|error| format!("写入主动买卖量失败: {error}"))?;
            }
            written += 1;
        }
    }
    tx.commit()
        .map_err(|error| format!("提交导入失败: {error}"))?;
    Ok(written)
}

/// 创建独立历史表：funding/OI 不再依赖实时 market_metrics 的 NOT NULL 列。
pub fn ensure_metrics_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS funding_history(\
         symbol TEXT NOT NULL, ts INTEGER NOT NULL, rate REAL NOT NULL, \
         source_ts INTEGER, received_at INTEGER, available_at INTEGER, PRIMARY KEY(symbol, ts)); \
         CREATE TABLE IF NOT EXISTS open_interest_history(\
         symbol TEXT NOT NULL, ts INTEGER NOT NULL, value REAL NOT NULL, change_pct REAL NOT NULL, \
         source_ts INTEGER, received_at INTEGER, available_at INTEGER, \
         PRIMARY KEY(symbol, ts));",
    )
    .map_err(|error| format!("建表 funding_history/open_interest_history 失败: {error}"))?;
    crate::market_store::ensure_time_columns(conn)
}

/// 只解析 K 线数量，供 `--dry-run` 使用。
pub fn count_klines(path: &Path) -> Result<usize, String> {
    Ok(parse_klines_csv(&read_text(path)?)?.len())
}

/// 只解析 metrics 行数：在内存库跑同一导入流程，不触碰真实数据库。
pub fn count_metrics(path: &Path, kind: &str) -> Result<usize, String> {
    let conn = Connection::open_in_memory().map_err(|error| format!("创建临时库失败: {error}"))?;
    import_metrics(&conn, "__count__", kind, path)
}

/// 导入 Binance Data Vision `metrics` / `fundingRate` 归档。
/// `kind` 为 `funding` 或 `oi`；表头按常见列名自动识别。
pub fn import_metrics(
    conn: &Connection,
    symbol: &str,
    kind: &str,
    path: &Path,
) -> Result<usize, String> {
    ensure_metrics_tables(conn)?;
    let text = read_text(path)?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return Err("metrics CSV 为空".into());
    };
    let header: Vec<String> = first
        .split(',')
        .map(|field| field.trim().trim_matches('"').to_lowercase())
        .collect();
    let find = |names: &[&str]| -> Option<usize> {
        header
            .iter()
            .position(|field| names.contains(&field.as_str()))
    };
    let ts_index =
        find(&["calc_time", "calctime", "create_time", "timestamp", "time"]).unwrap_or(0);
    let value_names: &[&str] = if kind == "funding" {
        &["funding_rate", "fundingrate", "last_funding_rate"]
    } else {
        &["sum_open_interest", "open_interest", "openinterest"]
    };
    let value_index = find(value_names).unwrap_or(1);
    let change_index = find(&[
        "open_interest_change_pct",
        "sum_open_interest_change",
        "change_pct",
    ]);
    let rows: Vec<&str> = if header.iter().any(|field| field.parse::<i64>().is_ok()) {
        // 没有表头：第一行就是数据。
        std::iter::once(first).chain(lines).collect()
    } else {
        lines.collect()
    };
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启 metrics 导入事务失败: {error}"))?;
    let now_ms = crate::now_millis();
    let mut written = 0;
    {
        let mut funding = tx
            .prepare(
                "INSERT OR REPLACE INTO funding_history(symbol, ts, rate, source_ts, received_at, available_at) \
                 VALUES(?1, ?2, ?3, ?2, ?4, ?2)",
            )
            .map_err(|error| format!("准备 funding 导入失败: {error}"))?;
        let mut oi = tx
            .prepare(
                "INSERT OR REPLACE INTO open_interest_history(symbol, ts, value, change_pct, \
                 source_ts, received_at, available_at) VALUES(?1, ?2, ?3, ?4, ?2, ?5, ?2)",
            )
            .map_err(|error| format!("准备 OI 导入失败: {error}"))?;
        for line in rows {
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            if fields.len() <= ts_index || fields.len() <= value_index {
                continue;
            }
            let (Ok(mut ts), Ok(value)) = (
                fields[ts_index].parse::<i64>(),
                fields[value_index].parse::<f64>(),
            ) else {
                continue;
            };
            if !value.is_finite() {
                continue;
            }
            if ts.abs() < 1_000_000_000_000 {
                ts *= 1_000;
            }
            if kind == "funding" {
                funding
                    .execute(rusqlite::params![symbol, ts, value, now_ms])
                    .map_err(|error| format!("写入 funding 失败: {error}"))?;
            } else {
                let change = change_index
                    .filter(|index| fields.len() > *index)
                    .and_then(|index| fields[index].parse::<f64>().ok())
                    .filter(|value| value.is_finite())
                    .unwrap_or(0.0);
                oi.execute(rusqlite::params![symbol, ts, value, change, now_ms])
                    .map_err(|error| format!("写入 OI 失败: {error}"))?;
            }
            written += 1;
        }
    }
    tx.commit()
        .map_err(|error| format!("提交 metrics 导入失败: {error}"))?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binance_rows_and_skips_bad_lines() {
        let csv = "open_time,open,high,low,close,volume,close_time\n\
                   1000,100,101,99,100.5,10,2000\n\
                   bad,row\n\
                   3000,100,99,98,99,5,4000\n";
        let bars = parse_klines_csv(csv).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].close_time, 2000);
        assert_eq!(bars[1].close, 99.0);
    }

    #[test]
    fn rejects_empty_csv() {
        assert!(parse_klines_csv("open_time,open\n").is_err());
    }

    #[test]
    fn parses_taker_buy_volume_for_flow() {
        let csv = "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n\
                   1000,100,101,99,100.5,10,2000,1000,5,4,400,0\n";
        let rows = parse_klines_csv_with_flow(csv).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, Some((4.0, 6.0)));
    }

    #[test]
    fn imports_taker_flow_into_market_flow() {
        let dir = std::env::temp_dir().join(format!("nq-flow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("BTCUSDT-1h.csv");
        std::fs::write(
            &path,
            "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n\
             1000,100,101,99,100.5,10,2000,1000,5,4,400,0\n\
             2000,100,102,99,101.5,20,3000,2000,6,12,1200,0\n",
        )
        .unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let count = import_klines(&conn, "BTCUSDT", "1h", &path).unwrap();
        assert_eq!(count, 2);
        let flow = crate::market_store::load_flow(&conn, "BTCUSDT", "1h", 0, 4000);
        assert_eq!(flow, vec![(2000, 4.0, 6.0), (3000, 12.0, 8.0)]);
        let (source_ts, received_at, available_at): (i64, i64, i64) = conn
            .query_row(
                "SELECT source_ts, received_at, available_at FROM market_candles \
                 WHERE symbol='BTCUSDT' AND close_time=2000",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(source_ts, 2000);
        assert_eq!(available_at, 2000, "历史归档按交易所事件时间可用");
        assert!(received_at >= 2000, "received_at 记录本地入库时间");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_zip_csv_roundtrip() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("nq-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("klines.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("BTCUSDT-1h.csv", options).unwrap();
        writer
            .write_all(
                b"open_time,open,high,low,close,volume,close_time\n1000,100,101,99,100.5,10,2000\n",
            )
            .unwrap();
        writer.finish().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::market_store::ensure_table(&conn).unwrap();
        let count = import_klines(&conn, "BTCUSDT", "1h", &path).unwrap();
        assert_eq!(count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
