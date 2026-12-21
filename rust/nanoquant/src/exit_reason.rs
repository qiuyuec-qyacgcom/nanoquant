//! 退出原因枚举：管仓、快平、回测、风控平仓共用同一套取值。
//!
//! 这些字符串会落进 `trades.exit_reason` 与 `orders.purpose`，是历史统计的口径，
//! **只增不改**：改名字会让旧交易的归因对不上。

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    StopLoss,
    GlobalStopLoss,
    GlobalTakeProfit,
    TakeProfit,
    RoiTarget,
    TrailingStop,
    /// 移动止损在盈利侧触发，单独归类为锁盈，避免与普通移动止损混算。
    TrailingStopLockProfit,
    SignalFlip,
    Invalidation,
    #[allow(dead_code)]
    Liquidation,
    Timeout,
    RiskHalt,
    /// 部分止盈不是整仓退出，但审计需要同一套取值。
    PartialTakeProfit,
    /// ADL 风险主动减仓（部分或整仓）。
    AdlReduce,
    /// 清算级联主动降仓（部分减仓）。
    LiquidationReduce,
    /// 盈利侧反向对冲腿（单向模式退化为减仓锁盈）；保留历史取值供解析。
    #[allow(dead_code)]
    ProfitHedge,
    /// 主仓已离场，反向对冲腿随之平掉。
    HedgeParentClosed,
    /// 人工平仓由外部调用方触发，保留枚举值供解析。
    #[allow(dead_code)]
    Manual,
    /// NQ-Exit 模型全平。
    #[allow(dead_code)]
    ModelExit,
    /// NQ-Exit 模型部分减仓。
    #[allow(dead_code)]
    ModelReduce,
}

