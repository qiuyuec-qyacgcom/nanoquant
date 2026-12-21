//! 1ms.news 本地存储：消息去重、事件合并、查询与统计。

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::news::client::NewsItem;
use crate::news::text::{infer_symbols, sanitize_list, sanitize_text};

pub const MESSAGE_COLUMNS: &str =
    "m.id,m.ts,m.time_text,m.title,m.summary,m.sentiment,m.importance,\
m.symbols,m.source_id,m.source_name,m.source_type,m.url,m.original,m.tags,m.asset,m.category,m.ai,\
m.original_truncated,e.id,e.sources,e.messages,e.title";

pub struct IngestStats {
    pub inserted: usize,
    pub max_id: i64,
}

pub fn ingest(conn: &Connection, items: &[NewsItem]) -> Result<IngestStats, String> {
    let now = crate::now();
    let enabled = enabled_symbols(conn);
    let mut inserted = 0usize;
    let mut max_id = 0i64;
    for item in items {
        if item.id <= 0 {
            continue;
        }
        let title = sanitize_text(&item.title);
        let summary = sanitize_text(&item.summary);
        let original = sanitize_text(&item.original);
        let time_text = sanitize_text(&item.time);
        let tags = sanitize_list(&item.tags);
        let mut symbols: Vec<String> = item
            .symbols
            .iter()
            .map(|symbol| sanitize_text(symbol).trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect();
        if symbols.is_empty() {
            symbols = infer_symbols(&title, &summary, &tags, &enabled);
        }
        let symbols_json = serde_json::to_string(&symbols).unwrap_or_else(|_| "[]".into());
        let tags_json = serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into());
        let asset = item.asset.as_deref().map(sanitize_text);
        let category = item.category.as_deref().map(sanitize_text);
        let (source_id, source_name, source_type) = item
            .source
            .as_ref()
            .map(|source| {
                (
                    sanitize_text(&source.id),
                    sanitize_text(&source.name),
                    sanitize_text(&source.kind),
                )
            })
            .unwrap_or_default();
        if let Some(event) = &item.event {
            let event_title = sanitize_text(&event.title);
            conn.execute(
                "INSERT INTO news_events(id,title,sources,messages,first_at,last_update_at,updated_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7) \
                 ON CONFLICT(id) DO UPDATE SET title=excluded.title, sources=excluded.sources, \
                 messages=excluded.messages, first_at=COALESCE(news_events.first_at, excluded.first_at), \
                 last_update_at=excluded.last_update_at, updated_at=excluded.updated_at",
                params![
                    event.id,
                    event_title,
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
                time_text,
                title,
                summary,
                normalize_sentiment(&item.sentiment),
                item.importance,
                symbols_json,
                source_id,
                source_name,
                source_type,
                item.url,
                original,
                tags_json,
                asset,
                category,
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

fn enabled_symbols(conn: &Connection) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT symbol FROM trading_symbols WHERE enabled != 0 ORDER BY sort_order, symbol",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |row| row.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// 清洗历史行里已落库的 U+FFFD，并为缺失 symbols 的消息补推断交易对。
pub fn backfill_clean(conn: &Connection) -> Result<usize, String> {
    let enabled = enabled_symbols(conn);
    let rows: Vec<(
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    )> = {
        let mut stmt = conn
            .prepare(
                "SELECT id,title,COALESCE(summary,''),COALESCE(original,''),COALESCE(tags,'[]'),\
                 COALESCE(symbols,'[]'),COALESCE(source_id,''),COALESCE(source_name,''),\
                 COALESCE(time_text,'') FROM news_messages",
            )
            .map_err(|error| error.to_string())?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    let mut changed = 0usize;
    for (id, title, summary, original, tags, symbols, source_id, source_name, time_text) in rows {
        let clean_title = sanitize_text(&title);
        let clean_summary = sanitize_text(&summary);
        let clean_original = sanitize_text(&original);
        let clean_source_id = sanitize_text(&source_id);
        let clean_source_name = sanitize_text(&source_name);
        let clean_time_text = sanitize_text(&time_text);
        let tag_values: Vec<String> =
            serde_json::from_str::<Vec<String>>(&tags).unwrap_or_default();
        let clean_tags = sanitize_list(&tag_values);
        let symbol_values: Vec<String> =
            serde_json::from_str::<Vec<String>>(&symbols).unwrap_or_default();
        let mut clean_symbols: Vec<String> = symbol_values
            .iter()
            .map(|symbol| sanitize_text(symbol).trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect();
        if clean_symbols.is_empty() {
            clean_symbols = infer_symbols(&clean_title, &clean_summary, &clean_tags, &enabled);
        }
        let new_tags = serde_json::to_string(&clean_tags).unwrap_or_else(|_| "[]".into());
        let new_symbols = serde_json::to_string(&clean_symbols).unwrap_or_else(|_| "[]".into());
        if clean_title != title
            || clean_summary != summary
            || clean_original != original
            || clean_source_id != source_id
            || clean_source_name != source_name
            || clean_time_text != time_text
            || new_tags != tags
            || new_symbols != symbols
        {
            conn.execute(
                "UPDATE news_messages SET title=?1,summary=?2,original=?3,source_id=?4,\
                 source_name=?5,time_text=?6,tags=?7,symbols=?8 WHERE id=?9",
                params![
                    clean_title,
                    clean_summary,
                    clean_original,
                    clean_source_id,
                    clean_source_name,
                    clean_time_text,
                    new_tags,
                    new_symbols,
                    id
                ],
            )
            .map_err(|error| error.to_string())?;
            changed += 1;
        }
    }
    let events: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare("SELECT id,title FROM news_events")
            .map_err(|error| error.to_string())?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, title) in events {
        let clean = sanitize_text(&title);
        if clean != title {
            conn.execute(
                "UPDATE news_events SET title=?1 WHERE id=?2",
                params![clean, id],
            )
            .map_err(|error| error.to_string())?;
            changed += 1;
        }
    }
    Ok(changed)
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
            sanitize_text(value["title"].as_str().unwrap_or("")),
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
    conn.query_row("SELECT COALESCE(MAX(id),0) FROM news_messages", [], |row| {
        row.get(0)
    })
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
            let symbols = parse_json(&row.get::<_, String>(7)?);

            let event_id: Option<i64> = row.get(18)?;
            let event_sources = row.get::<_, Option<i64>>(19).ok().flatten();
            let event_messages = row.get::<_, Option<i64>>(20).ok().flatten();
            let event_title = row
                .get::<_, Option<String>>(21)
                .ok()
                .flatten()
                .map(|title| sanitize_text(&title));
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "time": row.get::<_, Option<String>>(2)?.map(|text| sanitize_text(&text)),
                "title": sanitize_text(&row.get::<_, String>(3)?),
                "summary": sanitize_text(&row.get::<_, String>(4)?),
                "sentiment": row.get::<_, String>(5)?,
                "importance": row.get::<_, Option<i64>>(6)?,
                "symbols": symbols,
                "source": {
                    "id": row.get::<_, Option<String>>(8)?.map(|text| sanitize_text(&text)),
                    "name": row.get::<_, Option<String>>(9)?.map(|text| sanitize_text(&text)),
                    "type": row.get::<_, Option<String>>(10)?.map(|text| sanitize_text(&text)),
                },
                "url": row.get::<_, Option<String>>(11)?,
                "original": row.get::<_, Option<String>>(12)?.map(|text| sanitize_text(&text)),
                "tags": sanitize_json_strings(parse_json(&row.get::<_, String>(13)?)),
                "asset": row.get::<_, Option<String>>(14)?.map(|text| sanitize_text(&text)),
                "category": row.get::<_, Option<String>>(15)?.map(|text| sanitize_text(&text)),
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

fn sanitize_json_strings(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(text) => Value::String(sanitize_text(&text)),
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

/// 事件级情绪：多数票；平票或中性占多数时归为中性，避免同事件多来源标签互相打架。
fn aggregate_sentiment(up: i64, down: i64, neutral: i64) -> &'static str {
    if neutral >= up && neutral >= down {
        "neutral"
    } else if up > down {
        "up"
    } else if down > up {
        "down"
    } else {
        "neutral"
    }
}

fn merge_event_rows(rows: &[Value]) -> Value {
    let mut base = rows[0].clone();
    let mut up = 0_i64;
    let mut down = 0_i64;
    let mut neutral = 0_i64;
    let mut symbols: Vec<String> = Vec::new();
    for row in rows {
        match row["sentiment"].as_str().unwrap_or("neutral") {
            "up" => up += 1,
            "down" => down += 1,
            _ => neutral += 1,
        }
        if let Some(items) = row["symbols"].as_array() {
            for item in items {
                if let Some(symbol) = item.as_str() {
                    if !symbols.iter().any(|existing| existing == symbol) {
                        symbols.push(symbol.to_string());
                    }
                }
            }
        }
    }
    let title = base["event"]["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| base["title"].as_str().unwrap_or("").to_string());
    let min_id = rows
        .iter()
        .filter_map(|row| row["id"].as_i64())
        .min()
        .unwrap_or(0);
    if let Some(object) = base.as_object_mut() {
        object.insert("title".into(), json!(title));
        object.insert(
            "sentiment".into(),
            json!(aggregate_sentiment(up, down, neutral)),
        );
        object.insert(
            "sentiment_counts".into(),
            json!({"up": up, "down": down, "neutral": neutral}),
        );
        object.insert("symbols".into(), json!(symbols));
        object.insert("grouped_reports".into(), json!(rows.len()));
        object.insert("min_id".into(), json!(min_id));
    }
    base
}

/// 列表按事件合并多来源报道：同一 event_id 只返回一行，并聚合情绪与交易对。
pub fn query_grouped(conn: &Connection, filter: &QueryFilter) -> Result<Vec<Value>, String> {
    let fetch = QueryFilter {
        limit: 200,
        before_id: filter.before_id,
        sentiment: filter.sentiment.clone(),
        source: filter.source.clone(),
        symbol: filter.symbol.clone(),
        hours: filter.hours,
        event_id: filter.event_id,
    };
    let rows = query(conn, &fetch)?;
    let limit = filter.limit.clamp(1, 200) as usize;
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<Value>> =
        std::collections::HashMap::new();
    for row in rows {
        let key = row
            .get("event")
            .and_then(|event| event.get("id"))
            .and_then(Value::as_i64)
            .map(|id| format!("e{id}"))
            .unwrap_or_else(|| format!("m{}", row["id"].as_i64().unwrap_or(0)));
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(row);
    }
    let mut out = Vec::new();
    for key in order {
        if out.len() >= limit {
            break;
        }
        let Some(rows) = groups.remove(&key) else {
            continue;
        };
        if rows.len() == 1 {
            if let Some(row) = rows.into_iter().next() {
                out.push(row);
            }
        } else {
            out.push(merge_event_rows(&rows));
        }
    }
    Ok(out)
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
            let symbols = parse_json(&row.get::<_, String>(7)?);
            let tags = parse_json(&row.get::<_, String>(13)?);
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "time": row.get::<_, Option<String>>(2)?.map(|text| sanitize_text(&text)),
                "title": sanitize_text(&row.get::<_, String>(3)?),
                "summary": sanitize_text(&row.get::<_, String>(4)?),
                "sentiment": row.get::<_, String>(5)?,
                "importance": row.get::<_, Option<i64>>(6)?,
                "symbols": symbols,
                "source": {
                    "id": row.get::<_, Option<String>>(8)?.map(|text| sanitize_text(&text)),
                    "name": row.get::<_, Option<String>>(9)?.map(|text| sanitize_text(&text)),
                    "type": row.get::<_, Option<String>>(10)?.map(|text| sanitize_text(&text)),
                },
                "url": row.get::<_, Option<String>>(11)?,
                "original": row.get::<_, Option<String>>(12)?.map(|text| sanitize_text(&text)),
                "tags": sanitize_json_strings(tags),
            }))
        })
        .map_err(|error| error.to_string())?;
    Ok(rows.filter_map(Result::ok).collect())
}

pub fn overview(conn: &Connection, hours: i64) -> Result<Value, String> {
    // 窗口起点按整分钟对齐：前后台在同一分钟内请求得到同一份统计，避免 24h 滑动窗口
    // 因请求相差几十秒而出现两个不同的利好/利空计数。
    let now_ms = crate::now_millis();
    let window_end = ((now_ms + 59_999) / 60_000) * 60_000;
    let since = window_end - hours.max(1) * 3_600_000;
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
        .query_row(
            "SELECT COUNT(*) FROM news_messages WHERE ts>=?1",
            [since],
            |row| row.get(0),
        )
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
        "window_end": window_end / 1000,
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
                    "title": sanitize_text(&row.get::<_, String>(1)?),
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
                "title": sanitize_text(&row.get::<_, String>(0)?),
                "summary": sanitize_text(&row.get::<_, String>(1)?),
                "sentiment": row.get::<_, String>(2)?,
                "source": row.get::<_, Option<String>>(3)?.map(|text| sanitize_text(&text)),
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
        crate::schema::migrate(&conn).unwrap();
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

    #[test]
    fn ingest_sanitizes_text_and_infers_symbols() {
        let conn = conn();
        let mut bad = item(10, "down");
        bad.title = "铜、\u{FFFD}\u{FFFD}\u{FFFD}特币与比特币".into();
        bad.summary = "上游正文\u{FFFD}\u{FFFD}损坏".into();
        bad.symbols = vec![];
        bad.tags = vec!["#利好".into(), "#抗\u{FFFD}子".into()];
        bad.event = Some(crate::news::client::EventRef {
            id: 77,
            messages: 1,
            sources: 1,
            title: "事件\u{FFFD}标题".into(),
            ..Default::default()
        });
        ingest(&conn, &[bad]).unwrap();
        let rows = query(
            &conn,
            &QueryFilter {
                limit: 10,
                before_id: None,
                sentiment: None,
                source: None,
                symbol: None,
                hours: None,
                event_id: None,
            },
        )
        .unwrap();
        assert_eq!(rows[0]["title"], "铜、特币与比特币");
        assert_eq!(rows[0]["summary"], "上游正文损坏");
        assert_eq!(rows[0]["tags"], json!(["#利好", "#抗子"]));
        assert_eq!(rows[0]["event"]["title"], "事件标题");
        assert!(rows[0]["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol == "BTCUSDT"));
        let stored: String = conn
            .query_row("SELECT title FROM news_messages WHERE id=10", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, "铜、特币与比特币");
    }

    #[test]
    fn query_grouped_merges_same_event_with_consistent_sentiment() {
        let conn = conn();
        let mut first = item(20, "up");
        first.event = Some(crate::news::client::EventRef {
            id: 18878,
            messages: 2,
            sources: 2,
            title: "同一事件".into(),
            ..Default::default()
        });
        first.symbols = vec![];
        first.title = "MetaMask接入Arcus".into();
        let mut second = item(21, "neutral");
        second.ts = first.ts - 1000;
        second.event = Some(crate::news::client::EventRef {
            id: 18878,
            messages: 2,
            sources: 2,
            title: "同一事件".into(),
            ..Default::default()
        });
        second.symbols = vec!["ETHUSDT".into()];
        second.title = "Arcus集成至MetaMask Swaps".into();
        ingest(&conn, &[first, second, item(22, "down")]).unwrap();
        let grouped = query_grouped(
            &conn,
            &QueryFilter {
                limit: 10,
                before_id: None,
                sentiment: None,
                source: None,
                symbol: None,
                hours: None,
                event_id: None,
            },
        )
        .unwrap();
        assert_eq!(grouped.len(), 2, "同一事件的两条报道合并成一行");
        let merged = grouped
            .iter()
            .find(|row| row["event"]["id"] == 18878)
            .expect("缺少合并事件");
        assert_eq!(merged["title"], "同一事件");
        assert_eq!(merged["sentiment"], "neutral", "利好与中性平票归中性");
        assert_eq!(merged["sentiment_counts"]["up"], 1);
        assert_eq!(merged["sentiment_counts"]["neutral"], 1);
        assert_eq!(merged["grouped_reports"], 2);
        assert_eq!(merged["symbols"], json!(["ETHUSDT"]));
        assert!(grouped.iter().any(|row| row["id"] == 22));
    }

    #[test]
    fn query_sanitizes_legacy_garbled_rows() {
        let conn = conn();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,summary,sentiment,symbols,fetched_at) \
             VALUES(30,?1,'铜、\u{FFFD}\u{FFFD}\u{FFFD}特币','正文\u{FFFD}损坏','neutral','[]',?1)",
            [crate::now_millis()],
        )
        .unwrap();
        let rows = query(
            &conn,
            &QueryFilter {
                limit: 10,
                before_id: None,
                sentiment: None,
                source: None,
                symbol: None,
                hours: None,
                event_id: None,
            },
        )
        .unwrap();
        assert_eq!(rows[0]["title"], "铜、特币");
        assert_eq!(rows[0]["summary"], "正文损坏");
    }

    #[test]
    fn backfill_clean_repairs_legacy_rows_and_symbols() {
        let conn = conn();
        conn.execute_batch(
            "INSERT INTO news_messages(id,event_id,ts,title,summary,sentiment,symbols,tags,fetched_at) \
             VALUES(40,99,1,'比特币\u{FFFD}新闻','摘要','down','[]','[]',1); \
             INSERT INTO news_events(id,title,sources,messages,updated_at) \
             VALUES(99,'事件\u{FFFD}标题',1,1,1);",
        )
        .unwrap();
        let changed = backfill_clean(&conn).unwrap();
        assert!(changed >= 2);
        let (title, symbols): (String, String) = conn
            .query_row(
                "SELECT title,symbols FROM news_messages WHERE id=40",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "比特币新闻");
        assert!(
            symbols.contains("BTCUSDT"),
            "空 symbols 要补推断值: {symbols}"
        );
        let event_title: String = conn
            .query_row("SELECT title FROM news_events WHERE id=99", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(event_title, "事件标题");
    }

    #[test]
    fn overview_reports_minute_aligned_window_end() {
        let conn = conn();
        ingest(&conn, &[item(50, "up")]).unwrap();
        let value = overview(&conn, 24).unwrap();
        assert_eq!(value["total"], 1);
        let window_end = value["window_end"].as_i64().unwrap();
        assert_eq!(window_end % 60, 0, "窗口截止按整分钟对齐");
        assert!(window_end * 1000 >= crate::now_millis());
    }
}
