use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use nq_godkiller::engine::{EngineConfig, GodkillerEngine};
use nq_godkiller::expr::MarketExtras;
use nq_godkiller::feedback::StateStore;
use nq_godkiller::news::NewsSnapshot;
use nq_godkiller::replay::{replay, ReplayConfig, StrategyMetric};
use nq_godkiller::review::FileReviewBridge;
use nq_godkiller::strategy::{StrategyPatch, StrategyRegistry};
use nq_godkiller::stream::{DecisionEvent, DecisionSink, JsonlSink};
use nq_godkiller::GodkillerModel;
use std::io::BufRead;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            2
        }
    };
    std::process::exit(code);
}

fn run(args: &[String]) -> nq_godkiller::Result<()> {
    let command = args.first().map(String::as_str).unwrap_or("help");
    let root = arg(args, "--root")
        .map(PathBuf::from)
        .unwrap_or_else(default_root);
    match command {
        "list" => {
            let registry = StrategyRegistry::load(&root)?;
            println!("{}", serde_json::to_string_pretty(&registry.index()?)?);
        }
        "validate" => {
            let registry = StrategyRegistry::load(&root)?;
            println!(
                "{}",
                serde_json::json!({"ok": true, "count": registry.len(), "root": root})
            );
        }
        "add" => {
            let file = arg(args, "--file")
                .ok_or_else(|| nq_godkiller::Error::Validation("add 需要 --file".into()))?;
            let text = fs::read_to_string(file)?;
            let mut registry = StrategyRegistry::load(&root)?;
            let strategy = registry.add_json(&text, args.iter().any(|a| a == "--overwrite"))?;
            println!("{}", serde_json::to_string_pretty(&strategy)?);
        }
        "weight" => {
            let id = arg(args, "--id")
                .ok_or_else(|| nq_godkiller::Error::Validation("weight 需要 --id".into()))?;
            let value: f64 = arg(args, "--value")
                .ok_or_else(|| nq_godkiller::Error::Validation("weight 需要 --value".into()))?
                .parse()
                .map_err(|_| nq_godkiller::Error::Validation("weight 非数字".into()))?;
            let mut registry = StrategyRegistry::load(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&registry.set_weight(&id, value)?)?
            );
        }
        "patch" => {
            let id = arg(args, "--id")
                .ok_or_else(|| nq_godkiller::Error::Validation("patch 需要 --id".into()))?;
            let file = arg(args, "--file")
                .ok_or_else(|| nq_godkiller::Error::Validation("patch 需要 --file".into()))?;
            let patch: StrategyPatch = serde_json::from_str(&fs::read_to_string(file)?)?;
            let mut registry = StrategyRegistry::load(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&registry.apply_patch(&id, &patch)?)?
            );
        }
        "eval" => {
            let frame_file = arg(args, "--frame")
                .ok_or_else(|| nq_godkiller::Error::Validation("eval 需要 --frame".into()))?;
            let frame: nanoquant_model_sdk::FeatureFrame =
                serde_json::from_str(&fs::read_to_string(frame_file)?)?;
            frame
                .validate()
                .map_err(|e| nq_godkiller::Error::Validation(e.message))?;
            let extras = match arg(args, "--extras") {
                Some(path) => serde_json::from_str::<MarketExtras>(&fs::read_to_string(path)?)?,
                None => MarketExtras::default(),
            };
            let news = match arg(args, "--news") {
                Some(path) => serde_json::from_str::<NewsSnapshot>(&fs::read_to_string(path)?)?,
                None => NewsSnapshot::default(),
            };
            let registry = StrategyRegistry::load(&root)?;
            let engine = GodkillerEngine::new(registry, EngineConfig::default());
            let result = engine.evaluate(&frame, &extras, &news)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        "manifest" => {
            println!(
                "{}",
                fs::read_to_string(root.parent().unwrap_or(&root).join("manifest.json"))?
            );
        }
        "index" => {
            let registry = StrategyRegistry::load(&root)?;
            registry.rebuild_index()?;
            println!("{}", serde_json::to_string_pretty(&registry.index()?)?);
        }
        "pack" => {
            let out = arg(args, "--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("packed"));
            let count = nq_godkiller::compact::pack_dir(&root, &out)?;
            println!(
                "{}",
                serde_json::json!({"ok": true, "packed": count, "out": out})
            );
        }
        "unpack" => {
            let token = arg(args, "--token")
                .ok_or_else(|| nq_godkiller::Error::Validation("unpack ?? --token".into()))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&nq_godkiller::unpack(&token)?)?
            );
        }
        "replay" => {
            let frames_path = arg(args, "--frames")
                .ok_or_else(|| nq_godkiller::Error::Validation("replay ?? --frames".into()))?;
            let frames: Vec<nanoquant_model_sdk::FeatureFrame> = read_list(&frames_path)?;
            let extras: Vec<nq_godkiller::expr::MarketExtras> = match arg(args, "--extras") {
                Some(p) => read_list(&p)?,
                None => Vec::new(),
            };
            let news: Vec<nq_godkiller::news::NewsSnapshot> = match arg(args, "--news") {
                Some(p) => read_list(&p)?,
                None => Vec::new(),
            };
            let cfg = ReplayConfig {
                horizon_bars: arg(args, "--horizon")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(4),
                fee_pct: arg(args, "--fee")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0.06),
                min_trades: arg(args, "--min-trades")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1),
            };
            let registry = StrategyRegistry::load(&root)?;
            let engine = GodkillerEngine::new(registry, EngineConfig::default());
            let metrics = replay(&engine, &frames, &extras, &news, &cfg);
            if let Some(out) = arg(args, "--out") {
                fs::write(out, serde_json::to_string_pretty(&metrics)?)?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"count": metrics.len(), "metrics": metrics})
                )?
            );
        }
        "archive" => {
            let ids = arg(args, "--ids")
                .or_else(|| arg(args, "--id"))
                .ok_or_else(|| nq_godkiller::Error::Validation("archive ?? --id ? --ids".into()))?;
            let mut registry = StrategyRegistry::load(&root)?;
            let mut archived = Vec::new();
            for id in ids.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                archived.push(registry.archive(id)?);
            }
            registry.rebuild_index()?;
            let _ = nq_godkiller::compact::pack_dir(&root, root.join("packed"))?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"archived": archived, "active": registry.len()})
                )?
            );
        }
        "dedup" => {
            let threshold: f64 = arg(args, "--threshold")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.8);
            let metrics = match arg(args, "--metrics") {
                Some(path) => read_metrics(&path)?,
                None => BTreeMap::new(),
            };
            let mut registry = StrategyRegistry::load(&root)?;
            let plan = nq_godkiller::similarity::plan(&registry, &metrics, threshold);
            let apply = args.iter().any(|a| a == "--apply");
            if apply && metrics.is_empty() {
                return Err(nq_godkiller::Error::Validation(
                    "dedup --apply ?? --metrics???????????".into(),
                ));
            }
            let mut archived = Vec::new();
            if apply {
                for cluster in &plan {
                    for member in &cluster.archive {
                        archived.push(registry.archive(&member.id)?);
                    }
                }
                registry.rebuild_index()?;
                let _ = nq_godkiller::compact::pack_dir(&root, root.join("packed"))?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "threshold": threshold,
                    "clusters": plan.len(),
                    "applied": apply,
                    "archived": archived,
                    "plan": plan,
                }))?
            );
        }
        "research" => {
            #[cfg(feature = "http")]
            {
                let provider = nq_godkiller::HttpOnlineProvider::new()?;
                let config = nq_godkiller::research::config_from(
                    arg(args, "--queries"),
                    arg(args, "--interval").and_then(|v| v.parse().ok()),
                    arg(args, "--limit").and_then(|v| v.parse().ok()),
                    arg(args, "--cache"),
                );
                let added = nq_godkiller::research_once(&provider, &config)?;
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "added": added, "cache": config.cache})
                );
            }
            #[cfg(not(feature = "http"))]
            return Err(nq_godkiller::Error::Review("?????? http feature".into()));
        }
        "search" => {
            #[cfg(feature = "http")]
            {
                use nq_godkiller::OnlineProvider;
                let query = arg(args, "--query")
                    .ok_or_else(|| nq_godkiller::Error::Validation("search ?? --query".into()))?;
                let limit = arg(args, "--limit")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(8);
                let provider = nq_godkiller::HttpOnlineProvider::new()?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&provider.search(&query, limit)?)?
                );
            }
            #[cfg(not(feature = "http"))]
            return Err(nq_godkiller::Error::Review("?????? http feature".into()));
        }
        "fetch" => {
            #[cfg(feature = "http")]
            {
                use nq_godkiller::OnlineProvider;
                let url = arg(args, "--url")
                    .ok_or_else(|| nq_godkiller::Error::Validation("fetch ?? --url".into()))?;
                let provider = nq_godkiller::HttpOnlineProvider::new()?;
                let text = provider.fetch(&url)?;
                println!("{}", nq_godkiller::review::take_chars(&text, 20_000));
            }
            #[cfg(not(feature = "http"))]
            return Err(nq_godkiller::Error::Review("?????? http feature".into()));
        }
        "serve" => {
            if let Some(inbox) = arg(args, "--review-inbox") {
                let stream = arg(args, "--stream").ok_or_else(|| {
                    nq_godkiller::Error::Validation("--review-inbox ?????? --stream".into())
                })?;
                let registry = StrategyRegistry::load(&root)?;
                let state_path = arg(args, "--state").unwrap_or_else(|| {
                    root.parent()
                        .unwrap_or(&root)
                        .join("state.json")
                        .to_string_lossy()
                        .to_string()
                });
                let mut model = GodkillerModel::new(
                    registry,
                    EngineConfig::default(),
                    StateStore::new(state_path),
                    Box::new(JsonlSink::open(stream)?),
                    Box::new(FileReviewBridge::new(inbox)),
                )?;
                let feedback_inbox = arg(args, "--feedback-inbox");
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    let line = line?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Some(path) = &feedback_inbox {
                        let _ = model.ingest_feedback(path);
                    }
                    let value: serde_json::Value = serde_json::from_str(&line)?;
                    let frame_value = value.get("frame").cloned().unwrap_or_else(|| value.clone());
                    let frame: nanoquant_model_sdk::FeatureFrame =
                        serde_json::from_value(frame_value)?;
                    frame
                        .validate()
                        .map_err(|e| nq_godkiller::Error::Validation(e.message))?;
                    let extras = value
                        .get("extras")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                    let news = value
                        .get("news")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                    let result = model.process(&frame, &extras, &news)?;
                    let batch = nq_godkiller::to_signal_batch(&result);
                    println!(
                        "{}",
                        serde_json::json!({"kind":"round","as_of":result.as_of,"intents":result.intents,"signals":batch})
                    );
                }
                return Ok(());
            }
            let sink = arg(args, "--stream").map(JsonlSink::open).transpose()?;
            let registry = StrategyRegistry::load(&root)?;
            let engine = GodkillerEngine::new(registry, EngineConfig::default());
            #[cfg(feature = "http")]
            let news_provider = nq_godkiller::HttpNewsProvider::from_env()
                .ok()
                .map(
                    |provider| match arg(args, "--news-interval").and_then(|v| v.parse().ok()) {
                        Some(seconds) => provider.with_poll_interval(seconds),
                        None => provider,
                    },
                );
            #[cfg(not(feature = "http"))]
            let _news_provider: Option<()> = None;
            #[cfg(feature = "http")]
            let live_news = args.iter().any(|a| a == "--news-live");
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let value: serde_json::Value = serde_json::from_str(&line)?;
                let frame_value = value.get("frame").cloned().unwrap_or_else(|| value.clone());
                let frame: nanoquant_model_sdk::FeatureFrame = serde_json::from_value(frame_value)?;
                frame
                    .validate()
                    .map_err(|e| nq_godkiller::Error::Validation(e.message))?;
                let extras = value
                    .get("extras")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                let news = value
                    .get("news")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                #[cfg(feature = "http")]
                let news = if let (true, Some(provider)) = (live_news, news_provider.as_ref()) {
                    use nq_godkiller::news::NewsProvider;
                    provider.snapshot()
                } else {
                    news
                };
                #[cfg(not(feature = "http"))]
                let _ = &news;
                let result = engine.evaluate(&frame, &extras, &news)?;
                let mut review_requests = Vec::new();
                if let Some(sink) = &sink {
                    for decision in &result.decisions {
                        sink.emit(&DecisionEvent::Signal {
                            decision: decision.clone(),
                        })?;
                    }
                }
                for intent in &result.intents {
                    if let Some(decision) =
                        result.decisions.iter().find(|d| d.symbol == intent.symbol)
                    {
                        let packet = nq_godkiller::ReviewPacket {
                            signal_id: intent.signal_id.clone(),
                            symbol: decision.symbol.clone(),
                            as_of: decision.as_of,
                            strategy_direction: decision.direction,
                            strategy_score: decision.score,
                            strategy_confidence: decision.confidence,
                            regime: decision.regime.clone(),
                            market: decision.indicators.clone(),
                            market_context: serde_json::json!({
                                "regime": decision.regime,
                                "symbol": decision.symbol,
                                "direction": decision.direction.as_str(),
                                "score": decision.score,
                                "confidence": decision.confidence,
                                "analysis_coverage": decision.analysis_coverage,
                                "voted_strategies": decision.voted_strategies,
                                "total_strategies": decision.total_strategies,
                            }),
                            news: news.to_json(),
                            votes: decision
                                .votes
                                .iter()
                                .filter(|vote| vote.direction == decision.direction)
                                .cloned()
                                .collect(),
                            analyses: decision.analyses.clone(),
                            analysis_coverage: decision.analysis_coverage,
                            voted_strategies: decision.voted_strategies,
                            total_strategies: decision.total_strategies,
                            inference_scale: 1.0,
                            analysis_status_counts: decision.analysis_status_counts.clone(),
                            neural_direction: decision.neural_direction,
                            neural_confidence: decision.neural_confidence,
                            neural_probs: decision.neural_probs.clone(),
                            neural_override: decision.neural_override,
                            calibration: None,
                        };
                        if let Some(sink) = &sink {
                            sink.emit(&DecisionEvent::ReviewRequest {
                                packet: packet.clone(),
                            })?;
                        }
                        review_requests.push(packet);
                    }
                }
                let batch = nq_godkiller::to_signal_batch(&result);
                println!(
                    "{}",
                    serde_json::json!({"kind":"round","as_of":result.as_of,"intents":result.intents,"review_requests":review_requests,"signals":batch})
                );
            }
        }
        "status" => {
            let path = arg(args, "--file")
                .or_else(|| env::var("NQ_GODKILLER_STATE").ok())
                .unwrap_or_else(|| "data/nq-godkiller-state.json".into());
            let state = StateStore::new(&path).load()?;
            let state_bytes = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            let report = serde_json::json!({
                "state_file": path,
                "state_bytes": state_bytes,
                "state_size_warn": state_bytes > 4 * 1024 * 1024,
                "closed_trades": state.closed_trades,
                "cumulative_pnl_pct": state.cumulative_pnl_pct,
                "inference_scale": state.inference_scale,
                "inference_scale_by_regime": state.inference_scale_by_regime,
                "inference_scale_by_family": state.inference_scale_by_family,
                "dynamic_weights": state.dynamic_weights,
                "neural_scale": state.neural_scale,
                "neural_paused_until": state.neural_paused_until,
                "neural_stat": state.neural_stat,
                "neural_retrain_suggested": state.neural_retrain_suggested(),
                "review_feedback_count": state.review_feedback.len(),
                "applied_closes_count": state.applied_closes.len(),
                "feedback_offset": state.feedback_cursor.offset,
                "closes_offset": state.closes_cursor.offset,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "sources" => {
            let registry = StrategyRegistry::load(&root)?;
            let rows: Vec<_> = registry.iter().map(|s| serde_json::json!({
                "id": s.id, "code": s.code, "name": s.name, "source": s.source, "family": s.family
            })).collect();
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"count": rows.len(), "strategies": rows})
                )?
            );
        }
        "help" | "--help" | "-h" => {
            println!(
                "nq-godkiller list|validate|add|weight|patch|archive|manifest|index|pack|unpack|eval|replay|dedup|research|search|fetch|serve|sources|status [--root DIR] [--file STATE]"
            );
        }
        other => {
            return Err(nq_godkiller::Error::Validation(format!(
                "未知命令: {other}"
            )))
        }
    }
    Ok(())
}

