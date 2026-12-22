use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::expr::{CrossSection, EvalContext, MarketExtras};
use crate::news::NewsSnapshot;
use crate::strategy::{DirectionMode, Strategy, StrategyRegistry};
use crate::types::{Direction, StrategyAnalysis, StrategyVote, SymbolDecision, TradeIntent};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineConfig {
    pub min_confidence: f64,
    pub min_analysis_coverage: f64,
    pub news_veto_default: f64,
    #[serde(default = "default_news_veto_penalty")]
    pub news_veto_penalty: f64,
    /// 神经模型覆盖策略方向所需的最小校准置信度（验证集阈值）。
    #[serde(default = "default_neural_min_confidence")]
    pub neural_min_confidence: f64,
    /// 允许神经模型覆盖的方向白名单；验证集 long 方向扣费后为负，默认仅 short。
    #[serde(default = "default_neural_allowed_directions")]
    pub neural_allowed_directions: Vec<String>,
    /// AI 否决惩罚所需的最小策略共识置信度：被否决候选的 strategy_confidence
    /// 低于该值时只留痕、不调整动态权重与神经 scale。默认 0.0 = 保持旧行为。
    #[serde(default)]
    pub ai_veto_penalty_min_confidence: f64,
}

fn default_news_veto_penalty() -> f64 {
    0.5
}
fn default_neural_min_confidence() -> f64 {
    0.58
}
fn default_neural_allowed_directions() -> Vec<String> {
    vec!["short".to_string()]
}
impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.18,
            min_analysis_coverage: 0.10,
            news_veto_default: 0.7,
            news_veto_penalty: 0.5,
            neural_min_confidence: default_neural_min_confidence(),
            neural_allowed_directions: default_neural_allowed_directions(),
            ai_veto_penalty_min_confidence: 0.0,
        }
    }
}

