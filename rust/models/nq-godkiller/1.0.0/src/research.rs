use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::online::{OnlineProvider, SourceHit};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResearchConfig {
    pub queries: Vec<String>,
    pub interval_sec: u64,
    pub limit: usize,
    pub cache: PathBuf,
}

impl Default for ResearchConfig {
    fn default() -> Self {
        Self {
            queries: vec![
                "crypto perpetual futures breakout strategy".into(),
                "crypto perpetual order flow strategy".into(),
                "crypto cross sectional momentum".into(),
                "crypto volatility breakout".into(),
                "crypto liquidation cascade strategy".into(),
            ],
            interval_sec: 900,
            limit: 5,
            cache: PathBuf::from("data/research/nq-godkiller-sources.jsonl"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResearchEntry {
    ts: i64,
    query: String,
    hits: Vec<SourceHit>,
}

pub fn run_once(provider: &dyn OnlineProvider, config: &ResearchConfig) -> Result<usize> {
    let mut known = load_known(&config.cache)?;
    let mut added = 0;
    if let Some(parent) = config.cache.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.cache)?;
    for query in &config.queries {
        let hits = provider.search(query, config.limit)?;
        let fresh: Vec<SourceHit> = hits
            .into_iter()
            .filter(|hit| known.insert(hit.url.clone()))
            .collect();
        if fresh.is_empty() {
            continue;
        }
        added += fresh.len();
        let entry = ResearchEntry {
            ts: crate::now_ms(),
            query: query.clone(),
            hits: fresh,
        };
        writeln!(file, "{}", serde_json::to_string(&entry)?)?;
    }
    file.flush()?;
    Ok(added)
}

pub fn spawn(provider: Box<dyn OnlineProvider>, config: ResearchConfig) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        match run_once(provider.as_ref(), &config) {
            Ok(count) => eprintln!("nq-godkiller research: +{count} sources"),
            Err(error) => eprintln!("nq-godkiller research: {error}"),
        }
        thread::sleep(Duration::from_secs(config.interval_sec.max(60)));
    })
}

pub fn spawn_shared(
    provider: Arc<dyn OnlineProvider>,
    config: ResearchConfig,
) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        match run_once(provider.as_ref(), &config) {
            Ok(count) => eprintln!("nq-godkiller research: +{count} sources"),
            Err(error) => eprintln!("nq-godkiller research: {error}"),
        }
        thread::sleep(Duration::from_secs(config.interval_sec.max(60)));
    })
}

fn load_known(path: &PathBuf) -> Result<BTreeSet<String>> {
    let mut known = BTreeSet::new();
    if !path.exists() {
        return Ok(known);
    }
    let text = fs::read_to_string(path)?;
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<ResearchEntry>(line) else {
            continue;
        };
        for hit in entry.hits {
            known.insert(hit.url);
        }
    }
    Ok(known)
}

pub fn config_from(
    queries: Option<String>,
    interval_sec: Option<u64>,
    limit: Option<usize>,
    cache: Option<String>,
) -> ResearchConfig {
    let mut config = ResearchConfig::default();
    if let Some(queries) = queries {
        let parsed: Vec<String> = queries
            .split('|')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect();
        if !parsed.is_empty() {
            config.queries = parsed;
        }
    }
    if let Some(interval) = interval_sec {
        config.interval_sec = interval;
    }
    if let Some(limit) = limit {
        config.limit = limit;
    }
    if let Some(cache) = cache {
        config.cache = PathBuf::from(cache);
    }
    config
}