fn read_list<T: serde::de::DeserializeOwned>(path: &str) -> nq_godkiller::Result<Vec<T>> {
    let text = fs::read_to_string(path)?;
    if let Ok(items) = serde_json::from_str::<Vec<T>>(&text) {
        return Ok(items);
    }
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        out.push(serde_json::from_str::<T>(line)?);
    }
    Ok(out)
}

fn read_metrics(path: &str) -> nq_godkiller::Result<BTreeMap<String, StrategyMetric>> {
    let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(path)?)?;
    let array = value
        .get("strategies")
        .and_then(|v| v.as_array())
        .or_else(|| value.as_array());
    let Some(array) = array else {
        return Err(nq_godkiller::Error::Validation(
            "metrics ????? strategies ??".into(),
        ));
    };
    let mut out = BTreeMap::new();
    for item in array {
        let metric: StrategyMetric = serde_json::from_value(item.clone())?;
        out.insert(metric.id.clone(), metric);
    }
    Ok(out)
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn default_root() -> PathBuf {
    if let Ok(value) = env::var("NQ_GODKILLER_STRATEGIES") {
        return PathBuf::from(value);
    }
    let candidates = [
        PathBuf::from("strategies"),
        PathBuf::from("rust/models/nq-godkiller/1.0.0/strategies"),
    ];
    candidates
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("strategies"))
}
