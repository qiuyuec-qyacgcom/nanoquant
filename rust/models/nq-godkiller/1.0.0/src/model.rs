use nanoquant_model_sdk::{Action, FeatureFrame, Signal, SignalBatch};
use serde_json::json;

use crate::engine::{EngineConfig, GodkillerEngine, RoundResult};
use crate::error::Result;
use crate::expr::MarketExtras;
use crate::feedback::{Evolver, ModelState, ReviewFeedback, StateStore};
use crate::news::NewsSnapshot;
use crate::review::{AiReviewer, ReviewDecision, ReviewGate, ReviewPacket};
use crate::strategy::{Strategy, StrategyPatch, StrategyRegistry};
use crate::stream::{DecisionEvent, DecisionSink};
use crate::types::{ClosedTrade, Reflection, SymbolDecision, TradeIntent};

pub struct GodkillerModel {
    pub engine: GodkillerEngine,
    pub state: ModelState,
    pub state_store: StateStore,
    pub sink: Box<dyn DecisionSink>,
    pub reviewer: Box<dyn AiReviewer>,
    pub gate: ReviewGate,
    pub evolver: Evolver,
}

impl GodkillerModel {
    pub fn new(
        registry: StrategyRegistry,
        config: EngineConfig,
        state_store: StateStore,
        sink: Box<dyn DecisionSink>,
        reviewer: Box<dyn AiReviewer>,
    ) -> Result<Self> {
        let state = state_store.load()?;
        let mut engine = GodkillerEngine::new(registry, config);
        engine.inference_scale = state.inference_scale;
        engine.inference_scale_by_regime = state.inference_scale_by_regime.clone();
        engine.inference_scale_by_family = state.inference_scale_by_family.clone();
        engine.neural_scale = state.neural_scale;
        engine.neural_paused_until = state.neural_paused_until;
        engine.neural_temp_primary = state.temp_primary;
        engine.neural_temp_secondary = state.temp_secondary;
        for (id, weight) in &state.dynamic_weights {
            engine.set_dynamic_weight(id, *weight);
        }
        Ok(Self {
            engine,
            state,
            state_store,
            sink,
            reviewer,
            gate: ReviewGate::default(),
            evolver: Evolver::default(),
        })
    }

    /// Attach the neural artifact and bind online neural feedback state to its
    /// fingerprint. A changed artifact (retrained/recalibrated) resets stale
    /// `neural_stat` / `neural_scale` / pause state deterministically.
    pub fn attach_neural_model(&mut self, neural: crate::neural::NeuralModel) -> bool {
        let fingerprint = neural.fingerprint();
        let mut reset = false;
        if self.state.neural_model_fingerprint != fingerprint {
            reset = !self.state.neural_model_fingerprint.is_empty()
                || self.state.neural_stat.trades > 0
                || (self.state.neural_scale - 1.0).abs() > 1e-12
                || self.state.neural_paused_until != 0;
            self.state.neural_model_fingerprint = fingerprint;
            self.state.neural_stat = crate::feedback::NeuralStat::default();
            self.state.neural_scale = 1.0;
            self.state.neural_paused_until = 0;
        }
        self.engine.neural = Some(neural);
        self.engine.neural_scale = self.state.neural_scale;
        self.engine.neural_paused_until = self.state.neural_paused_until;
        if reset {
            let _ = self.state_store.save(&self.state);
        }
        reset
    }

    pub fn process(
        &mut self,
        frame: &FeatureFrame,
        extras: &MarketExtras,
        news: &NewsSnapshot,
    ) -> Result<RoundResult> {
        let result = self.engine.evaluate(frame, extras, news)?;
        for decision in &result.decisions {
            self.sink.emit(&DecisionEvent::Signal {
                decision: decision.clone(),
            })?;
        }
        for intent in &result.intents {
            let decision = result
                .decisions
                .iter()
                .find(|d| d.symbol == intent.symbol && d.direction == intent.direction);
            let packet = match decision {
                Some(d) => self.review_packet(d, intent, news),
                None => continue,
            };
            self.sink.emit(&DecisionEvent::ReviewRequest {
                packet: packet.clone(),
            })?;
            let response = self.reviewer.review(&packet)?;
            self.accept_ai_review(intent, &packet, response)?;
        }
        self.state_store.save(&self.state)?;
        Ok(result)
    }

