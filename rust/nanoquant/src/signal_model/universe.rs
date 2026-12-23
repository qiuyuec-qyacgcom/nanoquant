//! 全市场 universe 快照：把合约元数据、24h 成交额、点差与盘口深度固化成点时记录。
//!
//! 快照的 `as_of` 一律使用 UTC **秒**（与项目其它行情表一致），
//! 而 `FeatureFrame::as_of` 使用毫秒；两者在边界处转换，不混用。

use std::collections::HashMap;

use rusqlite::{params, Connection};
use serde_json::Value;

use crate::signal_model::policy::{admit, RejectReason, UniverseCandidate, UniversePolicy};

/// 一条 universe 快照记录。
#[derive(Debug, Clone, PartialEq)]
pub struct UniverseRow {
    pub symbol: String,
    /// 合约当前是否可交易。
    pub trading: bool,
    /// 截至 `as_of` 的上市天数；-1 表示上市日期未知。
    pub listing_age_days: i64,
    /// 24 小时成交额（USDT）；`None` = 行情缺失。
    pub quote_volume_24h: Option<f64>,
    /// 盘口点差（%）；`None` = 盘口缺失。
    pub spread_pct: Option<f64>,
    /// 盘口 ±1% 名义深度（USD）；`None` = 未采集或采集失败。
    pub depth_usd: Option<f64>,
    /// 是否进入 NQ-Godkiller 可交易 universe。
    pub admitted: bool,
    /// 全部拒绝原因，便于按原因聚合。
    pub reasons: Vec<RejectReason>,
}

fn is_usdt_perpetual(row: &Value) -> bool {
    matches!(
        row["contractType"].as_str(),
        Some("PERPETUAL") | Some("TRADIFI_PERPETUAL")
    ) && row["quoteAsset"] == "USDT"
}

/// 上市天数按 UTC 日差向下取整；日期缺失或非法返回 -1（未知）。
pub fn listing_age_days(row: &Value, as_of_sec: i64) -> i64 {
    let Some(onboard_ms) = row["onboardDate"].as_i64().filter(|value| *value > 0) else {
        return -1;
    };
    let onboard_sec = onboard_ms.div_euclid(1_000);
    as_of_sec
        .saturating_sub(onboard_sec)
        .div_euclid(86_400)
        .max(0)
}

/// 构建全市场快照。
///
/// 只保留 USDT 永续合约记录；停牌/退市合约也会写入，仅 `trading=false`，
/// 确保「不进入可交易集合」有据可查，而不是静默消失。
pub fn build_rows(
    contracts: &[Value],
    tickers: &HashMap<String, f64>,
    books: &HashMap<String, f64>,
    depths: &HashMap<String, Option<f64>>,
    policy: &UniversePolicy,
    as_of_sec: i64,
) -> Vec<UniverseRow> {
    contracts
        .iter()
        .filter_map(|row| {
            let symbol = row["symbol"].as_str()?;
            if !is_usdt_perpetual(row) {
                return None;
            }
            let trading = crate::symbols::valid_contract(row, symbol);
            let quote_volume_24h = tickers
                .get(symbol)
                .copied()
                .filter(|value| value.is_finite());
            let spread_pct = books.get(symbol).copied().filter(|value| value.is_finite());
            let depth_usd = depths
                .get(symbol)
                .copied()
                .flatten()
                .filter(|value| value.is_finite());
            let candidate = UniverseCandidate {
                symbol: symbol.to_string(),
                trading,
                listing_age_days: listing_age_days(row, as_of_sec),
                quote_volume_24h: quote_volume_24h.unwrap_or(f64::NAN),
                spread_pct: spread_pct.unwrap_or(f64::NAN),
                depth_usd: depth_usd.unwrap_or(f64::NAN),
            };
            let admission = admit(policy, &candidate);
            Some(UniverseRow {
                symbol: symbol.to_string(),
                trading,
                listing_age_days: candidate.listing_age_days,
                quote_volume_24h,
                spread_pct,
                depth_usd,
                admitted: admission.admitted(),
                reasons: admission.reasons,
            })
        })
        .collect()
}

