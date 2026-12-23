//! NanoQuant 主服务入口。
//!
//! Rust 单进程承载鉴权、行情、信号（NQ-Godkiller）、风控、交易、AI 复核、
//! 反馈/复盘与前端静态托管；运维命令通过 `nanoquant ops <command>` 提供。

#![allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::collapsible_if,
    clippy::needless_borrows_for_generic_args,
    clippy::cloned_ref_to_slice_refs,
    clippy::needless_borrow,
    clippy::borrow_deref_ref
)]

/// 交易所请求统一 User-Agent；Cloudflare/WAF 对无 UA 的自动化请求可能返回 418。
pub(crate) const USER_AGENT: &str = concat!("NanoQuant/", env!("CARGO_PKG_VERSION"));

mod ai;

#[cfg(test)]
mod test_support;

mod account_balance;
mod ai_analysis;
mod ai_client;
mod ai_market;
mod ai_providers;
mod ai_review;

mod api_error;
mod app_state;
mod archive;
mod auth;

mod backup;
mod book_stream;
mod bootstrap;
mod cli;
mod config;
mod cycle;
mod cycle_timing;
mod db;
mod engine;
mod engine_actions;
mod events;

mod evolution_review;
mod exchange_time;
mod exec_client;
mod execution;
mod exit_attribution;
mod exit_model;
mod exit_reason;
mod fast_risk;
mod funding;

mod history;
mod indicators;
mod insight;

mod kline_stream;
mod liquidation_risk;
mod live;
mod loss_signature;
mod loss_signature_api;
mod manage;
mod market_context;
mod market_store;
mod market_stream;

mod news;
mod oi_regime;
mod ops_tools;
mod param_registry;
mod performance;
mod protection_api;
mod providers;
mod public;
mod quant;
mod reasoning;
mod reconcile;
mod regime;
mod rescue;
mod review;
mod risk;
mod rl_exec;
mod runtime;
mod scan;
mod schema;
mod score_calibration;
mod secret;
mod settings_api;
mod sign;
mod signal_audit;
mod signal_model;

mod user_stream;

mod submit;
mod symbol_scan;
mod symbol_speed;
mod symbols;
mod system;

mod ws;
mod wsauth;

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::app_state::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tracing::info;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize)]
struct Health {
    ok: bool,
    name: &'static str,
    version: &'static str,
    build_time: &'static str,
    uptime_sec: i64,
    kernel: &'static str,
}

/// 日志文件体积上限：超过后轮转成 .1，只保留一份旧文件。
/// 之前 append 无上限，长期运行的 nanoquant.log 会无限增长。
const LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;

struct LogFile {
    path: std::path::PathBuf,
    file: std::fs::File,
    written: u64,
}

/// 日志双写：stdout（systemd journal 里能看到）+ 日志文件（面板「服务日志」读它）。
/// 之前只写 stdout，面板的「服务日志」永远是空的——引擎出错根本无从查起。
#[derive(Clone)]
struct TeeWriter {
    file: std::sync::Arc<std::sync::Mutex<LogFile>>,
}

impl std::io::Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut file) = self.file.lock() {
            if file.written + buf.len() as u64 > LOG_MAX_BYTES {
                let old = file.path.with_extension("log.1");
                let _ = std::fs::rename(&file.path, &old);
                if let Ok(reopened) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&file.path)
                {
                    file.file = reopened;
                    file.written = 0;
                }
            }
            if file.file.write_all(buf).is_ok() {
                let _ = file.file.flush();
                file.written += buf.len() as u64;
            }
        }
        std::io::stdout().write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// 北京时间（UTC+8）日志计时器：面板服务日志直接可读，不再显示 UTC。
struct BeijingTime;

