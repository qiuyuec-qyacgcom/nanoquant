//! `nq-signal-model` 进程入口：`--serve` 后从 stdin 读 `FeatureFrame`，
//! 向 stdout 写 `SignalBatch` 或结构化 `ModelError`。
//!
//! 进程不读取数据库、环境密钥或交易所凭证；生命周期由主服务管理。
//! 联网只访问公开行情接口（见 `market_state`），用于补齐标的市场状态。

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use nanoquant_model_sdk::protocol::{read_frame, write_frame};
use nanoquant_model_sdk::{FeatureFrame, ModelError};
use nanoquant_signals::declarative::DeclarativeSpec;
use nq_qxqy::evidence::EvidenceEngine;
use nq_qxqy::market_state::{self, Fetcher, MarketCache, MarketConfig};
use nq_qxqy::meta::MetaParams;
use nq_qxqy::weights::Weights;
use nq_qxqy::xs_rank::XsRankArtifact;

/// 启动期失败：回写结构化错误后退出，由主服务决定回滚。
fn fail(message: String) -> ! {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let _ = write_frame(&mut output, &ModelError::internal(message));
    std::process::exit(1);
}

fn option(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|argument| argument == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn usage() -> ! {
    eprintln!("用法: nq-signal-model --serve [--weights-file <path>]");
    eprintln!("      nq-signal-model --market-state <SYMBOL> [--market-url <url>]");
    eprintln!("      nq-signal-model --analyze <SYMBOL> --weights-file <path> [--market-url <url>]");
    eprintln!("环境变量: NQ_MODEL_PARAMS（manifest 参数 JSON）、NQ_MODEL_PLUGINS（声明式插件文件）");
    eprintln!("          NQ_MODEL_MARKET_URL、NQ_MODEL_MARKET_BACKUP_URLS、NQ_MODEL_MARKET_REFRESH_SEC、NQ_MODEL_MARKET_TIMEOUT_MS");
    std::process::exit(2);
}

/// 命令行 `--market-url` 优先于环境变量；都缺失时按环境变量判定（缺失即关闭）。
fn market_config(args: &[String]) -> Option<MarketConfig> {
    let url = option(args, "--market-url")?;
    let env_config = MarketConfig::from_env();
    let backups = option(args, "--market-backup-urls")
        .or_else(|| std::env::var("NQ_MODEL_MARKET_BACKUP_URLS").ok())
        .unwrap_or_default();
    let backup_urls: Vec<&str> = backups.split(',').map(str::trim).collect();
    let refresh_sec = env_config.as_ref().map(|config| config.refresh_sec).unwrap_or(60);
    let timeout_ms = env_config.as_ref().map(|config| config.timeout_ms).unwrap_or(5_000);
    Some(MarketConfig::new(&url, &backup_urls, refresh_sec, timeout_ms))
}

fn load_engine(params: &MetaParams, raw_params: BTreeMap<String, f64>) -> EvidenceEngine {
    // 声明式插件文件；缺失时只有内置的 8 因子与 10 策略。
    let mut engine = match std::env::var("NQ_MODEL_PLUGINS") {
        Ok(path) if !path.trim().is_empty() => {
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => fail(format!("读取插件声明 {path} 失败: {error}")),
            };
            let spec = match DeclarativeSpec::from_json(&text) {
                Ok(spec) => spec,
                Err(error) => fail(error),
            };
            match EvidenceEngine::with_declarative(params.clone(), spec) {
                Ok(engine) => engine,
                Err(error) => fail(error),
            }
        }
        _ => EvidenceEngine::builtin(params.clone()),
    };
    engine.set_plugin_params(raw_params);
    engine
}

fn load_xs_artifact(path: Option<PathBuf>) -> Option<Result<XsRankArtifact, ModelError>> {
    let path = path?;
    let text = std::fs::read_to_string(&path).ok()?;
    if !text.contains("nq-xs-rank-v1") {
        return None;
    }
    Some(XsRankArtifact::load(&path))
}

fn load_weights(path: Option<PathBuf>) -> Option<Weights> {
    match path {
        Some(path) => match Weights::load(&path) {
            Ok(weights) => Some(weights),
            Err(error) => {
                let stdout = io::stdout();
                let mut output = stdout.lock();
                let _ = write_frame(&mut output, &error);
                std::process::exit(1);
            }
        },
        None => None,
    }
}

