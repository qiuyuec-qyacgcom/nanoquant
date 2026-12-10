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
fn output_problem_attributes_truncation_and_thinking_only_output() {
    assert!(output_problem("正文", "stop", 1000).is_empty());
    assert!(output_problem("", "length", 128).contains("截断"));
    assert!(output_problem("", "length", 1024).contains("3000+"));
    assert!(output_problem("", "length", 4096).contains("预算已较大"));
    assert!(output_problem("", "stop", 4096).contains("thinking"));
}

#[test]
fn parses_v1_and_v2_decisions_into_chinese_fields() {
    let v1 = r#"{"action":"LONG","reason":"突破","risk_flags":["a"]}"#;
    let decision = parse_decision(v1, None).unwrap();
    assert_eq!(decision.action, "open_long");

    let v2 = r#"{"a":"S","r":[1,9],"k":[16],"x":2,"n":{"rsi":71.25},"f":"fade rally"}"#;
    let decision = parse_decision(v2, None).unwrap();
    assert_eq!(decision.action, "open_short");
    assert!(decision.reason.contains("趋势结构与信号方向一致"));
    assert!(decision.reason.contains("预期波动不足以覆盖双边手续费"));
    assert!(decision.reason.contains("RSI 71.25"));
    assert!(decision.reason.contains("fade rally"));
    assert_eq!(decision.risk_flags.len(), 1);
    assert!(decision.invalidation.contains("EMA21"));
}

#[test]
fn legacy_ai_leverage_and_stop_fields_are_ignored() {
    let ctx = json!({"price": 100.0});
    let v2 = r#"{"a":"S","l":12,"m":20,"s":1.5,"t":3,"r":[1],"k":[9],"x":2}"#;
    let decision = parse_decision(v2, Some(&ctx)).unwrap();
    assert_eq!(
        decision.action, "open_short",
        "遗留仓位字段不应影响动作解析"
    );
    assert!(!decision.reason.is_empty(), "理由仍应正常生成");

    let v1 = r#"{"action":"long","leverage":12,"margin_pct":20,"sl_pct":1.5,"tp_pct":3,"reason":"突破"}"#;
    let decision = parse_decision(v1, Some(&ctx)).unwrap();
    assert_eq!(decision.action, "open_long");
    assert_eq!(decision.reason, "突破");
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

#[tokio::test]
async fn fetch_remote_models_falls_back_to_v1_when_first_candidate_fails() {
    let transport = FakeTransport::new(
        Vec::new(),
        vec![
            HttpReply {
                status: 404,
                body: "not found".to_string(),
            },
            HttpReply {
                status: 200,
                body: "{\"data\":[{\"id\":\"m2\"},{\"id\":\"m1\"},{\"id\":\"m1\"}]}".to_string(),
            },
        ],
    );
    let result = fetch_remote_models(
        &transport,
        "https://api.example.com/v1",
        "k",
        "openai_chat",
        5,
    )
    .await;
    assert_eq!(result["ok"], true);
    assert_eq!(result["total"], 2);
    assert_eq!(result["models"][0]["id"], "m1", "结果按 id 排序并去重");
    let urls = transport.seen_urls.lock().unwrap();
    assert_eq!(urls[0], "https://api.example.com/v1/models");
    assert_eq!(urls[1], "https://api.example.com/models");
}

#[test]
fn v2_extended_fields_are_parsed() {
    let ctx = json!({"price": 100.0});
    let text = r#"{"a":"L","c":0.7,"l":5,"m":20,"s":30,"t":60,
        "why":"趋势向上，量能放大","risk":"上方套牢盘密集","inv":"跌破 EMA21",
        "ip":95.0,"vb":6,"dq":0.8,"rr":1.5,"ep":100.2}"#;
    let d = parse_decision(text, Some(&ctx)).unwrap();
    assert_eq!(d.reason, "趋势向上，量能放大");
    assert_eq!(d.invalidation, "跌破 EMA21");
    assert_eq!(d.invalidation_price, Some(95.0));
    assert_eq!(d.valid_bars, Some(6));
    assert_eq!(d.data_quality, Some(0.8));
    assert_eq!(d.rr_target, Some(1.5));
    assert_eq!(d.entry_price, Some(100.2));
}

#[test]
fn free_text_fields_keep_chinese_and_respect_total_budget() {
    let ctx = json!({"price": 100.0});
    let long = "很".repeat(3000);
    let text = format!(
        r#"{{"a":"H","c":0.5,"why":"{}","risk":"{}","inv":"{}","f":"中文补充"}}"#,
        long, long, long
    );
    let d = parse_decision(&text, Some(&ctx)).unwrap();
    assert!(d.reason.contains('很'));
    assert!(d.reason.chars().count() <= 2000);
    assert!(d.invalidation.chars().count() <= 500);
    assert!(
        d.risk_flags
            .iter()
            .map(|s| s.chars().count())
            .sum::<usize>()
            <= 500
    );
}

