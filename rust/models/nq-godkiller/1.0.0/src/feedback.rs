use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use serde::{Deserialize, Serialize};

use crate::engine::GodkillerEngine;
use crate::error::Result;
use crate::review::AiReviewResponse;
use crate::strategy::StrategyPatch;
use crate::types::Direction;
use crate::types::{ClosedTrade, Reflection, WeightChange};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StrategyStat {
    pub wins: u64,
    pub losses: u64,
    #[serde(default)]
    pub pnl_pct_sum: f64,
    pub last_closed_at: i64,
    pub review_disagreements: u64,
    pub ai_opposite: u64,
    pub ai_not_worth: u64,
    pub patches: u64,
}

/// Feedback statistics for trades whose direction came from the neural layer.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NeuralStat {
    pub trades: u64,
    pub wins: u64,
    pub losses: u64,
    #[serde(default)]
    pub pnl_pct_sum: f64,
    pub consecutive_losses: u64,
    pub pauses: u64,
    pub ai_opposite: u64,
    pub ai_not_worth: u64,
    pub last_closed_at: i64,
}

impl ModelState {
    /// Deterministic trigger for the offline retraining/calibration loop.
    pub fn neural_retrain_suggested(&self) -> bool {
        let stat = &self.neural_stat;
        stat.pauses >= 2
            || (stat.trades >= 20 && (stat.losses >= stat.wins || stat.pnl_pct_sum <= 0.0))
    }
}

/// Neural override pause after three consecutive neural-driven losses.
pub const NEURAL_PAUSE_MS: i64 = 24 * 60 * 60 * 1_000;

/// True when the closed trade's persisted model signal shows the neural layer
/// supplied the traded direction.
pub fn neural_driven(trade: &ClosedTrade) -> bool {
    trade
        .market_snapshot
        .pointer("/model_signal/neural/driven")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || trade
            .market_snapshot
            .pointer("/neural/driven")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

/// Append-only JSONL 消费游标：记录已处理到的字节偏移与文件头指纹。
///
/// 反馈文件由宿主追加写入；保存游标后每次只读取新增行，避免超过
/// 内存去重窗口后重复应用旧反馈。文件被替换或截断时从头读取。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCursor {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub head_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelState {
    pub schema: String,
    pub updated_at: i64,
    pub dynamic_weights: BTreeMap<String, f64>,
    pub stats: BTreeMap<String, StrategyStat>,
    pub closed_trades: u64,
    #[serde(default)]
    pub cumulative_pnl_pct: f64,
    #[serde(default)]
    pub review_feedback: Vec<ReviewFeedback>,
    #[serde(default)]
    pub applied_closes: Vec<String>,
    #[serde(default)]
    pub feedback_cursor: StreamCursor,
    #[serde(default)]
    pub closes_cursor: StreamCursor,
    #[serde(default = "default_inference_scale")]
    pub inference_scale: f64,
    #[serde(default)]
    pub inference_scale_by_regime: BTreeMap<String, f64>,
    #[serde(default)]
    pub inference_scale_by_family: BTreeMap<String, f64>,
    #[serde(default)]
    pub neural_stat: NeuralStat,
    #[serde(default = "default_inference_scale")]
    pub neural_scale: f64,
    #[serde(default)]
    pub neural_paused_until: i64,
    /// Fingerprint of the neural artifact the online feedback state belongs to.
    #[serde(default)]
    pub neural_model_fingerprint: String,
}