impl EngineConfig {
    /// 量化闸门从模型目录 manifest.json 的 `parameters` 读取（策略即数据）。
    /// 文件缺失、JSON 损坏或字段非法时逐项回退内置默认；越界值按范围收敛。
    pub fn from_manifest_file(path: &std::path::Path) -> Self {
        let mut config = Self::default();
        let Ok(text) = std::fs::read_to_string(path) else {
            return config;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return config;
        };
        let params = &value["parameters"];
        if let Some(v) = params["min_confidence"].as_f64() {
            config.min_confidence = v.clamp(0.0, 1.0);
        }
        if let Some(v) = params["min_analysis_coverage"].as_f64() {
            config.min_analysis_coverage = v.clamp(0.0, 1.0);
        }
        if let Some(v) = params["ai_veto_penalty_min_confidence"].as_f64() {
            config.ai_veto_penalty_min_confidence = v.clamp(0.0, 1.0);
        }
        if let Some(v) = params["neural_min_confidence"].as_f64() {
            config.neural_min_confidence = v.clamp(0.0, 1.0);
        }
        config
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoundResult {
    pub as_of: i64,
    pub mode: String,
    pub regime: String,
    pub decisions: Vec<SymbolDecision>,
    pub intents: Vec<TradeIntent>,
}

pub struct GodkillerEngine {
    pub registry: StrategyRegistry,
    pub config: EngineConfig,
    pub dynamic_weights: BTreeMap<String, f64>,
    pub inference_scale: f64,
    pub inference_scale_by_regime: BTreeMap<String, f64>,
    pub inference_scale_by_family: BTreeMap<String, f64>,
    pub neural: Option<crate::neural::NeuralModel>,
    /// Confidence multiplier learned from neural-driven closed trades.
    pub neural_scale: f64,
    /// While `as_of < neural_paused_until` the neural layer may not override direction.
    pub neural_paused_until: i64,
    /// 运行时温度重校准覆盖（主/secondary）；None = 制品温度。
    pub neural_temp_primary: Option<f64>,
    pub neural_temp_secondary: Option<f64>,
}

impl GodkillerEngine {
    pub fn new(registry: StrategyRegistry, config: EngineConfig) -> Self {
        Self {
            registry,
            config,
            dynamic_weights: BTreeMap::new(),
            inference_scale: 1.0,
            inference_scale_by_regime: BTreeMap::new(),
            inference_scale_by_family: BTreeMap::new(),
            neural: None,
            neural_scale: 1.0,
            neural_paused_until: 0,
            neural_temp_primary: None,
            neural_temp_secondary: None,
        }
    }

    pub fn dynamic_weight(&self, id: &str) -> f64 {
        self.dynamic_weights
            .get(id)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.1, 3.0)
    }

    pub fn set_dynamic_weight(&mut self, id: &str, value: f64) {
        self.dynamic_weights
            .insert(id.to_string(), value.clamp(0.1, 3.0));
    }

    pub fn inference_scale_for(&self, regime: &str) -> f64 {
        self.inference_scale_by_regime
            .get(regime)
            .copied()
            .unwrap_or(self.inference_scale)
            .clamp(0.5, 1.5)
    }

    pub fn evaluate(
        &self,
        frame: &FeatureFrame,
        extras: &MarketExtras,
        news: &NewsSnapshot,
    ) -> Result<RoundResult> {
        let regime = frame.market.regime.as_str();
        let cross = build_cross_section(frame, extras, news);
        let mut decisions = Vec::with_capacity(frame.symbols.len());
        let mut intents = Vec::new();
        for symbol in &frame.symbols {
            let decision = self.evaluate_symbol(
                symbol,
                regime,
                frame.as_of,
                &frame.market,
                extras,
                &cross,
                news,
            );
            if decision.eligible {
                intents.push(self.intent(&decision));
            }
            decisions.push(decision);
        }
        Ok(RoundResult {
            as_of: frame.as_of,
            mode: frame.mode.clone(),
            regime: regime.to_string(),
            decisions,
            intents,
        })
    }

    /// Evaluate one strategy for one symbol. Used by replay/ranking and by the
    /// main round evaluator.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_strategy(
        &self,
        strategy: &Strategy,
        symbol: &SymbolFeatures,
        regime: &str,
        extras: &MarketExtras,
        cross: &CrossSection,
        news: &NewsSnapshot,
    ) -> Option<StrategyVote> {
        if !strategy.enabled || !strategy.is_regime_allowed(regime) {
            return None;
        }
        let ctx = EvalContext {
            symbol,
            regime,
            extras,
            cross,
            params: &BTreeMap::new(),
        };
        let filters_ok = strategy.filters.iter().all(|f| {
            crate::expr::Expr::parse(f)
                .and_then(|e| e.eval(&ctx))
                .map(|v| v.truthy())
                .unwrap_or(false)
        });
        if !filters_ok {
            return None;
        }
        let long = eval_bool(&strategy.long_when, &ctx);
        let short = eval_bool(&strategy.short_when, &ctx);
        let news_value = news.sentiment(&symbol.symbol);
        let (mut direction, raw_score) = match (long, short) {
            (true, false) => (Direction::Long, strategy_score(strategy, &ctx)),
            (false, true) => (Direction::Short, strategy_score(strategy, &ctx)),
            (true, true) => {
                if news_value >= 0.0 {
                    (Direction::Long, strategy_score(strategy, &ctx))
                } else {
                    (Direction::Short, strategy_score(strategy, &ctx))
                }
            }
            (false, false) => return None,
        };
        direction = match strategy.direction {
            DirectionMode::Both => direction,
            DirectionMode::LongOnly if direction == Direction::Long => direction,
            DirectionMode::ShortOnly if direction == Direction::Short => direction,
            _ => return None,
        };
        let mut score = raw_score.clamp(0.0, 1.0);
        if strategy.news.sensitive {
            let aligned = (direction == Direction::Long && news_value >= 0.0)
                || (direction == Direction::Short && news_value <= 0.0);
            let veto = if strategy.news.veto_abs > 0.0 {
                strategy.news.veto_abs
            } else {
                self.config.news_veto_default
            };
            if !aligned && news_value.abs() >= veto {
                return None;
            }
            if aligned {
                score = (score * (1.0 + strategy.news.boost)).clamp(0.0, 1.0);
            }
        }
        let weight = strategy.weight * self.dynamic_weight(&strategy.id);
        Some(StrategyVote {
            strategy_id: strategy.id.clone(),
            code: strategy.code.clone(),
            family: strategy.family.clone(),
            direction,
            score,
            raw_score,
            weight,
            weighted: score * weight,
            reason: if direction == Direction::Long {
                strategy.long_when.clone()
            } else {
                strategy.short_when.clone()
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_symbol(
        &self,
        symbol: &SymbolFeatures,
        regime: &str,
        as_of: i64,
        market: &MarketContext,
        extras: &MarketExtras,
        cross: &CrossSection,
        news: &NewsSnapshot,
    ) -> SymbolDecision {
        let ctx = EvalContext {
            symbol,
            regime,
            extras,
            cross,
            params: &BTreeMap::new(),
        };
        let mut votes = Vec::new();
        let mut blocked = Vec::new();
        let news_value = news.sentiment(&symbol.symbol);

        if symbol.candles_1h.len() < 30 && symbol.candles_4h.len() < 12 {
            blocked.push("K线不足".into());
        }

        let mut analyses = Vec::with_capacity(self.registry.enabled().count());
        for strategy in self.registry.enabled() {
            let weight = strategy.weight * self.dynamic_weight(&strategy.id);
            let long_reason = strategy.long_when.clone();
            let short_reason = strategy.short_when.clone();
            if !strategy.is_regime_allowed(regime) {
                analyses.push(StrategyAnalysis {
                    strategy_id: strategy.id.clone(),
                    code: strategy.code.clone(),
                    family: strategy.family.clone(),
                    status: "regime_blocked".into(),
                    direction: Direction::Flat,
                    score: 0.0,
                    weight,
                    reason: format!("regime {regime} not allowed"),
                });
                continue;
            }
            let filters_ok = strategy.filters.iter().all(|f| {
                crate::expr::Expr::parse(f)
                    .and_then(|e| e.eval(&ctx))
                    .map(|v| v.truthy())
                    .unwrap_or(false)
            });
            if !filters_ok {
                blocked.push(format!("{} filter", strategy.code));
                analyses.push(StrategyAnalysis {
                    strategy_id: strategy.id.clone(),
                    code: strategy.code.clone(),
                    family: strategy.family.clone(),
                    status: "filter_failed".into(),
                    direction: Direction::Flat,
                    score: 0.0,
                    weight,
                    reason: strategy.filters.join(" && "),
                });
                continue;
            }
            let long = eval_bool(&strategy.long_when, &ctx);
            let short = eval_bool(&strategy.short_when, &ctx);
            let (direction, raw_score) = match (long, short) {
                (true, false) => (Direction::Long, strategy_score(strategy, &ctx)),
                (false, true) => (Direction::Short, strategy_score(strategy, &ctx)),
                (true, true) => {
                    if news_value >= 0.0 {
                        (Direction::Long, strategy_score(strategy, &ctx))
                    } else {
                        (Direction::Short, strategy_score(strategy, &ctx))
                    }
                }
                (false, false) => {
                    analyses.push(StrategyAnalysis {
                        strategy_id: strategy.id.clone(),
                        code: strategy.code.clone(),
                        family: strategy.family.clone(),
                        status: "no_signal".into(),
                        direction: Direction::Flat,
                        score: 0.0,
                        weight,
                        reason: "conditions not met".into(),
                    });
                    continue;
                }
            };
            let direction = match strategy.direction {
                DirectionMode::Both => direction,
                DirectionMode::LongOnly if direction == Direction::Long => direction,
                DirectionMode::ShortOnly if direction == Direction::Short => direction,
                DirectionMode::FlatOnly => {
                    analyses.push(StrategyAnalysis {
                        strategy_id: strategy.id.clone(),
                        code: strategy.code.clone(),
                        family: strategy.family.clone(),
                        status: "direction_blocked".into(),
                        direction: Direction::Flat,
                        score: 0.0,
                        weight,
                        reason: "flat_only".into(),
                    });
                    continue;
                }
                _ => {
                    analyses.push(StrategyAnalysis {
                        strategy_id: strategy.id.clone(),
                        code: strategy.code.clone(),
                        family: strategy.family.clone(),
                        status: "direction_blocked".into(),
                        direction: Direction::Flat,
                        score: 0.0,
                        weight,
                        reason: format!("direction mode blocks {direction:?}"),
                    });
                    continue;
                }
            };
            let mut score = raw_score.clamp(0.0, 1.0);
            if strategy.news.sensitive {
                let aligned = (direction == Direction::Long && news_value >= 0.0)
                    || (direction == Direction::Short && news_value <= 0.0);
                let veto = if strategy.news.veto_abs > 0.0 {
                    strategy.news.veto_abs
                } else {
                    self.config.news_veto_default
                };
                if !aligned && news_value.abs() >= veto {
                    blocked.push(format!("{} news_veto {:.2}", strategy.code, news_value));
                    analyses.push(StrategyAnalysis {
                        strategy_id: strategy.id.clone(),
                        code: strategy.code.clone(),
                        family: strategy.family.clone(),
                        status: "news_veto".into(),
                        direction,
                        score,
                        weight,
                        reason: format!("news {:.2}", news_value),
                    });
                    continue;
                }
                if aligned {
                    score = (score * (1.0 + strategy.news.boost)).clamp(0.0, 1.0);
                }
            }
            let weighted = score * weight;
            let reason = if direction == Direction::Long {
                long_reason
            } else {
                short_reason
            };
            votes.push(StrategyVote {
                strategy_id: strategy.id.clone(),
                code: strategy.code.clone(),
                family: strategy.family.clone(),
                direction,
                score,
                raw_score,
                weight,
                weighted,
                reason: reason.clone(),
            });
            analyses.push(StrategyAnalysis {
                strategy_id: strategy.id.clone(),
                code: strategy.code.clone(),
                family: strategy.family.clone(),
                status: "voted".into(),
                direction,
                score,
                weight,
                reason,
            });
        }

        votes.sort_by(|a, b| {
            b.weighted
                .partial_cmp(&a.weighted)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let inference = crate::inference::infer(
            &analyses,
            self.config.min_confidence,
            self.config.min_analysis_coverage,
            self.inference_scale_for(regime),
            self.config.news_veto_penalty,
            &self.inference_scale_by_family,
        );
        if let Some(reason) = &inference.blocked_reason {
            blocked.push(reason.clone());
        }
        let mut direction = inference.direction;
        let mut confidence = inference.confidence;
        let mut neural_direction = None;
        let mut neural_confidence = 0.0;
        let mut neural_probs = Vec::new();
        let mut neural_override = false;
        let mut neural_primary_short = 0.0;
        let mut neural_secondary_short = 0.0;
        if let Some(model) = &self.neural {
            let temps = match (self.neural_temp_primary, self.neural_temp_secondary) {
                (Some(p), Some(s)) => Some((p, s)),
                (Some(p), None) => Some((p, model.artifact_temperatures().1.unwrap_or(p))),
                _ => None,
            };
            if let Ok(detailed) = crate::neural::predict_detailed(symbol, model, temps) {
                neural_probs = detailed.probs.clone();
                neural_primary_short = detailed.primary_short;
                neural_secondary_short = detailed.secondary_short;
                if let Some((idx, prob)) = detailed
                    .probs
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                {
                    neural_confidence = *prob;
                    neural_direction = model
                        .labels
                        .get(idx)
                        .and_then(|label| Direction::parse(label));
                    let neural_paused =
                        self.neural_paused_until > 0 && as_of < self.neural_paused_until;
                    let effective_confidence =
                        (neural_confidence * self.neural_scale).clamp(0.0, 1.0);
                    if let Some(nd) = neural_direction {
                        let allowed = self
                            .config
                            .neural_allowed_directions
                            .iter()
                            .any(|item| item.eq_ignore_ascii_case(nd.as_str()));
                        if nd.is_directional()
                            && allowed
                            && !neural_paused
                            && effective_confidence >= self.config.neural_min_confidence
                        {
                            direction = nd;
                            confidence = effective_confidence;
                            neural_override = true;
                        }
                    }
                }
            }
        }
        let eligible = direction.is_directional();
        let long_share = inference.long_share;
        let short_share = inference.short_share;
        SymbolDecision {
            symbol: symbol.symbol.clone(),
            as_of,
            direction,
            score: confidence,
            confidence,
            long_score: long_share,
            short_score: short_share,
            regime: regime.to_string(),
            eligible,
            blocked,
            votes,
            analyses,
            analysis_coverage: inference.coverage,
            voted_strategies: inference.voted_strategies,
            total_strategies: inference.total_strategies,
            analysis_status_counts: inference.status_counts,
            analysis_summary: inference.summary,
            neural_direction,
            neural_confidence,
            neural_probs,
            neural_override,
            neural_primary_short,
            neural_secondary_short,
            indicators: indicators(symbol, news_value, extras, market),
        }
    }

    pub(crate) fn intent(&self, decision: &SymbolDecision) -> TradeIntent {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        decision.symbol.hash(&mut hasher);
        decision.as_of.hash(&mut hasher);
        decision.direction.as_str().hash(&mut hasher);
        let signal_id = format!("gk-{:016x}", hasher.finish());
        let contributors: Vec<String> = decision
            .votes
            .iter()
            .take(8)
            .map(|v| v.code.clone())
            .collect();
        let snapshot = json!({
            "regime": decision.regime,
            "long_score": decision.long_score,
            "short_score": decision.short_score,
            "votes": decision.votes.iter().take(8).collect::<Vec<_>>(),
            "neural": {
                "direction": decision.neural_direction,
                "confidence": decision.neural_confidence,
                "probs": decision.neural_probs,
                "scale": self.neural_scale,
            },
        });
        TradeIntent {
            signal_id,
            symbol: decision.symbol.clone(),
            as_of: decision.as_of,
            direction: decision.direction,
            confidence: decision.confidence,
            // 协议字段保留：值是共识线性缩放（confidence×50），不是期望边际。
            consensus_confidence_x50: decision.confidence * 50.0,
            stop_atr: 2.0,
            take_profit_atr: 3.0,
            max_hold_hours: 24,
            contributors,
            strategy_snapshot: snapshot,
        }
    }
}

fn eval_bool(expr: &str, ctx: &EvalContext<'_>) -> bool {
    if expr.trim().is_empty() {
        return false;
    }
    crate::expr::Expr::parse(expr)
        .and_then(|e| e.eval(ctx))
        .map(|v| v.truthy())
        .unwrap_or(false)
}

fn strategy_score(strategy: &Strategy, ctx: &EvalContext<'_>) -> f64 {
    strategy
        .score
        .as_ref()
        .and_then(|text| {
            crate::expr::Expr::parse(text)
                .and_then(|e| e.eval(ctx))
                .ok()
                .and_then(|v| v.num().ok())
        })
        .unwrap_or(0.5)
}

fn indicators(
    symbol: &SymbolFeatures,
    news: f64,
    extras: &MarketExtras,
    market: &MarketContext,
) -> Value {
    let closes: Vec<f64> = symbol.candles_1h.iter().map(|b| b.close).collect();
    let last = symbol.candles_1h.last();
    let extra_values = extras
        .values
        .iter()
        .filter_map(|(field, values)| {
            values
                .get(&symbol.symbol)
                .map(|value| (field.clone(), json!(value)))
        })
        .collect::<serde_json::Map<String, Value>>();
    json!({
        "price": closes.last().copied().unwrap_or(0.0),
        "open": last.map(|b| b.open),
        "high": last.map(|b| b.high),
        "low": last.map(|b| b.low),
        "volume": last.map(|b| b.volume),
        "ema20": ema(&closes, 20),
        "ema50": ema(&closes, 50),
        "ema100": ema(&closes, 100),
        "rsi14": rsi(&closes, 14),
        "atr_pct": atr_pct(&symbol.candles_1h, 14),
        "ret24": ret(&closes, 24),
        "vol24": vol(&closes, 24),
        "funding_rate": symbol.funding_rate,
        "funding_percentile": symbol.funding_percentile,
        "open_interest": symbol.open_interest,
        "oi_change_pct": symbol.oi_change_pct,
        "spread_pct": symbol.spread_pct,
        "depth_usd": symbol.depth_usd,
        "book_imbalance": symbol.book_imbalance,
        "taker_delta": symbol.taker_buy_sell_delta,
        "cvd_usd": symbol.cvd_usd,
        "cross_section_rank": symbol.cross_section_rank,
        "cross_section_zscore": symbol.cross_section_zscore,
        "quote_volume_24h": symbol.quote_volume_24h,
        "listing_age_days": symbol.listing_age_days,
        "news_sentiment": news,
        "market": {
            "regime": market.regime,
            "btc_return_24h": market.btc_return_24h,
            "universe_size": market.universe_size,
            "median_spread_pct": market.median_spread_pct,
        },
        "extras": extra_values,
    })
}

pub(crate) fn build_cross_section(
    frame: &FeatureFrame,
    extras: &MarketExtras,
    news: &NewsSnapshot,
) -> CrossSection {
    let mut fields: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let names = [
        "ret24",
        "ret4",
        "funding_rate",
        "open_interest",
        "quote_volume",
        "cvd_usd",
        "atr_pct",
        "book_imbalance",
        "taker_delta",
        "spread_pct",
        "news_sentiment",
    ];
    for symbol in &frame.symbols {
        let closes: Vec<f64> = symbol.candles_1h.iter().map(|b| b.close).collect();
        let closes4: Vec<f64> = symbol.candles_4h.iter().map(|b| b.close).collect();
        let values = [
            ("ret24", ret(&closes, 24)),
            ("ret4", ret(&closes4, 6)),
            ("funding_rate", symbol.funding_rate.unwrap_or(f64::NAN)),
            ("open_interest", symbol.open_interest.unwrap_or(f64::NAN)),
            ("quote_volume", symbol.quote_volume_24h.unwrap_or(f64::NAN)),
            ("cvd_usd", symbol.cvd_usd.unwrap_or(f64::NAN)),
            ("atr_pct", atr_pct(&symbol.candles_1h, 14)),
            ("book_imbalance", symbol.book_imbalance.unwrap_or(f64::NAN)),
            (
                "taker_delta",
                symbol.taker_buy_sell_delta.unwrap_or(f64::NAN),
            ),
            ("spread_pct", symbol.spread_pct.unwrap_or(f64::NAN)),
            ("news_sentiment", news.sentiment(&symbol.symbol)),
        ];
        for (name, value) in values {
            if value.is_finite() {
                fields
                    .entry(name.to_string())
                    .or_default()
                    .insert(symbol.symbol.clone(), value);
            }
        }
    }
    for (field, values) in &extras.values {
        for (symbol, value) in values {
            if value.is_finite() {
                fields
                    .entry(field.clone())
                    .or_default()
                    .insert(symbol.clone(), *value);
            }
        }
    }
    let mut rank = BTreeMap::new();
    let mut z = BTreeMap::new();
    for (field, values) in fields {
        let mut sorted: Vec<(String, f64)> = values.into_iter().collect();
        sorted.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let n = sorted.len();
        let mean = sorted.iter().map(|(_, v)| v).sum::<f64>() / n as f64;
        let std = (sorted.iter().map(|(_, v)| (v - mean).powi(2)).sum::<f64>() / n as f64).sqrt();
        let mut ranks = BTreeMap::new();
        let mut zs = BTreeMap::new();
        for (idx, (symbol, value)) in sorted.into_iter().enumerate() {
            ranks.insert(
                symbol.clone(),
                if n <= 1 {
                    0.5
                } else {
                    idx as f64 / (n - 1) as f64
                },
            );
            zs.insert(
                symbol,
                if std > 1e-12 {
                    (value - mean) / std
                } else {
                    0.0
                },
            );
        }
        rank.insert(field.clone(), ranks);
        z.insert(field, zs);
    }
    let _ = names;
    CrossSection { rank, z }
}

fn ret(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() <= period {
        return f64::NAN;
    }
    let prev = values[values.len() - 1 - period];
    if prev <= 0.0 {
        f64::NAN
    } else {
        values[values.len() - 1] / prev - 1.0
    }
}
fn ema(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() < period {
        return f64::NAN;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut out = values[values.len() - period];
    for v in &values[values.len() - period + 1..] {
        out = alpha * *v + (1.0 - alpha) * out;
    }
    out
}
fn rsi(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() <= period {
        return f64::NAN;
    }
    let mut gains = 0.0;
    let mut losses = 0.0;
    for pair in values.windows(2).rev().take(period) {
        let d = pair[1] - pair[0];
        if d >= 0.0 {
            gains += d;
        } else {
            losses -= d;
        }
    }
    if losses == 0.0 {
        100.0
    } else {
        100.0 - 100.0 / (1.0 + gains / losses)
    }
}
fn vol(values: &[f64], period: usize) -> f64 {
    if period < 2 || values.len() <= period {
        return f64::NAN;
    }
    let rets: Vec<f64> = values
        .windows(2)
        .rev()
        .take(period)
        .map(|p| p[1] / p[0] - 1.0)
        .collect();
    let mean = rets.iter().sum::<f64>() / rets.len() as f64;
    (rets.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / rets.len() as f64).sqrt()
}

fn atr_pct(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() <= period {
        return f64::NAN;
    }
    let mut sum = 0.0;
    for i in bars.len() - period..bars.len() {
        let prev = bars[i - 1].close;
        let b = &bars[i];
        sum += (b.high - b.low)
            .max((b.high - prev).abs())
            .max((b.low - prev).abs());
    }
    let close = bars.last().map(|b| b.close).unwrap_or(f64::NAN);
    if close <= 0.0 {
        f64::NAN
    } else {
        sum / period as f64 / close
    }
}
