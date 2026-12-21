use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::types::{Direction, StrategyAnalysis, StrategyVote};

pub const SUMMARY_LIMIT_CHARS: usize = 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewPacket {
    #[serde(default)]
    pub signal_id: String,
    pub symbol: String,
    pub as_of: i64,
    /// The only direction the AI is allowed to review.
    pub strategy_direction: Direction,
    pub strategy_score: f64,
    pub strategy_confidence: f64,
    pub regime: String,
    /// Target symbol indicators.
    pub market: Value,
    /// Target-symbol review context only. Other symbols must never enter AI review.
    #[serde(default)]
    pub market_context: Value,
    pub news: Value,
    /// Only votes in the proposed direction. Full audit votes stay in the
    /// `signal` decision event; this packet is for AI review only.
    pub votes: Vec<StrategyVote>,
    /// Every enabled strategy analysis for this symbol, including non-votes.
    #[serde(default)]
    pub analyses: Vec<StrategyAnalysis>,
    #[serde(default)]
    pub analysis_coverage: f64,
    #[serde(default)]
    pub voted_strategies: usize,
    #[serde(default)]
    pub total_strategies: usize,
    #[serde(default = "default_scale")]
    pub inference_scale: f64,
    #[serde(default)]
    pub analysis_status_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub neural_direction: Option<Direction>,
    #[serde(default)]
    pub neural_confidence: f64,
    #[serde(default)]
    pub neural_probs: Vec<f64>,
    #[serde(default)]
    pub neural_override: bool,
    /// 历史同 confidence 分段的实盘胜率参考数据（由宿主注入）。
    ///
    /// 这是**分桶参考数据**，不是概率校准：样本量不足时统计效力不足，
    /// 可信度由 AI 自行判断。宿主不注入时为 None。
    #[serde(default)]
    pub calibration: Option<Value>,
}

fn default_scale() -> f64 {
    1.0
}

impl ReviewPacket {
    pub fn supporting_votes(&self) -> Vec<&StrategyVote> {
        self.votes
            .iter()
            .filter(|vote| vote.direction == self.strategy_direction)
            .take(5)
            .collect()
    }

    fn scoped_market_context(&self) -> Value {
        let mut context = self.market_context.clone();
        let Some(object) = context.as_object_mut() else {
            return context;
        };
        object.remove("breadth");
        object.remove("universe_size");
        object.insert("review_symbol_count".into(), json!(1));
        if let Some(signals) = object.get_mut("signals").and_then(Value::as_array_mut) {
            signals.retain(|item| item.get("symbol").and_then(Value::as_str) == Some(&self.symbol));
        }
        context
    }

    pub fn to_ai_json(&self) -> Value {
        let supporting: Vec<Value> = self
            .supporting_votes()
            .into_iter()
            .map(|vote| {
                json!({
                    "code": vote.code,
                    "family": vote.family,
                    "score": round4(vote.score),
                    "weight": round4(vote.weight),
                    "reason": vote.reason,
                })
            })
            .collect();
        let analyses: Vec<Value> = self
            .analyses
            .iter()
            .map(|item| {
                json!({
                    "code": item.code,
                    "family": item.family,
                    "status": item.status,
                    "direction": item.direction.as_str(),
                    "score": round4(item.score),
                    "weight": round4(item.weight),
                    "reason": item.reason,
                })
            })
            .collect();
        json!({
            "task": "nq_godkiller_direction_review",
            "strategy_analyses": analyses,
            "symbol": self.symbol,
            "as_of": self.as_of,
            "regime": self.regime,
            "quant": {
                "direction": self.strategy_direction.as_str(),
                "score": round4(self.strategy_score),
                "confidence": round4(self.strategy_confidence),
                "analysis_coverage": round4(self.analysis_coverage),
                "voted_strategies": self.voted_strategies,
                "total_strategies": self.total_strategies,
                "inference_scale": round4(self.inference_scale),
                "analysis_status_counts": self.analysis_status_counts,
                "calibration": self.calibration,
                "neural": {
                    "direction": self.neural_direction.map(|d| d.as_str()),
                    "confidence": round4(self.neural_confidence),
                    "probs": self.neural_probs,
                    "override": self.neural_override,
                },
                "supporting_votes": supporting
            },
            "market": self.market,
            "market_context": self.scoped_market_context(),
            "news": self.news,
            "instructions": {
                "scope": format!("只分析 quant.direction={} 这一方向；不要选择反向，不要要求换方向", self.strategy_direction.as_str()),
                "decision": format!("判断 {} 方向当前是否值得开仓，返回 worth_trading=true/false", self.strategy_direction.as_str()),
                "direction_rule": format!("direction 必须回填 {}；返回 flat 或其他方向视为拒绝", self.strategy_direction.as_str()),
                "summary": format!("用不超过{SUMMARY_LIMIT_CHARS}个中文字符总结送入数据"),
                "output": {
                    "summary": "<=60 chars",
                    "direction": self.strategy_direction.as_str(),
                    "worth_trading": "bool",
                    "confidence": "0..1",
                    "reason": "short reason",
                    "invalidation": "optional price text"
                }
            }
        })
    }