    /// Build the exact packet the host should send to its project AI provider.
    pub fn review_packet(
        &self,
        decision: &SymbolDecision,
        intent: &TradeIntent,
        news: &NewsSnapshot,
    ) -> ReviewPacket {
        let context = serde_json::json!({
            "regime": decision.regime,
            "symbol": decision.symbol,
            "direction": decision.direction.as_str(),
            "score": decision.score,
            "confidence": decision.confidence,
        });
        self.packet(decision, intent, news, &context)
    }

    /// Apply the project AI provider's response. This is the only path that can
    /// emit `ai_review_passed`; no response means no open.
    pub fn accept_ai_review(
        &mut self,
        intent: &TradeIntent,
        packet: &ReviewPacket,
        response: crate::review::AiReviewResponse,
    ) -> Result<ReviewDecision> {
        let response_snapshot = response.clone();
        let raw = serde_json::to_value(&response)?;
        let review = self.gate.check(intent.direction, response);
        self.sink.emit(&DecisionEvent::ReviewResult {
            packet: packet.clone(),
            decision: review.clone(),
            raw,
        })?;
        if review.allowed {
            self.sink.emit(&DecisionEvent::AiReviewPassed {
                intent: intent.clone(),
                decision: review.clone(),
            })?;
        } else {
            let feedback = ReviewFeedback {
                ts: crate::now_ms(),
                signal_id: intent.signal_id.clone(),
                symbol: intent.symbol.clone(),
                strategy_direction: intent.direction,
                ai_direction: review.ai_direction,
                worth_trading: review.allowed,
                ai_worth_trading: response_snapshot.worth_trading,
                confidence: review.confidence,
                summary: review.summary.clone(),
                reason: review.reason.clone(),
                contributors: intent.contributors.clone(),
                packet: serde_json::to_value(packet)?,
                response: response_snapshot,
            };
            let reflection =
                self.evolver
                    .on_review_rejection(&mut self.engine, &mut self.state, feedback);
            self.sink.emit(&DecisionEvent::Reflection { reflection })?;
        }
        self.state_store.save(&self.state)?;
        Ok(review)
    }

    pub fn ingest_closes(&mut self, path: impl AsRef<std::path::Path>) -> Result<usize> {
        let path = path.as_ref();
        let previous_cursor = self.state.closes_cursor.clone();
        if self.state.closes_cursor.path.is_empty()
            && self.state.closes_cursor.offset == 0
            && !self.state.applied_closes.is_empty()
        {
            // 旧版本状态没有游标：把游标初始化到当前文件末尾，避免升级后重放历史平仓。
            self.state.closes_cursor = crate::feedback::cursor_at_end(path)?;
        }
        let (trades, cursor) =
            crate::feedback::load_closed_trades_since(path, &self.state.closes_cursor)?;
        let cursor_changed = cursor != previous_cursor;
        self.state.closes_cursor = cursor;
        let mut applied = 0;
        let mut now = crate::now_ms();
        for trade in trades {
            if self
                .state
                .applied_closes
                .iter()
                .any(|id| id == &trade.signal_id)
            {
                continue;
            }
            now = now.max(trade.closed_at);
            Self::collect_temp_sample(&mut self.state, &trade);
            self.apply_close(&trade)?;
            self.state.applied_closes.push(trade.signal_id.clone());
            applied += 1;
        }
        if applied > 0 {
            // 季度温度重校准：用神经驱动平仓样本重拟合专家温度（推理时覆盖）。
            let artifact_temps = self
                .engine
                .neural
                .as_ref()
                .map(|n| n.artifact_temperatures())
                .unwrap_or((1.0, None));
            if let Some((tp, ts)) = crate::feedback::maybe_recalibrate_temperatures(
                &mut self.state,
                artifact_temps,
                now,
            ) {
                self.engine.neural_temp_primary = Some(tp);
                self.engine.neural_temp_secondary = ts;
            }
        }
        if self.state.applied_closes.len() > 2000 {
            let drain = self.state.applied_closes.len() - 2000;
            self.state.applied_closes.drain(0..drain);
        }
        if applied > 0 || cursor_changed {
            self.state_store.save(&self.state)?;
        }
        Ok(applied)
    }

