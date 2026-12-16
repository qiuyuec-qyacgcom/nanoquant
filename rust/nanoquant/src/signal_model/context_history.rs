//! 上下文历史：把实盘用到的订单流、清算、宏观与盘口墙按时间落库，
//! 回测帧按 `as_of` 取回，使模型在实盘与回测两条路径上看到同一份上下文。
//!
//! - 新闻已在 `news_messages` 里，不重复落库；这里只存内存态上下文。
//! - 记录的是「实盘当时实际用到的值」。回放按各类有效期取舍，与实盘的新鲜度口径一致：
//!   过期即视为缺失，不做插值。
//! - 落库有节流：同一 `(kind, symbol)` 两次写入至少间隔 `min_spacing_ms`；
//!   内容未变时按 `heartbeat_ms` 补一条心跳，保证回放在有效期内仍能取到。

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use nanoquant_model_sdk::FootprintLevel;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::providers::MarketSnapshot;
use crate::signal_model::extras::FrameExtras;

/// 恐惧贪婪指数（市场级）。
pub const KIND_FEAR_GREED: &str = "fear_greed";
/// 日频宏观（市场级）。
pub const KIND_MACRO: &str = "macro";
/// 清算流是否已连接（市场级）。
pub const KIND_LIQUIDATION_READY: &str = "liquidation_ready";
/// 标的级外部上下文：多空比、主动买卖比、基差、买卖盘大单墙。
pub const KIND_SYMBOL_CONTEXT: &str = "symbol_context";
/// 标的级真实清算统计（5m/15m）。
pub const KIND_LIQUIDATION: &str = "liquidation";
/// 标的级当日清算密集区。
pub const KIND_LIQUIDATION_CLUSTER: &str = "liquidation_cluster";
/// 标的级订单流：主动买卖差（USD）与 VPIN。
pub const KIND_FLOW: &str = "flow";
/// 标的级 footprint 前几档。
pub const KIND_FOOTPRINT: &str = "footprint";

/// 全部类别（测试与诊断用）。
#[cfg(test)]
pub const KINDS: [&str; 8] = [
    KIND_FEAR_GREED,
    KIND_MACRO,
    KIND_LIQUIDATION_READY,
    KIND_SYMBOL_CONTEXT,
    KIND_LIQUIDATION,
    KIND_LIQUIDATION_CLUSTER,
    KIND_FLOW,
    KIND_FOOTPRINT,
];

/// 市场级记录使用的 symbol 占位。
pub const MARKET_SYMBOL: &str = "__market__";
/// 历史保留时长：30 天。
pub const RETENTION_MS: i64 = 30 * 86_400_000;
/// 新闻窗口与最低重要度；与多策略评估的 `news_event` 默认配置一致。
pub const DEFAULT_NEWS_WINDOW_MIN: i64 = 120;
pub const DEFAULT_NEWS_MIN_IMPORTANCE: i64 = 2;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

/// 回放时各类的有效时长：超过即视为缺失。
pub fn ttl_ms(kind: &str) -> i64 {
    match kind {
        KIND_FEAR_GREED => 2 * HOUR_MS,
        KIND_MACRO => 48 * HOUR_MS,
        KIND_LIQUIDATION_READY => HOUR_MS,
        KIND_SYMBOL_CONTEXT => 10 * MINUTE_MS,
        KIND_LIQUIDATION | KIND_LIQUIDATION_CLUSTER | KIND_FLOW | KIND_FOOTPRINT => 5 * MINUTE_MS,
        _ => 0,
    }
}

/// 内容未变时的补写间隔（心跳）。
pub fn heartbeat_ms(kind: &str) -> i64 {
    match kind {
        KIND_FEAR_GREED => 30 * MINUTE_MS,
        KIND_MACRO => 6 * HOUR_MS,
        KIND_LIQUIDATION_READY => 10 * MINUTE_MS,
        KIND_SYMBOL_CONTEXT => 5 * MINUTE_MS,
        KIND_LIQUIDATION | KIND_LIQUIDATION_CLUSTER => 2 * MINUTE_MS,
        KIND_FLOW | KIND_FOOTPRINT => MINUTE_MS,
        _ => MINUTE_MS,
    }
}

/// 同一 `(kind, symbol)` 两次写入的最小间隔。
pub fn min_spacing_ms(_kind: &str) -> i64 {
    MINUTE_MS
}

/// 一条上下文快照。`payload` 的键就是 `FrameExtras` 的键（footprint 例外，键为 `levels`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub kind: &'static str,
    pub symbol: String,
    pub as_of_ms: i64,
    pub payload: Value,
}

fn object(entries: Vec<(&str, Option<f64>)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        if let Some(value) = value.filter(|value| value.is_finite()) {
            map.insert(key.to_string(), json!(value));
        }
    }
    Value::Object(map)
}