#[test]
fn invalidation_and_entry_price_outside_range_become_none() {
    let ctx = json!({"price": 100.0});
    let text = r#"{"a":"L","c":0.7,"ip":50.0,"ep":101.0}"#;
    let d = parse_decision(text, Some(&ctx)).unwrap();
    assert_eq!(d.invalidation_price, None);
    assert_eq!(d.entry_price, None);
}

#[test]
fn v1_payload_still_parses() {
    let ctx = json!({"price": 100.0});
    let text = r#"{"action":"hold","reason":"观望"}"#;
    let d = parse_decision(text, Some(&ctx)).unwrap();
    assert_eq!(d.action, "hold");
    assert_eq!(d.data_quality, None);
}

#[test]
fn free_text_fields_fall_back_to_code_tables() {
    let ctx = json!({"price": 100.0});
    let text = r#"{"a":"L","c":0.7,"r":[1],"k":[2],"x":3}"#;
    let d = parse_decision(text, Some(&ctx)).unwrap();
    assert!(d.reason.contains("EMA 多头排列"), "{}", d.reason);
    assert!(d.risk_flags.iter().any(|s| s.contains("短周期动量延续")));
    assert!(d.invalidation.contains("RSI 回升至 30"));
}

#[test]
fn extended_numbers_are_clamped() {
    let ctx = json!({"price": 100.0});
    let low = parse_decision(r#"{"a":"L","c":0.7,"dq":-1,"rr":-1,"vb":0.4}"#, Some(&ctx)).unwrap();
    assert_eq!(low.data_quality, Some(0.0));
    assert_eq!(low.rr_target, Some(0.0));
    assert_eq!(low.valid_bars, Some(VB_MIN));

    let high = parse_decision(r#"{"a":"L","c":0.7,"dq":2,"rr":11,"vb":25}"#, Some(&ctx)).unwrap();
    assert_eq!(high.data_quality, Some(DQ_MAX));
    assert_eq!(high.rr_target, Some(RR_MAX));
    assert_eq!(high.valid_bars, Some(VB_MAX));
}

#[test]
fn invalidation_and_entry_price_need_a_positive_mark() {
    let text = r#"{"a":"L","c":0.7,"ip":95.0,"ep":100.2}"#;
    let no_ctx = parse_decision(text, None).unwrap();
    assert_eq!(no_ctx.invalidation_price, None);
    assert_eq!(no_ctx.entry_price, None);

    let zero = json!({"price": 0.0});
    let zero_ctx = parse_decision(text, Some(&zero)).unwrap();
    assert_eq!(zero_ctx.invalidation_price, None);
    assert_eq!(zero_ctx.entry_price, None);
}

#[test]
fn extended_numbers_accept_string_digits() {
    let ctx = json!({"price": 100.0});
    let d = parse_decision(
        r#"{"a":"L","c":0.7,"ip":"95.0","dq":"0.8","rr":"1.5","ep":"100.2"}"#,
        Some(&ctx),
    )
    .unwrap();
    assert_eq!(d.invalidation_price, Some(95.0));
    assert_eq!(d.data_quality, Some(0.8));
    assert_eq!(d.rr_target, Some(1.5));
    assert_eq!(d.entry_price, Some(100.2));
}

#[test]
fn valid_bars_accepts_float_integral_values() {
    let ctx = json!({"price": 100.0});
    let d = parse_decision(r#"{"a":"L","c":0.7,"vb":6.0}"#, Some(&ctx)).unwrap();
    assert_eq!(d.valid_bars, Some(6));
}

#[test]
fn vb_zero_means_not_given() {
    let ctx = json!({"price": 100.0});
    let d = parse_decision(r#"{"a":"L","c":0.7,"vb":0}"#, Some(&ctx)).unwrap();
    assert_eq!(d.valid_bars, None);
}

#[test]
fn effective_max_tokens_respects_provider_ceiling() {
    assert_eq!(effective_max_tokens(Some(16000), 32000), 32000);
    assert_eq!(effective_max_tokens(Some(16000), 3000), 16000);
    assert_eq!(effective_max_tokens(None, 3000), 3000);
}

#[test]
fn min_max_tokens_flag_controls_budget_floor() {
    // 默认语义：显式预算就是上限，不因 provider 上限更高而被抬高。
    assert_eq!(resolve_max_tokens(Some(8000), 32000, false), 8000);
    // 只有显式开启下限语义（复核/预览）才把 provider 上限作为下限。
    assert_eq!(resolve_max_tokens(Some(8000), 32000, true), 32000);
    assert_eq!(resolve_max_tokens(None, 3000, false), 3000);
    assert_eq!(resolve_max_tokens(None, 3000, true), 3000);
    // 任何情况下预算至少为 1。
    assert_eq!(resolve_max_tokens(Some(0), 0, false), 1);
    assert_eq!(resolve_max_tokens(Some(0), 0, true), 1);
}

#[test]
fn blank_free_text_is_not_appended() {
    let ctx = json!({"price": 100.0});
    let ascii = parse_decision(r#"{"a":"H","c":0.5,"why":"理由","f":"   "}"#, Some(&ctx)).unwrap();
    assert!(!ascii.reason.contains(FREE_PREFIX));

    let cjk = parse_decision(
        "{\"a\":\"H\",\"c\":0.5,\"why\":\"理由\",\"f\":\"\\u3000\\u3000\"}",
        Some(&ctx),
    )
    .unwrap();
    assert!(!cjk.reason.contains(FREE_PREFIX));

    let newline =
        parse_decision(r#"{"a":"H","c":0.5,"why":"理由","f":"a\nb"}"#, Some(&ctx)).unwrap();
    assert!(newline.reason.ends_with("a b"), "{}", newline.reason);
}

#[test]
fn reason_budget_includes_numeric_and_free_blocks() {
    let ctx = json!({"price": 100.0, "features": {"rsi": 70.0, "v": 2.0}});
    let long = "很".repeat(3000);
    let text = format!(
        r#"{{"a":"L","c":0.7,"why":"{}","inv":"{}","risk":"{}","f":"{}"}}"#,
        long, long, long, long
    );
    let d = parse_decision(&text, Some(&ctx)).unwrap();
    assert!(
        d.reason.chars().count() <= TEXT_BUDGET,
        "length {}",
        d.reason.chars().count()
    );
    assert!(d.reason.starts_with(&"很".repeat(WHY_MAX)));
    assert!(d.reason.contains(METRIC_PREFIX));
    assert!(d.reason.contains(FREE_PREFIX));
}

#[test]
fn circuit_opens_after_threshold_and_blocks() {
    let name = format!("circuit-threshold-{}", std::process::id());
    let now = 10_000;
    assert!(circuit_allow(&name, now));
    circuit_failure(&name, now, 3, 60);
    circuit_failure(&name, now, 3, 60);
    assert!(circuit_allow(&name, now), "未达阈值仍应放行");
    circuit_failure(&name, now, 3, 60);
    assert!(!circuit_allow(&name, now), "达到阈值后应熔断");
    assert!(!circuit_allow(&name, now + 59), "冷却期内继续熔断");
    assert!(circuit_allow(&name, now + 60), "冷却结束后恢复");
}

#[test]
fn circuit_resets_after_success() {
    let name = format!("circuit-success-{}", std::process::id());
    let now = 20_000;
    circuit_failure(&name, now, 1, 60);
    assert!(!circuit_allow(&name, now));
    circuit_success(&name);
    assert!(circuit_allow(&name, now), "成功后失败计数必须清零");
    circuit_failure(&name, now, 2, 60);
    assert!(circuit_allow(&name, now), "成功后再失败一次不应立即熔断");
}

#[test]
fn circuit_allows_after_cooldown() {
    let name = format!("circuit-cooldown-{}", std::process::id());
    let now = 30_000;
    circuit_failure(&name, now, 1, 60);
    assert!(!circuit_allow(&name, now));
    assert!(circuit_allow(&name, now + 60));
}

#[tokio::test]
async fn chat_with_fallback_skips_open_circuit() {
    let path = std::env::temp_dir().join("nq-ai-circuit-fallback.db");
    let db = fixture_db(&path);
    let primary_name = format!("alpha-circuit-{}", std::process::id());
    let fallback_name = format!("beta-circuit-{}", std::process::id());
    let mut primary = provider();
    primary.name = primary_name.clone();
    let mut fallback = provider();
    fallback.name = fallback_name.clone();
    fallback.model = "fallback-model".to_string();
    for _ in 0..3 {
        circuit_failure(&primary_name, crate::now(), 3, 60);
    }
    assert!(!circuit_allow(&primary_name, crate::now()));
    let body = "{\"choices\":[{\"message\":{\"content\":\"{\\\"a\\\":\\\"H\\\"}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}";
    let transport = FakeTransport::new(
        vec![HttpReply {
            status: 200,
            body: body.to_string(),
        }],
        Vec::new(),
    );
    let messages = vec![ChatMessage::new("user", "decide")];
    let cfg = AiConfig::default();
    let chain = vec![primary.clone(), fallback.clone()];
    let outcome = chat_with_fallback(
        &transport,
        &db,
        &chain,
        ChatCall::new(&messages, "decision"),
        &cfg,
    )
    .await;
    assert!(outcome.ok, "{}", outcome.error);
    assert_eq!(outcome.provider, fallback_name);
    assert_eq!(
        transport.seen_posts.lock().unwrap().len(),
        1,
        "熔断的供应商不应发起请求"
    );
    assert_eq!(outcome.attempts[0]["note"], "circuit_open");

    for _ in 0..3 {
        circuit_failure(&fallback_name, crate::now(), 3, 60);
    }
    let blocked = chat_with_fallback(
        &transport,
        &db,
        &chain,
        ChatCall::new(&messages, "decision"),
        &cfg,
    )
    .await;
    assert!(!blocked.ok);
    assert!(blocked.error.contains("熔断"), "{}", blocked.error);
    assert_eq!(
        transport.seen_posts.lock().unwrap().len(),
        1,
        "全部熔断时不发请求"
    );
    let _ = std::fs::remove_file(&path);
}