    /// 从平仓反馈的 market_snapshot.neural 提取决策时专家概率样本（仅神经驱动短向）。
    fn collect_temp_sample(state: &mut ModelState, trade: &ClosedTrade) {
        let Some(neural) = trade.market_snapshot.get("neural") else {
            return;
        };
        if !neural
            .get("driven")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return;
        }
        if trade.direction != crate::types::Direction::Short {
            return;
        }
        let (Some(p), Some(s)) = (
            neural
                .get("primary_short")
                .and_then(serde_json::Value::as_f64),
            neural
                .get("secondary_short")
                .and_then(serde_json::Value::as_f64),
        ) else {
            return;
        };
        if !p.is_finite() || !s.is_finite() || p <= 0.0 || s <= 0.0 {
            return;
        }
        crate::feedback::push_temp_sample(
            state,
            crate::feedback::TempSample {
                closed_at: trade.closed_at,
                primary_short: p,
                secondary_short: s,
                win: trade.pnl_pct > 0.0,
            },
        );
    }

    fn apply_close(&mut self, trade: &ClosedTrade) -> Result<Reflection> {
        let reflection = self
            .evolver
            .on_close(&mut self.engine, &mut self.state, trade);
        self.sink.emit(&DecisionEvent::Close {
            trade: trade.clone(),
        })?;
        self.sink.emit(&DecisionEvent::Reflection {
            reflection: reflection.clone(),
        })?;
        Ok(reflection)
    }

    pub fn close_trade(&mut self, trade: &ClosedTrade) -> Result<Reflection> {
        let reflection = self.apply_close(trade)?;
        self.state_store.save(&self.state)?;
        Ok(reflection)
    }

    pub fn add_strategy_json(&mut self, text: &str, overwrite: bool) -> Result<Strategy> {
        self.engine.registry.add_json(text, overwrite)
    }

    pub fn patch_strategy(&mut self, id: &str, patch: &StrategyPatch) -> Result<Strategy> {
        self.engine.registry.apply_patch(id, patch)
    }

    pub fn set_weight(&mut self, id: &str, weight: f64) -> Result<Strategy> {
        let strategy = self.engine.registry.set_weight(id, weight)?;
        self.state.dynamic_weights.remove(id);
        self.state_store.save(&self.state)?;
        Ok(strategy)
    }

    pub fn suggest_patches(&self) -> Vec<(String, StrategyPatch)> {
        self.evolver.suggest_patches(&self.state)
    }

    /// Deterministic self-reflection over the accumulated statistics.
    pub fn think(&self, as_of: i64) -> Reflection {
        let mut observations = Vec::new();
        let mut patches = Vec::new();
        for (id, stat) in &self.state.stats {
            let total = stat.wins + stat.losses;
            if total > 0 {
                observations.push(format!(
                    "{}: 胜{} / 负{}，pnl {:+.1}%，AI 分歧{}次（反向{}，不值得{}），patch{}次",
                    id,
                    stat.wins,
                    stat.losses,
                    stat.pnl_pct_sum,
                    stat.review_disagreements,
                    stat.ai_opposite,
                    stat.ai_not_worth,
                    stat.patches
                ));
            }
        }
        let neural = &self.state.neural_stat;
        if neural.trades > 0 {
            observations.push(format!(
                "神经模型：{} 笔，胜{} / 负{}，pnl {:+.1}%，scale {:.3}，AI 否决 反向{} / 不值得{}，暂停至 {}",
                neural.trades,
                neural.wins,
                neural.losses,
                neural.pnl_pct_sum,
                self.state.neural_scale,
                neural.ai_opposite,
                neural.ai_not_worth,
                self.state.neural_paused_until
            ));
        } else if self.engine.neural.is_some() {
            observations.push(format!(
                "神经模型已加载：scale {:.3}，尚无已完成反馈样本",
                self.state.neural_scale
            ));
        }
        for feedback in self.state.review_feedback.iter().rev().take(10) {
            observations.push(format!(
                "AI 复核 {} {} -> {}: {}",
                feedback.symbol,
                feedback.strategy_direction.as_str(),
                feedback.ai_direction.as_str(),
                feedback.reason
            ));
        }
        for (id, patch) in self.suggest_patches() {
            if let Ok(value) = serde_json::to_value(&patch) {
                patches.push(serde_json::json!({"strategy_id": id, "patch": value}));
            }
        }
        Reflection {
            as_of,
            closed_trade: None,
            weight_changes: Vec::new(),
            observations,
            strategy_patches: patches,
        }
    }

    /// Apply only deterministic, low-risk patches suggested by the evolver
    /// (weight and tag changes). Expression changes remain human/AI reviewed.
    pub fn auto_evolve(&mut self) -> Result<Vec<Reflection>> {
        let suggestions = self.suggest_patches();
        let mut out = Vec::new();
        for (id, patch) in suggestions {
            let applied = self.engine.registry.apply_patch(&id, &patch)?;
            if let Some(stat) = self.state.stats.get_mut(&id) {
                stat.patches += 1;
            }
            let reflection = Reflection {
                as_of: crate::now_ms(),
                closed_trade: None,
                weight_changes: Vec::new(),
                observations: vec![format!("{} -> v{} {}", id, applied.version, patch.note)],
                strategy_patches: vec![serde_json::json!({"strategy_id": id, "patch": patch})],
            };
            self.sink.emit(&DecisionEvent::Reflection {
                reflection: reflection.clone(),
            })?;
            out.push(reflection);
        }
        self.state_store.save(&self.state)?;
        Ok(out)
    }

    pub fn ingest_feedback(&mut self, path: impl AsRef<std::path::Path>) -> Result<usize> {
        let path = path.as_ref();
        let previous_cursor = self.state.feedback_cursor.clone();
        if self.state.feedback_cursor.path.is_empty()
            && self.state.feedback_cursor.offset == 0
            && !self.state.review_feedback.is_empty()
        {
            // 旧版本状态没有游标：把游标初始化到当前文件末尾，避免升级后重放历史复核反馈。
            self.state.feedback_cursor = crate::feedback::cursor_at_end(path)?;
        }
        let (items, cursor) =
            crate::feedback::load_feedback_since(path, &self.state.feedback_cursor)?;
        let cursor_changed = cursor != previous_cursor;
        self.state.feedback_cursor = cursor;
        let mut applied = 0;
        for feedback in items {
            if self
                .state
                .review_feedback
                .iter()
                .any(|item| item.signal_id == feedback.signal_id)
            {
                continue;
            }
            let reflection =
                self.evolver
                    .on_review_rejection(&mut self.engine, &mut self.state, feedback);
            self.sink.emit(&DecisionEvent::Reflection { reflection })?;
            applied += 1;
        }
        if applied > 0 || cursor_changed {
            self.state_store.save(&self.state)?;
        }
        Ok(applied)
    }

    pub fn save_state(&self) -> Result<()> {
        self.state_store.save(&self.state)
    }

    fn packet(
        &self,
        decision: &SymbolDecision,
        intent: &TradeIntent,
        news: &NewsSnapshot,
        context: &serde_json::Value,
    ) -> ReviewPacket {
        ReviewPacket {
            signal_id: intent.signal_id.clone(),
            symbol: decision.symbol.clone(),
            as_of: decision.as_of,
            strategy_direction: decision.direction,
            strategy_score: decision.score,
            strategy_confidence: decision.confidence,
            regime: decision.regime.clone(),
            market: decision.indicators.clone(),
            market_context: context.clone(),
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
            inference_scale: self.engine.inference_scale,
            analysis_status_counts: decision.analysis_status_counts.clone(),
            neural_direction: decision.neural_direction,
            neural_confidence: decision.neural_confidence,
            neural_probs: decision.neural_probs.clone(),
            neural_override: decision.neural_override,
            calibration: None,
        }
    }
}

