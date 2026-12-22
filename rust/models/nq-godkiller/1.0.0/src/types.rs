use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Long,
    Short,
    #[default]
    Flat,
}

impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Flat => "flat",
        }
    }
    pub const fn is_directional(self) -> bool {
        matches!(self, Self::Long | Self::Short)
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "long" | "buy" | "多" => Some(Self::Long),
            "short" | "sell" | "空" => Some(Self::Short),
            "flat" | "neutral" | "观望" | "空仓" => Some(Self::Flat),
            _ => None,
        }
    }
    pub const fn opposite(self) -> Self {
        match self {
            Self::Long => Self::Short,
            Self::Short => Self::Long,
            Self::Flat => Self::Flat,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyVote {
    pub strategy_id: String,
    pub code: String,
    pub family: String,
    pub direction: Direction,
    pub score: f64,
    pub raw_score: f64,
    pub weight: f64,
    pub weighted: f64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyAnalysis {
    pub strategy_id: String,
    pub code: String,
    pub family: String,
    pub status: String,
    pub direction: Direction,
    pub score: f64,
    pub weight: f64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SymbolDecision {
    pub symbol: String,
    pub as_of: i64,
    pub direction: Direction,
    pub score: f64,
    pub confidence: f64,
    pub long_score: f64,
    pub short_score: f64,
    pub regime: String,
    pub eligible: bool,
    pub blocked: Vec<String>,
    pub votes: Vec<StrategyVote>,
    #[serde(default)]
    pub analyses: Vec<StrategyAnalysis>,
    #[serde(default)]
    pub analysis_coverage: f64,
    #[serde(default)]
    pub voted_strategies: usize,
    #[serde(default)]
    pub total_strategies: usize,
    #[serde(default)]
    pub analysis_status_counts: std::collections::BTreeMap<String, usize>,
    #[serde(default)]
    pub analysis_summary: String,
    #[serde(default)]
    pub neural_direction: Option<Direction>,
    #[serde(default)]
    pub neural_confidence: f64,
    #[serde(default)]
    pub neural_probs: Vec<f64>,
    #[serde(default)]
    pub neural_override: bool,
    /// 决策时两个专家的 short 概率（信任门前），供运行时温度重校准使用。
    #[serde(default)]
    pub neural_primary_short: f64,
    #[serde(default)]
    pub neural_secondary_short: f64,
    pub indicators: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TradeIntent {
    pub signal_id: String,
    pub symbol: String,
    pub as_of: i64,
    pub direction: Direction,
    pub confidence: f64,
    /// 共识线性缩放值（confidence×50），**不是期望边际**（不含手续费/滑点/波动）。
    /// 字段保留仅为协议兼容，主服务不得据此做门槛或决策判断。
    pub consensus_confidence_x50: f64,
    pub stop_atr: f64,
    pub take_profit_atr: f64,
    pub max_hold_hours: i64,
    pub contributors: Vec<String>,
    pub strategy_snapshot: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClosedTrade {
    pub signal_id: String,
    pub symbol: String,
    pub direction: Direction,
    pub entry_price: f64,
    pub exit_price: f64,
    #[serde(default)]
    pub pnl_pct: f64,
    pub closed_at: i64,
    pub contributors: Vec<String>,
    pub market_snapshot: serde_json::Value,
    pub note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reflection {
    pub as_of: i64,
    pub closed_trade: Option<ClosedTrade>,
    pub weight_changes: Vec<WeightChange>,
    pub observations: Vec<String>,
    pub strategy_patches: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WeightChange {
    pub strategy_id: String,
    pub from: f64,
    pub to: f64,
    pub reason: String,
}
