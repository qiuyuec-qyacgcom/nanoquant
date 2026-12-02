//! NQ-全新全异（NQ-QXQY）信号模型子系统。
//!
//! 主进程侧的模型进程管理、版本注册、构建与回滚都挂在这个模块下；
//! 模型可复用的公共契约在独立 crate `nanoquant-model-sdk`。

/// 当前信号模型名称（版本注册、内置激活与准入检查共用）。
pub const MODEL_NAME: &str = "nq-qxqy";

/// 模型职责：同一职责只允许一个 active 版本。
pub const MODEL_ROLE_SIGNAL: &str = "signal_generation";
pub const MODEL_ROLE_AI_REVIEW: &str = "ai_review";
pub const MODEL_ROLE_RISK: &str = "risk_judgement";
pub const MODEL_ROLE_EXECUTION: &str = "execution_optimization";
pub const MODEL_ROLES: &[&str] = &[
    MODEL_ROLE_SIGNAL,
    MODEL_ROLE_AI_REVIEW,
    MODEL_ROLE_RISK,
    MODEL_ROLE_EXECUTION,
];

pub mod adapter;

pub mod builtin;
pub mod client;
pub mod execution_client;
pub mod execution_model;
pub mod feature_store;
pub mod features;
pub mod forge;
pub mod gate;
pub mod learn;
pub mod policy;
pub mod protocol;
pub mod registry;
pub mod review_client;
pub mod reviewer;
pub mod risk_client;
pub mod role_client;
pub mod risk_model;
pub mod universe;