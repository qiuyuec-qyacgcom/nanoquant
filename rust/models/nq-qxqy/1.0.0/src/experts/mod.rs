//! 子专家：每个专家只输出方向分数与权重，不直接下单。

pub mod breakout;
pub mod carry;
pub mod cross_section;
pub mod flow;
pub mod mean_reversion;
pub mod regime;
pub mod trend;

/// 专家输出。`score ∈ [-1,1]`（正=做多），`weight ∈ [0,1]`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vote {
    pub score: f64,
    pub weight: f64,
}

impl Vote {
    pub fn new(score: f64, weight: f64) -> Self {
        Self {
            score: score.clamp(-1.0, 1.0),
            weight: weight.clamp(0.0, 1.0),
        }
    }
}