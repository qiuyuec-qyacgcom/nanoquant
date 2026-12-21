//! 运维 CLI：`nanoquant ops <command>`。
//!
//! 命令行只复用库代码与配置解析，不启动 HTTP 监听。每条命令输出可机读 JSON
//! （`--format json`）或可读文本，并以退出码表达结论：0 通过、1 业务失败、2 参数非法。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::db::Db;
use crate::quant::round2;

pub const COMMANDS: &[(&str, &str)] = &[
    ("preflight", "环境只读预检：数据库、配置、凭证、磁盘、时钟"),
    ("reconcile", "成交与实盘对账（--self-test 使用内置样本）"),
    ("reset-password", "重置管理员密码 [--password <p>]"),
    ("backup-create", "创建备份包（更新前快照，默认加密）"),
    ("backup-drill", "创建 → 校验 → 还原 → 失败回滚演练"),
    ("archive-replay", "回放归档 JSONL 到临时库"),
    ("cleanup-history", "清理历史事件/信号（默认 dry-run）"),
    (
        "model-status",
        "查看 NQ-Godkiller 在线状态文件与权重/神经缩放",
    ),
    (
        "score-report",
        "按 confidence 分桶统计历史实盘胜率（--mode live）",
    ),
    ("verify-partial-tp", "部分止盈链路固定输入复核"),
    ("p99-bench", "本地签名与落库 p99 基准"),
    ("rtt-probe", "交易所 RTT 探针"),
    ("bench-exec", "执行侧压测"),
    ("p99-real", "模拟盘真实下单链路 p99"),
    ("mock-exchange", "模拟交易所 /fapi/*"),
    ("mock-exec-core", "模拟执行内核"),
    ("verify-exec-core", "执行内核签名逐字节比对"),
    ("show-exec-secret", "输出当前交易环境的交易所 Secret"),
    (
        "set-exchange-credentials",
        "写入交易所 API Key/Secret 并切换交易环境",
    ),
];

#[derive(Default)]
struct Options {
    command: String,
    json: bool,
    /// 未识别的 `--flag`；非空时直接报错，避免旧二进制/拼写错误被静默忽略。
    unknown_flags: Vec<String>,
    db_path: String,
    password: Option<String>,
    apply: bool,
    vacuum: bool,
    force: bool,
    self_test: bool,
    keep: bool,
    plain: bool,
    name: Option<String>,
    backtest: Option<String>,
    live: Option<String>,
    mode: Option<String>,
    file: Option<String>,
    symbol: Option<String>,
    orders: Option<i64>,
    delay_ms: Option<i64>,
    per_minute: Option<i64>,
    target: Option<String>,
    seconds: Option<i64>,
    port: Option<u16>,
    secret: Option<String>,
    api_key: Option<String>,
    api_secret: Option<String>,
    from_stdin: bool,
}

fn parse(argv: &[String], config: &Config) -> Options {
    let mut options = Options {
        db_path: config.db_path.clone(),
        ..Options::default()
    };
    let mut index = 0;
    while index < argv.len() {
        let arg = argv[index].as_str();
        match arg {
            "--format" => {
                index += 1;
                options.json = argv.get(index).map(String::as_str) == Some("json");
            }
            "--db" => {
                index += 1;
                if let Some(value) = argv.get(index) {
                    options.db_path = value.clone();
                }
            }
            "--password" => {
                index += 1;
                options.password = argv.get(index).cloned();
            }
            "--apply" => options.apply = true,
            "--vacuum" => options.vacuum = true,
            "--force" => options.force = true,
            "--self-test" => options.self_test = true,
            "--keep" => options.keep = true,
            "--plain" => options.plain = true,
            "--yes" => {}
            "--name" => {
                index += 1;
                options.name = argv.get(index).cloned();
            }
            "--backtest" => {
                index += 1;
                options.backtest = argv.get(index).cloned();
            }
            "--live" => {
                index += 1;
                options.live = argv.get(index).cloned();
            }
            "--mode" => {
                index += 1;
                options.mode = argv.get(index).cloned();
            }
            "--file" => {
                index += 1;
                options.file = argv.get(index).cloned();
            }
            "--symbol" => {
                index += 1;
                options.symbol = argv.get(index).cloned();
            }
            "--orders" => {
                index += 1;
                options.orders = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--delay-ms" => {
                index += 1;
                options.delay_ms = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--per-minute" => {
                index += 1;
                options.per_minute = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--target" => {
                index += 1;
                options.target = argv.get(index).cloned();
            }
            "--seconds" => {
                index += 1;
                options.seconds = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--port" => {
                index += 1;
                options.port = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--secret" => {
                index += 1;
                options.secret = argv.get(index).cloned();
            }
            "--api-key" => {
                index += 1;
                options.api_key = argv.get(index).cloned();
            }
            "--api-secret" => {
                index += 1;
                options.api_secret = argv.get(index).cloned();
            }
            "--from-stdin" => options.from_stdin = true,
            "--help" | "-h" => {}
            other if other.starts_with("--") => options.unknown_flags.push(other.to_string()),
            other if options.command.is_empty() => options.command = other.to_string(),
            _ => {}
        }
        index += 1;
    }
    options
}

