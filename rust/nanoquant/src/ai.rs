//! AI 调用记录。对齐 `api/routes/ai.py` 的日志与用量两个只读接口。
//!
//! 用量窗口是滚动 30 天；只统计调用次数、成功/失败与 tokens，不返回费用或预算。
//! `purpose` 用前缀匹配，`decision` 能带出 `decision:scan` 这类细分用途。

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/ai/logs", get(logs))
        .route("/ai/usage", get(usage))
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    purpose: String,
}

fn default_limit() -> i64 {
    60
}

async fn logs(State(db): State<Db>, Query(q): Query<LogsQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 500);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "error": "数据库不可用"}).into();
    };
    let (sql, args): (String, Vec<String>) = if q.purpose.is_empty() {
        ("SELECT id, ts, provider, model, purpose, ok, latency_ms, prompt_tokens, completion_tokens, error, raw_text \
          FROM ai_call_logs ORDER BY ts DESC LIMIT ?1".to_string(), vec![limit.to_string()])
    } else {
        ("SELECT id, ts, provider, model, purpose, ok, latency_ms, prompt_tokens, completion_tokens, error, raw_text \
          FROM ai_call_logs WHERE purpose LIKE ?1 || '%' ORDER BY ts DESC LIMIT ?2".to_string(), vec![q.purpose, limit.to_string()])
    };
    let mut stmt = conn.prepare(&sql).expect("prepare logs");
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "provider": r.get::<_, String>(2)?,
                "model": r.get::<_, String>(3)?,
                "purpose": r.get::<_, String>(4)?,
                "ok": r.get::<_, i64>(5)? != 0,
                "latency_ms": r.get::<_, i64>(6)?,
                "prompt_tokens": r.get::<_, i64>(7)?,
                "completion_tokens": r.get::<_, i64>(8)?,
                "error": r.get::<_, String>(9)?,
                "raw_text": r.get::<_, String>(10)?,
            }))
        })
        .expect("query logs")
        .collect::<Result<_, _>>()
        .expect("log rows");
    json!({ "items": items }).into()
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn percentile_ms(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some(sorted[rank])
}

fn latency_summary(values: &mut [i64]) -> Value {
    if values.is_empty() {
        return json!({"samples": 0, "p50_ms": null, "p95_ms": null, "p99_ms": null, "max_ms": null});
    }
    values.sort_unstable();
    json!({
        "samples": values.len(),
        "p50_ms": percentile_ms(values, 0.50),
        "p95_ms": percentile_ms(values, 0.95),
        "p99_ms": percentile_ms(values, 0.99),
        "max_ms": values.last().copied(),
    })
}

/// 失败原因归类：只用于聚合展示，保留原始 error 字段在调用日志里。
fn classify_error(error: &str) -> &'static str {
    let lower = error.to_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") || error.contains("超时") {
        "超时"
    } else if lower.contains("finish_reason=length")
        || lower.contains("max_tokens")
        || error.contains("截断")
    {
        "输出截断"
    } else if lower.contains("429") || lower.contains("rate limit") || error.contains("限流") {
        "限流"
    } else if lower.contains("json")
        || lower.contains("parse")
        || error.contains("解析")
        || error.contains("无效")
    {
        "响应解析失败"
    } else if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || error.contains("鉴权")
        || error.contains("key")
    {
        "鉴权失败"
    } else if lower.contains("network")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("error sending request")
    {
        "网络错误"
    } else if error.trim().is_empty() {
        "未知"
    } else {
        "其他"
    }
}

#[derive(Default)]
struct UsageBucket {
    calls: i64,
    ok: i64,
    errors: i64,
    tokens: i64,
    latencies: Vec<i64>,
}

impl UsageBucket {
    fn record(&mut self, ok: bool, latency_ms: i64, tokens: i64) {
        self.calls += 1;
        self.tokens += tokens;
        if ok {
            self.ok += 1;
        } else {
            self.errors += 1;
        }
        if latency_ms > 0 {
            self.latencies.push(latency_ms);
        }
    }

    fn failure_rate_pct(&self) -> f64 {
        if self.calls > 0 {
            round2(self.errors as f64 / self.calls as f64 * 100.0)
        } else {
            0.0
        }
    }

    fn to_json(&self) -> Value {
        let mut latencies = self.latencies.clone();
        json!({
            "calls": self.calls,
            "ok": self.ok,
            "errors": self.errors,
            "failure_rate_pct": self.failure_rate_pct(),
            "tokens": self.tokens,
            "latency_ms": latency_summary(&mut latencies),
        })
    }
}

