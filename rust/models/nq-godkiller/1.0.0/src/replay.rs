use std::collections::BTreeMap;

use nanoquant_model_sdk::FeatureFrame;
use serde::{Deserialize, Serialize};

use crate::engine::{build_cross_section, GodkillerEngine};
use crate::expr::MarketExtras;
use crate::news::NewsSnapshot;
use crate::types::Direction;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayConfig {
    pub horizon_bars: usize,
    pub fee_bps: f64,
    pub min_trades: u32,
}
impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            horizon_bars: 4,
            fee_bps: 6.0,
            min_trades: 1,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StrategyMetric {
    pub id: String,
    pub code: String,
    pub family: String,
    pub trades: u32,
    pub wins: u32,
    pub losses: u32,
    pub win_rate: f64,
    pub gross_win_bps: f64,
    pub gross_loss_bps: f64,
    pub net_bps: f64,
    pub avg_pnl_bps: f64,
    pub profit_factor: f64,
    pub score: f64,
    pub symbols: Vec<String>,
}

impl StrategyMetric {
    fn finish(&mut self, min_trades: u32) {
        let total = self.wins + self.losses;
        self.trades = total;
        self.win_rate = if total == 0 {
            0.0
        } else {
            self.wins as f64 / total as f64
        };
        self.avg_pnl_bps = if total == 0 {
            0.0
        } else {
            self.net_bps / total as f64
        };
        self.profit_factor = if self.gross_loss_bps <= 1e-9 {
            if self.gross_win_bps > 0.0 {
                99.0
            } else {
                0.0
            }
        } else {
            self.gross_win_bps / self.gross_loss_bps
        };
        self.score = if total < min_trades {
            -1_000_000.0
        } else {
            self.avg_pnl_bps * self.win_rate.sqrt()
        };
    }
}