pub fn to_signal_batch(result: &RoundResult) -> SignalBatch {
    let signals = result
        .decisions
        .iter()
        .map(|d| {
            let action = match d.direction {
                crate::types::Direction::Long => Action::Long,
                crate::types::Direction::Short => Action::Short,
                crate::types::Direction::Flat => Action::Flat,
            };
            let long = d.long_score.clamp(0.0, 1.0);
            let short = d.short_score.clamp(0.0, 1.0);
            let flat = (1.0 - long - short).max(0.0);
            let direction_strength = if d.confidence >= 0.45 {
                3
            } else if d.confidence >= 0.25 {
                2
            } else if d.confidence >= 0.1 {
                1
            } else {
                0
            };
            let factor_scores = d
                .analyses
                .iter()
                .map(|item| {
                    let signed = if item.status == "voted" {
                        match item.direction {
                            crate::types::Direction::Long => item.score,
                            crate::types::Direction::Short => -item.score,
                            crate::types::Direction::Flat => 0.0,
                        }
                    } else {
                        0.0
                    };
                    (item.code.clone(), signed.clamp(-1.0, 1.0))
                })
                .collect();
            Signal {
                symbol: d.symbol.clone(),
                action,
                score: d.score.clamp(0.0, 1.0),
                // 协议字段保留：值是共识线性缩放（confidence×50），不是期望边际。
                consensus_confidence_x50: d.confidence * 50.0,
                horizon_bars: 24,
                max_hold_minutes: 1440,
                direction_probs: [long, short, flat],
                direction_strength,
                stop_atr_band: [1.8, 2.2],
                factor_scores,
                plan_band: None,
            }
        })
        .collect();
    SignalBatch {
        as_of: result.as_of,
        model_version: "nq-godkiller-1.0.0".into(),
        signals,
    }
}