/// 供系统诊断复用的近期调用健康摘要。
pub(crate) fn health_summary(conn: &rusqlite::Connection, since: i64) -> Value {
    let Ok(mut stmt) = conn.prepare("SELECT ok, latency_ms FROM ai_call_logs WHERE ts >= ?1")
    else {
        return json!({"calls": 0, "failures": 0, "failure_rate_pct": 0.0, "latency_ms": latency_summary(&mut Vec::new())});
    };
    let Ok(rows) = stmt.query_map([since], |row| {
        Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)?))
    }) else {
        return json!({"calls": 0, "failures": 0, "failure_rate_pct": 0.0, "latency_ms": latency_summary(&mut Vec::new())});
    };
    let mut calls = 0_i64;
    let mut failures = 0_i64;
    let mut latencies = Vec::new();
    for (ok, latency_ms) in rows.flatten() {
        calls += 1;
        if !ok {
            failures += 1;
        }
        if latency_ms > 0 {
            latencies.push(latency_ms);
        }
    }
    json!({
        "calls": calls,
        "failures": failures,
        "failure_rate_pct": if calls > 0 { round2(failures as f64 / calls as f64 * 100.0) } else { 0.0 },
        "latency_ms": latency_summary(&mut latencies),
    })
}

async fn usage(State(db): State<Db>) -> Json<Value> {
    let now = crate::now();
    let since_30d = now - 30 * 86400;
    let since_24h = now - 86400;
    let Ok(conn) = db.read() else {
        return json!({
            "by_day": [],
            "by_provider": [],
            "by_purpose": [],
            "error_breakdown": [],
            "total_30d": {"calls": 0, "calls_24h": 0},
            "error": "数据库不可用",
        })
        .into();
    };
    let mut stmt = conn
        .prepare(
            "SELECT ts, provider, purpose, ok, latency_ms, prompt_tokens, completion_tokens, error \
             FROM ai_call_logs WHERE ts >= ?1",
        )
        .expect("prepare usage");
    let rows: Vec<(i64, String, String, i64, i64, i64, i64, String)> = stmt
        .query_map([since_30d], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .expect("query usage")
        .collect::<Result<_, _>>()
        .expect("usage rows");

    let mut by_day: std::collections::BTreeMap<String, (i64, i64, i64)> =
        std::collections::BTreeMap::new();
    let mut by_provider: std::collections::BTreeMap<String, UsageBucket> =
        std::collections::BTreeMap::new();
    let mut by_purpose: std::collections::BTreeMap<String, UsageBucket> =
        std::collections::BTreeMap::new();
    let mut errors: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let mut all_latencies = Vec::new();
    let mut calls_24h = 0_i64;
    let mut failed_24h = 0_i64;
    let mut failed_30d = 0_i64;
    for (ts, provider, purpose, ok, latency_ms, prompt, completion, error) in &rows {
        let ok = *ok != 0;
        let tokens = prompt + completion;
        let day = local_day(&conn, *ts);
        let d = by_day.entry(day).or_insert((0, 0, 0));
        d.0 += 1;
        d.1 += i64::from(ok);
        d.2 += tokens;
        let provider_name = if provider.is_empty() {
            "unknown"
        } else {
            provider
        };
        by_provider
            .entry(provider_name.to_string())
            .or_default()
            .record(ok, *latency_ms, tokens);
        let purpose_name = if purpose.is_empty() {
            "unknown"
        } else {
            purpose.as_str()
        };
        by_purpose
            .entry(purpose_name.to_string())
            .or_default()
            .record(ok, *latency_ms, tokens);
        if *latency_ms > 0 {
            all_latencies.push(*latency_ms);
        }
        if !ok {
            failed_30d += 1;
            *errors.entry(classify_error(error).to_string()).or_insert(0) += 1;
            if *ts >= since_24h {
                failed_24h += 1;
            }
        }
        if *ts >= since_24h {
            calls_24h += 1;
        }
    }
    let days: Vec<Value> = by_day
        .iter()
        .map(|(date, (calls, ok, tokens))| json!({"date": date, "calls": calls, "ok": ok, "tokens": tokens}))
        .collect();
    let mut providers: Vec<(&String, &UsageBucket)> = by_provider.iter().collect();
    providers.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(b.0)));
    let providers: Vec<Value> = providers
        .into_iter()
        .map(|(name, bucket)| {
            let mut value = bucket.to_json();
            if let Some(object) = value.as_object_mut() {
                object.insert("provider".into(), json!(name));
            }
            value
        })
        .collect();
    let mut purposes: Vec<(&String, &UsageBucket)> = by_purpose.iter().collect();
    purposes.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(b.0)));
    let purposes: Vec<Value> = purposes
        .into_iter()
        .map(|(name, bucket)| {
            let mut value = bucket.to_json();
            if let Some(object) = value.as_object_mut() {
                object.insert("purpose".into(), json!(name));
            }
            value
        })
        .collect();
    let mut error_breakdown: Vec<(&String, &i64)> = errors.iter().collect();
    error_breakdown.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let error_breakdown: Vec<Value> = error_breakdown
        .into_iter()
        .map(|(category, count)| json!({"category": category, "count": count}))
        .collect();
    let total_calls = rows.len() as i64;
    json!({
        "by_day": days,
        "by_provider": providers,
        "by_purpose": purposes,
        "error_breakdown": error_breakdown,
        "total_30d": {
            "calls": total_calls,
            "ok": total_calls - failed_30d,
            "failed": failed_30d,
            "failure_rate_pct": if total_calls > 0 { round2(failed_30d as f64 / total_calls as f64 * 100.0) } else { 0.0 },
            "calls_24h": calls_24h,
            "failed_24h": failed_24h,
            "failure_rate_24h_pct": if calls_24h > 0 { round2(failed_24h as f64 / calls_24h as f64 * 100.0) } else { 0.0 },
        },
        "latency_ms": latency_summary(&mut all_latencies),
        "generated_at": now,
    })
    .into()
}

