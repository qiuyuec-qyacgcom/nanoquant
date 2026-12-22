use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use nq_godkiller::engine::{EngineConfig, GodkillerEngine};
use nq_godkiller::expr::MarketExtras;
use nq_godkiller::news::NewsSnapshot;
use nq_godkiller::strategy::StrategyRegistry;
use nq_godkiller::types::Direction;

const HOUR: i64 = 3_600_000;
const START: i64 = 1_735_689_600_000; // 2025-01-01 UTC
const END: i64 = 1_796_083_200_000; // 2026-12-01 UTC
const STEP: i64 = 48 * HOUR;

struct Sym {
    name: String,
    b1: Vec<Bar>,
    b4: Vec<Bar>,
}

fn read_bars(data: &[u8], off: &mut usize) -> Vec<Bar> {
    let n = u32::from_le_bytes(data[*off..*off + 4].try_into().unwrap()) as usize;
    *off += 4;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut p = *off;
        let ot = i64::from_le_bytes(data[p..p + 8].try_into().unwrap());
        p += 8;
        let ct = i64::from_le_bytes(data[p..p + 8].try_into().unwrap());
        p += 8;
        let mut f = [0.0f64; 7];
        for x in &mut f {
            *x = f64::from_le_bytes(data[p..p + 8].try_into().unwrap());
            p += 8;
        }
        *off = p;
        out.push(Bar {
            open_time: ot,
            close_time: ct,
            open: f[0],
            high: f[1],
            low: f[2],
            close: f[3],
            volume: f[4],
            quote_volume: f[5],
            taker_buy_quote_volume: f[6],
        });
    }
    out
}