impl ExitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ExitReason::StopLoss => "stop_loss",
            ExitReason::GlobalStopLoss => "global_stop_loss",
            ExitReason::GlobalTakeProfit => "global_take_profit",
            ExitReason::TakeProfit => "take_profit",
            ExitReason::RoiTarget => "roi_target",
            ExitReason::TrailingStop => "trailing_stop",
            ExitReason::TrailingStopLockProfit => "trailing_stop_lock_profit",
            ExitReason::SignalFlip => "signal_flip",
            ExitReason::Invalidation => "invalidation",
            ExitReason::Liquidation => "liquidation",
            ExitReason::Timeout => "timeout",
            ExitReason::RiskHalt => "halt_flatten",
            ExitReason::PartialTakeProfit => "partial_take_profit",
            ExitReason::AdlReduce => "adl_reduce",
            ExitReason::LiquidationReduce => "liquidation_reduce",
            ExitReason::ProfitHedge => "profit_hedge",
            ExitReason::HedgeParentClosed => "hedge_parent_closed",
            ExitReason::Manual => "manual",
            ExitReason::ModelExit => "model_exit",
            ExitReason::ModelReduce => "model_reduce",
        }
    }

    /// 解析历史退出原因；未知值返回 None。仅测试使用。
    #[cfg(test)]
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "stop_loss" => ExitReason::StopLoss,
            "global_stop_loss" => ExitReason::GlobalStopLoss,
            "global_take_profit" => ExitReason::GlobalTakeProfit,
            "take_profit" => ExitReason::TakeProfit,
            "roi_target" => ExitReason::RoiTarget,
            "trailing_stop" => ExitReason::TrailingStop,
            "trailing_stop_lock_profit" => ExitReason::TrailingStopLockProfit,
            "signal_flip" => ExitReason::SignalFlip,
            "invalidation" => ExitReason::Invalidation,
            "liquidation" => ExitReason::Liquidation,
            "timeout" => ExitReason::Timeout,
            "halt_flatten" => ExitReason::RiskHalt,
            "partial_take_profit" => ExitReason::PartialTakeProfit,
            "adl_reduce" => ExitReason::AdlReduce,
            "liquidation_reduce" => ExitReason::LiquidationReduce,
            "profit_hedge" => ExitReason::ProfitHedge,
            "hedge_parent_closed" => ExitReason::HedgeParentClosed,
            "manual" => ExitReason::Manual,
            "model_exit" => ExitReason::ModelExit,
            "model_reduce" => ExitReason::ModelReduce,
            _ => return None,
        })
    }

    /// 全部取值：漂移守卫测试据此检查字符串集合。仅测试使用。
    #[cfg(test)]
    pub fn all() -> &'static [ExitReason] {
        &[
            ExitReason::StopLoss,
            ExitReason::GlobalStopLoss,
            ExitReason::GlobalTakeProfit,
            ExitReason::TakeProfit,
            ExitReason::RoiTarget,
            ExitReason::TrailingStop,
            ExitReason::TrailingStopLockProfit,
            ExitReason::SignalFlip,
            ExitReason::Invalidation,
            ExitReason::Liquidation,
            ExitReason::Timeout,
            ExitReason::RiskHalt,
            ExitReason::PartialTakeProfit,
            ExitReason::AdlReduce,
            ExitReason::LiquidationReduce,
            ExitReason::ProfitHedge,
            ExitReason::HedgeParentClosed,
            ExitReason::Manual,
            ExitReason::ModelExit,
            ExitReason::ModelReduce,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_round_trips_through_its_string() {
        for reason in ExitReason::all() {
            assert_eq!(ExitReason::from_str(reason.as_str()), Some(*reason));
        }
    }

    #[test]
    fn the_string_set_is_frozen() {
        // 退出原因是历史数据的一部分：新增取值要显式改这里，否则旧统计口径会漂移。
        let mut names: Vec<&str> = ExitReason::all().iter().map(|r| r.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "adl_reduce",
                "global_stop_loss",
                "global_take_profit",
                "halt_flatten",
                "hedge_parent_closed",
                "invalidation",
                "liquidation",
                "liquidation_reduce",
                "manual",
                "model_exit",
                "model_reduce",
                "partial_take_profit",
                "profit_hedge",
                "roi_target",
                "signal_flip",
                "stop_loss",
                "take_profit",
                "timeout",
                "trailing_stop",
                "trailing_stop_lock_profit",
            ]
        )
    }

    /// 会落库到 `trades.exit_reason` / `orders.purpose` 的生产模块。
    const EXIT_REASON_SOURCES: &[(&str, &str)] = &[
        ("manage.rs", include_str!("manage.rs")),
        ("execution.rs", include_str!("execution.rs")),
        ("runtime.rs", include_str!("runtime.rs")),
        ("live.rs", include_str!("live.rs")),
        ("cycle.rs", include_str!("cycle.rs")),
        ("fast_risk.rs", include_str!("fast_risk.rs")),
    ];

    /// `purpose` 位置允许的非退出原因订单用途。
    const NON_EXIT_PURPOSES: &[&str] = &[
        "entry",
        "close",
        "partial-tp",
        "protection",
        "loss_hedge",
        "liquidation-reduce",
    ];

    #[test]
    fn no_unknown_reason_literal_is_left_in_the_production_path() {
        // 只扫生产代码：测试里用字面量断言是允许的。
        // 覆盖范围从 manage.rs 扩到所有会写退出原因/平仓用途的模块，
        // 防止 `let purpose = "take_profit"` 这类裸字面量绕过枚举。
        for (name, source) in EXIT_REASON_SOURCES {
            let production = source
                .find("\nmod tests {")
                .map_or(*source, |index| &source[..index]);
            for (index, line) in production.lines().enumerate() {
                let line_no = index + 1;
                for needle in ["reason: \"", "purpose: \""] {
                    let Some(start) = line.find(needle) else {
                        continue;
                    };
                    let rest = &line[start + needle.len()..];
                    let Some(end) = rest.find('"') else { continue };
                    let value = &rest[..end];
                    if value.starts_with("AI ") {
                        continue;
                    }
                    if needle.starts_with("purpose") && NON_EXIT_PURPOSES.contains(&value) {
                        continue;
                    }
                    assert!(
                        ExitReason::from_str(value).is_some(),
                        "{name}:{line_no} 出现了枚举外的退出原因 {value}"
                    );
                }
            }
        }
    }
}
