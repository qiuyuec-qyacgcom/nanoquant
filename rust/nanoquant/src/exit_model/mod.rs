//! NQ-Exit online exit-model infrastructure: config, registry, features, policy,
//! audit, health, monitor and offline replay.

#![allow(dead_code, unused_imports)]

pub mod api;
pub mod audit;
pub mod config;
pub mod features;
pub mod governance;
pub mod health;
pub mod monitor;
pub mod policy;
pub mod registry;
pub mod replay;
pub mod runner;
pub mod tick;

pub use runner::ExitModelRuntime;

pub use config::{ExitMode, ExitModelConfig};
pub use health::{ExitHealth, HealthLevel};
pub use monitor::{
    decide_from_output, reduce_or_full_close, ExitModelRunner, ExitMonitor, ModelOutput,
    MonitorDecision, MonitorDecisionKind, MonitoredPosition,
};
pub use policy::{constrained_reduce_qty, decide, ExitModelAction, PolicyDecision};
pub use registry::{ExitManifest, ExitRegistry, ExitThresholds, VerifiedExitModel};