/// 在调用方事务内覆盖写入同一 `as_of` 的快照。
pub fn persist(
    conn: &Connection,
    as_of_sec: i64,
    mode: &str,
    rows: &[UniverseRow],
) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM universe_snapshots WHERE as_of=?1 AND mode=?2",
        params![as_of_sec, mode],
    )
    .map_err(|error| format!("清理同刻 universe 快照失败: {error}"))?;
    let mut stmt = conn
        .prepare(
            "INSERT OR REPLACE INTO universe_snapshots(\
             as_of, mode, symbol, trading, listing_age_days, quote_volume_24h, spread_pct, \
             depth_usd, admitted, reject_reasons) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .map_err(|error| format!("准备 universe 快照写入失败: {error}"))?;
    for row in rows {
        let reasons = serde_json::to_string(&row.reasons)
            .map_err(|error| format!("序列化拒绝原因失败: {error}"))?;
        stmt.execute(params![
            as_of_sec,
            mode,
            row.symbol,
            row.trading,
            row.listing_age_days,
            row.quote_volume_24h,
            row.spread_pct,
            row.depth_usd,
            row.admitted,
            reasons
        ])
        .map_err(|error| format!("写入 universe 快照 {} 失败: {error}", row.symbol))?;
    }
    Ok(rows.len())
}

/// 清理过期快照；返回删除行数。
pub fn prune(conn: &Connection, before_sec: i64) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM universe_snapshots WHERE as_of < ?1",
        params![before_sec],
    )
    .map_err(|error| format!("清理过期 universe 快照失败: {error}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const AS_OF: i64 = 1_800_000_000;

    fn contract(symbol: &str, status: &str, age_days: i64) -> Value {
        json!({
            "symbol": symbol,
            "contractType": "PERPETUAL",
            "status": status,
            "quoteAsset": "USDT",
            "onboardDate": (AS_OF - age_days * 86_400) * 1_000,
        })
    }

    #[test]
    fn listing_age_uses_utc_day_difference_and_handles_missing_onboard() {
        let row = contract("BTCUSDT", "TRADING", 30);
        assert_eq!(listing_age_days(&row, AS_OF), 30);
        assert_eq!(listing_age_days(&row, AS_OF + 86_400), 31);
        assert_eq!(listing_age_days(&json!({"symbol": "X"}), AS_OF), -1);
        // 上线时间未来一天，按日差 -1 处理，同样夹到 0 以上。
        assert_eq!(listing_age_days(&row, AS_OF - 86_400), 29);
    }

    #[test]
    fn two_hundred_symbol_fixture_covers_admission_rules() {
        let mut contracts = Vec::new();
        let mut tickers = HashMap::new();
        let mut books = HashMap::new();
        let mut depths = HashMap::new();
        for index in 0..170 {
            let symbol = format!("OK{index}USDT");
            contracts.push(contract(&symbol, "TRADING", 365));
            tickers.insert(symbol.clone(), 100_000_000.0);
            books.insert(symbol.clone(), 0.015);
            depths.insert(symbol, Some(1_000_000.0));
        }
        for index in 0..10 {
            let symbol = format!("NEW{index}USDT");
            contracts.push(contract(&symbol, "TRADING", 10));
            tickers.insert(symbol.clone(), 100_000_000.0);
            books.insert(symbol.clone(), 0.015);
            depths.insert(symbol, Some(1_000_000.0));
        }
        for index in 0..10 {
            let symbol = format!("THIN{index}USDT");
            contracts.push(contract(&symbol, "TRADING", 365));
            tickers.insert(symbol.clone(), 100_000.0);
            books.insert(symbol.clone(), 0.015);
            depths.insert(symbol, Some(1_000_000.0));
        }
        for index in 0..5 {
            let symbol = format!("BREAK{index}USDT");
            contracts.push(contract(&symbol, "SETTLING", 365));
            tickers.insert(symbol.clone(), 100_000_000.0);
            books.insert(symbol.clone(), 0.015);
            depths.insert(symbol, Some(1_000_000.0));
        }
        for index in 0..5 {
            let symbol = format!("NODATA{index}USDT");
            contracts.push(contract(&symbol, "TRADING", 365));
        }
        // 非 USDT 永续不应进入快照。
        contracts.push(json!({
            "symbol": "BTCUSDC",
            "contractType": "PERPETUAL",
            "status": "TRADING",
            "quoteAsset": "USDC",
            "onboardDate": (AS_OF - 86_400 * 365) * 1_000,
        }));

        let rows = build_rows(
            &contracts,
            &tickers,
            &books,
            &depths,
            &UniversePolicy::default(),
            AS_OF,
        );
        assert_eq!(rows.len(), 200, "只统计 USDT 永续");
        assert_eq!(rows.iter().filter(|row| row.trading).count(), 195);
        assert_eq!(rows.iter().filter(|row| row.admitted).count(), 170);
        let new = rows.iter().find(|row| row.symbol == "NEW0USDT").unwrap();
        assert_eq!(new.reasons, vec![RejectReason::NewListing]);
        let thin = rows.iter().find(|row| row.symbol == "THIN0USDT").unwrap();
        assert_eq!(thin.reasons, vec![RejectReason::LowVolume]);
        let suspended = rows.iter().find(|row| row.symbol == "BREAK0USDT").unwrap();
        assert!(!suspended.trading);
        assert_eq!(suspended.reasons, vec![RejectReason::NotTrading]);
        let missing = rows.iter().find(|row| row.symbol == "NODATA0USDT").unwrap();
        assert_eq!(
            missing.reasons,
            vec![
                RejectReason::LowVolume,
                RejectReason::WideSpread,
                RejectReason::ThinDepth
            ]
        );
        assert!(missing.depth_usd.is_none(), "缺失深度不得写 0");
    }

    #[test]
    fn persist_overwrites_same_as_of_and_prune_removes_old_rows() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        let rows = build_rows(
            &[contract("BTCUSDT", "TRADING", 365)],
            &HashMap::from([("BTCUSDT".to_string(), 1e8)]),
            &HashMap::from([("BTCUSDT".to_string(), 1.5)]),
            &HashMap::new(),
            &UniversePolicy {
                min_depth_usd: 0.0,
                ..UniversePolicy::default()
            },
            AS_OF,
        );
        persist(&conn, AS_OF, "live", &rows).unwrap();
        persist(&conn, AS_OF, "live", &rows).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM universe_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(prune(&conn, AS_OF + 1).unwrap(), 1);
    }
}