impl BeijingTime {
    fn now_parts() -> (i64, u32, u32, u32, u32, u32, u32) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs() as i64 + 8 * 3_600;
        let millis = now.subsec_millis();
        let days = secs.div_euclid(86_400);
        let day_secs = secs.rem_euclid(86_400);
        let hour = (day_secs / 3_600) as u32;
        let minute = (day_secs % 3_600 / 60) as u32;
        let second = (day_secs % 60) as u32;
        // Howard Hinnant civil_from_days：天数 → (年, 月, 日)。
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = if m <= 2 { y + 1 } else { y };
        (year, m, d, hour, minute, second, millis)
    }
}

impl tracing_subscriber::fmt::time::FormatTime for BeijingTime {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let (year, month, day, hour, minute, second, millis) = Self::now_parts();
        write!(
            w,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03} +08:00"
        )
    }
}

/// 装好日志订阅器：文件写不进去就退回 stdout，不能因为日志把服务拖垮。
fn init_tracing(home: &std::path::Path, level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| format!("nanoquant={level},tower_http=info").into());
    let logs_dir = std::env::var_os("NANOQUANT_LOG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join("logs"));
    let log_path = logs_dir.join("nanoquant.log");
    let file = std::fs::create_dir_all(&logs_dir).ok().and_then(|_| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok()
            .map(|handle| LogFile {
                written: handle.metadata().map(|meta| meta.len()).unwrap_or(0),
                path: log_path.clone(),
                file: handle,
            })
    });
    match file {
        Some(file) => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_timer(BeijingTime)
                .with_writer(TeeWriter {
                    file: std::sync::Arc::new(std::sync::Mutex::new(file)),
                })
                .init();
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_timer(BeijingTime)
                .init();
        }
    }
}

