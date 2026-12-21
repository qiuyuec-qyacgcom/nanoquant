//! NQ-全新全异（NQ-Godkiller）信号模型子系统。
//!
//! 主进程侧的模型进程管理、版本注册、构建与回滚都挂在这个模块下；
//! 模型可复用的公共契约在独立 crate `nanoquant-model-sdk`。

/// 当前信号模型名称（版本注册、内置激活与准入检查共用）。
pub const MODEL_NAME: &str = "nq-qxqy";

pub mod features;
pub mod policy;
pub mod registry;
pub mod universe;