fn default_inference_scale() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewFeedback {
    pub ts: i64,
    pub signal_id: String,
    pub symbol: String,
    pub strategy_direction: Direction,
    pub ai_direction: Direction,
    pub worth_trading: bool,
    #[serde(default)]
    pub ai_worth_trading: bool,
    pub confidence: f64,
    pub summary: String,
    pub reason: String,
    pub contributors: Vec<String>,
    pub packet: serde_json::Value,
    pub response: AiReviewResponse,
}
impl Default for ModelState {
    fn default() -> Self {
        Self {
            schema: "nq-godkiller.state/v1".into(),
            updated_at: 0,
            dynamic_weights: BTreeMap::new(),
            stats: BTreeMap::new(),
            closed_trades: 0,
            cumulative_pnl_pct: 0.0,
            review_feedback: Vec::new(),
            applied_closes: Vec::new(),
            feedback_cursor: StreamCursor::default(),
            closes_cursor: StreamCursor::default(),
            inference_scale: 1.0,
            inference_scale_by_regime: BTreeMap::new(),
            inference_scale_by_family: BTreeMap::new(),
            neural_stat: NeuralStat::default(),
            neural_scale: 1.0,
            neural_paused_until: 0,
            neural_model_fingerprint: String::new(),
        }
    }
}

pub struct StateStore {
    path: PathBuf,
}
impl StateStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
    pub fn load(&self) -> Result<ModelState> {
        if !self.path.exists() {
            return Ok(ModelState::default());
        }
        Ok(serde_json::from_str(&fs::read_to_string(&self.path)?)?)
    }
    pub fn save(&self, state: &ModelState) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
        if self.path.exists() {
            fs::remove_file(&self.path)?;
        }
        fs::rename(tmp, &self.path)?;
        Ok(())
    }
}

pub struct Evolver {
    pub learning_rate: f64,
    pub min_weight: f64,
    pub max_weight: f64,
}
impl Default for Evolver {
    fn default() -> Self {
        Self {
            learning_rate: 0.06,
            min_weight: 0.1,
            max_weight: 3.0,
        }
    }
}

impl Evolver {
    fn adjust_inference_scale(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        regime: &str,
        families: &BTreeSet<String>,
        delta: f64,
    ) {
        let old = state.inference_scale;
        state.inference_scale = (state.inference_scale + delta).clamp(0.5, 1.5);
        engine.inference_scale = state.inference_scale;
        if regime != "unknown" && !regime.is_empty() {
            let entry = state
                .inference_scale_by_regime
                .entry(regime.to_string())
                .or_insert(old);
            *entry = (*entry + delta).clamp(0.5, 1.5);
            engine
                .inference_scale_by_regime
                .insert(regime.to_string(), *entry);
        }
        for family in families {
            let entry = state
                .inference_scale_by_family
                .entry(family.clone())
                .or_insert(old);
            *entry = (*entry + delta).clamp(0.5, 1.5);
            engine
                .inference_scale_by_family
                .insert(family.clone(), *entry);
        }
    }