fn local_day(conn: &rusqlite::Connection, ts: i64) -> String {
    conn.query_row(
        "SELECT strftime('%Y-%m-%d', ?1, 'unixepoch', 'localtime')",
        [ts],
        |r| r.get(0),
    )
    .unwrap_or_else(|_| "1970-01-01".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn seed(path: &std::path::Path) -> Db {
        let _ = std::fs::remove_file(path);
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, purpose TEXT, \
             ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT); \
             INSERT INTO app_settings VALUES('ai','{\"max_calls_per_hour\":30}',0); \
             INSERT INTO ai_call_logs VALUES(1,strftime('%s','now')-1000,'alpha','m','decision:scan',1,10,100,50,0.125,'','{}'); \
             INSERT INTO ai_call_logs VALUES(2,strftime('%s','now')-500,'','m','decision:manage',0,20,10,0,0.0,'超时',''); \
             INSERT INTO ai_call_logs VALUES(3,strftime('%s','now')-40*86400,'alpha','m','decision',1,5,1,1,9.0,'','');",
        )
        .unwrap();
        drop(conn);
        Db::open(path.to_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn logs_filter_by_purpose_prefix_newest_first() {
        let path = std::env::temp_dir().join("nq-ai-logs.db");
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(seed(&path));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ai/logs?purpose=decision")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        let items = body["items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            3,
            "前缀 decision 应带出 decision:scan 与 decision:manage"
        );
        assert!(items[0]["ts"].as_i64().unwrap() >= items[1]["ts"].as_i64().unwrap());
        assert_eq!(items.iter().find(|i| i["id"] == 2).unwrap()["ok"], false);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn usage_drops_rows_older_than_thirty_days_and_sorts_providers_by_calls() {
        let path = std::env::temp_dir().join("nq-ai-usage.db");
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(seed(&path));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ai/usage")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["total_30d"]["calls"], 2, "40 天前的调用不进 30 天窗口");
        assert_eq!(body["total_30d"]["calls_24h"], 2);
        assert!(body.get("budget").is_none(), "用量接口不再返回预算字段");
        assert!(
            body["total_30d"].get("cost_usd").is_none(),
            "用量接口不再返回费用字段"
        );
        assert_eq!(
            body["by_provider"][0]["provider"], "alpha",
            "调用次数多的排前面"
        );
        assert_eq!(
            body["by_provider"][1]["provider"], "unknown",
            "空提供方归到 unknown"
        );
        assert_eq!(body["by_provider"][1]["errors"], 1);
        assert!(
            body["by_provider"][0].get("cost").is_none(),
            "按供应商聚合不再返回成本"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn usage_reports_latency_failure_rate_and_error_breakdown() {
        let path = std::env::temp_dir().join("nq-ai-usage-stats.db");
        let app = Router::new()
            .nest("/api/v1", routes())
            .with_state(seed(&path));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ai/usage")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["total_30d"]["calls"], 2);
        assert_eq!(body["total_30d"]["failed"], 1);
        assert_eq!(body["total_30d"]["failure_rate_pct"], 50.0);
        assert_eq!(body["total_30d"]["failed_24h"], 1);
        assert_eq!(body["total_30d"]["failure_rate_24h_pct"], 50.0);
        assert_eq!(body["latency_ms"]["samples"], 2);
        assert_eq!(body["latency_ms"]["max_ms"], 20);
        assert_eq!(body["error_breakdown"][0]["category"], "超时");
        assert_eq!(body["error_breakdown"][0]["count"], 1);
        let purpose = body["by_purpose"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["purpose"] == "decision:manage")
            .unwrap();
        assert_eq!(purpose["errors"], 1);
        assert_eq!(purpose["latency_ms"]["max_ms"], 20);
        assert!(body["by_provider"][0]["failure_rate_pct"].is_number());
        assert!(body["generated_at"].is_number());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn classify_error_maps_common_failures() {
        assert_eq!(classify_error("AI 复核超时"), "超时");
        assert_eq!(
            classify_error("输出被 max_tokens=1200 截断 (finish_reason=length)"),
            "输出截断"
        );
        assert_eq!(classify_error("HTTP 429 rate limit"), "限流");
        assert_eq!(classify_error("JSON 解析失败"), "响应解析失败");
        assert_eq!(classify_error("error sending request for url"), "网络错误");
        assert_eq!(classify_error(""), "未知");
    }
}
