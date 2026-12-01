//! 1ms.news 本地存储：消息去重、事件合并、查询与统计。

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::news::client::NewsItem;

pub const MESSAGE_COLUMNS: &str = "m.id,m.ts,m.time_text,m.title,m.summary,m.sentiment,m.importance,\
m.symbols,m.source_id,m.source_name,m.source_type,m.url,m.original,m.tags,m.asset,m.category,m.ai,\
m.original_truncated,e.id,e.sources,e.messages,e.title";

pub struct IngestStats {
    pub inserted: usize,
    pub max_id: i64,
}

pub fn ensure(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS news_events(
           id INTEGER PRIMARY KEY,
           title VARCHAR(400) NOT NULL,
           sources INTEGER NOT NULL DEFAULT 0,
           messages INTEGER NOT NULL DEFAULT 0,
           first_at VARCHAR(32),
           last_update_at VARCHAR(32),
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS news_messages(
           id INTEGER PRIMARY KEY,
           event_id INTEGER,
           ts INTEGER NOT NULL,
           time_text VARCHAR(32),
           title VARCHAR(400) NOT NULL,
           summary TEXT NOT NULL DEFAULT '',
           sentiment VARCHAR(16) NOT NULL DEFAULT 'neutral',
           importance INTEGER,
           symbols TEXT NOT NULL DEFAULT '[]',
           source_id VARCHAR(80),
           source_name VARCHAR(120),
           source_type VARCHAR(16),
           url VARCHAR(800),
           original TEXT,
           tags TEXT NOT NULL DEFAULT '[]',
           asset VARCHAR(32),
           category VARCHAR(64),
           ai BOOLEAN NOT NULL DEFAULT 0,
           original_truncated BOOLEAN NOT NULL DEFAULT 0,
           fetched_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS ix_news_messages_ts ON news_messages(ts);
         CREATE INDEX IF NOT EXISTS ix_news_messages_sentiment ON news_messages(sentiment);
         CREATE INDEX IF NOT EXISTS ix_news_messages_event ON news_messages(event_id);
         CREATE INDEX IF NOT EXISTS ix_news_messages_source ON news_messages(source_id);",
    )
    .map_err(|error| format!("创建资讯表失败: {error}"))
}

pub fn ingest(conn: &Connection, items: &[NewsItem]) -> Result<IngestStats, String> {
    let now = crate::now();
    let mut inserted = 0usize;
    let mut max_id = 0i64;
    for item in items {
        if item.id <= 0 {
            continue;
        }
        let symbols = serde_json::to_string(&item.symbols).unwrap_or_else(|_| "[]".into());
        let tags = serde_json::to_string(&item.tags).unwrap_or_else(|_| "[]".into());
        let (source_id, source_name, source_type) = item
            .source
            .as_ref()
            .map(|source| (source.id.clone(), source.name.clone(), source.kind.clone()))
            .unwrap_or_default();
        if let Some(event) = &item.event {
            conn.execute(
                "INSERT INTO news_events(id,title,sources,messages,first_at,last_update_at,updated_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7) \
                 ON CONFLICT(id) DO UPDATE SET title=excluded.title, sources=excluded.sources, \
                 messages=excluded.messages, first_at=COALESCE(news_events.first_at, excluded.first_at), \
                 last_update_at=excluded.last_update_at, updated_at=excluded.updated_at",
                params![
                    event.id,
                    event.title,
                    event.sources,
                    event.messages,
                    item.time,
                    item.time,
                    now
                ],
            )
            .map_err(|error| format!("写入资讯事件失败: {error}"))?;
        }
        conn.execute(
            "INSERT INTO news_messages(id,event_id,ts,time_text,title,summary,sentiment,importance,\
             symbols,source_id,source_name,source_type,url,original,tags,asset,category,ai,\
             original_truncated,fetched_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20) \
             ON CONFLICT(id) DO UPDATE SET event_id=excluded.event_id, ts=excluded.ts, \
             time_text=excluded.time_text, title=excluded.title, summary=excluded.summary, \
             sentiment=excluded.sentiment, importance=excluded.importance, symbols=excluded.symbols, \
             source_id=excluded.source_id, source_name=excluded.source_name, source_type=excluded.source_type, \
             url=excluded.url, original=excluded.original, tags=excluded.tags, asset=excluded.asset, \
             category=excluded.category, ai=excluded.ai, original_truncated=excluded.original_truncated, \
             fetched_at=excluded.fetched_at",
            params![
                item.id,
                item.event.as_ref().map(|event| event.id),
                if item.ts > 0 { item.ts } else { crate::now_millis() },
                item.time,
                item.title,
                item.summary,
                normalize_sentiment(&item.sentiment),
                item.importance,
                symbols,
                source_id,
                source_name,
                source_type,
                item.url,
                item.original,
                tags,
                item.asset,
                item.category,
                item.ai,
                item.original_truncated,
                now
            ],
        )
        .map_err(|error| format!("写入资讯消息失败: {error}"))?;
        inserted += 1;
        max_id = max_id.max(item.id);
    }
    Ok(IngestStats { inserted, max_id })
}

pub fn upsert_event(conn: &Connection, value: &Value) -> Result<(), String> {
    let id = value["id"].as_i64().unwrap_or(0);
    if id <= 0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO news_events(id,title,sources,messages,first_at,last_update_at,updated_at) \
         VALUES(?1,?2,?3,?4,?5,?6,?7) \
         ON CONFLICT(id) DO UPDATE SET title=excluded.title, sources=excluded.sources, \
         messages=excluded.messages, last_update_at=excluded.last_update_at, updated_at=excluded.updated_at",
        params![
            id,
            value["title"].as_str().unwrap_or(""),
            value["sources"].as_i64().unwrap_or(0),
            value["messages"].as_i64().unwrap_or(0),
            value["first_at"].as_str(),
            value["last_update_at"].as_str(),
            crate::now()
        ],
    )
    .map_err(|error| format!("更新资讯事件失败: {error}"))?;
    Ok(())
}