pub fn run(argv: &[String], config: &Config) -> i32 {
    let argv = if argv.first().map(String::as_str) == Some("ops") {
        &argv[1..]
    } else {
        argv
    };
    let wants_help = argv
        .iter()
        .any(|arg| arg == "--help" || arg == "-h" || arg.is_empty());
    let options = parse(argv, config);
    if wants_help && options.command.is_empty() {
        print_help();
        return 0;
    }
    if options.command.is_empty() {
        print_help();
        return 2;
    }
    if !COMMANDS.iter().any(|(name, _)| *name == options.command) {
        eprintln!("未知命令: {}", options.command);
        print_help();
        return 2;
    }
    if !options.unknown_flags.is_empty() {
        eprintln!("未知参数: {}", options.unknown_flags.join(", "));
        return 2;
    }
    let result = match options.command.as_str() {
        "preflight" => preflight(&options),
        "reconcile" => reconcile(&options),
        "reset-password" => reset_password(&options),
        "backup-create" => backup_create(&options),
        "backup-drill" => backup_drill(&options),
        "archive-replay" => archive_replay(&options),
        "cleanup-history" => cleanup_history(&options),
        "model-status" => model_status(&options),
        "score-report" => score_report(&options),
        "verify-partial-tp" => verify_partial_tp(&options),
        "p99-bench" => p99_bench(&options),
        "rtt-probe" => rtt_probe_command(&options),
        "bench-exec" => bench_exec_command(&options),
        "p99-real" => p99_real_command(&options),
        "mock-exchange" => mock_service(&options, true),
        "mock-exec-core" => mock_service(&options, false),
        "verify-exec-core" => verify_exec_core_command(&options),
        "show-exec-secret" => show_exec_secret(&options, config),
        "set-exchange-credentials" => set_exchange_credentials(&options, config),
        other => Err((2, format!("未知命令: {other}"))),
    };
    match result {
        Ok((code, value)) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                );
            } else {
                print_human(&value);
            }
            code
        }
        Err((code, detail)) => {
            if options.json {
                println!("{}", json!({"ok": false, "error": detail}));
            } else {
                eprintln!("FAIL: {detail}");
            }
            code
        }
    }
}

fn print_help() {
    println!("NanoQuant 运维 CLI（不启动 HTTP）");
    println!();
    println!("用法: nanoquant ops <command> [options]");
    println!();
    println!("命令:");
    for (name, help) in COMMANDS {
        println!("  {name:<26} {help}");
    }
    println!();
    println!("通用选项: --format json  --db <path>  --help");
}