/// 读取实盘内存态，产出可落库的快照。新闻不在其中（已在 `news_messages`）。
pub fn live_snapshots(markets: &[MarketSnapshot], now_ms: i64) -> Vec<Snapshot> {
    let mut out = Vec::new();
    if let Some(value) = crate::market_context::fear_greed(now_ms) {
        out.push(Snapshot {
            kind: KIND_FEAR_GREED,
            symbol: MARKET_SYMBOL.to_string(),
            as_of_ms: now_ms,
            payload: object(vec![("fear_greed", Some(value.value))]),
        });
    }
    if let Some(macro_context) = crate::market_context::macro_snapshot(now_ms) {
        out.push(Snapshot {
            kind: KIND_MACRO,
            symbol: MARKET_SYMBOL.to_string(),
            as_of_ms: now_ms,
            payload: object(vec![
                (
                    "stablecoin_change_7d_pct",
                    macro_context.stablecoin_change_7d_pct,
                ),
                ("btc_mvrv", macro_context.btc_mvrv),
                ("dxy_change_5d_pct", macro_context.dxy_change_5d_pct),
                ("us10y_change_bp", macro_context.us10y_change_bp),
                ("vix", macro_context.vix),
            ]),
        });
    }
    out.push(Snapshot {
        kind: KIND_LIQUIDATION_READY,
        symbol: MARKET_SYMBOL.to_string(),
        as_of_ms: now_ms,
        payload: object(vec![(
            "liquidation_ready",
            Some(if crate::market_context::liquidation_ready() {
                1.0
            } else {
                0.0
            }),
        )]),
    });
    for market in markets {
        let symbol = market.symbol.as_str();
        let external = crate::market_context::symbol_snapshot(symbol, now_ms);
        if external.updated_ms > 0 {
            out.push(Snapshot {
                kind: KIND_SYMBOL_CONTEXT,
                symbol: symbol.to_string(),
                as_of_ms: now_ms,
                payload: object(vec![
                    ("global_long_short_ratio", external.global_long_short_ratio),
                    ("taker_buy_sell_ratio", external.taker_buy_sell_ratio),
                    (
                        "taker_buy_sell_ratio_fast",
                        external.taker_buy_sell_ratio_fast,
                    ),
                    ("basis_pct", external.basis_pct),
                    ("bid_wall_usd", external.bid_wall_usd),
                    ("bid_wall_distance_pct", external.bid_wall_distance_pct),
                    ("bid_wall_ratio", external.bid_wall_ratio),
                    ("ask_wall_usd", external.ask_wall_usd),
                    ("ask_wall_distance_pct", external.ask_wall_distance_pct),
                    ("ask_wall_ratio", external.ask_wall_ratio),
                ]),
            });
        }
        let liquidation = crate::market_context::liquidation_stats(symbol, now_ms);
        if liquidation.count_15m > 0 {
            out.push(Snapshot {
                kind: KIND_LIQUIDATION,
                symbol: symbol.to_string(),
                as_of_ms: now_ms,
                payload: object(vec![
                    ("liq_long_usd_5m", Some(liquidation.long_usd_5m)),
                    ("liq_short_usd_5m", Some(liquidation.short_usd_5m)),
                    ("liq_long_usd_15m", Some(liquidation.long_usd_15m)),
                    ("liq_short_usd_15m", Some(liquidation.short_usd_15m)),
                    ("liq_count_15m", Some(liquidation.count_15m as f64)),
                    ("liq_last_ts_ms", Some(liquidation.last_ts_ms as f64)),
                ]),
            });
        }
        let (above, below) =
            crate::market_context::liquidation_clusters(symbol, now_ms, market.mark_price);
        if above.is_some() || below.is_some() {
            out.push(Snapshot {
                kind: KIND_LIQUIDATION_CLUSTER,
                symbol: symbol.to_string(),
                as_of_ms: now_ms,
                payload: object(vec![
                    ("liq_cluster_above_pct", above.map(|item| item.distance_pct)),
                    ("liq_cluster_above_usd", above.map(|item| item.usd)),
                    ("liq_cluster_below_pct", below.map(|item| item.distance_pct)),
                    ("liq_cluster_below_usd", below.map(|item| item.usd)),
                ]),
            });
        }
        let flow = vec![
            ("taker_delta_usd", crate::book_stream::taker_delta(symbol)),
            ("vpin", crate::book_stream::vpin(symbol)),
        ];
        if flow.iter().any(|(_, value)| value.is_some()) {
            out.push(Snapshot {
                kind: KIND_FLOW,
                symbol: symbol.to_string(),
                as_of_ms: now_ms,
                payload: object(flow),
            });
        }
        let levels = crate::book_stream::footprint(symbol, 5);
        if !levels.is_empty() {
            out.push(Snapshot {
                kind: KIND_FOOTPRINT,
                symbol: symbol.to_string(),
                as_of_ms: now_ms,
                payload: json!({
                    "levels": levels
                        .iter()
                        .map(|level| json!({
                            "price": level.price,
                            "buy_usd": level.buy_usd,
                            "sell_usd": level.sell_usd,
                        }))
                        .collect::<Vec<_>>()
                }),
            });
        }
    }
    out
}