fn load_sym(path: &PathBuf) -> Option<Sym> {
    let data = fs::read(path).ok()?;
    if data.len() < 5 || &data[..5] != b"NQGK1" {
        return None;
    }
    let mut off = 5;
    let b1 = read_bars(&data, &mut off);
    let b4 = read_bars(&data, &mut off);
    if b1.len() < 130 || b4.len() < 45 {
        return None;
    }
    let name = path.file_stem()?.to_string_lossy().to_string();
    Some(Sym { name, b1, b4 })
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| r"D:\nanoquant-training\bars".into());
    let out = std::env::args()
        .nth(2)
        .unwrap_or_else(|| r"D:\nanoquant-training\reports\strategy_accuracy.json".into());
    let root = std::env::args().nth(3).unwrap_or_else(|| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("strategies")
            .to_string_lossy()
            .to_string()
    });
    let registry = StrategyRegistry::load(&root).expect("registry");
    let engine = GodkillerEngine::new(registry, EngineConfig::default());
    let mut syms = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|x| x.to_str()) == Some("bin") {
                if let Some(s) = load_sym(&p) {
                    syms.push(s);
                }
            }
        }
    }
    eprintln!("symbols={}", syms.len());
    let btc = syms.iter().position(|s| s.name == "BTCUSDT");
    let mut stats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut regime_stats: BTreeMap<String, BTreeMap<String, (u64, u64)>> = BTreeMap::new();
    let mut regime_samples: BTreeMap<String, u64> = BTreeMap::new();
    let mut samples = 0u64;
    let mut ts = START;
    while ts < END {
        let mut features = Vec::new();
        let mut futures: Vec<(String, f64)> = Vec::new();
        for s in &syms {
            let idx = s.b1.partition_point(|b| b.close_time <= ts);
            if idx < 120 {
                continue;
            }
            let fut_idx = idx + 4;
            if fut_idx >= s.b1.len() {
                continue;
            }
            let cur = s.b1[idx - 1].close;
            let fut = s.b1[fut_idx].close;
            if cur <= 0.0 || fut <= 0.0 {
                continue;
            }
            let f4 = s.b4.partition_point(|b| b.close_time <= ts);
            if f4 < 40 {
                continue;
            }
            let c1 = s.b1[idx - 120..idx].to_vec();
            let c4 = s.b4[f4 - 40..f4].to_vec();
            let qv: f64 = c1
                .iter()
                .rev()
                .take(24)
                .map(|b| {
                    if b.quote_volume > 0.0 {
                        b.quote_volume
                    } else {
                        b.close * b.volume
                    }
                })
                .sum();
            let last_bar = c1.last().unwrap();
            // 历史 bars 没有逐根盘口；用 1h 振幅的 5% 作为点差代理（cap 12bp），
            // 真实历史 spread_pct 校验见任务清单单独条目，避免代理把流动性过滤全部拦死。
            let spread_proxy = if last_bar.close > 0.0 {
                ((last_bar.high - last_bar.low) / last_bar.close * 100.0 * 0.05).clamp(0.005, 0.12)
            } else {
                2.0
            };
            features.push(SymbolFeatures {
                symbol: s.name.clone(),
                candles_1h: c1,
                candles_4h: c4,
                candles_15m: vec![],
                candles_30m: vec![],
                candles_1d: vec![],
                funding_rate: None,
                funding_percentile: None,
                open_interest: None,
                oi_change_pct: None,
                book_imbalance: None,
                taker_buy_sell_delta: None,
                cvd_usd: None,
                spread_pct: Some(spread_proxy),
                depth_usd: Some(1_000_000.0),
                quote_volume_24h: Some(qv),
                listing_age_days: Some(400),
                cross_section_rank: None,
                cross_section_zscore: None,
                basis_pct: None,
                premium_pct: None,
            });
            futures.push((s.name.clone(), fut / cur - 1.0));
        }
        if !features.is_empty() {
            let btc_return = btc
                .and_then(|index| {
                    let s = &syms[index];
                    let idx = s.b1.partition_point(|b| b.close_time <= ts);
                    if idx < 25 {
                        return None;
                    }
                    let current = s.b1[idx - 1].close;
                    let previous = s.b1[idx - 25].close;
                    (previous > 0.0).then_some(current / previous - 1.0)
                })
                .unwrap_or(0.0);
            let regime = if btc_return > 0.01 {
                "trend_up"
            } else if btc_return < -0.01 {
                "trend_down"
            } else {
                "range"
            };
            let frame = FeatureFrame {
                as_of: ts,
                mode: "replay".into(),
                symbols: features,
                market: MarketContext {
                    regime: regime.into(),
                    btc_return_24h: Some(btc_return),
                    universe_size: 0,
                    median_spread_pct: Some(0.01),
                },
                extras: BTreeMap::new(),
                footprints: BTreeMap::new(),
            };
            if let Ok(round) =
                engine.evaluate(&frame, &MarketExtras::default(), &NewsSnapshot::default())
            {
                samples += 1;
                *regime_samples.entry(regime.to_string()).or_default() += 1;
                let regime_map = regime_stats.entry(regime.to_string()).or_default();
                for (d, (_, ret)) in round.decisions.iter().zip(futures.iter()) {
                    if ret.abs() < 1e-9 {
                        continue;
                    }
                    for a in &d.analyses {
                        if a.status != "voted" || !a.direction.is_directional() {
                            continue;
                        }
                        let ok = (a.direction == Direction::Long && *ret > 0.0)
                            || (a.direction == Direction::Short && *ret < 0.0);
                        for target in [
                            stats.entry(a.code.clone()).or_default(),
                            regime_map.entry(a.code.clone()).or_default(),
                        ] {
                            target.1 += 1;
                            if ok {
                                target.0 += 1;
                            }
                        }
                    }
                }
            }
        }
        ts += STEP;
    }
    let to_rows = |stats: &BTreeMap<String, (u64, u64)>| {
        let mut rows: Vec<serde_json::Value> = stats
            .iter()
            .map(|(code, (ok, total))| {
                serde_json::json!({"code": code, "correct": ok, "signals": total, "accuracy": if *total > 0 { *ok as f64 / *total as f64 } else { 0.0 }})
            })
            .collect();
        rows.sort_by(|a, b| b["signals"].as_u64().cmp(&a["signals"].as_u64()));
        rows
    };
    let rows = to_rows(&stats);
    let regimes: serde_json::Map<String, serde_json::Value> = regime_stats
        .iter()
        .map(|(regime, map)| {
            (
                regime.clone(),
                serde_json::json!({
                    "samples": regime_samples.get(regime).copied().unwrap_or(0),
                    "strategies": to_rows(map),
                }),
            )
        })
        .collect();
    let report = serde_json::json!({
        "samples": samples,
        "step_hours": STEP / HOUR,
        "strategies": rows,
        "regimes": regimes,
    });
    if let Some(parent) = std::path::Path::new(&out).parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!(
        "samples={samples} strategies={} out={out}",
        report["strategies"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    );
}