pub fn max_id(conn: &Connection) -> i64 {
    conn.query_row("SELECT COALESCE(MAX(id),0) FROM news_messages", [], |row| row.get(0))
        .unwrap_or(0)
}

pub fn purge(conn: &Connection, before_ts: i64) -> Result<usize, String> {
    let removed = conn
        .execute("DELETE FROM news_messages WHERE ts < ?1", [before_ts])
        .map_err(|error| format!("清理资讯失败: {error}"))?;
    conn.execute(
        "DELETE FROM news_events WHERE id NOT IN (SELECT DISTINCT event_id FROM news_messages \
         WHERE event_id IS NOT NULL)",
        [],
    )
    .map_err(|error| format!("清理资讯事件失败: {error}"))?;
    Ok(removed)
}

pub struct QueryFilter {
    pub limit: i64,
    pub before_id: Option<i64>,
    pub sentiment: Option<String>,
    pub source: Option<String>,
    pub symbol: Option<String>,
    pub hours: Option<i64>,
    pub event_id: Option<i64>,
}

pub fn query(conn: &Connection, filter: &QueryFilter) -> Result<Vec<Value>, String> {
    let mut sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM news_messages m \
         LEFT JOIN news_events e ON e.id=m.event_id WHERE 1=1"
    );
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(hours) = filter.hours {
        sql.push_str(" AND m.ts >= ?");
        args.push((crate::now_millis() - hours.max(1) * 3_600_000).into());
    }
    if let Some(sentiment) = &filter.sentiment {
        if !sentiment.is_empty() {
            sql.push_str(" AND m.sentiment = ?");
            args.push(sentiment.clone().into());
        }
    }
    if let Some(source) = &filter.source {
        if !source.is_empty() {
            sql.push_str(" AND m.source_id = ?");
            args.push(source.clone().into());
        }
    }
    if let Some(symbol) = &filter.symbol {
        if !symbol.is_empty() {
            sql.push_str(" AND m.symbols LIKE ?");
            args.push(format!("%\"{}\"%", symbol.to_uppercase()).into());
        }
    }
    if let Some(before_id) = filter.before_id {
        sql.push_str(" AND m.id < ?");
        args.push(before_id.into());
    }
    if let Some(event_id) = filter.event_id {
        sql.push_str(" AND m.event_id = ?");
        args.push(event_id.into());
    }
    sql.push_str(" ORDER BY m.ts DESC, m.id DESC LIMIT ?");
    args.push(filter.limit.clamp(1, 200).into());
    let mut stmt = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), |row| {
            let symbols = row.get::<_, String>(7)?;

            let event_id: Option<i64> = row.get(18)?;
            let event_sources = row.get::<_, Option<i64>>(19).ok().flatten();
            let event_messages = row.get::<_, Option<i64>>(20).ok().flatten();
            let event_title = row.get::<_, Option<String>>(21).ok().flatten();
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "time": row.get::<_, Option<String>>(2)?,
                "title": row.get::<_, String>(3)?,
                "summary": row.get::<_, String>(4)?,
                "sentiment": row.get::<_, String>(5)?,
                "importance": row.get::<_, Option<i64>>(6)?,
                "symbols": parse_json(&symbols),
                "source": {
                    "id": row.get::<_, Option<String>>(8)?,
                    "name": row.get::<_, Option<String>>(9)?,
                    "type": row.get::<_, Option<String>>(10)?,
                },
                "url": row.get::<_, Option<String>>(11)?,
                "original": row.get::<_, Option<String>>(12)?,
                "tags": parse_json(&row.get::<_, String>(13)?),
                "asset": row.get::<_, Option<String>>(14)?,
                "category": row.get::<_, Option<String>>(15)?,
                "ai": row.get::<_, bool>(16)?,
                "original_truncated": row.get::<_, bool>(17)?,
                "event": event_id.map(|id| json!({
                    "id": id,
                    "sources": event_sources,
                    "messages": event_messages,
                    "title": event_title,
                })),
            }))
        })
        .map_err(|error| error.to_string())?;
    Ok(rows.filter_map(Result::ok).collect())
}

fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!([]))
}


pub fn search_local(conn: &Connection, q: &str, limit: i64) -> Result<Vec<Value>, String> {
    let pattern = format!("%{}%", q.trim());
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, time_text, title, summary, sentiment, importance, symbols, source_id, \
             source_name, source_type, url, original, tags FROM news_messages \
             WHERE title LIKE ?1 OR summary LIKE ?1 ORDER BY ts DESC LIMIT ?2",
        )
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map(params![pattern, limit.clamp(1, 100)], |row| {
            let symbols = row.get::<_, String>(7)?;
            let tags = row.get::<_, String>(13)?;
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "time": row.get::<_, Option<String>>(2)?,
                "title": row.get::<_, String>(3)?,
                "summary": row.get::<_, String>(4)?,
                "sentiment": row.get::<_, String>(5)?,
                "importance": row.get::<_, Option<i64>>(6)?,
                "symbols": parse_json(&symbols),
                "source": {
                    "id": row.get::<_, Option<String>>(8)?,
                    "name": row.get::<_, Option<String>>(9)?,
                    "type": row.get::<_, Option<String>>(10)?,
                },
                "url": row.get::<_, Option<String>>(11)?,
                "original": row.get::<_, Option<String>>(12)?,
                "tags": parse_json(&tags),
            }))
        })
        .map_err(|error| error.to_string())?;
    Ok(rows.filter_map(Result::ok).collect())
}

pub fn overview(conn: &Connection, hours: i64) -> Result<Value, String> {
    let since = crate::now_millis() - hours.max(1) * 3_600_000;
    let mut counts = json!({"up": 0, "down": 0, "neutral": 0});
    {
        let mut stmt = conn
            .prepare(
                "SELECT sentiment, COUNT(*) FROM news_messages WHERE ts>=?1 GROUP BY sentiment",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([since], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| error.to_string())?;
        for (sentiment, count) in rows.flatten() {
            counts[sentiment] = json!(count);
        }
    }
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM news_messages WHERE ts>=?1", [since], |row| {
            row.get(0)
        })
        .unwrap_or(0);
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT event_id) FROM news_messages WHERE ts>=?1 AND event_id IS NOT NULL",
            [since],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let sources: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT source_id) FROM news_messages WHERE ts>=?1 AND source_id IS NOT NULL",
            [since],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut symbol_counts = std::collections::BTreeMap::<String, i64>::new();
    if let Ok(mut stmt) = conn.prepare("SELECT symbols FROM news_messages WHERE ts>=?1") {
        if let Ok(rows) = stmt.query_map([since], |row| row.get::<_, String>(0)) {
            for raw in rows.flatten() {
                if let Some(items) = parse_json(&raw).as_array() {
                    for item in items {
                        if let Some(symbol) = item.as_str() {
                            *symbol_counts.entry(symbol.to_string()).or_default() += 1;
                        }
                    }
                }
            }
        }
    }
    let mut symbols: Vec<(String, i64)> = symbol_counts.into_iter().collect();
    symbols.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_symbols: Vec<Value> = symbols
        .into_iter()
        .take(10)
        .map(|(symbol, count)| json!({"symbol": symbol, "count": count}))
        .collect();
    Ok(json!({
        "hours": hours,
        "total": total,
        "events": events,
        "sources": sources,
        "sentiment": counts,
        "sentiment_index": if total > 0 {
            (counts["up"].as_i64().unwrap_or(0) - counts["down"].as_i64().unwrap_or(0)) as f64
                / total as f64
        } else {
            0.0
        },
        "top_symbols": top_symbols,
    }))
}