/// 把一条快照写进扩展输入；未知键照写，由模型侧按键名读取（未知键不会被消费）。
pub fn add_snapshot(extras: &mut FrameExtras, snapshot: &Snapshot) {
    if snapshot.kind == KIND_FOOTPRINT {
        let levels = snapshot
            .payload
            .get("levels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(FootprintLevel {
                            price: item.get("price")?.as_f64()?,
                            buy_usd: item.get("buy_usd")?.as_f64()?,
                            sell_usd: item.get("sell_usd")?.as_f64()?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        extras.set_footprint(&snapshot.symbol, levels);
        return;
    }
    let Some(object) = snapshot.payload.as_object() else {
        return;
    };
    for (key, value) in object {
        let Some(number) = value.as_f64() else {
            continue;
        };
        if snapshot.symbol == MARKET_SYMBOL {
            extras.set_market(key, Some(number));
        } else {
            extras.set_symbol(&snapshot.symbol, key, Some(number));
        }
    }
}

/// 落库：带节流与心跳。返回实际写入的行数。
pub fn record_snapshots(conn: &Connection, snapshots: &[Snapshot]) -> Result<usize, String> {
    if snapshots.is_empty() {
        return Ok(0);
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启上下文历史事务失败: {error}"))?;
    let mut written = 0usize;
    for snapshot in snapshots {
        let payload = serde_json::to_string(&snapshot.payload)
            .map_err(|error| format!("序列化上下文快照失败: {error}"))?;
        let latest: Option<(i64, String)> = tx
            .query_row(
                "SELECT as_of_ms, payload FROM context_history \
                 WHERE kind=?1 AND symbol=?2 ORDER BY as_of_ms DESC LIMIT 1",
                params![snapshot.kind, snapshot.symbol],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("读取上下文历史失败: {error}"))?;
        if let Some((last_ts, last_payload)) = latest {
            let gap = snapshot.as_of_ms - last_ts;
            if gap < min_spacing_ms(snapshot.kind) {
                continue;
            }
            if last_payload == payload && gap < heartbeat_ms(snapshot.kind) {
                continue;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO context_history(kind, symbol, as_of_ms, payload) \
             VALUES(?1, ?2, ?3, ?4)",
            params![snapshot.kind, snapshot.symbol, snapshot.as_of_ms, payload],
        )
        .map_err(|error| format!("写入上下文历史失败: {error}"))?;
        written += 1;
    }
    tx.commit()
        .map_err(|error| format!("提交上下文历史失败: {error}"))?;
    Ok(written)
}

/// 采集实盘上下文并落库，同时按天清理过期记录。
pub fn record_live(
    conn: &Connection,
    markets: &[MarketSnapshot],
    now_ms: i64,
) -> Result<usize, String> {
    let written = record_snapshots(conn, &live_snapshots(markets, now_ms))?;
    prune(conn, now_ms)?;
    Ok(written)
}

/// 删除超过保留期的记录；每天最多执行一次。
pub fn prune(conn: &Connection, now_ms: i64) -> Result<usize, String> {
    let day = now_ms.div_euclid(86_400_000).to_string();
    let last: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='context_history.prune_day'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取清理标记失败: {error}"))?;
    if last.as_deref() == Some(day.as_str()) {
        return Ok(0);
    }
    let removed = conn
        .execute(
            "DELETE FROM context_history WHERE as_of_ms < ?1",
            params![now_ms - RETENTION_MS],
        )
        .map_err(|error| format!("清理上下文历史失败: {error}"))?;
    conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES('context_history.prune_day', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        params![day, now_ms / 1000],
    )
    .map_err(|error| format!("写入清理标记失败: {error}"))?;
    Ok(removed)
}

fn latest_payload(conn: &Connection, kind: &str, symbol: &str, as_of_ms: i64) -> Option<Value> {
    let ttl = ttl_ms(kind);
    if ttl <= 0 {
        return None;
    }
    // prepare_cached：回测与训练导出逐样本调用时复用已编译语句。
    let mut stmt = conn
        .prepare_cached(
            "SELECT payload FROM context_history \
             WHERE kind=?1 AND symbol=?2 AND as_of_ms<=?3 AND as_of_ms>=?4 \
             ORDER BY as_of_ms DESC LIMIT 1",
        )
        .ok()?;
    let text: Option<String> = stmt
        .query_row(params![kind, symbol, as_of_ms, as_of_ms - ttl], |row| row.get(0))
        .optional()
        .ok()
        .flatten();
    text.and_then(|text| serde_json::from_str(&text).ok())
}

/// 把新闻信号写进扩展输入。
pub fn add_news(
    extras: &mut FrameExtras,
    rows: &[crate::news::NewsRow],
    symbols: &[String],
    as_of_ms: i64,
    window_min: i64,
    min_importance: i64,
) {
    for (symbol, signal) in
        crate::news::signals_from_rows(rows, symbols, as_of_ms, window_min, min_importance)
    {
        let sign = if signal.side == "long" { 1.0 } else { -1.0 };
        extras.set_symbol(&symbol, "news_score", Some(sign * signal.score.abs()));
        extras.set_symbol(&symbol, "news_importance", Some(signal.importance as f64));
        extras.set_symbol(&symbol, "news_count", Some(signal.count as f64));
    }
}

/// 按 `as_of` 取回上下文并写成扩展输入；任何读取失败都退化为缺失。
pub trait ContextLoader: Send + Sync {
    /// 上下文历史（不含新闻）。
    fn context_at(&self, symbols: &[String], as_of_ms: i64) -> FrameExtras;

    /// 一次性取 `[start_ms, end_ms]` 内的新闻行，供批量按 `as_of` 聚合。
    fn news_rows(&self, start_ms: i64, end_ms: i64) -> Vec<crate::news::NewsRow>;

    /// 按 `as_of` 取上下文历史与新闻。
    fn extras_at(
        &self,
        symbols: &[String],
        as_of_ms: i64,
        news_window_min: i64,
        news_min_importance: i64,
    ) -> FrameExtras {
        let mut extras = self.context_at(symbols, as_of_ms);
        let rows = self.news_rows(as_of_ms - news_window_min.max(1) * 60_000, as_of_ms);
        add_news(
            &mut extras,
            &rows,
            symbols,
            as_of_ms,
            news_window_min,
            news_min_importance,
        );
        extras
    }

    /// 上下文历史的指纹；用于回测信号缓存键，避免历史变化后命中旧缓存。
    fn fingerprint(&self) -> String;
}

/// 按 `as_of` 收集一轮上下文快照。`lookup(kind, symbol, as_of_ms)` 负责取最新一条。
///
/// 数据库版与内存版共用这段逻辑，保证两条路径看到的键与取舍完全一致。
fn collect_snapshots(
    symbols: &[String],
    as_of_ms: i64,
    mut lookup: impl FnMut(&str, &str, i64) -> Option<Value>,
) -> FrameExtras {
    let mut extras = FrameExtras::new();
    for kind in [KIND_FEAR_GREED, KIND_MACRO, KIND_LIQUIDATION_READY] {
        if let Some(payload) = lookup(kind, MARKET_SYMBOL, as_of_ms) {
            add_snapshot(
                &mut extras,
                &Snapshot {
                    kind,
                    symbol: MARKET_SYMBOL.to_string(),
                    as_of_ms,
                    payload,
                },
            );
        }
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for symbol in symbols {
        if !seen.insert(symbol.as_str()) {
            continue;
        }
        for kind in [
            KIND_SYMBOL_CONTEXT,
            KIND_LIQUIDATION,
            KIND_LIQUIDATION_CLUSTER,
            KIND_FLOW,
            KIND_FOOTPRINT,
        ] {
            if let Some(payload) = lookup(kind, symbol, as_of_ms) {
                add_snapshot(
                    &mut extras,
                    &Snapshot {
                        kind,
                        symbol: symbol.clone(),
                        as_of_ms,
                        payload,
                    },
                );
            }
        }
    }
    extras
}

/// 基于主库 `context_history` 与 `news_messages` 的读取器。
pub struct DbContextLoader {
    conn: Arc<Mutex<Connection>>,
}

impl DbContextLoader {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    /// 一次性把 `symbols` 相关的上下文与新闻读进内存，供回测逐帧无锁读取。
    ///
    /// 回测数据集在一次运行内不变，逐帧点查 `context_history` 是每帧
    /// `3 + 5 × 标的数` 次查询，并行生成信号时还会争抢主连接锁。
    pub fn prefetch(
        &self,
        symbols: &[String],
        since_ms: i64,
    ) -> MemoryContextLoader {
        let mut snapshots: BTreeMap<(String, String), Vec<(i64, Value)>> = BTreeMap::new();
        let mut news = Vec::new();
        // 只取回测标的与市场级记录：其余标的的上下文这一轮根本不会被查到。
        let wanted: HashSet<&str> = symbols
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(MARKET_SYMBOL))
            .collect();
        if let Ok(conn) = self.conn.lock() {
            // 取更早的边界：宁可多读也不会漏掉 TTL 窗口内的行。prune 正常运行时
            // 更早的行已被删除，多读的成本接近零。
            let floor = since_ms.min(crate::now_millis() - RETENTION_MS);
            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT kind, symbol, as_of_ms, payload FROM context_history \
                 WHERE as_of_ms >= ?1 ORDER BY kind, symbol, as_of_ms",
            ) {
                let rows = stmt.query_map(params![floor], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                });
                if let Ok(rows) = rows {
                    for (kind, symbol, as_of_ms, payload) in rows.flatten() {
                        if !wanted.contains(symbol.as_str()) {
                            continue;
                        }
                        let Ok(payload) = serde_json::from_str::<Value>(&payload) else {
                            continue;
                        };
                        snapshots
                            .entry((kind, symbol))
                            .or_default()
                            .push((as_of_ms, payload));
                    }
                }
            }
            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT ts, sentiment, importance, symbols FROM news_messages \
                 WHERE ts>=?1 AND sentiment IN ('up','down') ORDER BY ts",
            ) {
                let rows = stmt.query_map(params![floor], |row| {
                    Ok(crate::news::NewsRow {
                        ts: row.get(0)?,
                        sentiment: row.get(1)?,
                        importance: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        symbols: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    })
                });
                if let Ok(rows) = rows {
                    news = rows.flatten().collect();
                }
            }
        }
        let fingerprint = format!("mem:{}|{}", snapshots.values().map(Vec::len).sum::<usize>(), news.len());
        MemoryContextLoader {
            snapshots,
            news,
            fingerprint,
        }
    }
}