pub fn market_context(result: &RoundResult) -> serde_json::Value {
    let signals: Vec<serde_json::Value> = result
        .decisions
        .iter()
        .map(|decision| {
            serde_json::json!({
                "symbol": decision.symbol,
                "direction": decision.direction.as_str(),
                "score": decision.score,
                "confidence": decision.confidence,
                "analysis_coverage": decision.analysis_coverage,
                "voted_strategies": decision.voted_strategies,
                "total_strategies": decision.total_strategies,
                "analysis_status_counts": decision.analysis_status_counts,
                "analysis_summary": decision.analysis_summary,
                "regime": decision.regime,
            })
        })
        .collect();
    let long = result
        .decisions
        .iter()
        .filter(|d| d.direction == crate::types::Direction::Long)
        .count();
    let short = result
        .decisions
        .iter()
        .filter(|d| d.direction == crate::types::Direction::Short)
        .count();
    let flat = result.decisions.len().saturating_sub(long + short);
    serde_json::json!({
        "as_of": result.as_of,
        "regime": result.regime,
        "universe_size": result.decisions.len(),
        "breadth": {"long": long, "short": short, "flat": flat},
        "signals": signals,
    })
}

pub fn intent_json(intent: &TradeIntent) -> serde_json::Value {
    json!({
        "signal_id": intent.signal_id,
        "symbol": intent.symbol,
        "as_of": intent.as_of,
        "direction": intent.direction.as_str(),
        "confidence": intent.confidence,
        // 协议字段的直传镜像：共识线性缩放值，不是期望边际。
        "consensus_confidence_x50": intent.consensus_confidence_x50,
        "stop_atr": intent.stop_atr,
        "take_profit_atr": intent.take_profit_atr,
        "max_hold_hours": intent.max_hold_hours,
        "contributors": intent.contributors,
    })
}
