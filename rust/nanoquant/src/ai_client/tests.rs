use super::*;
use std::sync::Mutex;

#[test]
fn ai_config_default_review_budget() {
    let cfg = AiConfig::default();
    assert_eq!(cfg.review_budget_sec, 20);
}

struct FakeTransport {
    posts: Mutex<Vec<HttpReply>>,
    gets: Mutex<Vec<HttpReply>>,
    seen_posts: Mutex<Vec<Value>>,
    seen_urls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new(posts: Vec<HttpReply>, gets: Vec<HttpReply>) -> Self {
        Self {
            posts: Mutex::new(posts),
            gets: Mutex::new(gets),
            seen_posts: Mutex::new(Vec::new()),
            seen_urls: Mutex::new(Vec::new()),
        }
    }
}

impl AiTransport for FakeTransport {
    fn post_json<'a>(
        &'a self,
        _url: &'a str,
        _headers: &'a [(String, String)],
        body: &'a Value,
        _timeout_secs: u64,
    ) -> BoxFuture<'a, Result<HttpReply, String>> {
        self.seen_posts.lock().unwrap().push(body.clone());
        let reply = self
            .posts
            .lock()
            .unwrap()
            .drain(..1)
            .next()
            .unwrap_or(HttpReply {
                status: 500,
                body: "fixture exhausted".to_string(),
            });
        Box::pin(async move { Ok(reply) })
    }

    fn get_json<'a>(
        &'a self,
        url: &'a str,
        _headers: &'a [(String, String)],
        _timeout_secs: u64,
    ) -> BoxFuture<'a, Result<HttpReply, String>> {
        self.seen_urls.lock().unwrap().push(url.to_string());
        let reply = self
            .gets
            .lock()
            .unwrap()
            .drain(..1)
            .next()
            .unwrap_or(HttpReply {
                status: 404,
                body: "not found".to_string(),
            });
        Box::pin(async move { Ok(reply) })
    }
}

fn fixture_db(path: &std::path::Path) -> Db {
    let _ = std::fs::remove_file(path);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, purpose TEXT, \
             ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT); \
             INSERT INTO app_settings VALUES('ai','{\"max_calls_per_hour\":2,\"timeout_sec\":5}',0);",
        )
        .unwrap();
    drop(conn);
    Db::open(path.to_str().unwrap()).unwrap()
}

fn provider() -> ProviderConfig {
    ProviderConfig {
        id: 1,
        name: "alpha".to_string(),
        protocol: "openai_chat".to_string(),
        base_url: "https://api.example.com/v1".to_string(),
        api_key: "sk-test".to_string(),
        model: "deepseek-v4".to_string(),
        temperature: 0.2,
        max_tokens: 1024,
        reasoning_effort: "high".to_string(),
        timeout_sec: 5,
        json_mode: true,
    }
}

#[test]
fn log_call_records_the_current_trade_mode() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, \
               purpose TEXT, ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, \
               completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT, mode TEXT); \
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             INSERT INTO engine_state VALUES('mode','live',0);",
    )
    .unwrap();
    let db = Db {
        path: String::new(),
        conn: std::sync::Arc::new(Mutex::new(conn)),
    };

    let id = log_call(&db, &provider(), "review", true, 120, 10, 5, 0.01, "", "");

    assert!(id > 0);
    let mode: String = db
        .lock()
        .query_row("SELECT mode FROM ai_call_logs WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(mode, "live", "AI 日志必须带上当时的交易环境");
}

#[test]
fn join_url_matches_legacy_candidates() {
    assert_eq!(
        join_url("https://api.deepseek.com/v1", "openai_chat").unwrap(),
        "https://api.deepseek.com/v1/chat/completions"
    );
    assert_eq!(
        join_url("https://gw.example.com/openai", "openai_chat").unwrap(),
        "https://gw.example.com/openai/chat/completions"
    );
    assert_eq!(
        join_url("https://api.anthropic.com", "anthropic_messages").unwrap(),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        join_url("https://api.openai.com/v1", "openai_responses").unwrap(),
        "https://api.openai.com/v1/responses"
    );
    assert!(join_url("", "openai_chat").is_err());
}

#[test]

fn extract_json_handles_fences_prose_and_trailing_commas() {
    let fenced = "说明\n```json\n{\"a\":\"L\",\"c\":0.5,}\n```";
    let data = extract_json(fenced).unwrap();
    assert_eq!(data.get("a").unwrap(), "L");
    let prose = "answer: {\"action\":\"hold\"} tail";
    assert_eq!(extract_json(prose).unwrap().get("action").unwrap(), "hold");
    assert!(extract_json("   ").is_err());
}

#[test]
fn extract_json_escapes_raw_control_chars() {
    // 部分模型会把控制字符原样塞进 JSON 字符串，serde 会拒绝；清洗后应能解析。
    let text = "{\"a\":\"L\u{1}M\u{1f}\",\"c\":0.5}";
    let data = extract_json(text).unwrap();
    assert_eq!(
        data.get("a").and_then(Value::as_str),
        Some("L\u{1}M\u{1f}"),
        "清洗只做转义，不能改写字符串内容"
    );
    assert_eq!(data.get("c").and_then(Value::as_f64), Some(0.5));
}

#[test]
fn ai_total_timeout_is_a_hard_upper_bound_for_each_request() {
    assert_eq!(
        effective_timeout_sec(120, 45),
        45,
        "供应商行 120s 不能越过 ai.timeout_sec=45s"
    );
    assert_eq!(effective_timeout_sec(5, 45), 5, "只能收紧，不能放大");
    assert_eq!(effective_timeout_sec(120, 0), 120, "0 表示不额外限制");
    assert_eq!(effective_timeout_sec(0, 45), 1, "供应商超时至少 1 秒");
}

