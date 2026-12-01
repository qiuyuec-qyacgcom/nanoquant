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
        let (Ok(open_time), Ok(close_time)) = (
            fields[0].parse::<i64>(),
            fields[6].parse::<i64>(),
        ) else {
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
        bars.push(Bar {
            open_time,
            close_time,
            open,
            high,
            low,
            close,
            volume,
        });
    }
    if bars.is_empty() {
        return Err("CSV 中没有可导入的 K 线".into());
    }
    Ok(bars)
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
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
    let text = read_text(path)?;
    let bars = parse_klines_csv(&text)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启导入事务失败: {error}"))?;
    let mut written = 0;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO market_candles(symbol, interval, close_time, open, high, low, close, volume) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|error| format!("准备导入失败: {error}"))?;
        for bar in bars {
            stmt.execute(rusqlite::params![
                symbol,
                interval,
                bar.close_time,
                bar.open,
                bar.high,
                bar.low,
                bar.close,
                bar.volume
            ])
            .map_err(|error| format!("写入导入行失败: {error}"))?;
            written += 1;
        }
    }
    tx.commit().map_err(|error| format!("提交导入失败: {error}"))?;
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
}