/// score-report 的人类可读输出：一张总表 + 每个方向一张表。
fn print_score_report(value: &Value) {
    let mode = value["mode"].as_str().unwrap_or("");
    let total = value["sample_total"].as_u64().unwrap_or(0);
    let out_of_range = value["out_of_range_samples"].as_u64().unwrap_or(0);
    let threshold = value["min_bucket_samples"].as_u64().unwrap_or(20);
    println!("mode={mode}  样本={total}  分桶宽度=0.05  统计效力门槛 n>={threshold}");
    if out_of_range > 0 {
        println!("提示：{out_of_range} 条样本的 signal_score 越界（不在 [0,1]），已剔除");
    }
    let monotonic = match value["monotonic_sufficient_buckets"].as_bool() {
        Some(true) => "样本足够的分桶胜率单调不降",
        Some(false) => "样本足够的分桶胜率非单调",
        None => "样本足够的分桶不足两个，无法判断单调性",
    };
    println!("单调性：{monotonic}");
    print_bucket_table(
        "全部方向",
        value["buckets"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    );
    if let Some(by_side) = value["by_side"].as_object() {
        for (side, buckets) in by_side {
            print_bucket_table(
                &format!("方向 {side}"),
                buckets.as_array().map(Vec::as_slice).unwrap_or(&[]),
            );
        }
    }
}

fn print_bucket_table(title: &str, buckets: &[Value]) {
    println!();
    println!("— {title} —");
    println!(
        "{:<16}{:>7}{:>9}{:>12}{:>13}  备注",
        "分桶", "n", "胜率", "平均pnl", "累计pnl"
    );
    for bucket in buckets {
        let low = bucket["bucket_low"].as_f64().unwrap_or(0.0);
        let high = bucket["bucket_high"].as_f64().unwrap_or(0.0);
        let n = bucket["n"].as_u64().unwrap_or(0);
        let win_rate = bucket["win_rate"]
            .as_f64()
            .map(|value| format!("{:.1}%", value * 100.0))
            .unwrap_or_else(|| "-".to_string());
        let avg_pnl = bucket["avg_pnl"]
            .as_f64()
            .map(|value| format!("{value:.4}"))
            .unwrap_or_else(|| "-".to_string());
        let total_pnl = bucket["total_pnl"]
            .as_f64()
            .map(|value| format!("{value:.4}"))
            .unwrap_or_else(|| "-".to_string());
        let note = if bucket["sufficient"] == true {
            ""
        } else {
            "样本不足"
        };
        println!("[{low:.2},{high:.2}){n:>7}{win_rate:>9}{avg_pnl:>12}{total_pnl:>13}  {note}");
    }
}

fn print_human(value: &Value) {
    // 密钥类命令要的是「纯文本一行」，脚本直接捕获就能用。
    if let Some(secret) = value.get("raw_secret").and_then(Value::as_str) {
        println!("{secret}");
        return;
    }
    if value["command"] == "score-report" {
        print_score_report(value);
        return;
    }
    if let Some(checks) = value["checks"].as_array() {
        for check in checks {
            println!(
                "{}  {}: {}",
                if check["ok"] == true { "PASS" } else { "FAIL" },
                check["name"].as_str().unwrap_or(""),
                check["detail"].as_str().unwrap_or("")
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
        );
    }
}

fn open_db(path: &str) -> Result<Db, (i32, String)> {
    Db::open(path).map_err(|error| (1, format!("无法打开数据库 {path}: {error}")))
}

fn preflight(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let security = db.setting("security").ok().flatten().unwrap_or(Value::Null);

    let mut checks: Vec<Value> = Vec::new();
    checks.push(json!({
        "name": "数据库",
        "ok": true,
        "detail": format!("{} 可读", options.db_path),
    }));
    let has_password = security["password_hash"]
        .as_str()
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    checks.push(json!({
        "name": "管理员",
        "ok": has_password,
        "detail": if has_password { "密码哈希存在".to_string() } else { "缺少密码哈希".to_string() },
    }));
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    checks.push(json!({
        "name": "表结构",
        "ok": tables >= 20,
        "detail": format!("{tables} 张表（基线 30）"),
    }));

    let mode: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='mode'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "demo".to_string());
    let master_ok = master_key_path(options).is_some_and(|path| path.is_file());
    checks.push(json!({
        "name": "主密钥",
        "ok": master_ok,
        "detail": if master_ok { "文件存在".to_string() } else { "未找到主密钥文件".to_string() },
    }));
    let data_dir = Path::new(&options.db_path)
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let writable = std::fs::create_dir_all(data_dir).is_ok()
        && std::fs::write(data_dir.join(".preflight.tmp"), b"ok")
            .map(|_| std::fs::remove_file(data_dir.join(".preflight.tmp")).is_ok())
            .unwrap_or(false);
    checks.push(json!({
        "name": "数据目录",
        "ok": writable,
        "detail": if writable { format!("{} 可写", data_dir.display()) } else { format!("{} 不可写", data_dir.display()) },
    }));
    let clock_ok = crate::now() > 1_600_000_000;
    checks.push(json!({
        "name": "时钟",
        "ok": clock_ok,
        "detail": format!("ts={}", crate::now()),
    }));
    checks.push(json!({
        "name": "交易环境",
        "ok": mode == "demo" || mode == "live",
        "detail": mode,
    }));
    let ok = checks.iter().all(|check| check["ok"] == true);
    Ok((
        if ok { 0 } else { 1 },
        json!({"ok": ok, "mode": mode, "checks": checks}),
    ))
}
fn master_key_path(options: &Options) -> Option<PathBuf> {
    let db = Path::new(&options.db_path);
    db.parent().map(|dir| dir.join(".master_key"))
}

/// 输出当前交易环境的交易所 Secret：执行内核部署脚本要它才能签名。
fn show_exec_secret(options: &Options, config: &Config) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let mode = options
        .mode
        .clone()
        .filter(|value| value == "live" || value == "demo")
        .or_else(|| {
            db.conn.lock().ok().and_then(|conn| {
                conn.query_row(
                    "SELECT value FROM engine_state WHERE key='mode'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
        })
        .unwrap_or_else(|| "demo".to_string());
    let data = db
        .setting("data")
        .map_err(|error| (1, error.to_string()))?
        .unwrap_or(Value::Null);
    let field = if mode == "live" {
        "live_api_secret_enc"
    } else {
        "demo_api_secret_enc"
    };
    let ciphertext = data[field].as_str().unwrap_or("").trim().to_string();
    if ciphertext.is_empty() {
        return Err((
            1,
            format!("{mode} 环境没有配置交易所 Secret（先在参数页填写 API 凭证）"),
        ));
    }
    let key_raw = std::fs::read_to_string(&config.key_file)
        .map_err(|error| (1, format!("读取主密钥失败: {error}")))?;
    let secret =
        crate::secret::decrypt_secret(key_raw.trim(), &ciphertext).map_err(|error| (1, error))?;
    if secret.trim().is_empty() {
        return Err((
            1,
            format!("{mode} 环境没有配置交易所 Secret（先在参数页填写 API 凭证）"),
        ));
    }
    Ok((0, json!({"ok": true, "mode": mode, "raw_secret": secret})))
}

/// 写入指定交易环境的交易所 API 凭证，并把交易环境切过去。
///
/// 安装脚本在服务首次启动后调用：密钥走标准输入（`--from-stdin` 两行）或参数，
fn set_exchange_credentials(
    options: &Options,
    config: &Config,
) -> Result<(i32, Value), (i32, String)> {
    let (raw_key, raw_secret) = if options.from_stdin {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        let key = lines.next().and_then(Result::ok).unwrap_or_default();
        let secret = lines.next().and_then(Result::ok).unwrap_or_default();
        (key, secret)
    } else {
        (
            options.api_key.clone().unwrap_or_default(),
            options.api_secret.clone().unwrap_or_default(),
        )
    };
    let api_key = raw_key.trim().to_string();
    let api_secret = raw_secret.trim().to_string();
    if api_key.is_empty() || api_secret.is_empty() {
        return Err((
            1,
            "需要同时提供 API Key 与 API Secret（--api-key/--api-secret，或 --from-stdin 读取两行）"
                .to_string(),
        ));
    }
    crate::sign::validate_api_key(&api_key).map_err(|error| (2, error))?;
    crate::sign::validate_api_secret(&api_secret).map_err(|error| (2, error))?;
    let mode = options
        .mode
        .clone()
        .unwrap_or_else(|| "live".to_string())
        .trim()
        .to_lowercase();
    if mode != "live" && mode != "demo" {
        return Err((1, "交易环境只能是 live 或 demo".to_string()));
    }
    let master_key = std::fs::read_to_string(&config.key_file)
        .map_err(|error| (1, format!("读取主密钥失败: {error}")))?;
    let master_key = master_key.trim();
    let key_enc = crate::secret::encrypt_secret(master_key, &api_key)
        .map_err(|error| (1, format!("加密 API Key 失败: {error}")))?;
    let secret_enc = crate::secret::encrypt_secret(master_key, &api_secret)
        .map_err(|error| (1, format!("加密 API Secret 失败: {error}")))?;

    let db = open_db(&options.db_path)?;
    let conn = db.lock();
    let mut data: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='data'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let object = data
        .as_object_mut()
        .ok_or((1, "data 配置不是对象".to_string()))?;
    object.insert(format!("{mode}_api_key_enc"), json!(key_enc));
    object.insert(format!("{mode}_api_secret_enc"), json!(secret_enc));
    let payload = serde_json::to_string(&data).map_err(|error| (1, error.to_string()))?;
    let now = crate::now();
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('data', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (&payload, now),
    )
    .map_err(|error| (1, format!("写入交易所凭证失败: {error}")))?;
    conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES('mode', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (&mode, now),
    )
    .map_err(|error| (1, format!("切换交易环境失败: {error}")))?;
    // 与面板的「交易环境」开关一致：engine 配置组同步 mode，公开站与状态页才不会仍显示 demo。
    let mut engine: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='engine'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(object) = engine.as_object_mut() {
        object.insert("mode".to_string(), json!(mode));
    } else {
        engine = json!({"mode": mode});
    }
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('engine', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (engine.to_string(), now),
    )
    .map_err(|error| (1, format!("同步交易环境配置失败: {error}")))?;
    let audit = json!({
        format!("{mode}_api_key_enc"): {"from": null, "to": "***"},
        format!("{mode}_api_secret_enc"): {"from": null, "to": "***"},
    });
    let _ = conn.execute(
        "INSERT INTO settings_audit(ts, user, group_name, changes, ip) \
         VALUES(?1, '', 'data', ?2, '')",
        (now, audit.to_string()),
    );
    Ok((
        0,
        json!({
            "ok": true,
            "mode": mode,
            "api_key_masked": crate::system::mask_secret(&api_key),
            "detail": format!("{mode} 环境凭证已保存，交易环境已切换为 {mode}"),
        }),
    ))
}
fn reset_password(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let password = match options.password.clone() {
        Some(value) if !value.trim().is_empty() => value,
        _ => {
            let length = 16usize;
            let alphabet: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789"
                .chars()
                .collect();
            let mut out = String::with_capacity(length);
            let mut seed = crate::now_millis() as u64;
            for _ in 0..length {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                out.push(alphabet[(seed >> 33) as usize % alphabet.len()]);
            }
            out
        }
    };
    let salt = crate::secret::random_hex(16);
    let hash = crate::auth::hash_password(&password, &salt);
    let mut security = db
        .setting("security")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let object = security
        .as_object_mut()
        .ok_or_else(|| (1, "security 配置不是对象".to_string()))?;
    object.insert("password_hash".to_string(), json!(hash));
    object.insert("password_is_default".to_string(), json!(false));
    let version = object
        .get("token_version")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;
    object.insert("token_version".to_string(), json!(version));
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('security', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (
            serde_json::to_string(&security).unwrap_or_else(|_| "{}".to_string()),
            crate::now(),
        ),
    )
    .map_err(|error| (1, error.to_string()))?;
    Ok((
        0,
        json!({
            "ok": true,
            "username": security["username"].as_str().unwrap_or("admin"),
            "password": password,
            "token_version": version,
            "notice": "新密码仅在本次终端输出，请立即保存并修改",
        }),
    ))
}
fn model_status(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let path = options.file.clone().unwrap_or_else(|| {
        std::env::var("NQ_GODKILLER_STATE")
            .unwrap_or_else(|_| "data/nq-godkiller-state.json".into())
    });
    let path_ref = Path::new(&path);
    if !path_ref.is_file() {
        return Ok((
            0,
            json!({
                "ok": true,
                "exists": false,
                "path": path,
                "detail": "尚未生成 NQ-Godkiller 状态文件",
            }),
        ));
    }
    let state = nq_godkiller::feedback::StateStore::new(path_ref)
        .load()
        .map_err(|error| (1, format!("读取 NQ-Godkiller 状态失败: {error}")))?;
    Ok((
        0,
        json!({
            "ok": true,
            "exists": true,
            "path": path,
            "schema": state.schema,
            "updated_at": state.updated_at,
            "closed_trades": state.closed_trades,
            "cumulative_pnl_bps": state.cumulative_pnl_bps,
            "dynamic_weights": state.dynamic_weights,
            "strategy_stats": state.stats,
            "neural_stat": state.neural_stat,
            "neural_scale": state.neural_scale,
            "neural_paused_until": state.neural_paused_until,
            "neural_retrain_suggested": state.neural_retrain_suggested(),
            "review_feedback_count": state.review_feedback.len(),
            "applied_closes_count": state.applied_closes.len(),
            "feedback_offset": state.feedback_cursor.offset,
            "closes_offset": state.closes_cursor.offset,
        }),
    ))
}

/// confidence 分桶胜率统计（只读）。
///
/// `--mode` 未指定时用库里的当前引擎模式（engine_state.mode）。
fn score_report(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let mode = match options.mode.clone() {
        Some(mode) if !mode.trim().is_empty() => mode.trim().to_string(),
        _ => current_engine_mode(&db),
    };
    let conn = db
        .read()
        .map_err(|error| (1, format!("读取数据库失败: {error}")))?;
    let mut value = crate::ops_tools::score_report(&conn, &mode).map_err(|error| (1, error))?;
    if let Some(object) = value.as_object_mut() {
        object.insert("db_path".into(), json!(options.db_path));
        object.insert("generated_at_ms".into(), json!(crate::now_millis()));
    }
    Ok((0, value))
}

/// 库里的当前引擎模式；读取失败时回退 demo。
fn current_engine_mode(db: &Db) -> String {
    db.read()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|mode| mode == "live" || mode == "demo")
        .unwrap_or_else(|| "demo".to_string())
}

fn cleanup_history(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let system = db.setting("system").ok().flatten().unwrap_or(Value::Null);
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    let event_days = system["event_retention_days"].as_i64().unwrap_or(14).max(1);
    let signal_days = system["signal_retention_days"]
        .as_i64()
        .unwrap_or(14)
        .max(1);
    let equity_days = system["equity_retention_days"]
        .as_i64()
        .unwrap_or(30)
        .max(1);
    let now = crate::now();
    let event_cutoff = now - event_days * 86_400;
    let signal_cutoff = now - signal_days * 86_400;
    let equity_cutoff = now - equity_days * 86_400;
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE ts < ?1",
            [event_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let signals: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM signals WHERE ts < ?1",
            [signal_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let equity: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM equity_points WHERE ts < ?1",
            [equity_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut deleted = json!({"engine_events": 0, "signals": 0, "equity_points": 0});
    if options.apply {
        if options.vacuum && !options.force && service_reachable() {
            return Err((
                1,
                "服务在线，--vacuum 被拒绝（需先停服或加 --force）".to_string(),
            ));
        }
        deleted["engine_events"] = json!(conn
            .execute("DELETE FROM engine_events WHERE ts < ?1", [event_cutoff])
            .unwrap_or(0));
        deleted["signals"] = json!(conn
            .execute("DELETE FROM signals WHERE ts < ?1", [signal_cutoff])
            .unwrap_or(0));
        deleted["equity_points"] = json!(conn
            .execute("DELETE FROM equity_points WHERE ts < ?1", [equity_cutoff])
            .unwrap_or(0));
        if options.vacuum {
            let _ = conn.execute_batch("VACUUM;");
        }
    }
    Ok((
        0,
        json!({
            "ok": true,
            "apply": options.apply,
            "dry_run": !options.apply,
            "cutoff": {
                "engine_events": event_cutoff,
                "signals": signal_cutoff,
                "equity_points": equity_cutoff
            },
            "matched": {
                "engine_events": events,
                "signals": signals,
                "equity_points": equity
            },
            "deleted": deleted,
            "vacuum": options.vacuum && options.apply,
        }),
    ))
}
fn backup_create(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let name = options.name.clone().unwrap_or_else(|| "manual".to_string());
    let output =
        crate::backup::create_standalone(&options.db_path, &key_file, &name, !options.plain)
            .map_err(|error| (1, error))?;
    Ok((0, output))
}

fn backup_drill(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let output = crate::backup::drill(&options.db_path, &key_file, options.keep)
        .map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}
fn run_async<F, T>(future: F) -> Result<T, String>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("创建异步运行时失败: {error}"))
            .map(|runtime| runtime.block_on(future))
    })
    .join()
    .map_err(|_| "异步任务线程异常".to_string())?
}
fn verify_partial_tp(options: &Options) -> Result<(i32, Value), (i32, String)> {
    use crate::manage::{manage, ManageAction, ManagedPosition};

    let db = open_db(&options.db_path)?;
    let strategy = db
        .setting("strategy")
        .ok()
        .flatten()
        .unwrap_or_else(|| crate::settings_api::defaults_of("strategy"));
    let risk = db
        .setting("risk")
        .ok()
        .flatten()
        .unwrap_or_else(|| crate::settings_api::defaults_of("risk"));
    let mut cfg = crate::runtime::EngineRuntime::manage_config(&strategy, &risk);
    let symbol = options
        .symbol
        .clone()
        .unwrap_or_else(|| "BTCUSDT".to_string())
        .to_uppercase();
    let mut checks: Vec<Value> = Vec::new();

    if cfg.partial_tp_at_r <= 0.0 {
        cfg.partial_tp_at_r = 1.0;
    }
    // 这个自检只验证部分止盈/保本链路；时间阶梯止盈有独立用例，
    // 不能让它在同一组固定输入里抢先命中。
    cfg.roi_table.clear();
    let risk = 5.0;
    let entry = 100.0;
    let mut base = ManagedPosition {
        side: "long".to_string(),
        entry_price: entry,
        mark_price: entry + cfg.partial_tp_at_r * risk,
        peak_price: entry + cfg.partial_tp_at_r * risk,
        sl_price: entry - risk,
        initial_sl: entry - risk,
        tp_price: 0.0,
        qty: 1.0,
        partial_taken: false,
        score: 0.0,
        age_sec: 0,
        leverage: 10.0,
        held_minutes: 0.0,
    };
    let expected_qty = {
        let raw = base.qty * cfg.partial_tp_ratio;
        let stepped = if cfg.qty_step > 0.0 {
            (raw / cfg.qty_step + 1e-12).floor() * cfg.qty_step
        } else {
            raw
        };
        if stepped < cfg.min_qty - 1e-12 {
            0.0
        } else {
            stepped
        }
    };
    let action = manage(&base, &cfg);
    let partial_qty = match action {
        ManageAction::PartialTakeProfit { qty } => Some(qty),
        _ => None,
    };
    checks.push(json!({
        "name": "R 达到阈值触发部分止盈",
        "ok": partial_qty.is_some_and(|qty| (qty - expected_qty).abs() < 1e-9),
        "detail": format!("R={} qty={:?} expect={expected_qty}", cfg.partial_tp_at_r, partial_qty),
    }));

    base.partial_taken = true;
    let action = manage(&base, &cfg);
    let breakeven_ok = matches!(
        action,
        ManageAction::MoveToBreakeven { new_sl } if (new_sl - entry * 1.0004).abs() < 1e-9
    );
    checks.push(json!({
        "name": "剩余仓位止损上移保本",
        "ok": breakeven_ok,
        "detail": format!("{:?}", action).replace('\n', " "),
    }));

    let mut doubled = base.clone();
    doubled.mark_price = entry + cfg.partial_tp_at_r * risk * 2.0;
    doubled.peak_price = doubled.mark_price;
    let action = manage(&doubled, &cfg);
    checks.push(json!({
        "name": "已部分止盈不再触发第二次",
        "ok": !matches!(action, ManageAction::PartialTakeProfit { .. }),
        "detail": format!("{:?}", action).replace('\n', " "),
    }));

    let pool = db
        .conn
        .lock()
        .ok()
        .and_then(|conn| {
            let total: i64 = conn
                .query_row("SELECT COUNT(*) FROM trading_symbols", [], |row| row.get(0))
                .ok()?;
            let present: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM trading_symbols WHERE symbol=?1",
                    [&symbol],
                    |row| row.get(0),
                )
                .ok()?;
            Some((total, present))
        })
        .unwrap_or((0, 0));
    if pool.0 > 0 && pool.1 == 0 {
        checks.push(json!({
            "name": "标的在池",
            "ok": false,
            "detail": format!("{symbol} 不在标的池（仅用于标注，未发起实盘下单）"),
        }));
    }

    let ok = checks.iter().all(|check| check["ok"] == true);
    Ok((
        if ok { 0 } else { 1 },
        json!({
            "ok": ok,
            "symbol": symbol,
            "source": "内置固定输入，复用 manage 同口径规则（不下单）",
            "checks": checks,

        }),
    ))
}