#[cfg(test)]
mod legacy_schema_tests {
    use super::*;

    #[test]
    fn legacy_universe_table_gets_spread_pct_column_and_persists() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧口径建的表：没有 spread_pct（只有历史列）。
        conn.execute_batch(
            "CREATE TABLE universe_snapshots(\
             id INTEGER PRIMARY KEY, as_of INTEGER NOT NULL, mode TEXT NOT NULL, symbol TEXT NOT NULL, \
             trading INTEGER NOT NULL, listing_age_days INTEGER, quote_volume_24h REAL, \
             depth_usd REAL, admitted INTEGER NOT NULL, \
             reject_reasons TEXT NOT NULL DEFAULT '[]', UNIQUE(as_of, mode, symbol));",
        )
        .unwrap();
        // 模拟启动迁移链的补列步骤（ensure_signal_model 的 CREATE IF NOT EXISTS 不会补列）。
        crate::schema::ensure_signal_model(&conn).unwrap();
        assert!(
            crate::schema::column_exists(&conn, "universe_snapshots", "spread_pct").unwrap(),
            "旧表必须补齐 spread_pct 列"
        );
        let row = UniverseRow {
            symbol: "ETHUSDT".into(),
            trading: true,
            listing_age_days: 200,
            quote_volume_24h: Some(1e8),
            spread_pct: Some(0.02),
            depth_usd: Some(1_000_000.0),
            admitted: true,
            reasons: vec![],
        };
        let written = persist(&conn, 1_700_000_000, "demo", &[row]).unwrap();
        assert_eq!(written, 1, "补列后写入快照必须成功");
        let got: f64 = conn
            .query_row(
                "SELECT spread_pct FROM universe_snapshots WHERE symbol='ETHUSDT'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!((got - 0.02).abs() < 1e-12);
        // 幂等：再跑一次迁移链不报错。
        crate::schema::ensure_signal_model(&conn).unwrap();
    }
}