    pub fn on_close(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        trade: &ClosedTrade,
    ) -> Reflection {
        let mut changes = Vec::new();
        let mut observations = Vec::new();
        state.closed_trades += 1;
        state.cumulative_pnl_pct += trade.pnl_pct;
        let outcome = (trade.pnl_pct / 100.0).clamp(-1.0, 1.0);
        let from_scale = state.inference_scale;
        let regime = trade
            .market_snapshot
            .get("regime")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string();
        let families: BTreeSet<String> = trade
            .contributors
            .iter()
            .filter_map(|id| {
                engine
                    .registry
                    .get(id)
                    .map(|strategy| strategy.family.clone())
            })
            .collect();
        self.adjust_inference_scale(
            engine,
            state,
            &regime,
            &families,
            self.learning_rate * 0.25 * outcome,
        );
        if (state.inference_scale - from_scale).abs() > 1e-9 {
            observations.push(format!(
                "inference confidence scale {:.3} -> {:.3} ({:+.1}%)",
                from_scale, state.inference_scale, trade.pnl_pct
            ));
        }
        for id in &trade.contributors {
            let Some(strategy) = engine.registry.get(id).cloned() else {
                continue;
            };
            let from = engine.dynamic_weight(id);
            let delta = self.learning_rate * outcome;
            let to = (from + delta).clamp(self.min_weight, self.max_weight);
            engine.set_dynamic_weight(id, to);
            state.dynamic_weights.insert(id.clone(), to);
            let stat = state.stats.entry(id.clone()).or_default();
            if trade.pnl_pct > 0.0 {
                stat.wins += 1;
            } else {
                stat.losses += 1;
            }
            stat.pnl_pct_sum += trade.pnl_pct;
            stat.last_closed_at = trade.closed_at;
            changes.push(WeightChange {
                strategy_id: id.clone(),
                from,
                to,
                reason: format!("close {} {:+.1}%", strategy.code, trade.pnl_pct),
            });
        }
        if trade.pnl_pct > 0.0 {
            observations.push(format!(
                "{} {} 盈利 {:+.1}%，提升贡献策略权重",
                trade.symbol,
                trade.direction.as_str(),
                trade.pnl_pct
            ));
        } else {
            observations.push(format!(
                "{} {} 亏损 {:+.1}%，降低贡献策略权重",
                trade.symbol,
                trade.direction.as_str(),
                trade.pnl_pct
            ));
        }
        self.feedback_neural_close(engine, state, trade, &mut observations);
        state.updated_at = trade.closed_at;
        Reflection {
            as_of: trade.closed_at,
            closed_trade: Some(trade.clone()),
            weight_changes: changes,
            observations,
            strategy_patches: Vec::new(),
        }
    }

    /// Online feedback for neural-overridden trades: adjust confidence scale,
    /// pause after consecutive losses, and emit a deterministic observation.
    fn feedback_neural_close(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        trade: &ClosedTrade,
        observations: &mut Vec<String>,
    ) {
        if !neural_driven(trade) {
            return;
        }
        let outcome = (trade.pnl_pct / 100.0).clamp(-1.0, 1.0);
        let from_scale = state.neural_scale;
        let from_pause = state.neural_paused_until;
        let stat = &mut state.neural_stat;
        stat.trades += 1;
        stat.pnl_pct_sum += trade.pnl_pct;
        stat.last_closed_at = trade.closed_at;
        let mut delta = self.learning_rate * 0.25 * outcome;
        if trade.pnl_pct > 0.0 {
            stat.wins += 1;
            stat.consecutive_losses = 0;
        } else {
            stat.losses += 1;
            stat.consecutive_losses += 1;
        }
        if stat.consecutive_losses >= 3 {
            delta -= 0.05;
            stat.consecutive_losses = 0;
            stat.pauses += 1;
            state.neural_paused_until = trade.closed_at.saturating_add(NEURAL_PAUSE_MS);
        }
        state.neural_scale = (state.neural_scale + delta).clamp(0.5, 1.5);
        engine.neural_scale = state.neural_scale;
        engine.neural_paused_until = state.neural_paused_until;
        observations.push(format!(
            "神经反馈 {} {} {:+.1}%: scale {:.3} -> {:.3}{}",
            trade.symbol,
            trade.direction.as_str(),
            trade.pnl_pct,
            from_scale,
            state.neural_scale,
            if state.neural_paused_until != from_pause {
                format!("，连续亏损暂停覆盖至 {}", state.neural_paused_until)
            } else {
                String::new()
            }
        ));
    }

    /// Offline weight/calibration training from historical closed trades.
    pub fn fit_closes(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        closes: &[ClosedTrade],
    ) -> Vec<Reflection> {
        closes
            .iter()
            .map(|trade| self.on_close(engine, state, trade))
            .collect()
    }