    pub fn prompt(&self) -> String {
        format!(
            "你是 NQ-Godkiller 的入场复核器。只读下面 JSON，不要改写任何交易参数。\n\
             1) 只分析 quant.direction 给出的这一个方向，不要判断反方向。\n\
             2) 用不超过 60 个中文字符总结送入数据。\n\
             3) 判断这个方向当前是否值得开仓；worth_trading=true 表示同意开仓。\n\
             4) direction 必须回填 quant.direction；返回 flat 或其他方向视为拒绝。\n\
             5) 只输出一个 JSON 对象，字段: summary, direction, worth_trading, confidence, reason, invalidation。\n\
             语义说明：quant.confidence 是策略共识净占比，不是概率；quant.calibration 是历史同 confidence 分段的实盘胜率与样本数（分桶参考数据，非概率校准），n 不足 20 时统计效力不足，仅供参考。\n\
             输入:\n{}",
            serde_json::to_string_pretty(&self.to_ai_json()).unwrap_or_else(|_| "{}".into())
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiReviewResponse {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub direction: Option<Direction>,
    #[serde(default)]
    pub worth_trading: bool,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub invalidation: Option<String>,
}

impl AiReviewResponse {
    pub fn normalize(&mut self) {
        self.summary = take_chars(&self.summary, SUMMARY_LIMIT_CHARS);
        self.confidence = self.confidence.clamp(0.0, 1.0);
        // Do not infer direction from prose: a missing direction must fail closed.
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewDecision {
    pub allowed: bool,
    pub reason: String,
    pub summary: String,
    pub ai_direction: Direction,
    pub quant_direction: Direction,
    pub confidence: f64,
}

pub struct ReviewGate {
    pub min_confidence: f64,
    pub same_direction_only: bool,
}
impl Default for ReviewGate {
    fn default() -> Self {
        Self {
            min_confidence: 0.55,
            same_direction_only: true,
        }
    }
}

impl ReviewGate {
    pub fn check(&self, quant: Direction, mut response: AiReviewResponse) -> ReviewDecision {
        response.normalize();
        let ai_direction = response.direction.unwrap_or(Direction::Flat);
        let same = ai_direction == quant;
        let confidence_ok = response.confidence >= self.min_confidence;
        let allowed = response.worth_trading
            && quant.is_directional()
            && (!self.same_direction_only || same)
            && confidence_ok;
        let reason = if !response.worth_trading {
            format!("AI 判定该方向不值得开仓: {}", response.reason)
        } else if self.same_direction_only && !same {
            format!(
                "AI 方向 {} 与策略方向 {} 不一致",
                ai_direction.as_str(),
                quant.as_str()
            )
        } else if !confidence_ok {
            format!(
                "AI 置信度 {:.2} 低于门槛 {:.2}",
                response.confidence, self.min_confidence
            )
        } else if !quant.is_directional() {
            "策略方向为 flat".into()
        } else {
            format!("AI 同意开仓: {}", response.reason)
        };
        ReviewDecision {
            allowed,
            reason,
            summary: response.summary,
            ai_direction,
            quant_direction: quant,
            confidence: response.confidence,
        }
    }
}

pub trait AiReviewer: Send + Sync {
    fn review(&self, packet: &ReviewPacket) -> Result<AiReviewResponse>;
}

pub struct CallbackReviewer<F> {
    pub callback: F,
}

impl<F> AiReviewer for CallbackReviewer<F>
where
    F: Fn(&ReviewPacket) -> Result<AiReviewResponse> + Send + Sync,
{
    fn review(&self, packet: &ReviewPacket) -> Result<AiReviewResponse> {
        (self.callback)(packet)
    }
}

pub struct AlwaysAgreeReviewer;
impl AiReviewer for AlwaysAgreeReviewer {
    fn review(&self, packet: &ReviewPacket) -> Result<AiReviewResponse> {
        Ok(AiReviewResponse {
            summary: format!(
                "{} {} 同向，允许复核",
                packet.symbol,
                packet.strategy_direction.as_str()
            ),
            direction: Some(packet.strategy_direction),
            worth_trading: true,
            confidence: 0.75,
            reason: "test reviewer".into(),
            invalidation: None,
        })
    }
}

/// File-based bridge to the host's project AI provider.
///
/// The host reads `review_request` events, calls its existing AI provider, then
/// appends `{"signal_id": "...", "response": {...}}` to this file. NQ-Godkiller
/// waits for the matching response, applies the same-direction gate, and only
/// then emits `ai_review_passed`.
pub struct FileReviewBridge {
    pub path: std::path::PathBuf,
    pub timeout: std::time::Duration,
    pub poll: std::time::Duration,
}

impl FileReviewBridge {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            timeout: std::time::Duration::from_secs(60),
            poll: std::time::Duration::from_millis(100),
        }
    }
}

impl AiReviewer for FileReviewBridge {
    fn review(&self, packet: &ReviewPacket) -> Result<AiReviewResponse> {
        let deadline = std::time::Instant::now() + self.timeout;
        loop {
            if let Ok(text) = std::fs::read_to_string(&self.path) {
                for line in text.lines() {
                    let Ok(value) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if value.get("signal_id").and_then(Value::as_str)
                        != Some(packet.signal_id.as_str())
                    {
                        continue;
                    }
                    let body = value.get("response").cloned().unwrap_or(value);
                    let mut response: AiReviewResponse = serde_json::from_value(body)?;
                    response.normalize();
                    return Ok(response);
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(Error::Review(format!(
                    "等待项目 AI 复核超时: {}",
                    packet.signal_id
                )));
            }
            std::thread::sleep(self.poll);
        }
    }
}

pub fn parse_ai_response(text: &str) -> Result<AiReviewResponse> {
    let value = extract_json(text).ok_or_else(|| Error::Review("AI 回复不含 JSON".into()))?;
    let mut response: AiReviewResponse = serde_json::from_value(value)?;
    response.normalize();
    Ok(response)
}

fn extract_json(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
        return Some(value);
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(&text[start..=end]).ok()
}

pub fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}