#[test]
fn provider_timeout_is_capped_by_recent_p95() {
    assert_eq!(capped_timeout_sec(45, None, 15), 45, "没有样本时保持配置值");
    assert_eq!(
        capped_timeout_sec(45, Some(500.0), 15),
        2,
        "p95×3 低于 2 秒时按 2 秒保底"
    );
    assert_eq!(capped_timeout_sec(45, Some(3_000.0), 15), 9, "p95×3 = 9 秒");
    assert_eq!(
        capped_timeout_sec(45, Some(60_000.0), 15),
        15,
        "入场复核封顶 15 秒"
    );
    assert_eq!(
        capped_timeout_sec(5, Some(3_000.0), 15),
        5,
        "封顶只能收紧，不能放大配置值"
    );
}

#[test]
fn review_purposes_use_provider_timeout_without_p95_cap() {
    for purpose in [
        "review",
        "engine_review",
        "batch_review",
        "global_review",
        "evolution_review",
        "parameter_tuning",
    ] {
        assert!(
            timeout_cap_for_purpose(purpose).is_none(),
            "{purpose} 是长任务，直接用供应商配置的超时"
        );
    }
    assert_eq!(
        timeout_cap_for_purpose("diagnose"),
        Some(15),
        "诊断探针仍是短调用，按 p95 收紧"
    );
}

#[test]
fn budget_blocks_hourly_rate() {
    let path = std::env::temp_dir().join("nq-ai-budget.db");
    let db = fixture_db(&path);
    let cfg = read_ai_config(&db);
    let conn = db.lock();
    assert_eq!(cfg.max_calls_per_hour, 2);
    assert!(budget_blocked(&conn, &cfg, 10_000).is_none());
    set_state_i64(&conn, "ai_calls_hour_bucket", 10_000 / 3600);
    set_state_i64(&conn, "ai_calls_hour_count", 2);
    assert!(budget_blocked(&conn, &cfg, 10_000)
        .unwrap()
        .contains("本小时"));
    drop(conn);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn chat_drops_reasoning_effort_after_400_and_retries_once() {
    let path = std::env::temp_dir().join("nq-ai-retry.db");
    let db = fixture_db(&path);
    let transport = FakeTransport::new(
            vec![
                HttpReply {
                    status: 400,
                    body: "{\"error\":\"unsupported reasoning_effort\"}".to_string(),
                },
                HttpReply {
                    status: 200,
                    body: "{\"choices\":[{\"message\":{\"content\":\"{\\\"a\\\":\\\"H\\\"}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}".to_string(),
                },
            ],
            Vec::new(),
        );
    let messages = vec![ChatMessage::new("user", "decide")];
    let mut call = ChatCall::new(&messages, "decision");
    call.retries = 1;
    let outcome = chat(&transport, &db, &provider(), call).await;
    assert!(outcome.ok, "第二次请求应成功: {}", outcome.error);
    assert_eq!(outcome.text, "{\"a\":\"H\"}");
    let seen = transport.seen_posts.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].get("reasoning_effort").is_some());
    assert!(seen[1].get("reasoning_effort").is_none());
    assert!(seen[1].get("response_format").is_none());
    let conn = db.lock();
    let logs: i64 = conn
        .query_row("SELECT COUNT(*) FROM ai_call_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(logs, 1, "成功调用必须留痕");
    drop(conn);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn chat_outcome_carries_its_own_log_id() {
    let path = std::env::temp_dir().join("nq-ai-log-id.db");
    let db = fixture_db(&path);
    let body = "{\"choices\":[{\"message\":{\"content\":\"{\\\"a\\\":\\\"H\\\"}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}";
    let transport = FakeTransport::new(
        vec![HttpReply {
            status: 200,
            body: body.to_string(),
        }],
        Vec::new(),
    );
    let messages = vec![ChatMessage::new("user", "decide")];
    let outcome = chat(
        &transport,
        &db,
        &provider(),
        ChatCall::new(&messages, "decision"),
    )
    .await;
    assert!(outcome.ok, "{}", outcome.error);
    assert!(outcome.log_id > 0);
    let conn = db.lock();
    let found: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ai_call_logs WHERE id=?1",
            [outcome.log_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, 1);
    drop(conn);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn chat_marks_truncated_output_as_failure() {
    let path = std::env::temp_dir().join("nq-ai-truncate.db");
    let db = fixture_db(&path);
    let transport = FakeTransport::new(
            vec![HttpReply {
                status: 200,
                body: "{\"choices\":[{\"message\":{\"content\":\"\"},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}".to_string(),
            }],
            Vec::new(),
        );
    let messages = vec![ChatMessage::new("user", "decide")];
    let mut call = ChatCall::new(&messages, "decision");
    call.retries = 0;
    let outcome = chat(&transport, &db, &provider(), call).await;
    assert!(!outcome.ok);
    assert!(outcome.error.contains("截断"), "{}", outcome.error);
    assert_eq!(outcome.finish_reason, "length");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn truncation_hint_scales_with_budget() {
    assert!(output_problem("", "length", 400).contains("探针预算偏小"));
    assert!(output_problem("", "length", 1024).contains("提到 3000+"));
    let large = output_problem("", "length", 8000);
    assert!(large.contains("预算已较大"), "{large}");
    assert!(
        !large.contains("提到 3000+"),
        "预算已 8000 时不得再建议提到 3000+"
    );
}
