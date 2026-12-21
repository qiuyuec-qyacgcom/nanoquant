//! NQ-Godkiller: strategy-as-data signal model.

pub mod compact;
pub mod engine;
pub mod error;
pub mod expr;
pub mod feedback;
#[cfg(feature = "http")]
pub mod http;
pub mod inference;
pub mod model;
pub mod neural;
pub mod news;
pub mod online;
pub mod replay;
pub mod research;
pub mod review;
pub mod similarity;
pub mod strategy;
pub mod stream;
pub mod types;

pub use compact::{pack, unpack};
pub use engine::{EngineConfig, GodkillerEngine, RoundResult};
pub use error::{Error, Result};
pub use feedback::{
    load_closed_trades, load_feedback, neural_driven, Evolver, ModelState, NeuralStat,
    ReviewFeedback, StateStore, NEURAL_PAUSE_MS,
};
#[cfg(feature = "http")]
pub use http::{HttpNewsProvider, HttpOnlineProvider, ProjectAiReviewer};
pub use inference::{infer as infer_signal, InferenceResult};
pub use model::{market_context, to_signal_batch, GodkillerModel};
pub use neural::{build_features, predict as predict_neural, NeuralModel, FEATURE_COUNT};
pub use news::{NewsHeadline, NewsProvider, NewsSnapshot};
pub use online::{OfflineProvider, OnlineProvider, SourceHit};
pub use replay::{replay, replay_inference, InferenceReplayMetric, ReplayConfig, StrategyMetric};
pub use research::{run_once as research_once, spawn as spawn_research, ResearchConfig};
pub use review::{
    AiReviewResponse, AiReviewer, CallbackReviewer, FileReviewBridge, ReviewDecision, ReviewGate,
    ReviewPacket, SUMMARY_LIMIT_CHARS,
};
pub use similarity::{clusters, plan as dedup_plan, similarity, DuplicateCluster};
pub use strategy::{
    DirectionMode, Strategy, StrategyIndex, StrategyPatch, StrategyRegistry, SCHEMA,
};
pub use types::{
    ClosedTrade, Direction, Reflection, StrategyAnalysis, StrategyVote, SymbolDecision, TradeIntent,
};

pub const MODEL_NAME: &str = "nq-godkiller";
pub const MODEL_VERSION: &str = "1.0.0";
pub const MODEL_CODE: &str = "GODKILLER";

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