fn print_json<T: serde::Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(error) => {
            eprintln!("输出序列化失败: {error}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let serve = args.iter().any(|argument| argument == "--serve");
    let state_symbol = option(&args, "--market-state");
    let analyze_symbol = option(&args, "--analyze");
    if !serve && state_symbol.is_none() && analyze_symbol.is_none() {
        usage();
    }
    let market = market_config(&args);

    // 单标的联网入口：拉取并打印市场状态 / 拉取后直接评估。
    if let Some(symbol) = state_symbol.or_else(|| analyze_symbol.clone()) {
        let Some(config) = market else {
            eprintln!("需要 --market-url <url> 或环境变量 NQ_MODEL_MARKET_URL");
            std::process::exit(2);
        };
        let fetcher = match Fetcher::new(&config) {
            Ok(fetcher) => fetcher,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
        let state = match fetcher.fetch(&symbol) {
            Ok(state) => state,
            Err(error) => {
                eprintln!("获取 {symbol} 市场状态失败: {error}");
                std::process::exit(1);
            }
        };
        if analyze_symbol.is_none() {
            print_json(&state);
            return;
        }
        let raw_params = std::env::var("NQ_MODEL_PARAMS")
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, f64>>(&raw).ok())
            .unwrap_or_default();
        let params = MetaParams::from_map(&raw_params);
        let engine = load_engine(&params, raw_params);
        let btc = fetcher.fetch("BTCUSDT").ok();
        let frame = market_state::frame_from_state(&state, btc.as_ref());
        let weights_path = option(&args, "--weights-file").map(PathBuf::from);
        let xs_artifact = match load_xs_artifact(weights_path.clone()) {
            Some(Ok(artifact)) => Some(artifact),
            Some(Err(error)) => {
                eprintln!("评估失败: {}", error.message);
                std::process::exit(1);
            }
            None => None,
        };
        let result = if let Some(artifact) = &xs_artifact {
            nq_qxqy::xs_rank::evaluate_frame(&frame, artifact, &params)
        } else {
            let weights = match load_weights(weights_path) {
                Some(weights) => weights,
                None => {
                    eprintln!("--analyze 需要 --weights-file <path>");
                    std::process::exit(2);
                }
            };
            nq_qxqy::evaluate_frame_with_plugins(&frame, &params, Some(&weights), &engine)
        };
        match result {
            Ok(batch) => print_json(&batch),
            Err(error) => {
                eprintln!("评估失败: {}", error.message);
                std::process::exit(1);
            }
        }
        return;
    }

    // 主服务激活版本时通过环境变量注入 manifest.parameters；缺失时使用默认参数。
    let raw_params = std::env::var("NQ_MODEL_PARAMS")
        .ok()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, f64>>(&raw).ok())
        .unwrap_or_default();
    let params = MetaParams::from_map(&raw_params);
    let engine = load_engine(&params, raw_params);
    let weights_path = option(&args, "--weights-file").map(PathBuf::from);
    let xs_artifact = match load_xs_artifact(weights_path.clone()) {
        Some(Ok(artifact)) => Some(artifact),
        Some(Err(error)) => fail(error.message),
        None => None,
    };
    let weights = if xs_artifact.is_none() {
        load_weights(weights_path)
    } else {
        None
    };

    // 联网：后台刷新市场状态，评估前用缓存补齐帧里缺失的字段。
    let cache = Arc::new(MarketCache::new());
    let refresher = market.map(|config| {
        let sender = market_state::spawn_refresher(config.clone(), cache.clone());
        (sender, config.max_age())
    });

    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    loop {
        let mut frame: FeatureFrame = match read_frame(&mut input) {
            Ok(frame) => frame,
            Err(error) => {
                // 输入结束或损坏：回写结构化错误后退出，由主服务决定重启/回滚。
                let _ = write_frame(&mut output, &error);
                break;
            }
        };
        if let Some((sender, max_age)) = &refresher {
            let symbols: Vec<String> = frame
                .symbols
                .iter()
                .map(|symbol| symbol.symbol.clone())
                .collect();
            let _ = sender.send(symbols);
            cache.apply(&mut frame, *max_age);
        }
        let result = if let Some(artifact) = &xs_artifact {
            nq_qxqy::xs_rank::evaluate_frame(&frame, artifact, &params)
        } else {
            nq_qxqy::evaluate_frame_with_plugins(&frame, &params, weights.as_ref(), &engine)
        };
        match result {
            Ok(batch) => {
                if write_frame(&mut output, &batch).is_err() {
                    break;
                }
            }
            Err(error) => {
                if write_frame(&mut output, &error).is_err() {
                    break;
                }
            }
        }
    }
}