    pub fn on_review_rejection(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        feedback: ReviewFeedback,
    ) -> Reflection {
        let strategy_confidence = feedback
            .packet
            .get("strategy_confidence")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let min_confidence = engine.config.ai_veto_penalty_min_confidence;
        if strategy_confidence < min_confidence {
            // 低置信候选被 AI 否决属于量化粗筛预期内的拒绝：量化层本来就把握不足，
            // 再惩罚策略权重/神经 scale 等于把「本不该放行的弱信号」记成策略错误，
            // 反馈信号有偏。这里只保留 ReviewFeedback 留痕，不调整任何权重与 scale。
            let observation = format!(
                "AI 复核否决 {} {}（策略置信 {:.3} < 惩罚阈值 {:.3}）：仅留痕，不调整策略权重与神经 scale",
                feedback.symbol,
                feedback.strategy_direction.as_str(),
                strategy_confidence,
                min_confidence
            );
            state.review_feedback.push(feedback);
            if state.review_feedback.len() > 200 {
                let drain = state.review_feedback.len() - 200;
                state.review_feedback.drain(0..drain);
            }
            state.updated_at = crate::now_ms();
            return Reflection {
                as_of: crate::now_ms(),
                closed_trade: None,
                weight_changes: Vec::new(),
                observations: vec![observation],
                strategy_patches: Vec::new(),
            };
        }
        let opposite = feedback.ai_direction.is_directional()
            && feedback.ai_direction != feedback.strategy_direction;
        let neural_aligned = feedback
            .packet
            .get("neural_direction")
            .and_then(serde_json::Value::as_str)
            .and_then(Direction::parse)
            .is_some_and(|direction| {
                direction.is_directional() && direction == feedback.strategy_direction
            });
        let penalty = if opposite { 0.95 } else { 0.985 };
        let from_scale = state.inference_scale;
        let scale_penalty = if opposite { 0.05 } else { 0.015 };
        let regime = feedback
            .packet
            .get("regime")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string();
        let families: BTreeSet<String> = feedback
            .contributors
            .iter()
            .filter_map(|id| {
                engine
                    .registry
                    .get(id)
                    .map(|strategy| strategy.family.clone())
            })
            .collect();
        self.adjust_inference_scale(engine, state, &regime, &families, -scale_penalty);
        let mut neural_change: Option<(f64, f64)> = None;
        if neural_aligned {
            let factor = if opposite {
                state.neural_stat.ai_opposite += 1;
                0.95
            } else if !feedback.ai_worth_trading {
                state.neural_stat.ai_not_worth += 1;
                0.985
            } else {
                1.0
            };
            if factor < 1.0 {
                let from = state.neural_scale;
                state.neural_scale = (from * factor).clamp(0.5, 1.5);
                engine.neural_scale = state.neural_scale;
                neural_change = Some((from, state.neural_scale));
            }
        }
        let mut changes = Vec::new();
        for id in &feedback.contributors {
            let from = engine.dynamic_weight(id);
            let to = (from * penalty).clamp(self.min_weight, self.max_weight);
            engine.set_dynamic_weight(id, to);
            state.dynamic_weights.insert(id.clone(), to);
            let stat = state.stats.entry(id.clone()).or_default();
            stat.review_disagreements += 1;
            if opposite {
                stat.ai_opposite += 1;
            } else if !feedback.ai_worth_trading {
                stat.ai_not_worth += 1;
            }
            if (from - to).abs() > 1e-9 {
                changes.push(WeightChange {
                    strategy_id: id.clone(),
                    from,
                    to,
                    reason: if opposite {
                        "AI 反向否决".into()
                    } else {
                        "AI 认为不值得开仓".into()
                    },
                });
            }
        }
        let mut observations = vec![if opposite {
            format!(
                "AI 反向 {} 否决 {} {} 方向：{}",
                feedback.ai_direction.as_str(),
                feedback.symbol,
                feedback.strategy_direction.as_str(),
                feedback.reason
            )
        } else {
            format!(
                "AI 复核 {} {} 不值得开仓：{}",
                feedback.symbol,
                feedback.strategy_direction.as_str(),
                feedback.reason
            )
        }];
        if (state.inference_scale - from_scale).abs() > 1e-9 {
            observations.push(format!(
                "inference confidence scale {:.3} -> {:.3}",
                from_scale, state.inference_scale
            ));
        }
        if let Some((from, to)) = neural_change {
            observations.push(format!(
                "neural confidence scale {:.3} -> {:.3}（AI 复核否决）",
                from, to
            ));
        }
        if !feedback.summary.is_empty() {
            observations.push(format!("AI 总结：{}", feedback.summary));
        }
        observations.push("AI 复核否决已记录；连续否决将触发降权与标签 patch".into());
        state.review_feedback.push(feedback);
        if state.review_feedback.len() > 200 {
            let drain = state.review_feedback.len() - 200;
            state.review_feedback.drain(0..drain);
        }
        state.updated_at = crate::now_ms();
        Reflection {
            as_of: crate::now_ms(),
            closed_trade: None,
            weight_changes: changes,
            observations,
            strategy_patches: Vec::new(),
        }
    }