/// 纯内存的上下文读取器：回测装载数据集时一次性预取，逐帧零 SQL、无锁。
pub struct MemoryContextLoader {
    snapshots: BTreeMap<(String, String), Vec<(i64, Value)>>,
    news: Vec<crate::news::NewsRow>,
    fingerprint: String,
}

impl MemoryContextLoader {
    /// 与仓库版 `latest_payload` 同口径：取 `as_of_ms` 之前最近一条，且不早于 `as_of_ms - ttl`。
    fn latest_payload(&self, kind: &str, symbol: &str, as_of_ms: i64) -> Option<Value> {
        let ttl = ttl_ms(kind);
        if ttl <= 0 {
            return None;
        }
        let rows = self
            .snapshots
            .get(&(kind.to_string(), symbol.to_string()))?;
        // 按 as_of_ms 升序写入：二分找最后一个 <= as_of_ms 的位置。
        let index = rows.partition_point(|(ts, _)| *ts <= as_of_ms);
        let (ts, payload) = rows[..index].last()?;
        (*ts >= as_of_ms - ttl).then(|| payload.clone())
    }
}

impl ContextLoader for MemoryContextLoader {
    fn context_at(&self, symbols: &[String], as_of_ms: i64) -> FrameExtras {
        collect_snapshots(symbols, as_of_ms, |kind, symbol, as_of| {
            self.latest_payload(kind, symbol, as_of)
        })
    }

    fn news_rows(&self, start_ms: i64, end_ms: i64) -> Vec<crate::news::NewsRow> {
        self.news
            .iter()
            .filter(|row| row.ts >= start_ms && row.ts <= end_ms)
            .cloned()
            .collect()
    }

    fn fingerprint(&self) -> String {
        self.fingerprint.clone()
    }
}

impl ContextLoader for DbContextLoader {
    fn context_at(&self, symbols: &[String], as_of_ms: i64) -> FrameExtras {
        let Ok(conn) = self.conn.lock() else {
            return FrameExtras::new();
        };
        collect_snapshots(symbols, as_of_ms, |kind, symbol, as_of| {
            latest_payload(&conn, kind, symbol, as_of)
        })
    }

    fn news_rows(&self, start_ms: i64, end_ms: i64) -> Vec<crate::news::NewsRow> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT ts, sentiment, importance, symbols FROM news_messages \
             WHERE ts>=?1 AND ts<=?2 AND sentiment IN ('up','down') ORDER BY ts",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![start_ms, end_ms], |row| {
            Ok(crate::news::NewsRow {
                ts: row.get(0)?,
                sentiment: row.get(1)?,
                importance: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                symbols: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    fn fingerprint(&self) -> String {
        let Ok(conn) = self.conn.lock() else {
            return "unavailable".to_string();
        };
        // 用最大 rowid：O(1) 查找，回测逐帧调用也不会扫表。
        let context: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM context_history",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let news: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM news_messages",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        format!("ctx:{context}|news:{news}")
    }
}

/// 同步结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct SyncReport {
    /// 复制（或 dry-run 时统计）的上下文历史行数。
    pub context_rows: usize,
    /// 复制（或 dry-run 时统计）的新闻行数。
    pub news_rows: usize,
    /// 在目标库新建的表。
    pub tables_created: Vec<String>,
    pub dry_run: bool,
}

/// 把主库的上下文历史与新闻同步到目标库（训练库）。
///
/// - 目标库必须已存在；不新建文件，也不在目标库跑主库迁移。
/// - 目标缺表时按源库的建表语句创建，索引同理。
/// - 写入用 `INSERT OR REPLACE`，重复执行幂等；`dry_run` 只统计不写入。
pub fn sync_to(
    conn: &Connection,
    target_path: &str,
    range: Option<(i64, i64)>,
    dry_run: bool,
) -> Result<SyncReport, String> {
    conn.execute("ATTACH DATABASE ?1 AS target", params![target_path])
        .map_err(|error| format!("挂载目标库失败: {error}"))?;
    let result = (|| -> Result<SyncReport, String> {
        let mut report = SyncReport {
            dry_run,
            ..SyncReport::default()
        };
        for (table, time_column) in [("context_history", "as_of_ms"), ("news_messages", "ts")] {
            let ddl: Option<String> = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("读取源库表结构失败: {error}"))?;
            let Some(ddl) = ddl else {
                return Err(format!(
                    "源库缺少 {table} 表；主库需先迁移到最新表结构（启动一次引擎，或本命令加 --migrate）"
                ));
            };
            if !dry_run {
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM target.sqlite_master WHERE type='table' AND name=?1)",
                        params![table],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("检查目标库表失败: {error}"))?;
                if !exists {
                    let create =
                        ddl.replacen("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS target.", 1);
                    conn.execute_batch(&create)
                        .map_err(|error| format!("在目标库建表 {table} 失败: {error}"))?;
                    report.tables_created.push(table.to_string());
                }
                let index_sqls: Vec<String> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name=?1 AND sql IS NOT NULL",
                        )
                        .map_err(|error| format!("读取源库索引失败: {error}"))?;
                    let rows = stmt
                        .query_map(params![table], |row| row.get::<_, String>(0))
                        .map_err(|error| format!("读取源库索引失败: {error}"))?;
                    rows.flatten().collect()
                };
                for sql in index_sqls {
                    let sql = sql
                        .replacen(
                            "CREATE UNIQUE INDEX ",
                            "CREATE UNIQUE INDEX IF NOT EXISTS target.",
                            1,
                        )
                        .replacen("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS target.", 1)
                        .replacen(
                            &format!(" ON {table} "),
                            &format!(" ON target.{table} "),
                            1,
                        );
                    conn.execute_batch(&sql)
                        .map_err(|error| format!("在目标库建索引失败: {error}"))?;
                }
            }
            let (where_clause, bounds) = match range {
                Some((since, until)) => (
                    format!(" WHERE {time_column}>=?1 AND {time_column}<=?2"),
                    vec![since, until],
                ),
                None => (String::new(), Vec::new()),
            };
            let count: usize = if dry_run {
                let sql = format!("SELECT COUNT(*) FROM main.{table}{where_clause}");
                conn.query_row(&sql, rusqlite::params_from_iter(bounds.iter()), |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| format!("统计 {table} 失败: {error}"))? as usize
            } else {
                let sql = format!(
                    "INSERT OR REPLACE INTO target.{table} SELECT * FROM main.{table}{where_clause}"
                );
                conn.execute(&sql, rusqlite::params_from_iter(bounds.iter()))
                    .map_err(|error| format!("同步 {table} 失败: {error}"))?
            };
            if table == "context_history" {
                report.context_rows = count;
            } else {
                report.news_rows = count;
            }
        }
        Ok(report)
    })();
    let _ = conn.execute("DETACH DATABASE target", []);
    result
}