/// 把后台任务状态写进 engine_state：面板据此区分「引擎停了」和「任务根本没起来」。
fn set_runtime_task(db: Option<&crate::db::Db>, value: &str) {
    let Some(db) = db else { return };
    let Ok(conn) = db.conn.lock() else { return };
    let _ = conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES('runtime_task', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        rusqlite::params![value, now()],
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    let config = config::Config::from_env(&args);
    let log_level = config::resolve_log_level(std::path::Path::new(&config.db_path));
    init_tracing(&config.home, &log_level);
    if let Some(index) = args.iter().position(|arg| arg == "ops") {
        let cli_args = args[index + 1..].to_vec();
        std::process::exit(cli::run(&cli_args, &config));
    }
    let addr: SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .expect("NANOQUANT_HOST/NANOQUANT_PORT 不是合法地址");

    let data_dir = config.data_dir.clone();
    let db_path = config.db_path.clone();
    std::fs::create_dir_all(&data_dir)
        .unwrap_or_else(|error| panic!("无法创建数据目录 {}: {error}", data_dir.display()));
    let key_path = config.key_file.clone();
    let admin_password = config.admin_password.clone();
    let bootstrap_report = bootstrap::initialize(
        std::path::Path::new(&db_path),
        &key_path,
        admin_password.as_deref(),
    )
    .unwrap_or_else(|error| panic!("数据库初始化失败: {error}"));
    if bootstrap_report.created_master_key {
        tracing::warn!("已生成主密钥文件，请单独备份保存（丢失后无法解密历史备份）");
    }
    if let Some(password) = bootstrap_report.generated_password.as_deref() {
        tracing::warn!("已生成初始管理员密码: {password}（首次登录后请立即修改）");
    }
    info!(
        tables = bootstrap_report.tables,
        created = bootstrap_report.created_database,
        "数据库已就绪"
    );
    let raw = std::fs::read_to_string(&key_path)
        .unwrap_or_else(|error| panic!("无法读取主密钥文件 {}: {error}", key_path.display()));
    let key = raw.trim();
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE, key);
    assert!(
        matches!(decoded, Ok(bytes) if bytes.len() == 32),
        "主密钥文件格式无效: {}",
        key_path.display()
    );
    let salt = env::var("NANOQUANT_SALT").unwrap_or_else(|_| "nanoquant-static-salt-v1".into());
    let (auth_state, db_handle) = match db::Db::open(&db_path) {
        Ok(db) => {
            info!("已加载数据库 {db_path}");
            (db.auth_state(key.as_bytes().to_vec(), salt), Some(db))
        }
        Err(e) => {
            tracing::warn!("{e}；以空鉴权状态启动（登录不可用，直到配置数据库）");
            (default_auth(), None)
        }
    };
    if let Some(db) = db_handle.as_ref() {
        // 记录本次启动时间：总览的「运行时长」与「进程是否重启过」都靠它。
        let conn = db.lock();
        let started = now();
        let _ = conn.execute(
            "INSERT INTO engine_state(key, value, updated_at) VALUES('service_started_at', ?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            (started.to_string(), started),
        );
    }
    let bus = events::EventBus::new(db_handle.clone());
    let mode_db = db_handle.clone();
    let klines = kline_stream::KlineHub::new(
        std::sync::Arc::new(kline_stream::BinanceWsSource),
        std::sync::Arc::new(move || current_mode(mode_db.as_ref())),
    );
    let master_key = auth_state
        .security
        .lock()
        .expect("security")
        .master_key
        .clone();
    let cycle_signal = std::sync::Arc::new(tokio::sync::Notify::new());
    let cycle_busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let review_cache: runtime::ReviewCacheMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let engine_control = runtime::EngineControl::with_cycle(
        db_handle.clone().expect("runtime database is available"),
        master_key.clone(),
        Some(cycle_signal.clone()),
        cycle_busy.clone(),
        runtime_active.clone(),
    )
    .with_review_cache(review_cache.clone());
    let state = AppState {
        started_at: now(),
        auth: auth_state,
        db: db_handle,
        engine_control,
        events: bus,
        klines,
    };
    let database = state.db.clone();
    let master_key = state
        .auth
        .security
        .lock()
        .expect("security")
        .master_key
        .clone();
    let events_bus = state.events.clone();
    let klines = state.klines.clone();
    // 每日自动备份：备份页承诺「下一轮检查（≤15 分钟）自动跑」，这里真的按 15 分钟检查一次。
    // 与交易引擎解耦：引擎停用时同样要备份。
    let auto_backup_state = state.clone();
    tokio::spawn(backup::spawn_auto_backup_task(auto_backup_state));

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("绑定 {addr} 失败: {e}"));

    // 签名时间戳依赖交易所时钟：先用 /fapi/v1/time 对时，之后每分钟刷新
    exchange_time::spawn_sync_task();
    let (stop_tx, stop_rx) = runtime::stop_channel();
    // AI 复核/调参状态：GA 完成任务后要立即复用同一状态自动激活。
    // AI 复核器必须注入引擎：漏了这一步，每个候选都会以「AI 复核不可用」被拒，
    // 信号审计里全是同一句话，真正的复核原因根本落不了库。
    let ai_state = database.as_ref().map(|db| {
        ai_providers::AiState::new(db.clone(), master_key.clone()).with_market(std::sync::Arc::new(
            ai_market::BinanceMarketSource::new(db.clone()),
        ))
    });
    // 自动换池独立任务：与交易引擎解耦，进程退出时随 stop_tx 一起收敛。
    if let Some(db) = database.clone() {
        tokio::spawn(crate::symbol_scan::run_loop(
            db.clone(),
            stop_tx.subscribe(),
        ));
        // 引擎行情：markPrice + 全市场 ticker + 多周期 K 线，全部走 WebSocket；
        // REST 仅在冷启动补历史 K 线与 WS 未就绪时兜底。
        tokio::spawn(crate::market_stream::run_task(
            db.clone(),
            stop_tx.subscribe(),
        ));
        // 外部行情上下文：恐惧贪婪、全局多空比、主动买卖比与基差；
        // 失败只让对应指标缺失，不阻塞交易主链路。
        // NQ-Exit 1m K 线 + tick 评估（shadow 只写审计，model 自动 reduce-only 平仓）。
        tokio::spawn(crate::exit_model::tick::run(
            crate::exit_model::tick::TickDeps {
                db: db.clone(),
                control: state.engine_control.clone(),
                events: state.events.clone(),
            },
            stop_tx.subscribe(),
        ));
        tokio::spawn(crate::market_context::run_task(
            db.clone(),
            stop_tx.subscribe(),
        ));
        // 用户数据流：listenKey + ACCOUNT_UPDATE / ORDER_TRADE_UPDATE，
        // 账户/持仓/挂单由事件驱动，REST 只做冷启动与过期兜底。
        tokio::spawn(crate::user_stream::run_task(
            db.clone(),
            master_key.clone(),
            stop_tx.subscribe(),
        ));
        // 本地盘口：bookTicker 合并流只在开关打开且 live/demo 时启动；
        // 未启动或断线时 snapshot 会自动回退 REST。
        if crate::book_stream::startup_enabled(&db) {
            tokio::spawn(crate::book_stream::run_task(
                db.clone(),
                stop_tx.subscribe(),
            ));
        }
        // 只要存在仓位，0.5 秒风控任务会直接检查止盈止损并平仓，不再等 480 秒周期。
        // 标记价/浮盈在同一循环里刷新，无需额外的 3 秒持仓标记任务。
        tokio::spawn(crate::fast_risk::run_fast_risk_task(
            db.clone(),
            master_key.clone(),
            stop_tx.subscribe(),
        ));
        // 行情留存清理：落库的 K 线按 data.keep_days 保留，超期自动删除。
        crate::market_store::spawn_retention_task(db.clone(), stop_tx.subscribe());

        // 1ms.news：REST 对账 + SSE 实时；无 key 时仅 REST 匿名限速。
        crate::news::spawn_scheduler(
            crate::news::NewsState::new(db.clone(), master_key.clone()),
            stop_tx.subscribe(),
        );

        // 可用余额/钱包直接读交易所账户接口，同样不受策略周期限制。
        tokio::spawn(crate::account_balance::run_account_balance_task(
            db,
            master_key.clone(),
            stop_tx.subscribe(),
        ));
    }

    // 独立调参任务已由 NQ-Godkiller 模型版本迭代替代，不再定时改 strategy。
    if let Some(ai) = ai_state.clone() {
        // 可选定时复盘：默认关闭，开启后按间隔自动跑批量复盘；平仓事务提交后仍会触发单笔复盘。
        tokio::spawn(crate::evolution_review::spawn_scheduler(
            ai,
            stop_tx.subscribe(),
        ));
    }
    // 执行内核端点：EXEC_TCP 优先，其次 EXEC_SOCKET（与旧 exec_endpoint 同口径）。
    let exec_endpoint = std::env::var("EXEC_TCP")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|addr| format!("tcp:{addr}"))
        .or_else(|| {
            std::env::var("EXEC_SOCKET")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(|path| format!("unix:{path}"))
        });
    let mut core_client: Option<std::sync::Arc<exec_client::ExecClient>> = None;
    let mut core_ready = false;
    match exec_endpoint {
        Some(endpoint) => {
            let client = exec_client::ExecClient::new(&endpoint);
            match client.handshake().await {
                Ok(hello) => {
                    info!(
                        endpoint = %endpoint,
                        kernel_version = hello["kernel_version"].as_str().unwrap_or("?"),
                        "执行内核握手成功"
                    );
                    client.spawn_maintainer();
                    client.spawn_reporter();
                    exec_client::install(client.clone());
                    core_client = Some(client);
                    core_ready = true;
                }
                Err(error) => {
                    // 强依赖：握手失败 → 交易引擎不启动（HTTP 查询/前端照常）。
                    eprintln!("执行内核握手失败：{error}，交易引擎不启动");
                    if let Some(db) = database.as_ref() {
                        if let Ok(conn) = db.conn.lock() {
                            let _ = conn.execute(
                                "INSERT INTO engine_events(ts, level, category, message, payload) \
                                 VALUES(?1, 'error', 'exec', ?2, '{}')",
                                (now(), format!("执行内核握手失败，交易引擎未启动：{error}")),
                            );
                        }
                    }
                    exec_client::install(client.clone());
                    core_client = Some(client);
                }
            }
        }
        None => {
            eprintln!("未配置 EXEC_TCP/EXEC_SOCKET，交易引擎不启动（默认执行内核为必选组件）");
            if let Some(db) = database.as_ref() {
                if let Ok(conn) = db.conn.lock() {
                    let _ = conn.execute(
                        "INSERT INTO engine_events(ts, level, category, message, payload) \
                         VALUES(?1, 'error', 'exec', ?2, '{}')",
                        (
                            now(),
                            "未配置执行内核端点（EXEC_TCP/EXEC_SOCKET），交易引擎未启动",
                        ),
                    );
                }
            }
        }
    }
    let app = router(state, config.frontend.clone());
    // 先落一个「准备中」：任务真正跑起来会改成 alive，锁没拿到会改成 lock_failed。
    // 面板靠这个字段区分「引擎停了」和「引擎压根没起来」。
    set_runtime_task(database.as_ref(), "starting");
    let runtime_task = match (database.clone(), ai_state.clone()) {
        (Some(db), Some(ai)) if core_ready => match runtime::acquire_lock(&data_dir) {
            Ok(lock) => {
                let mut engine = runtime::EngineRuntime::new(db, lock, master_key, events_bus)
                    .with_reviewer(std::sync::Arc::new(ai_review::EngineAiReviewer::new(
                        ai,
                        tokio::runtime::Handle::try_current().ok(),
                    )))
                    .with_review_cache(review_cache.clone())
                    .with_cycle(cycle_signal, cycle_busy, runtime_active);
                if let Some(client) = core_client.clone() {
                    engine = engine.with_exec_client(client);
                }
                Some(tokio::spawn(engine.run(stop_rx)))
            }
            Err(error) => {
                tracing::warn!(%error, "无法获取引擎锁，仅启动 HTTP 服务");
                set_runtime_task(database.as_ref(), "lock_failed");
                None
            }
        },
        // 执行内核只承担签名校验与延迟指标（下单走 provider REST），
        // 它不可用不应一票否决交易引擎：降级启动，管仓/止损照常运行。
        (Some(db), Some(ai)) => {
            tracing::warn!("执行内核未连接，交易引擎降级启动（管仓/止损不受影响）");
            set_runtime_task(database.as_ref(), "exec_degraded");
            match runtime::acquire_lock(&data_dir) {
                Ok(lock) => {
                    let mut engine = runtime::EngineRuntime::new(db, lock, master_key, events_bus)
                        .with_reviewer(std::sync::Arc::new(ai_review::EngineAiReviewer::new(
                            ai,
                            tokio::runtime::Handle::try_current().ok(),
                        )))
                        .with_review_cache(review_cache.clone())
                        .with_cycle(cycle_signal, cycle_busy, runtime_active);
                    if let Some(client) = core_client.clone() {
                        engine = engine.with_exec_client(client);
                    }
                    Some(tokio::spawn(engine.run(stop_rx)))
                }
                Err(error) => {
                    tracing::warn!(%error, "无法获取引擎锁，仅启动 HTTP 服务");
                    set_runtime_task(database.as_ref(), "lock_failed");
                    None
                }
            }
        }
        _ => {
            set_runtime_task(database.as_ref(), "no_runtime");
            None
        }
    };
    info!("NanoQuant (Rust) 监听 http://{addr}");
    let signal_stop_tx = stop_tx.clone();
    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = signal_stop_tx.send(true);
        })
        .await;
    let _ = stop_tx.send(true);
    // 关掉上游 K 线流，别让后台任务在进程退出后还挂着。
    klines.stop();
    if let Some(task) = runtime_task {
        if let Err(error) = task.await {
            tracing::error!(%error, "Rust 引擎后台任务异常结束");
        }
    }
    server_result.expect("服务异常退出");
}