    pub fn on_review_disagreement(
        &self,
        engine: &mut GodkillerEngine,
        state: &mut ModelState,
        strategy_ids: &[String],
        as_of: i64,
    ) -> Reflection {
        let mut changes = Vec::new();
        let families: BTreeSet<String> = strategy_ids
            .iter()
            .filter_map(|id| {
                engine
                    .registry
                    .get(id)
                    .map(|strategy| strategy.family.clone())
            })
            .collect();
        self.adjust_inference_scale(engine, state, "unknown", &families, -0.02);
        for id in strategy_ids {
            let from = engine.dynamic_weight(id);
            let to = (from * 0.98).clamp(self.min_weight, self.max_weight);
            engine.set_dynamic_weight(id, to);
            state.dynamic_weights.insert(id.clone(), to);
            state
                .stats
                .entry(id.clone())
                .or_default()
                .review_disagreements += 1;
            if (from - to).abs() > 1e-9 {
                changes.push(WeightChange {
                    strategy_id: id.clone(),
                    from,
                    to,
                    reason: "AI 复核连续否决".into(),
                });
            }
        }
        state.updated_at = as_of;
        Reflection {
            as_of,
            closed_trade: None,
            weight_changes: changes,
            observations: vec!["AI 与策略方向不一致，轻微降权等待反馈".into()],
            strategy_patches: Vec::new(),
        }
    }

    pub fn suggest_patches(&self, state: &ModelState) -> Vec<(String, StrategyPatch)> {
        let mut out = Vec::new();
        for (id, stat) in &state.stats {
            let total = stat.wins + stat.losses;
            if total >= 5 && stat.wins * 2 < total && stat.patches == 0 {
                out.push((
                    id.clone(),
                    StrategyPatch {
                        note: format!("auto: 胜率 {} / {} 低于 50%，降权", stat.wins, total),
                        weight: Some((stat.wins as f64 / total as f64).clamp(0.2, 0.9)),
                        ..Default::default()
                    },
                ));
            }
            if stat.review_disagreements >= 3 {
                out.push((
                    id.clone(),
                    StrategyPatch {
                        note: format!(
                            "auto: AI 否决 {} 次，加入观察标签",
                            stat.review_disagreements
                        ),
                        add_tag: Some("ai_disagreed".into()),
                        ..Default::default()
                    },
                ));
            }
            if stat.ai_opposite >= 2 && stat.patches == 0 {
                let weight =
                    (state.dynamic_weights.get(id).copied().unwrap_or(1.0) * 0.8).clamp(0.2, 0.9);
                out.push((
                    id.clone(),
                    StrategyPatch {
                        note: format!("auto: AI 反向否决 {} 次，降权", stat.ai_opposite),
                        weight: Some(weight),
                        add_tag: Some("ai_opposite".into()),
                        ..Default::default()
                    },
                ));
            }
            if stat.ai_not_worth >= 3 && stat.patches == 0 {
                let weight =
                    (state.dynamic_weights.get(id).copied().unwrap_or(1.0) * 0.9).clamp(0.2, 0.9);
                out.push((
                    id.clone(),
                    StrategyPatch {
                        note: format!("auto: AI 认为不值得开仓 {} 次，降权", stat.ai_not_worth),
                        weight: Some(weight),
                        add_tag: Some("ai_not_worth".into()),
                        ..Default::default()
                    },
                ));
            }
        }
        out
    }
}