pub fn event(conn: &Connection, id: i64) -> Result<Option<Value>, String> {
    let event = conn
        .query_row(
            "SELECT id,title,sources,messages,first_at,last_update_at FROM news_events WHERE id=?1",
            [id],
            |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "title": row.get::<_, String>(1)?,
                    "sources": row.get::<_, i64>(2)?,
                    "messages": row.get::<_, i64>(3)?,
                    "first_at": row.get::<_, Option<String>>(4)?,
                    "last_update_at": row.get::<_, Option<String>>(5)?,
                }))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(mut event) = event else {
        return Ok(None);
    };
    let items = query(
        conn,
        &QueryFilter {
            limit: 100,
            before_id: None,
            sentiment: None,
            source: None,
            symbol: None,
            hours: None,
            event_id: Some(id),
        },
    )?;
    event["items"] = json!(items);
    Ok(Some(event))
}

pub fn digest_rows(
    conn: &Connection,
    symbol: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>, String> {
    let mut sql = String::from(
        "SELECT title,summary,sentiment,source_name,symbols,ts FROM news_messages WHERE 1=1",
    );
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(symbol) = symbol {
        sql.push_str(" AND symbols LIKE ?");
        args.push(format!("%\"{}\"%", symbol.to_uppercase()).into());
    }
    sql.push_str(" ORDER BY ts DESC LIMIT ?");
    args.push(limit.clamp(1, 20).into());
    let mut stmt = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), |row| {
            Ok(json!({
                "title": row.get::<_, String>(0)?,
                "summary": row.get::<_, String>(1)?,
                "sentiment": row.get::<_, String>(2)?,
                "source": row.get::<_, Option<String>>(3)?,
                "symbols": parse_json(&row.get::<_, String>(4)?),
                "ts": row.get::<_, i64>(5)?,
            }))
        })
        .map_err(|error| error.to_string())?;
    Ok(rows.filter_map(Result::ok).collect())
}

fn normalize_sentiment(value: &str) -> String {
    match value {
        "up" => "up".into(),
        "down" => "down".into(),
        _ => "neutral".into(),
    }
}

use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ensure(&conn).unwrap();
        conn
    }

    fn item(id: i64, sentiment: &str) -> NewsItem {
        NewsItem {
            id,
            ts: crate::now_millis(),
            title: format!("t{id}"),
            summary: "s".into(),
            sentiment: sentiment.into(),
            symbols: vec!["BTCUSDT".into()],
            ..Default::default()
        }
    }

    #[test]
    fn ingest_deduplicates_and_counts_sentiment() {
        let conn = conn();
        ingest(&conn, &[item(1, "up"), item(2, "down")]).unwrap();
        ingest(&conn, &[item(1, "up")]).unwrap();
        assert_eq!(max_id(&conn), 2);
        assert_eq!(overview(&conn, 24).unwrap()["total"], json!(2));
        assert_eq!(overview(&conn, 24).unwrap()["sentiment"]["down"], json!(1));
    }

    #[test]
    fn query_filters_by_symbol_and_sentiment() {
        let conn = conn();
        let mut other = item(3, "down");
        other.symbols = vec!["ETHUSDT".into()];
        ingest(&conn, &[item(1, "up"), other]).unwrap();
        let rows = query(
            &conn,
            &QueryFilter {
                limit: 10,
                before_id: None,
                sentiment: Some("down".into()),
                source: None,
                symbol: Some("ETHUSDT".into()),
                hours: Some(24),
                event_id: None,
            },
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 3);
    }
}