fn router(state: AppState, frontend: Option<PathBuf>) -> Router {
    let mut api = Router::new()
        .route("/health", get(health))
        .with_state(state.clone())
        .merge(auth::routes().with_state(state.auth.clone()))
        .merge(ws::routes().with_state(state.clone()))
        .merge(kline_stream::routes().with_state(state.clone()));
    if let Some(database) = state.db.clone() {
        api = api.merge(symbols::routes().with_state(database.clone()));

        api = api.merge(backup::routes().with_state(state.clone()));

        let ai_state = ai_providers::AiState::new(
            database.clone(),
            state
                .auth
                .security
                .lock()
                .expect("security")
                .master_key
                .clone(),
        )
        .with_market(std::sync::Arc::new(ai_market::BinanceMarketSource::new(
            database.clone(),
        )));

        api = api.merge(public::routes().with_state(database.clone()));
        let news_state = news::NewsState::new(
            database.clone(),
            state
                .auth
                .security
                .lock()
                .expect("security")
                .master_key
                .clone(),
        );
        api = api.merge(news::routes().with_state(news_state));
        api = api.merge(engine::routes().with_state(database.clone()));

        api = api.merge(engine_actions::routes().with_state(state.clone()));
        api = api.merge(protection_api::routes().with_state(state.clone()));
        api = api.merge(reasoning::routes());
        api = api.merge(ai::routes().with_state(database.clone()));
        api = api.merge(ai_providers::routes().with_state(ai_state.clone()));
        api = api.merge(ai_analysis::routes().with_state(ai_state.clone()));

        let system_state = system::SystemState::new(database.clone(), state.started_at)
            .with_auth(state.auth.clone());
        let system_state = match exec_client::global() {
            Some(client) => system_state.with_exec_client(client),
            None => system_state,
        };
        system_state.start_runtime_probe();
        system::spawn_alert_task(system_state.clone());
        api = api.merge(system::routes().with_state(system_state));
        api = api.merge(settings_api::routes().with_state(database.clone()));
        api = api.merge(loss_signature_api::routes().with_state(database.clone()));
        api = api.merge(exit_model::api::routes().with_state(database.clone()));
        // 限流挂在 api 内层：外层 require_token 先跑，静态前端不经过这里。
        api = api.layer(axum::middleware::from_fn_with_state(
            database.clone(),
            auth::rate_limit,
        ));
    }

    let mut app = Router::new()
        .nest("/api/v1", api.fallback(unmigrated))
        .layer(axum::middleware::from_fn_with_state(
            state.auth.clone(),
            auth::force_password_change,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.auth,
            auth::require_token,
        ))
        .layer(CorsLayer::permissive());

    if let Some(dir) = frontend {
        let index = dir.join("index.html");
        info!("托管前端静态文件: {}", dir.display());
        let assets = dir.join("assets");
        if assets.is_dir() {
            app = app.nest_service("/assets", ServeDir::new(assets));
        }
        // index.html 不能在启动时固化：前端重新构建后资源 hash 会变，
        // 缓存旧 HTML 会让页面指向已不存在的 JS，整页白屏且控制台无报错。
        // 改为每次请求重读；读取失败时退回上一次成功的内容。
        let index_cache = std::sync::Arc::new(std::sync::Mutex::new(
            std::fs::read_to_string(&index).unwrap_or_default(),
        ));
        app = app.fallback(move |request: axum::extract::Request| {
            let index = index.clone();
            let index_cache = index_cache.clone();
            async move {
                let path = request.uri().path().to_string();
                if path.starts_with("/api/") {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "detail": "Not Found" })),
                    )
                        .into_response();
                }
                let body = match std::fs::read_to_string(&index) {
                    Ok(text) => {
                        let mut cache = index_cache.lock().expect("index cache");
                        *cache = text.clone();
                        text
                    }
                    Err(_) => index_cache.lock().expect("index cache").clone(),
                };
                axum::response::Html(body).into_response()
            }
        });
    }
    app
}

