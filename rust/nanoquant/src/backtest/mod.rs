//! NQ-BT：与 NQ-QXQY 同源的事件驱动回测核心。
//!
//! 模块只做纯计算：数据切片、撮合、组合风控、指标；API/存储由上层接线。

pub mod api;
pub mod costs;
pub mod data;
pub mod engine;
pub mod grid;
pub mod import;
pub mod metrics;
pub mod runtime_replay;
pub mod store;
pub mod strategy;
pub mod walkforward;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 开仓信号来源：内置模型，或线上 runtime 的多策略竞争。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EntryMode {
    /// 只用 nq-qxqy 单模型方向（历史口径）。
    #[default]
    Model,
    /// 16 策略竞争 + 分数校准 + regime/入场闸门；AI、新闻、败率门禁因缺历史数据放行。
    Ensemble,
}

/// 方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub const fn sign(self) -> f64 {
        match self {
            Self::Long => 1.0,
            Self::Short => -1.0,
        }
    }
}

/// 执行时点。`NextOpen` 为默认；`CheatOnOpen` 仅用于研究并会在结果中标注。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    NextOpen,
    CheatOnOpen,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Execution {
    pub mode: ExecutionMode,
    /// 成交延迟 bar 数：0=下一根开盘，1=再延后一根。
    pub latency_bars: usize,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::NextOpen,
            latency_bars: 0,
        }
    }
}

/// 回测运行参数。所有金额单位为 USDT，百分比用百分数（例如 20.0 = 20%）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub symbols: Vec<String>,
    pub start_ts: i64,
    pub end_ts: i64,
    pub timeframe: String,
    pub initial_equity: f64,
    /// 单仓保证金占当前权益的百分比。
    pub margin_pct: f64,
    pub leverage: f64,
    pub max_positions: usize,
    pub max_same_direction: usize,
    /// 0 = 不启用超时退出。
    pub max_hold_bars: usize,
    /// 0 = 使用模型止损距离；>0 强制使用全局止损百分比。
    pub global_stop_pct: f64,
    /// 0 = 不启用固定止盈（由模型止损/超时管理）。
    pub take_profit_pct: f64,
    /// >0 时按 `止损距离 × 该倍数` 设置止盈（与实盘 min_reward_risk_ratio 对齐）。
    #[serde(default)]
    pub take_profit_rr: f64,
    pub costs: costs::Costs,
    pub execution: Execution,
    pub model_version: String,
    /// 门禁使用的候选参数；空表示模型默认参数。
    #[serde(default)]
    pub model_params: BTreeMap<String, f64>,
    /// 开仓信号来源；缺省保持单模型口径。
    #[serde(default)]
    pub entry_mode: EntryMode,
    /// 允许历史 universe 未覆盖回测起点时继续（近似模式，结果会带幸存者偏差）。
    pub allow_partial_universe: bool,
    /// 决策周期 bar 数：5m 回测可设 12，只在每小时收盘后调模型。
    pub decision_interval: usize,
    /// 前视偏置体检：信号数据回退的 bar 数。
    pub signal_shift_bars: usize,
    /// 参数/策略/模型试验次数，用于 Deflated Sharpe。
    pub trials: usize,
    /// 救援腿：亏损接近止损时同向加仓。
    #[serde(default)]
    pub rescue_enabled: bool,
    #[serde(default = "default_rescue_trigger")]
    pub rescue_trigger_ratio: f64,
    #[serde(default = "default_rescue_add")]
    pub rescue_add_ratio: f64,
    #[serde(default = "default_rescue_max_adds")]
    pub rescue_max_adds: usize,
    #[serde(default = "default_rescue_max_risk")]
    pub rescue_max_risk_pct: f64,
    /// 盈利对冲腿：接近止盈时反向开仓，与实盘 profit_hedge 对齐。
    #[serde(default)]
    pub profit_hedge_enabled: bool,
    #[serde(default = "default_hedge_trigger")]
    pub profit_hedge_trigger_ratio: f64,
    #[serde(default = "default_hedge_ratio")]
    pub profit_hedge_ratio: f64,
}

fn default_rescue_trigger() -> f64 {
    0.2
}
fn default_rescue_add() -> f64 {
    0.3
}
fn default_rescue_max_adds() -> usize {
    1
}
fn default_rescue_max_risk() -> f64 {
    1.5
}
fn default_hedge_trigger() -> f64 {
    0.2
}
fn default_hedge_ratio() -> f64 {
    0.5
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            symbols: Vec::new(),
            start_ts: 0,
            end_ts: i64::MAX,
            timeframe: "1h".into(),
            initial_equity: 10_000.0,
            margin_pct: 20.0,
            leverage: 3.0,
            max_positions: 3,
            max_same_direction: 2,
            max_hold_bars: 0,
            global_stop_pct: 0.0,
            take_profit_pct: 0.0,
            take_profit_rr: 0.0,
            costs: costs::Costs::default(),
            execution: Execution::default(),
            model_version: "nq-qxqy-1.0.0".into(),
            model_params: BTreeMap::new(),
            entry_mode: EntryMode::Model,
            allow_partial_universe: true,
            decision_interval: 1,
            signal_shift_bars: 0,
            trials: 1,
            rescue_enabled: false,
            rescue_trigger_ratio: default_rescue_trigger(),
            rescue_add_ratio: default_rescue_add(),
            rescue_max_adds: default_rescue_max_adds(),
            rescue_max_risk_pct: default_rescue_max_risk(),
            profit_hedge_enabled: false,
            profit_hedge_trigger_ratio: default_hedge_trigger(),
            profit_hedge_ratio: default_hedge_ratio(),
        }
    }
}

/// 单笔成交记录。`pnl_pct` 以保证金为分母，`roi_pct` 以名义额为分母。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Trade {
    pub symbol: String,
    pub side: Side,
    pub entry_ts: i64,
    pub exit_ts: i64,
    pub entry: f64,
    pub exit: f64,
    pub qty: f64,
    pub notional: f64,
    pub leverage: f64,
    pub margin: f64,
    pub pnl: f64,
    pub pnl_pct: f64,
    pub roi_pct: f64,
    pub fees: f64,
    pub funding: f64,
    pub bars: usize,
    pub exit_reason: String,
    pub stop_pct: f64,
    pub tp_pct: f64,
    pub model_version: String,
    /// 该仓在持仓期间触发的同向救援加仓次数（合并进主仓）。
    #[serde(default)]
    pub rescue_adds: usize,
    /// 是否为盈利对冲子腿。
    #[serde(default)]
    pub hedge_leg: bool,

    pub factor_scores: Vec<(String, f64)>,
    pub mfe_pct: f64,
    pub mae_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub data_hash: String,
    pub model_version: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub initial_equity: f64,
    pub final_equity: f64,
    pub metrics: serde_json::Value,
    pub equity_curve: Vec<(i64, f64)>,
    pub trades: Vec<Trade>,
    pub warnings: Vec<String>,
}

/// 事件驱动引擎入口。
pub use engine::{run, run_with_cancel};