fn head_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn file_head_hash(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut head = [0u8; 64];
    let n = file.read(&mut head)?;
    Ok(head_hash(&head[..n]))
}

fn read_stream_chunk(path: &Path, cursor: &StreamCursor) -> Result<(String, StreamCursor)> {
    let path_text = path.to_string_lossy().into_owned();
    if !path.exists() {
        return Ok((
            String::new(),
            StreamCursor {
                path: path_text,
                offset: 0,
                head_hash: String::new(),
            },
        ));
    }
    let file_len = fs::metadata(path)?.len();
    let mut start = 0u64;
    if cursor.path == path_text && cursor.offset > 0 && cursor.offset <= file_len {
        let mut reusable = true;
        if cursor.offset >= 64 {
            reusable = file_head_hash(path)? == cursor.head_hash;
        }
        if reusable {
            start = cursor.offset;
        }
    }
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // 只消费到最后一个完整行，半行留给下一次读取，避免并发追加时丢数据。
    let complete_len = if text.ends_with('\n') {
        text.len()
    } else {
        text.rfind('\n').map(|index| index + 1).unwrap_or(0)
    };
    let consumed = text[..complete_len].to_string();
    let offset = start + complete_len as u64;
    let head_hash = if offset >= 64 {
        file_head_hash(path)?
    } else {
        String::new()
    };
    let next = StreamCursor {
        path: path_text,
        offset,
        head_hash,
    };
    Ok((consumed, next))
}

/// 把游标放到文件末尾（用于旧状态迁移，避免升级后重放全部历史反馈）。
pub fn cursor_at_end(path: impl AsRef<Path>) -> Result<StreamCursor> {
    let path = path.as_ref();
    let path_text = path.to_string_lossy().into_owned();
    if !path.exists() {
        return Ok(StreamCursor {
            path: path_text,
            offset: 0,
            head_hash: String::new(),
        });
    }
    let offset = fs::metadata(path)?.len();
    let head_hash = if offset >= 64 {
        file_head_hash(path)?
    } else {
        String::new()
    };
    Ok(StreamCursor {
        path: path_text,
        offset,
        head_hash,
    })
}

/// 从游标位置读取新增的 AI 复核反馈行。
pub fn load_feedback_since(
    path: impl AsRef<Path>,
    cursor: &StreamCursor,
) -> Result<(Vec<ReviewFeedback>, StreamCursor)> {
    let path = path.as_ref();
    let (text, next) = read_stream_chunk(path, cursor)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<ReviewFeedback>(line) {
            out.push(item);
        }
    }
    Ok((out, next))
}

/// 从游标位置读取新增的平仓反馈行。
pub fn load_closed_trades_since(
    path: impl AsRef<Path>,
    cursor: &StreamCursor,
) -> Result<(Vec<crate::types::ClosedTrade>, StreamCursor)> {
    let path = path.as_ref();
    let (text, next) = read_stream_chunk(path, cursor)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<crate::types::ClosedTrade>(line) {
            out.push(item);
        }
    }
    Ok((out, next))
}

pub fn load_feedback(path: impl AsRef<Path>) -> Result<Vec<ReviewFeedback>> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<ReviewFeedback>(line) {
            out.push(item);
        }
    }
    Ok(out)
}

pub fn load_closed_trades(path: impl AsRef<Path>) -> Result<Vec<crate::types::ClosedTrade>> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<crate::types::ClosedTrade>(line) {
            out.push(item);
        }
    }
    Ok(out)
}