fn p99_bench(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let orders = options.orders.unwrap_or(3000).max(1) as usize;
    let output = crate::ops_tools::p99_bench(orders).map_err(|error| (1, error))?;
    Ok((0, output))
}

fn rtt_probe_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| "testnet".to_string());
    let seconds = options.seconds.unwrap_or(60).max(1) as u64;
    let result = run_async(async move {
        crate::ops_tools::rtt_probe(&target, seconds, 4.0, "/fapi/v1/time").await
    })
    .map_err(|error| (1, error))?;
    result.map_err(|error| (1, error)).map(|output| (0, output))
}

fn bench_exec_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let orders = options.orders.unwrap_or(200).max(1) as usize;
    let delay = options.delay_ms.unwrap_or(0).max(0) as u64;
    let result = run_async(async move { crate::ops_tools::bench_exec(orders, delay).await })
        .map_err(|error| (1, error))?;
    let output = result.map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn p99_real_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let db_path = options.db_path.clone();
    let orders = options.orders.unwrap_or(15).max(1) as usize;
    let per_minute = options.per_minute.unwrap_or(5).max(1) as f64;
    let result = run_async(async move {
        crate::ops_tools::p99_real(&db_path, &key_file, orders, per_minute).await
    })
    .map_err(|error| (1, error))?;
    let output = result.map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn mock_service(options: &Options, exchange: bool) -> Result<(i32, Value), (i32, String)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let running = Arc::new(AtomicBool::new(true));
    if let Some(seconds) = options.seconds {
        if seconds > 0 {
            let flag = running.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(seconds as u64));
                flag.store(false, Ordering::Relaxed);
            });
        }
    }
    let port = options.port.unwrap_or(0);
    if exchange {
        let delay = options.delay_ms.unwrap_or(0).max(0) as u64;
        let output =
            crate::ops_tools::mock_exchange(port, delay, running).map_err(|error| (1, error))?;
        Ok((0, output))
    } else {
        let secret = options
            .secret
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or((2, "缺少 --secret".to_string()))?;
        let output =
            crate::ops_tools::mock_exec_core(port, &secret, running).map_err(|error| (1, error))?;
        Ok((0, output))
    }
}
fn verify_exec_core_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let output =
        crate::ops_tools::verify_exec_core(options.target.as_deref(), options.secret.as_deref())
            .map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn service_reachable() -> bool {
    use std::net::ToSocketAddrs;
    let Ok(mut addresses) = "127.0.0.1:8899".to_socket_addrs() else {
        return false;
    };
    addresses.any(|address| {
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(200))
            .is_ok()
    })
}