/// 各类在库里的行数与最新时间。
pub fn stats(conn: &Connection) -> BTreeMap<String, (i64, i64)> {
    let mut out = BTreeMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT kind, COUNT(*), COALESCE(MAX(as_of_ms), 0) FROM context_history GROUP BY kind",
    ) else {
        return out;
    };
    if let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    }) {
        for row in rows.flatten() {
            out.insert(row.0, (row.1, row.2));
        }
    }
    out
}

/// 上下文历史与新闻的存量概览（`ops context-stats` 用）；表不存在时返回空。
pub fn overview(conn: &Connection) -> serde_json::Value {
    let mut kinds = serde_json::Map::new();
    for (kind, (rows, latest)) in stats(conn) {
        let earliest: i64 = conn
            .query_row(
                "SELECT COALESCE(MIN(as_of_ms), 0) FROM context_history WHERE kind=?1",
                params![kind],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let symbols: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT symbol) FROM context_history WHERE kind=?1",
                params![kind],
                |row| row.get(0),
            )
            .unwrap_or(0);
        kinds.insert(
            kind,
            serde_json::json!({"rows": rows, "earliest_ms": earliest, "latest_ms": latest, "symbols": symbols}),
        );
    }
    let news: (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MIN(ts), 0), COALESCE(MAX(ts), 0) FROM news_messages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap_or((0, 0, 0));
    serde_json::json!({
        "context_history": kinds,
        "news_messages": {"rows": news.0, "earliest_ms": news.1, "latest_ms": news.2},
        "retention_days": RETENTION_MS / 86_400_000,
    })
}

/// 把快照列表写成扩展输入（测试用）。
#[cfg(test)]
pub fn extras_from_snapshots(snapshots: &[Snapshot]) -> FrameExtras {
    let mut extras = FrameExtras::new();
    for snapshot in snapshots {
        add_snapshot(&mut extras, snapshot);
    }
    extras
}