pub fn replay(
    engine: &GodkillerEngine,
    frames: &[FeatureFrame],
    extras: &[MarketExtras],
    news: &[NewsSnapshot],
    config: &ReplayConfig,
) -> Vec<StrategyMetric> {
    let mut metrics: BTreeMap<String, StrategyMetric> = BTreeMap::new();
    if frames.is_empty() {
        return Vec::new();
    }
    for strategy in engine.registry.enabled() {
        metrics.insert(
            strategy.id.clone(),
            StrategyMetric {
                id: strategy.id.clone(),
                code: strategy.code.clone(),
                family: strategy.family.clone(),
                ..Default::default()
            },
        );
    }
    let empty_extras = MarketExtras::default();
    let empty_news = NewsSnapshot::default();
    for i in 0..frames.len() {
        let frame = &frames[i];
        let extras_i = extras.get(i).unwrap_or(&empty_extras);
        let news_i = news.get(i).unwrap_or(&empty_news);
        let cross = build_cross_section(frame, extras_i, news_i);
        let future = frames.get(i + config.horizon_bars);
        for symbol in &frame.symbols {
            let Some(entry_price) = symbol.candles_1h.last().map(|b| b.close) else {
                continue;
            };
            if entry_price <= 0.0 {
                continue;
            }
            let future_price = future
                .and_then(|f| f.symbols.iter().find(|s| s.symbol == symbol.symbol))
                .and_then(|s| s.candles_1h.last().map(|b| b.close));
            let Some(exit_price) = future_price else {
                continue;
            };
            for strategy in engine.registry.enabled() {
                let Some(vote) = engine.evaluate_strategy(
                    strategy,
                    symbol,
                    &frame.market.regime,
                    extras_i,
                    &cross,
                    news_i,
                ) else {
                    continue;
                };
                if !vote.direction.is_directional() {
                    continue;
                }
                let raw = (exit_price / entry_price - 1.0) * 10_000.0;
                let pnl = match vote.direction {
                    Direction::Long => raw,
                    Direction::Short => -raw,
                    Direction::Flat => continue,
                } - config.fee_bps;
                let Some(metric) = metrics.get_mut(&strategy.id) else {
                    continue;
                };
                if pnl >= 0.0 {
                    metric.wins += 1;
                    metric.gross_win_bps += pnl;
                } else {
                    metric.losses += 1;
                    metric.gross_loss_bps += -pnl;
                }
                metric.net_bps += pnl;
                if !metric.symbols.contains(&symbol.symbol) {
                    metric.symbols.push(symbol.symbol.clone());
                }
            }
        }
    }
    let mut out: Vec<StrategyMetric> = metrics.into_values().collect();
    for metric in &mut out {
        metric.finish(config.min_trades);
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InferenceReplayMetric {
    pub frames: usize,
    pub decisions: usize,
    pub signals: usize,
    pub flat: usize,
    pub trades: usize,
    pub wins: usize,
    pub win_rate: f64,
    pub net_bps: f64,
    pub avg_net_bps: f64,
    pub avg_coverage: f64,
    pub avg_confidence: f64,
    pub status_counts: BTreeMap<String, usize>,
}

/// Replay the signal model's own inference layer and measure directional outcomes.
pub fn replay_inference(
    engine: &GodkillerEngine,
    frames: &[FeatureFrame],
    extras: &[MarketExtras],
    news: &[NewsSnapshot],
    config: &ReplayConfig,
) -> InferenceReplayMetric {
    let mut metric = InferenceReplayMetric::default();
    let empty_extras = MarketExtras::default();
    let empty_news = NewsSnapshot::default();
    let mut pnl_sum = 0.0;
    let mut pnl_count = 0usize;
    let mut coverage_sum = 0.0;
    let mut confidence_sum = 0.0;
    for i in 0..frames.len() {
        let frame = &frames[i];
        let extras_i = extras.get(i).unwrap_or(&empty_extras);
        let news_i = news.get(i).unwrap_or(&empty_news);
        let Ok(round) = engine.evaluate(frame, extras_i, news_i) else {
            continue;
        };
        metric.frames += 1;
        let future = frames.get(i + config.horizon_bars);
        for decision in &round.decisions {
            metric.decisions += 1;
            coverage_sum += decision.analysis_coverage;
            confidence_sum += decision.confidence;
            for (status, count) in &decision.analysis_status_counts {
                *metric.status_counts.entry(status.clone()).or_default() += count;
            }
            if !decision.direction.is_directional() {
                metric.flat += 1;
                continue;
            }
            metric.signals += 1;
            let Some(entry) = frame
                .symbols
                .iter()
                .find(|symbol| symbol.symbol == decision.symbol)
                .and_then(|symbol| symbol.candles_1h.last())
                .map(|bar| bar.close)
            else {
                continue;
            };
            let Some(exit) = future
                .and_then(|next| {
                    next.symbols
                        .iter()
                        .find(|symbol| symbol.symbol == decision.symbol)
                })
                .and_then(|symbol| symbol.candles_1h.last())
                .map(|bar| bar.close)
            else {
                continue;
            };
            if entry <= 0.0 || exit <= 0.0 {
                continue;
            }
            let raw_bps = (exit / entry - 1.0) * 10_000.0;
            let signed = match decision.direction {
                Direction::Long => raw_bps,
                Direction::Short => -raw_bps,
                Direction::Flat => 0.0,
            };
            let net = signed - config.fee_bps;
            metric.trades += 1;
            if net > 0.0 {
                metric.wins += 1;
            }
            pnl_sum += net;
            pnl_count += 1;
        }
    }
    if metric.decisions > 0 {
        metric.avg_coverage = coverage_sum / metric.decisions as f64;
        metric.avg_confidence = confidence_sum / metric.decisions as f64;
    }
    metric.net_bps = pnl_sum;
    if pnl_count > 0 {
        metric.avg_net_bps = pnl_sum / pnl_count as f64;
    }
    if metric.trades > 0 {
        metric.win_rate = metric.wins as f64 / metric.trades as f64;
    }
    metric
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CalibrationResult {
    pub config: crate::engine::EngineConfig,
    pub metric: InferenceReplayMetric,
}

/// Offline threshold calibration over the signal model's own inference layer.
pub fn calibrate_inference(
    engine: &GodkillerEngine,
    frames: &[FeatureFrame],
    extras: &[MarketExtras],
    news: &[NewsSnapshot],
    candidates: &[crate::engine::EngineConfig],
    config: &ReplayConfig,
) -> Option<CalibrationResult> {
    let mut best: Option<(f64, CalibrationResult)> = None;
    for candidate in candidates {
        let mut trial = GodkillerEngine::new(engine.registry.clone(), candidate.clone());
        trial.dynamic_weights = engine.dynamic_weights.clone();
        trial.inference_scale = engine.inference_scale;
        trial.inference_scale_by_regime = engine.inference_scale_by_regime.clone();
        trial.inference_scale_by_family = engine.inference_scale_by_family.clone();
        let metric = replay_inference(&trial, frames, extras, news, config);
        let score = if metric.trades > 0 {
            metric.avg_net_bps
        } else {
            f64::NEG_INFINITY
        };
        let replace = match &best {
            None => true,
            Some((best_score, _)) => score > *best_score,
        };
        if replace {
            best = Some((
                score,
                CalibrationResult {
                    config: candidate.clone(),
                    metric,
                },
            ));
        }
    }
    best.map(|(_, result)| result)
}