#[derive(Clone, Debug)]
struct ReconcileRow {
    symbol: String,
    side: String,
    entry: f64,
    exit: f64,
    pnl: f64,
}
fn parse_csv(path: &str) -> Result<Vec<ReconcileRow>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("读取 {path} 失败: {error}"))?;
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts
            .first()
            .is_some_and(|value| value.eq_ignore_ascii_case("symbol"))
        {
            continue;
        }
        if parts.len() < 5 {
            return Err(format!(
                "第 {} 行列数不足（需要 symbol,side,entry,exit,pnl）",
                index + 1
            ));
        }
        let number = |position: usize| -> Result<f64, String> {
            parts[position]
                .parse::<f64>()
                .map_err(|_| format!("第 {} 行第 {} 列不是数字", index + 1, position + 1))
        };
        rows.push(ReconcileRow {
            symbol: parts[0].to_uppercase(),
            side: parts[1].to_lowercase(),
            entry: number(2)?,
            exit: number(3)?,
            pnl: number(4)?,
        });
    }
    Ok(rows)
}

fn reconcile(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let (backtest, live) = if options.self_test {
        let rows = vec![
            ReconcileRow {
                symbol: "BTCUSDT".to_string(),
                side: "long".to_string(),
                entry: 100.0,
                exit: 110.0,
                pnl: 10.0,
            },
            ReconcileRow {
                symbol: "ETHUSDT".to_string(),
                side: "short".to_string(),
                entry: 200.0,
                exit: 190.0,
                pnl: 10.0,
            },
        ];
        (rows.clone(), rows)
    } else {
        let backtest = options
            .backtest
            .as_deref()
            .ok_or((2, "缺少 --backtest <csv>".to_string()))?;
        let live = options
            .live
            .as_deref()
            .ok_or((2, "缺少 --live <csv>".to_string()))?;
        (
            parse_csv(backtest).map_err(|error| (1, error))?,
            parse_csv(live).map_err(|error| (1, error))?,
        )
    };
    let mut matched = 0usize;
    let mut unmatched = 0usize;
    let mut bps_sum = 0.0;
    let mut bps_count = 0usize;
    let mut reason_mismatch = 0usize;
    for row in &backtest {
        match live
            .iter()
            .find(|live| live.symbol == row.symbol && live.side == row.side)
        {
            Some(live) => {
                matched += 1;
                for (backtest_price, live_price) in [(row.entry, live.entry), (row.exit, live.exit)]
                {
                    if live_price.abs() > 0.0 {
                        bps_sum += ((backtest_price - live_price) / live_price * 10_000.0).abs();
                        bps_count += 1;
                    }
                }
                if row.pnl.signum() != live.pnl.signum() {
                    reason_mismatch += 1;
                }
            }
            None => unmatched += 1,
        }
    }
    let live_only = live
        .iter()
        .filter(|live| {
            !backtest
                .iter()
                .any(|row| row.symbol == live.symbol && row.side == live.side)
        })
        .count();
    unmatched += live_only;
    let spread_bps = if bps_count > 0 {
        bps_sum / bps_count as f64
    } else {
        0.0
    };
    let match_rate = if backtest.is_empty() {
        0.0
    } else {
        matched as f64 / backtest.len() as f64 * 100.0
    };
    let ok = unmatched == 0 && reason_mismatch == 0 && spread_bps <= 5.0;
    Ok((
        if ok { 0 } else { 1 },
        json!({
            "ok": ok,
            "match_rate_pct": round2(match_rate),
            "spread_bps": round2(spread_bps),
            "reason_mismatch": reason_mismatch,
            "unmatched": unmatched,
            "backtest_rows": backtest.len(),
            "live_rows": live.len(),
        }),
    ))
}
fn archive_replay(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let file = options
        .file
        .clone()
        .ok_or((2, "缺少 --file <archive.jsonl.gz>".to_string()))?;
    let raw = std::fs::read(&file).map_err(|error| (1, format!("读取归档失败: {error}")))?;
    let mut decoder = flate2::read::GzDecoder::new(&raw[..]);
    let mut content = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut content)
        .map_err(|error| (1, format!("解压归档失败: {error}")))?;
    let name = Path::new(&file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let table = if name.starts_with("engine_events-") {
        "engine_events"
    } else if name.starts_with("signals-") {
        "signals"
    } else {
        return Err((2, "归档文件名无法识别表类型".to_string()));
    };
    let conn = rusqlite::Connection::open(&options.db_path)
        .map_err(|error| (1, format!("打开临时库 {} 失败: {error}", options.db_path)))?;
    let mut columns_stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| (1, error.to_string()))?;
    let columns: Vec<String> = columns_stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| (1, error.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| (1, error.to_string()))?;
    let mut imported = 0usize;
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    let mut sample = Vec::new();
    for line in content.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(object) = row.as_object() else {
            continue;
        };
        let fields: Vec<&String> = columns
            .iter()
            .filter(|column| object.contains_key(column.as_str()))
            .collect();
        if fields.is_empty() {
            continue;
        }
        let names = fields
            .iter()
            .map(|column| column.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let placeholders = (1..=fields.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("INSERT OR REPLACE INTO {table}({names}) VALUES({placeholders})");
        let values: Vec<rusqlite::types::Value> = fields
            .iter()
            .map(|column| crate::db::json_to_sql(&object[column.as_str()]))
            .collect();
        if conn
            .execute(&sql, rusqlite::params_from_iter(values))
            .is_ok()
        {
            imported += 1;
            if sample.len() < 3 {
                sample.push(row.clone());
            }
            if let Some(ts) = object.get("ts").and_then(Value::as_i64) {
                min_ts = min_ts.min(ts);
                max_ts = max_ts.max(ts);
            }
        }
    }
    Ok((
        0,
        json!({
            "ok": true,
            "table": table,
            "imported": imported,
            "time_range": if imported > 0 {
                json!({"from": min_ts, "to": max_ts})
            } else {
                json!(null)
            },
            "sample": sample,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            home: PathBuf::from("."),
            data_dir: PathBuf::from("."),
            db_path: String::new(),
            key_file: PathBuf::from(".master_key"),
            host: "127.0.0.1".to_string(),
            port: 8899,
            admin_password: None,
            frontend: None,
        }
    }

    #[test]
    fn help_lists_all_commands() {
        let text = COMMANDS.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        for name in [
            "preflight",
            "reconcile",
            "reset-password",
            "backup-create",
            "backup-drill",
            "archive-replay",
            "cleanup-history",
            "model-status",
            "verify-partial-tp",
            "p99-bench",
            "rtt-probe",
            "bench-exec",
            "p99-real",
            "verify-exec-core",
            "show-exec-secret",
            "set-exchange-credentials",
            "mock-exec-core",
            "mock-exchange",
        ] {
            assert!(text.contains(&name), "缺少命令 {name}");
        }
        assert_eq!(
            run(&["ops".to_string(), "--help".to_string()], &config()),
            0
        );
    }

    #[test]
    fn unknown_command_returns_2() {
        let code = run(&["ops".to_string(), "not-a-command".to_string()], &config());
        assert_eq!(code, 2);
    }

    #[test]
    fn unknown_flag_is_rejected_instead_of_silently_ignored() {
        let code = run(
            &[
                "ops".to_string(),
                "preflight".to_string(),
                "--max-trade-risk-pc".to_string(),
            ],
            &config(),
        );
        assert_eq!(code, 2);
    }

    #[test]
    fn help_flag_is_not_treated_as_unknown() {
        let options = parse(&["--help".to_string()], &config());
        assert!(options.unknown_flags.is_empty());
    }

    #[test]
    fn reset_password_updates_hash_and_bumps_token_version() {
        let dir = std::env::temp_dir().join(format!("nq-cli-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("old-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "reset-password".to_string(),
                "--password".to_string(),
                "new-password".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
        let db = Db::open(&cfg.db_path).unwrap();
        let security = db.setting("security").unwrap().unwrap();
        assert!(crate::auth::verify_password(
            "new-password",
            security["password_hash"].as_str().unwrap()
        ));
        assert_eq!(security["token_version"], 1);
        assert_eq!(security["password_is_default"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_exchange_credentials_encrypts_and_switches_mode() {
        let dir = std::env::temp_dir().join(format!("nq-cli-credentials-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        let key_path = dir.join(".master_key");
        crate::bootstrap::initialize(&db_path, &key_path, Some("test-password")).unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        cfg.key_file = key_path.clone();
        let api_key = "k".repeat(64);
        let api_secret = "s".repeat(64);
        let code = run(
            &[
                "ops".to_string(),
                "set-exchange-credentials".to_string(),
                "--api-key".to_string(),
                api_key.clone(),
                "--api-secret".to_string(),
                api_secret.clone(),
                "--mode".to_string(),
                "live".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
        let db = Db::open(&cfg.db_path).unwrap();
        let data = db.setting("data").unwrap().unwrap();
        let master = std::fs::read_to_string(&key_path).unwrap();
        assert_eq!(
            crate::secret::decrypt_secret(
                master.trim(),
                data["live_api_key_enc"].as_str().unwrap()
            )
            .unwrap(),
            api_key
        );
        assert_eq!(
            crate::secret::decrypt_secret(
                master.trim(),
                data["live_api_secret_enc"].as_str().unwrap()
            )
            .unwrap(),
            api_secret
        );
        let conn = db.lock();
        let mode: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mode, "live");
        let engine: Value = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='engine'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap();
        assert_eq!(engine["mode"], "live", "engine 配置组应同步为 live");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_passes_on_a_bootstrapped_database() {
        let dir = std::env::temp_dir().join(format!("nq-cli-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "preflight".to_string(),
                "--db".to_string(),
                cfg.db_path.clone(),
                "--yes".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "空库首启后预检应全部 PASS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_self_test_matches_perfectly() {
        let cfg = config();
        let code = run(
            &[
                "ops".to_string(),
                "reconcile".to_string(),
                "--self-test".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn backup_create_writes_encrypted_package_without_master_key() {
        let dir = std::env::temp_dir().join(format!("nq-cli-backup-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "backup-create".to_string(),
                "--name".to_string(),
                "pre-update".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "无 Python 的更新前备份必须由 Rust 独立完成");
        let backups = dir.join("backups");
        let files: Vec<PathBuf> = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file())
            .collect();
        assert!(
            files
                .iter()
                .any(|path| path.extension().is_some_and(|ext| ext == "enc")),
            "默认应生成加密备份包: {files:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_partial_tp_passes_with_fixed_inputs() {
        let dir = std::env::temp_dir().join(format!("nq-cli-vtp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "verify-partial-tp".to_string(),
                "--symbol".to_string(),
                "BTCUSDT".to_string(),
                "--db".to_string(),
                cfg.db_path.clone(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "四项固定输入断言应全部通过");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