/// legacy 内核（已退役） 里存在、Rust 尚未迁移的路由统一回 501，并点明具体路径。
/// 退化成 404 会让前端把「还没做」误判成「接口不存在」。
async fn unmigrated(req: axum::extract::Request) -> impl IntoResponse {
    let path = req.uri().path().to_string();
    let method = req.method().to_string();
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(serde_json::json!({
            "detail": format!("接口尚未迁移到 Rust: {method} {path}"),
            "kernel": "rust",
        })),
    )
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(Health {
            ok: true,
            name: "NanoQuant",
            version: VERSION,
            build_time: env!("BUILD_TIME"),
            uptime_sec: now() - state.started_at,
            kernel: "rust",
        }),
    )
}

/// 构造测试用的应用状态：带事件总线与 K 线中枢，但不连真实上游。
#[cfg(test)]
pub(crate) fn test_state(db: Option<db::Db>) -> AppState {
    let auth = default_auth();
    let master_key = auth.security.lock().expect("security").master_key.clone();
    AppState {
        started_at: now(),
        auth: auth.clone(),
        engine_control: runtime::EngineControl::new(
            db.clone().unwrap_or_else(|| db::Db {
                path: String::new(),
                conn: std::sync::Arc::new(std::sync::Mutex::new(
                    rusqlite::Connection::open_in_memory().expect("test database"),
                )),
            }),
            master_key,
        ),
        db,
        events: events::EventBus::new(None),
        klines: kline_stream::KlineHub::new(
            std::sync::Arc::new(kline_stream::BinanceWsSource),
            std::sync::Arc::new(|| "demo".to_string()),
        ),
    }
}