/// 快照键是否都属于扩展输入的已知键（footprint 只允许 `levels`）。
#[cfg(test)]
pub fn payload_keys_are_known(snapshot: &Snapshot) -> bool {
    use nanoquant_signals::strategy_plugins::{MARKET_EXTRA_KEYS, SYMBOL_EXTRA_KEYS};
    let Some(object) = snapshot.payload.as_object() else {
        return false;
    };
    if snapshot.kind == KIND_FOOTPRINT {
        return object.len() == 1 && object.contains_key("levels");
    }
    let known: &[&str] = if snapshot.symbol == MARKET_SYMBOL {
        &MARKET_EXTRA_KEYS
    } else {
        &SYMBOL_EXTRA_KEYS
    };
    object.keys().all(|key| known.contains(&key.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::CandleSnapshot;

    const HOUR_MS: i64 = 3_600_000;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        conn
    }

    fn market(symbol: &str) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.to_string(),
            mark_price: 100.0,
            timestamp: 0,
            quote_volume: 1e8,
            funding_rate: 0.0001,
            next_funding_time_ms: 0,
            funding_interval_ms: 0,
            open_interest: 1e6,
            open_interest_change_pct: 1.0,
            open_interest_change_4h_pct: None,
            top_position_ratio: None,
            top_position_ratio_pct: None,
            bid: 99.9,
            ask: 100.1,
            spread_bps: 2.0,
            candles: vec![CandleSnapshot {
                close_time: HOUR_MS,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 10.0,
            }],
        }
    }

    fn snapshot(kind: &'static str, symbol: &str, as_of_ms: i64, payload: Value) -> Snapshot {
        Snapshot {
            kind,
            symbol: symbol.to_string(),
            as_of_ms,
            payload,
        }
    }

    fn loader(conn: Connection) -> DbContextLoader {
        DbContextLoader::new(Arc::new(Mutex::new(conn)))
    }

    #[test]
    fn live_snapshots_use_only_known_keys() {
        let markets = vec![market("BTCUSDT"), market("ETHUSDT")];
        let snapshots = live_snapshots(&markets, 10 * HOUR_MS);
        // 清算就绪开关总会产出；其余取决于进程内是否有数据。
        assert!(snapshots
            .iter()
            .any(|item| item.kind == KIND_LIQUIDATION_READY));
        for item in &snapshots {
            assert!(KINDS.contains(&item.kind), "未知类别 {}", item.kind);
            assert!(payload_keys_are_known(item), "{item:?}");
        }
    }

    #[test]
    fn record_throttles_and_keeps_heartbeat() {
        let conn = db();
        let base = 100 * HOUR_MS;
        let fear = || snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, 0, json!({"fear_greed": 55.0}));
        let mut first = fear();
        first.as_of_ms = base;
        assert_eq!(record_snapshots(&conn, &[first.clone()]).unwrap(), 1);
        // 30 秒后内容未变：节流期内不写。
        let mut soon = first.clone();
        soon.as_of_ms = base + 30_000;
        assert_eq!(record_snapshots(&conn, &[soon]).unwrap(), 0);
        // 超过心跳间隔（30 分钟）仍写一条，保证回放有效期内取得到。
        let mut later = first.clone();
        later.as_of_ms = base + 31 * MINUTE_MS;
        assert_eq!(record_snapshots(&conn, &[later]).unwrap(), 1);
        // 内容变化：超过最小间隔即写。
        let mut changed = snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, base + 32 * MINUTE_MS, json!({"fear_greed": 70.0}));
        changed.as_of_ms = base + 32 * MINUTE_MS;
        assert_eq!(record_snapshots(&conn, &[changed]).unwrap(), 1);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM context_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn replay_reads_as_of_within_ttl_only() {
        let conn = db();
        let base = 100 * HOUR_MS;
        let snapshots = vec![
            snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, base, json!({"fear_greed": 55.0})),
            snapshot(KIND_MACRO, MARKET_SYMBOL, base, json!({"vix": 18.0, "btc_mvrv": 1.4})),
            snapshot(
                KIND_SYMBOL_CONTEXT,
                "BTCUSDT",
                base,
                json!({"basis_pct": -0.3, "taker_buy_sell_ratio": 1.2}),
            ),
            snapshot(
                KIND_FLOW,
                "BTCUSDT",
                base,
                json!({"taker_delta_usd": 35.0, "vpin": 0.4}),
            ),
            snapshot(
                KIND_FOOTPRINT,
                "BTCUSDT",
                base,
                json!({"levels": [{"price": 100.0, "buy_usd": 9e5, "sell_usd": 1e5}]}),
            ),
        ];
        assert_eq!(record_snapshots(&conn, &snapshots).unwrap(), 5);
        let loader = loader(conn);
        let symbols = vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()];

        let at_base = loader.extras_at(&symbols, base + MINUTE_MS, 120, 2);
        assert_eq!(at_base.market().get("fear_greed"), Some(&55.0));
        assert_eq!(at_base.market().get("vix"), Some(&18.0));
        let btc = at_base.symbol("BTCUSDT").unwrap();
        assert_eq!(btc.get("basis_pct"), Some(&-0.3));
        assert_eq!(btc.get("taker_delta_usd"), Some(&35.0));
        assert_eq!(at_base.footprint("BTCUSDT").unwrap().len(), 1);
        assert!(at_base.symbol("ETHUSDT").is_none(), "没有记录的标的不产出");

        // 6 分钟后：5 分钟有效期的订单流与 footprint 过期；10 分钟有效期的标的上下文仍在。
        let later = loader.extras_at(&symbols, base + 6 * MINUTE_MS, 120, 2);
        let btc = later.symbol("BTCUSDT").unwrap();
        assert!(!btc.contains_key("taker_delta_usd"));
        assert!(later.footprint("BTCUSDT").is_none());
        assert_eq!(btc.get("basis_pct"), Some(&-0.3));
        assert_eq!(later.market().get("fear_greed"), Some(&55.0));

        // 11 分钟后：标的上下文也过期；恐惧贪婪（2 小时）仍在。
        let stale = loader.extras_at(&symbols, base + 11 * MINUTE_MS, 120, 2);
        assert!(stale.symbol("BTCUSDT").is_none());
        assert_eq!(stale.market().get("fear_greed"), Some(&55.0));

        // 记录之前的时间点取不到任何东西。
        let before = loader.extras_at(&symbols, base - MINUTE_MS, 120, 2);
        assert!(before.is_empty());
    }

    /// 回测预取的内存读取器必须与逐帧查库的结果逐位一致。
    #[test]
    fn prefetched_loader_matches_database_loader() {
        let conn = db();
        let base = 100 * HOUR_MS;
        let snapshots = vec![
            snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, base, json!({"fear_greed": 55.0})),
            snapshot(KIND_MACRO, MARKET_SYMBOL, base, json!({"vix": 18.0})),
            // 同一 (kind, symbol) 多条：必须取 as_of 之前最近一条。
            snapshot(KIND_SYMBOL_CONTEXT, "BTCUSDT", base, json!({"basis_pct": -0.3})),
            snapshot(
                KIND_SYMBOL_CONTEXT,
                "BTCUSDT",
                base + 3 * MINUTE_MS,
                json!({"basis_pct": -0.8}),
            ),
            snapshot(KIND_FLOW, "BTCUSDT", base, json!({"vpin": 0.4})),
            snapshot(KIND_FLOW, "ETHUSDT", base, json!({"vpin": 0.6})),
        ];
        assert_eq!(record_snapshots(&conn, &snapshots).unwrap(), 6);
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
            params![base + MINUTE_MS],
        )
        .unwrap();

        let db_loader = loader(conn);
        let symbols = vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()];
        let memory = db_loader.prefetch(&symbols, base - HOUR_MS);

        // 覆盖：记录前、心跳窗口内、流类过期后、标的上下文过期后。
        for offset in [
            -MINUTE_MS,
            MINUTE_MS,
            3 * MINUTE_MS + 1,
            6 * MINUTE_MS,
            11 * MINUTE_MS,
            3 * HOUR_MS,
        ] {
            let as_of = base + offset;
            assert_eq!(
                memory.extras_at(&symbols, as_of, 120, 2),
                db_loader.extras_at(&symbols, as_of, 120, 2),
                "as_of=base{offset:+}ms 处两层结果不一致"
            );
        }
        // 多条同键时取最近一条。
        let at_later = memory.extras_at(&symbols, base + 4 * MINUTE_MS, 120, 2);
        assert_eq!(
            at_later.symbol("BTCUSDT").unwrap().get("basis_pct"),
            Some(&-0.8)
        );
        // 新闻窗口过滤。
        assert_eq!(memory.news_rows(base, base + 2 * MINUTE_MS).len(), 1);
        assert!(memory.news_rows(base + 2 * MINUTE_MS, base + 5 * MINUTE_MS).is_empty());
        // 指纹非空，供回测信号缓存键使用。
        assert!(memory.fingerprint().starts_with("mem:"));
    }

    #[test]
    fn replay_reads_news_as_of() {
        let conn = db();
        let now = 200 * HOUR_MS;
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
            params![now - 10 * MINUTE_MS],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(2,?1,'t','down',3,'[\"BTCUSDT\"]',?1)",
            params![now + 10 * MINUTE_MS],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(3,?1,'t','down',3,'[\"BTCUSDT\"]',?1)",
            params![now + 200 * MINUTE_MS],
        )
        .unwrap();
        let loader = loader(conn);
        let symbols = vec!["BTCUSDT".to_string()];
        // as_of = now：只看到 10 分钟前的看多新闻；10 分钟后的那条尚未发生。
        let at_now = loader.extras_at(&symbols, now, 120, 2);
        let btc = at_now.symbol("BTCUSDT").unwrap();
        assert!(btc["news_score"] > 0.0, "只看到 as_of 之前的新闻");
        assert_eq!(btc["news_count"], 1.0);
        // as_of = now + 30 分钟：窗口内一多一空，持平不产出信号。
        assert!(loader
            .extras_at(&symbols, now + 30 * MINUTE_MS, 120, 2)
            .symbol("BTCUSDT")
            .is_none());
        // as_of = now + 210 分钟：窗口 [now+90, now+210] 只剩 200 分钟处的看空新闻。
        let after = loader.extras_at(&symbols, now + 210 * MINUTE_MS, 120, 2);
        assert!(after.symbol("BTCUSDT").unwrap()["news_score"] < 0.0);
        let before = loader.extras_at(&symbols, now - 30 * MINUTE_MS, 120, 2);
        assert!(before.symbol("BTCUSDT").is_none());
    }

    #[test]
    fn prune_removes_expired_rows_once_per_day() {
        let conn = db();
        let now = 400 * HOUR_MS;
        let old = snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, now - RETENTION_MS - HOUR_MS, json!({"fear_greed": 10.0}));
        let fresh = snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, now - HOUR_MS, json!({"fear_greed": 20.0}));
        record_snapshots(&conn, &[old, fresh]).unwrap();
        assert_eq!(prune(&conn, now).unwrap(), 1);
        assert_eq!(prune(&conn, now + HOUR_MS).unwrap(), 0, "同一天只清一次");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM context_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn fingerprint_tracks_history_changes() {
        let conn = db();
        let loader = loader(conn);
        let before = loader.fingerprint();
        let conn = loader.conn.lock().unwrap();
        record_snapshots(
            &conn,
            &[snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, HOUR_MS, json!({"fear_greed": 55.0}))],
        )
        .unwrap();
        drop(conn);
        assert_ne!(before, loader.fingerprint());
    }

    #[test]
    fn sync_copies_rows_and_creates_tables_idempotently() {
        let conn = db();
        record_snapshots(
            &conn,
            &[snapshot(
                KIND_FEAR_GREED,
                MARKET_SYMBOL,
                HOUR_MS,
                json!({"fear_greed": 55.0}),
            )],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
            params![HOUR_MS],
        )
        .unwrap();
        let target = std::env::temp_dir().join(format!("nq-ctx-sync-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&target);
        {
            let file = Connection::open(&target).unwrap();
            file.execute_batch("CREATE TABLE placeholder(id INTEGER)").unwrap();
        }
        let path = target.to_str().unwrap();
        let report = sync_to(&conn, path, None, false).unwrap();
        assert_eq!(report.context_rows, 1);
        assert_eq!(report.news_rows, 1);
        assert_eq!(report.tables_created.len(), 2);
        {
            let file = Connection::open(&target).unwrap();
            let context: i64 = file
                .query_row("SELECT COUNT(*) FROM context_history", [], |row| row.get(0))
                .unwrap();
            let news: i64 = file
                .query_row("SELECT COUNT(*) FROM news_messages", [], |row| row.get(0))
                .unwrap();
            assert_eq!((context, news), (1, 1));
            let index: i64 = file
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='ix_context_history_lookup'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(index, 1, "唯一索引必须一并创建");
            // 目标库里读到的上下文与源一致。
            let payload: String = file
                .query_row(
                    "SELECT payload FROM context_history WHERE kind=?1",
                    params![KIND_FEAR_GREED],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(payload, "{\"fear_greed\":55.0}");
        }
        // 重复同步：幂等，不再建表。
        let again = sync_to(&conn, path, None, false).unwrap();
        assert_eq!(again.context_rows, 1);
        assert!(again.tables_created.is_empty());
        // dry-run 只统计；按时间范围过滤。
        let dry = sync_to(&conn, path, Some((HOUR_MS, 2 * HOUR_MS)), true).unwrap();
        assert_eq!(dry.context_rows, 1);
        assert_eq!(dry.news_rows, 1);
        let empty = sync_to(&conn, path, Some((10 * HOUR_MS, 20 * HOUR_MS)), true).unwrap();
        assert_eq!((empty.context_rows, empty.news_rows), (0, 0));
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn live_record_sync_replay_roundtrip() {
        // 实盘内存态 → 录制 → 同步 → 回放 的端到端核对，全部走公开入口。
        // 标的用测试专用名，避开其他测试写入的进程内全局态。
        let now = crate::now_millis();
        let symbol = "NQTESTUSDT";
        crate::market_context::set_liquidation_ready(true);
        crate::market_context::record_liquidation(symbol, "SELL", 2.0, 100.0, now - 30_000);
        crate::market_context::record_liquidation(symbol, "BUY", 1.0, 100.0, now - 20_000);
        for (ts, qty, buyer_is_maker) in [
            (now - 40_000, 3.0, false),
            (now - 35_000, 1.0, true),
            (now - 10_000, 2.0, false),
        ] {
            crate::book_stream::record_agg_trade(&crate::book_stream::AggTrade {
                symbol: symbol.to_string(),
                ts,
                price: 100.0,
                qty,
                buyer_is_maker,
            });
        }
        crate::book_stream::store(&crate::book_stream::BookTicker {
            symbol: symbol.to_string(),
            state: crate::book_stream::BookState {
                bid: 99.9,
                ask: 100.1,
                bid_qty: 8.0,
                ask_qty: 2.0,
                ts: now,
            },
        });
        let markets = vec![market(symbol)];
        let symbols = vec![symbol.to_string()];
        let conn = db();
        let news_symbols = serde_json::to_string(&vec![symbol]).unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) VALUES(1,?1,'t','up',3,?2,?1)",
            params![now - 5_000, news_symbols],
        )
        .unwrap();

        // 1) 实盘采集（模型帧用）与录制（历史用）读的是同一份内存态。
        let live = crate::signal_model::extras::collect_live(
            &crate::signal_model::extras::LiveContext {
                conn: &conn,
                markets: &markets,
                now_ms: now,
                news_window_min: 120,
                news_min_importance: 2,
                interval_ms: HOUR_MS,
                atr_period: 14,
            },
        );
        let written = record_live(&conn, &markets, now).unwrap();
        assert!(
            written >= 4,
            "就绪开关、清算、订单流、footprint 都应落库，实际 {written}"
        );

        // 2) 主库回放与实盘采集逐键一致（上下文部分）。
        let shared = Arc::new(Mutex::new(conn));
        let direct = DbContextLoader::new(shared.clone()).context_at(&symbols, now);
        assert_eq!(direct.market().get("liquidation_ready"), Some(&1.0));
        let values = direct.symbol(symbol).expect("应有标的级上下文");
        assert_eq!(values.get("liq_long_usd_5m"), Some(&200.0));
        assert_eq!(values.get("liq_short_usd_5m"), Some(&100.0));
        assert_eq!(values.get("liq_count_15m"), Some(&2.0));
        assert!(values
            .get("taker_delta_usd")
            .is_some_and(|value| *value > 0.5));
        assert!(!direct.footprint(symbol).unwrap_or_default().is_empty());
        let live_values = live.symbol(symbol).expect("实盘采集应有标的级键");
        for (key, value) in values {
            assert_eq!(
                live_values.get(key),
                Some(value),
                "键 {key} 与实盘采集不一致"
            );
        }
        // footprint 价格经 JSON 序列化再解析后可能差 1 个最低有效位，按相对误差比较；金额必须相等。
        let replayed_levels = direct.footprint(symbol).unwrap_or_default();
        let live_levels = live.footprint(symbol).unwrap_or_default();
        assert_eq!(replayed_levels.len(), live_levels.len());
        for (replayed_level, live_level) in replayed_levels.iter().zip(live_levels) {
            assert!(
                (replayed_level.price - live_level.price).abs() <= 1e-12 * live_level.price,
                "footprint 价格与实盘采集不一致: {replayed_level:?} vs {live_level:?}"
            );
            assert_eq!(
                (replayed_level.buy_usd, replayed_level.sell_usd),
                (live_level.buy_usd, live_level.sell_usd)
            );
        }

        // 3) 同步到训练库后，回放结果与主库一致；新闻随行同步。
        let target = std::env::temp_dir().join(format!("nq-ctx-e2e-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&target);
        {
            let file = Connection::open(&target).unwrap();
            file.execute_batch("CREATE TABLE placeholder(id INTEGER)")
                .unwrap();
        }
        let report = sync_to(&shared.lock().unwrap(), target.to_str().unwrap(), None, false).unwrap();
        assert_eq!(report.context_rows, written);
        assert_eq!(report.news_rows, 1);
        let trained = DbContextLoader::new(Arc::new(Mutex::new(Connection::open(&target).unwrap())));
        assert_eq!(trained.context_at(&symbols, now), direct);
        let with_news = trained.extras_at(&symbols, now, 120, 2);
        let replayed = with_news.symbol(symbol).expect("应有标的级上下文");
        assert_eq!(replayed.get("news_count"), Some(&1.0));
        assert!(replayed
            .get("news_score")
            .is_some_and(|value| *value > 0.0));
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn loader_exposes_news_rows_for_bulk_aggregation() {
        let conn = db();
        let now = 300 * HOUR_MS;
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
            params![now - 30 * MINUTE_MS],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(2,?1,'t','down',3,'[\"BTCUSDT\"]',?1)",
            params![now + 30 * MINUTE_MS],
        )
        .unwrap();
        let loader = loader(conn);
        let rows = loader.news_rows(0, now);
        assert_eq!(rows.len(), 1, "as_of 之后的新闻不返回");
        let mut extras = FrameExtras::new();
        let symbols = vec!["BTCUSDT".to_string()];
        add_news(&mut extras, &rows, &symbols, now, 120, 2);
        assert!(extras.symbol("BTCUSDT").unwrap()["news_score"] > 0.0);
    }

    #[test]
    fn ttl_and_heartbeat_cover_every_kind() {
        for kind in KINDS {
            assert!(ttl_ms(kind) >= MINUTE_MS, "{kind}");
            assert!(heartbeat_ms(kind) >= min_spacing_ms(kind), "{kind}");
            assert!(heartbeat_ms(kind) < ttl_ms(kind), "{kind} 心跳必须短于有效期");
        }
    }

    #[test]
    fn stats_groups_by_kind() {
        let conn = db();
        record_snapshots(
            &conn,
            &[
                snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, HOUR_MS, json!({"fear_greed": 55.0})),
                snapshot(KIND_FLOW, "BTCUSDT", HOUR_MS, json!({"vpin": 0.4})),
            ],
        )
        .unwrap();
        let stats = stats(&conn);
        assert_eq!(stats.get(KIND_FEAR_GREED).map(|item| item.0), Some(1));
        assert_eq!(stats.get(KIND_FLOW).map(|item| item.1), Some(HOUR_MS));
    }

    #[test]
    fn overview_reports_rows_per_kind_and_news() {
        let conn = db();
        record_snapshots(
            &conn,
            &[
                snapshot(KIND_FEAR_GREED, MARKET_SYMBOL, HOUR_MS, json!({"fear_greed": 55.0})),
                snapshot(KIND_FLOW, "BTCUSDT", 2 * HOUR_MS, json!({"vpin": 0.4})),
                snapshot(KIND_FLOW, "ETHUSDT", 3 * HOUR_MS, json!({"vpin": 0.5})),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at)              VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
            params![HOUR_MS],
        )
        .unwrap();
        let value = overview(&conn);
        assert_eq!(value["context_history"][KIND_FLOW]["rows"], 2);
        assert_eq!(value["context_history"][KIND_FLOW]["symbols"], 2);
        assert_eq!(value["context_history"][KIND_FEAR_GREED]["rows"], 1);
        assert_eq!(value["news_messages"]["rows"], 1);
        assert_eq!(value["retention_days"], 30);
    }

    #[test]
    fn extras_from_snapshots_maps_payloads() {
        let extras = extras_from_snapshots(&[
            snapshot(KIND_MACRO, MARKET_SYMBOL, HOUR_MS, json!({"vix": 18.0})),
            snapshot(KIND_FLOW, "BTCUSDT", HOUR_MS, json!({"vpin": 0.4})),
        ]);
        assert_eq!(extras.market().get("vix"), Some(&18.0));
        assert_eq!(extras.symbol("BTCUSDT").unwrap().get("vpin"), Some(&0.4));
    }
}