/// 当前交易环境：`engine_state.mode` 优先，其次 `engine` 配置组。
fn current_mode(db: Option<&db::Db>) -> String {
    let Some(db) = db else {
        return "demo".to_string();
    };
    let stored = db
        .conn
        .lock()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|mode| !mode.is_empty());
    if let Some(mode) = stored {
        return mode;
    }
    db.setting("engine")
        .ok()
        .flatten()
        .and_then(|value| {
            value
                .get("mode")
                .and_then(|mode| mode.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "demo".to_string())
}

fn default_auth() -> auth::AuthState {
    use std::sync::{Arc, Mutex};
    auth::AuthState {
        security: Arc::new(Mutex::new(auth::Security {
            username: "admin".into(),
            password_hash: String::new(),
            password_is_default: false,
            token_version: 0,
            session_ttl_hours: 12,
            master_key: Vec::new(),
            salt: "nanoquant-static-salt-v1".into(),
        })),
        throttle: Arc::new(Mutex::new(auth::LoginThrottle::new(8, 600))),
        db: None,
    }
}

pub(crate) fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut terminate) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        },
        Err(error) => {
            tracing::warn!(%error, "无法监听 SIGTERM");
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    // 非 unix 平台没有 SIGTERM：只等 Ctrl+C。
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    info!("收到停止信号，正在退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_reports_rust_kernel() {
        let app = router(test_state(None), None);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_support::response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["kernel"], "rust");
        assert_eq!(body["name"], "NanoQuant");
    }

    #[tokio::test]
    async fn private_api_requires_a_valid_token_while_health_remains_public() {
        let app = router(test_state(None), None);
        let private = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/engine/state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(private.status(), StatusCode::UNAUTHORIZED);
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let me = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me.status(), StatusCode::UNAUTHORIZED);
        let state = test_auth();
        state.security.lock().unwrap().password_is_default = true;
        let bearer = test_bearer(&state);
        let forced = router(
            AppState {
                auth: state,
                ..test_state(None)
            },
            None,
        );
        let change = forced
            .oneshot(
                Request::builder()
                    .uri("/api/v1/engine/state")
                    .header("authorization", bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(change.status(), StatusCode::FORBIDDEN);
        let health = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
    }

    fn test_auth() -> auth::AuthState {
        let state = default_auth();
        state.security.lock().unwrap().master_key = vec![17; 32];
        state
    }

    fn test_bearer(state: &auth::AuthState) -> String {
        let sec = state.security.lock().unwrap();
        let (token, _) = auth::issue_token(
            &sec.username,
            1,
            sec.token_version,
            &sec.master_key,
            &sec.salt,
            now(),
        );
        format!("Bearer {token}")
    }

    #[tokio::test]
    async fn metrics_show_account_data_only_to_the_current_session() {
        let auth = test_auth();
        let valid = test_bearer(&auth);
        let unrelated = test_auth();
        unrelated.security.lock().unwrap().master_key = vec![91; 32];
        let invalid = test_bearer(&unrelated);
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE equity_points(ts INTEGER, wallet REAL); INSERT INTO equity_points VALUES(1, 42.5);").unwrap();
        let db = db::Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        let app = router(
            AppState {
                auth: auth.clone(),
                ..test_state(Some(db))
            },
            None,
        );
        for (bearer, expected) in [
            (None, false),
            (Some(&invalid), false),
            (Some(&valid), true),
            (Some(&valid), false),
        ] {
            let mut request = Request::builder().uri("/api/v1/metrics");
            if let Some(bearer) = bearer {
                request = request.header("authorization", bearer.as_str());
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let text = crate::test_support::response_text(response).await;
            assert!(text.contains("nanoquant_up 1"));
            assert_eq!(
                text.contains("nanoquant_account_equity_usdt 42.5"),
                expected
            );
            assert_eq!(text.contains("nanoquant_account_open_positions"), expected);
            if expected {
                auth.security.lock().unwrap().token_version += 1;
            }
        }
    }

    #[tokio::test]
    async fn unmigrated_api_routes_answer_501_with_detail() {
        let auth = test_auth();
        let bearer = test_bearer(&auth);
        let app = router(
            AppState {
                auth,
                ..test_state(None)
            },
            None,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/engine/cycle-now")
                    .header("authorization", bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "未迁移接口不能退化成 404"
        );
        let body = crate::test_support::response_json(response).await;
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("engine/cycle-now"),
            "detail 应点明具体路径，实际: {detail}"
        );
    }

    #[tokio::test]
    async fn all_engine_contract_endpoints_reject_missing_token_with_401() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        schema::migrate(&conn).unwrap();
        let db = db::Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        let app = router(
            AppState {
                auth: test_auth(),
                ..test_state(Some(db))
            },
            None,
        );
        let cases = [
            ("GET", "/api/v1/engine/status"),
            ("GET", "/api/v1/engine/admission"),
            ("GET", "/api/v1/engine/trade-mode"),
            ("POST", "/api/v1/engine/trade-mode"),
            ("POST", "/api/v1/engine/control"),
            ("GET", "/api/v1/engine/execution"),
            ("POST", "/api/v1/engine/cycle-now"),
            ("POST", "/api/v1/engine/flatten"),
            ("POST", "/api/v1/engine/reset-anchors"),
            ("GET", "/api/v1/engine/positions"),
            ("POST", "/api/v1/engine/positions/1/protect"),
            ("POST", "/api/v1/engine/positions/1/close"),
            ("GET", "/api/v1/engine/orders"),
            ("GET", "/api/v1/engine/decisions"),
            ("GET", "/api/v1/engine/protection"),
            ("DELETE", "/api/v1/engine/protection/1"),
            ("GET", "/api/v1/engine/trades"),
            ("GET", "/api/v1/engine/signals"),
            ("GET", "/api/v1/engine/strategies"),
            ("GET", "/api/v1/engine/equity"),
            ("GET", "/api/v1/engine/stats"),
        ];
        for (method, path) in cases {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} 必须要求鉴权"
            );
        }
    }
}
