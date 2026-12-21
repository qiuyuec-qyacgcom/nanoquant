//! 持仓管理。出场规则沿用 legacy 内核（已退役）的 `detect_exit` / `_manage_positions`。
//!
//! 判定顺序固定：ATR 硬止损 → 全局 ROI 止盈止损 → 部分止盈 → 单仓止盈 → ROI 阶梯
//! → 移动止损 → 信号反转 → 保本上移。
//! 移动止损必须先浮盈到激活门槛才接管，否则开仓即追踪会把单子在硬止损之前
//! 被噪声扫掉。部分止盈的 R 用**初始**止损计算，当前止损上移后会失真。

use crate::exit_reason::ExitReason;

/// 管仓动作。
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ManageAction {
    /// 浮盈达到 N 倍初始风险，先平掉一部分。
    PartialTakeProfit {
        qty: f64,
    },
    /// ADL 风险主动减仓：浮盈比例 × 有效杠杆达到阈值时按比例减仓。
    AdlReduce {
        qty: f64,
    },
    /// 清算级联主动降仓：级联方向与持仓同向时按比例减仓（运行时注入）。
    LiquidationReduce {
        qty: f64,
    },
    /// 全部平仓，附带原因。
    Close {
        reason: String,
    },
    /// NQ-Exit 模型减仓（reduce-only，固定比例在运行时已折算成 qty）。
    #[allow(dead_code)]
    ModelReduce {
        qty: f64,
    },
    /// 止损上移到保本价。必须连同止盈一起重挂，否则止盈单被撤掉不再补。
    MoveToBreakeven {
        new_sl: f64,
    },
    Hold,
}

/// 一笔在管的仓位。
#[derive(Clone)]
pub struct ManagedPosition {
    pub side: String,
    pub entry_price: f64,
    pub mark_price: f64,
    /// 持仓期间的最有利价格：多头取最高，空头取最低。
    pub peak_price: f64,
    pub sl_price: f64,
    /// 开仓时的止损，部分止盈用它算 R，不用会随移动止损变化的当前止损。
    pub initial_sl: f64,
    pub tp_price: f64,
    pub qty: f64,
    /// 已部分止盈过就不再触发第二次。
    pub partial_taken: bool,
    /// 当轮重算的方向分。开仓时写入的分数不会随行情反转。
    pub score: f64,
    /// 持仓时长（秒）：8h 仍未达到 1R 时收紧止损。
    pub age_sec: i64,
    /// 开仓杠杆：时间阶梯止盈按保证金收益率计算，需要它把价格变动换算成 ROI。
    pub leverage: f64,
    /// 持仓时长（分钟）：供时间阶梯止盈查表。
    pub held_minutes: f64,
}

/// 管仓参数。
#[derive(Debug, Clone, PartialEq)]
pub struct ManageConfig {
    /// 浮盈达到多少个 R 时部分止盈，0 表示关闭。
    pub partial_tp_at_r: f64,
    /// 部分止盈平掉的比例。
    pub partial_tp_ratio: f64,
    /// 移动止损回撤：价格从峰值的回撤百分比，0 表示关闭。
    pub trailing_pct: f64,
    /// 移动止损激活门槛：浮盈先达到多少个初始 R 才开始追踪。
    pub trailing_arm_r: f64,
    /// 信号反转阈值。
    pub exit_threshold: f64,
    /// 浮盈达到多少个 R 时把止损上移到保本，0 表示关闭。
    pub breakeven_at_r: f64,
    /// 持仓超过该小时数仍未达到 stale_min_r 时，把止损收紧到保本；0=关闭。
    pub stale_exit_hours: f64,
    /// 时间止损要求的最低 R；低于它才收紧。
    pub stale_min_r: f64,
    /// 最大持仓小时数：超过后无论盈亏直接离场；0=关闭。
    pub max_hold_hours: f64,
    /// 时间阶梯止盈的 R 门槛：达到该 R 倍数后才启用 roi_table，0 表示不设门槛。
    pub roi_min_r: f64,
    /// 时间阶梯止盈 [[分钟, 保证金收益率%]]；随持仓时间递减止盈目标。
    pub roi_table: Vec<(f64, f64)>,
    /// ADL 风险减仓阈值（%）：浮盈价格比例 × 有效杠杆达到该值即主动减仓；0 = 关闭。
    pub adl_reduce_score_pct: f64,
    /// 触发 ADL 防护时的减仓比例（0..1）。
    pub adl_reduce_ratio: f64,
    pub qty_step: f64,
    pub min_qty: f64,
}

pub fn manage(pos: &ManagedPosition, cfg: &ManageConfig) -> ManageAction {
    let direction = if pos.side == "long" { 1.0 } else { -1.0 };
    let price_pct = if pos.entry_price > 0.0 {
        (pos.mark_price - pos.entry_price) * direction / pos.entry_price * 100.0
    } else {
        0.0
    };

    // ATR 保护价优先：止损距离由波动决定，不能被保证金收益率抢先。
    if pos.sl_price > 0.0 && hit(direction, pos.mark_price, pos.sl_price, true) {
        return ManageAction::Close {
            reason: ExitReason::StopLoss.as_str().to_string(),
        };
    }

    if cfg.partial_tp_at_r > 0.0 && !pos.partial_taken {
        let r = partial_tp_r(&pos.side, pos.entry_price, pos.initial_sl, pos.mark_price);
        if r >= cfg.partial_tp_at_r {
            let qty = partial_close_qty(pos.qty, cfg.partial_tp_ratio, cfg.qty_step, cfg.min_qty);
            if qty > 0.0 {
                return ManageAction::PartialTakeProfit { qty };
            }
        }
    }

    if pos.tp_price > 0.0 && hit(direction, pos.mark_price, pos.tp_price, false) {
        return ManageAction::Close {
            reason: ExitReason::TakeProfit.as_str().to_string(),
        };
    }

    // ADL 防护：浮盈比例 × 有效杠杆越高，越先被自动减仓；达到阈值先主动减一部分。
    if cfg.adl_reduce_score_pct > 0.0 && pos.qty > 0.0 {
        let adl_score = adl_priority_score_pct(pos);
        if adl_score >= cfg.adl_reduce_score_pct {
            let qty = partial_close_qty(pos.qty, cfg.adl_reduce_ratio, cfg.qty_step, cfg.min_qty);
            if qty > 0.0 {
                return ManageAction::AdlReduce { qty };
            }
        }
    }

    // 硬性最长持仓：超过上限仍未止盈/止损时直接离场。实测 12h 以上水下仓位
    // 持续吞噬权益，不能只把盈利仓位收紧止损。
    if cfg.max_hold_hours > 0.0 && pos.age_sec as f64 >= cfg.max_hold_hours * 3600.0 {
        return ManageAction::Close {
            reason: ExitReason::Timeout.as_str().to_string(),
        };
    }

    // 时间阶梯止盈：持仓越久，要求的保证金收益率越低；先用 R 门槛过滤，
    // 避免刚开仓的小波动就被阶梯扫出。
    if let Some(target) = roi_target(&cfg.roi_table, pos.held_minutes) {
        let roi_pct = price_pct * pos.leverage.max(1.0);
        let r_ok = cfg.roi_min_r <= 0.0
            || partial_tp_r(&pos.side, pos.entry_price, pos.initial_sl, pos.mark_price)
                >= cfg.roi_min_r;
        if r_ok && roi_pct >= target {
            return ManageAction::Close {
                reason: ExitReason::RoiTarget.as_str().to_string(),
            };
        }
    }

    if cfg.trailing_pct > 0.0 && pos.peak_price > 0.0 && pos.entry_price > 0.0 {
        // 激活门槛必须用初始风险：保本上移后当前 sl_price 会贴近成本，
        // 继续用它算 R 会让移动止损在分批止盈后立刻接管，过早锁盈。
        let risk = if pos.initial_sl > 0.0 {
            (pos.entry_price - pos.initial_sl).abs()
        } else if pos.sl_price > 0.0 {
            (pos.entry_price - pos.sl_price).abs()
        } else {
            pos.entry_price * 0.005
        }
        .max(1e-9);
        let favor = (pos.peak_price - pos.entry_price) * direction;
        if favor >= risk * cfg.trailing_arm_r {
            // 回撤按价格百分比：与杠杆无关，避免高杠杆下 0.8% 被放大成噪声级回撤。
            let pullback = cfg.trailing_pct / 100.0;
            let pulled_back = if direction > 0.0 {
                pos.mark_price <= pos.peak_price * (1.0 - pullback)
            } else {
                pos.mark_price >= pos.peak_price * (1.0 + pullback)
            };
            if pulled_back {
                // 盈利侧触发记锁盈，亏损侧仍是普通移动止损；历史统计与
                // 止损熔断不能把两者混成一类。
                let lock_profit = (pos.mark_price - pos.entry_price) * direction > 0.0;
                let reason = if lock_profit {
                    ExitReason::TrailingStopLockProfit
                } else {
                    ExitReason::TrailingStop
                };
                return ManageAction::Close {
                    reason: reason.as_str().to_string(),
                };
            }
        }
    }

    if direction > 0.0 && pos.score <= -cfg.exit_threshold {
        return ManageAction::Close {
            reason: ExitReason::SignalFlip.as_str().to_string(),
        };
    }
    if direction < 0.0 && pos.score >= cfg.exit_threshold {
        return ManageAction::Close {
            reason: ExitReason::SignalFlip.as_str().to_string(),
        };
    }

    // 时间止损：持仓超过 stale_exit_hours 仍未达到 stale_min_r，把止损收到保本。
    // 只处理已转正但未到 1R 的仓位：水下仓位把止损放到成本价上方会变成立即市价平仓，
    // 与「不直接全平」的建议相违背。
    if cfg.stale_exit_hours > 0.0 && pos.sl_price > 0.0 {
        let stale = (cfg.stale_exit_hours * 3600.0) as i64;
        if pos.age_sec >= stale {
            let risk = (pos.entry_price - pos.initial_sl).abs().max(1e-9);
            let r = (pos.mark_price - pos.entry_price) * direction / risk;
            if r >= 0.0 && r < cfg.stale_min_r {
                let new_sl = pos.entry_price * (1.0 + 0.0004 * direction);
                let tighter = (direction > 0.0 && new_sl > pos.sl_price)
                    || (direction < 0.0 && new_sl < pos.sl_price);
                if tighter {
                    return ManageAction::MoveToBreakeven { new_sl };
                }
            }
        }
    }

    if pos.sl_price > 0.0 && cfg.breakeven_at_r > 0.0 {
        let risk = if pos.initial_sl > 0.0 {
            (pos.entry_price - pos.initial_sl).abs()
        } else {
            (pos.entry_price - pos.sl_price).abs()
        }
        .max(1e-9);
        let r = (pos.mark_price - pos.entry_price) * direction / risk;
        if r >= cfg.breakeven_at_r {
            let new_sl = pos.entry_price * (1.0 + 0.0004 * direction);
            let tighter = (direction > 0.0 && new_sl > pos.sl_price)
                || (direction < 0.0 && new_sl < pos.sl_price);
            if tighter {
                return ManageAction::MoveToBreakeven { new_sl };
            }
        }
    }
    ManageAction::Hold
}

/// ADL 优先级分数（%）：浮盈价格比例 × 有效杠杆；浮亏按 0 计（ADL 只优先减盈利仓）。
pub fn adl_priority_score_pct(pos: &ManagedPosition) -> f64 {
    let direction = match pos.side.as_str() {
        "long" => 1.0,
        "short" => -1.0,
        _ => return 0.0,
    };
    if !pos.entry_price.is_finite()
        || pos.entry_price <= 0.0
        || !pos.mark_price.is_finite()
        || !pos.qty.is_finite()
        || pos.qty <= 0.0
    {
        return 0.0;
    }
    let profit_pct = (pos.mark_price - pos.entry_price) * direction / pos.entry_price * 100.0;
    if !profit_pct.is_finite() || profit_pct <= 0.0 {
        return 0.0;
    }
    let leverage = if pos.leverage.is_finite() && pos.leverage > 1.0 {
        pos.leverage
    } else {
        1.0
    };
    profit_pct * leverage
}

/// 时间阶梯累计止盈目标：取所有 `分钟 <= 当前持仓` 档位里最大的时间档。
pub(crate) fn roi_target(table: &[(f64, f64)], minutes: f64) -> Option<f64> {
    table
        .iter()
        .filter(|(at, _)| minutes >= *at)
        .max_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, pct)| *pct)
}

fn hit(direction: f64, mark: f64, level: f64, is_stop: bool) -> bool {
    if direction > 0.0 {
        if is_stop {
            mark <= level
        } else {
            mark >= level
        }
    } else if is_stop {
        mark >= level
    } else {
        mark <= level
    }
}

/// 浮盈相当于多少个初始风险。初始止损缺失时返回 0，不能拿 0 当止损算出假 R。
fn partial_tp_r(side: &str, entry: f64, initial_sl: f64, mark: f64) -> f64 {
    if initial_sl <= 0.0 || entry <= 0.0 {
        return 0.0;
    }
    let risk = (entry - initial_sl).abs();
    if risk <= 0.0 {
        return 0.0;
    }
    let direction = if side == "long" { 1.0 } else { -1.0 };
    (mark - entry) * direction / risk
}

/// 部分止盈的下单量：按步进取整，取整后低于最小量就返回 0，避免发出必被拒的单。
pub(crate) fn partial_close_qty(qty: f64, ratio: f64, step: f64, min_qty: f64) -> f64 {
    if qty <= 0.0 || ratio <= 0.0 {
        return 0.0;
    }
    let mut raw = qty * ratio;
    if step > 0.0 {
        raw = (raw / step + 1e-12).floor() * step;
    }
    if raw <= 0.0 || raw < min_qty - 1e-12 {
        return 0.0;
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_pos() -> ManagedPosition {
        ManagedPosition {
            side: "long".to_string(),
            entry_price: 100.0,
            mark_price: 100.0,
            peak_price: 100.0,
            sl_price: 98.0,
            initial_sl: 98.0,
            tp_price: 106.0,
            qty: 1.0,
            partial_taken: false,
            score: 0.0,
            age_sec: 0,
            leverage: 10.0,
            held_minutes: 0.0,
        }
    }

    fn cfg() -> ManageConfig {
        ManageConfig {
            partial_tp_at_r: 2.0,
            partial_tp_ratio: 0.5,
            trailing_pct: 1.0,
            trailing_arm_r: 1.5,
            exit_threshold: 0.6,
            breakeven_at_r: 1.0,
            stale_exit_hours: 0.0,
            stale_min_r: 1.0,
            max_hold_hours: 0.0,
            roi_min_r: 0.0,
            roi_table: Vec::new(),
            adl_reduce_score_pct: 0.0,
            adl_reduce_ratio: 0.25,
            qty_step: 0.001,
            min_qty: 0.001,
        }
    }

    #[test]
    fn trailing_stop_does_not_arm_before_profit_reaches_threshold() {
        let mut pos = long_pos();
        // 最高只到过 100.5（0.25R），现价回撤 1%：未达激活门槛，不能被移动止损扫掉
        pos.peak_price = 100.5;
        pos.mark_price = 99.4;
        assert_eq!(
            manage(&pos, &cfg()),
            ManageAction::Hold,
            "未激活的移动止损会在硬止损前被噪声扫掉"
        );
    }

    #[test]
    fn trailing_stop_uses_price_pullback_not_leverage() {
        let mut pos = long_pos();
        pos.peak_price = 110.0;
        pos.tp_price = 0.0; // 排除持仓自身止盈先命中
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.breakeven_at_r = 0.0;
        config.trailing_pct = 1.0;
        config.trailing_arm_r = 0.0;

        // 价格回撤 0.45%：未到 1% 阈值，高杠杆也不能把它放大成离场信号。
        pos.mark_price = 109.5;
        assert_eq!(manage(&pos, &config), ManageAction::Hold);

        // 价格回撤 1%：触发移动止损；仍在成本上方，归为锁盈。
        pos.mark_price = 108.9;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::TrailingStopLockProfit.as_str().to_string()
            }
        );
    }

    #[test]
    fn trailing_stop_below_entry_keeps_normal_reason() {
        let mut pos = long_pos();
        pos.peak_price = 101.0;
        pos.mark_price = 99.4; // 从峰值回撤约 1.6%，且低于开仓价
        pos.tp_price = 0.0;
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.breakeven_at_r = 0.0;
        config.trailing_pct = 1.0;
        config.trailing_arm_r = 0.0;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::TrailingStop.as_str().to_string()
            }
        );
    }

    #[test]
    fn trailing_arm_uses_initial_risk_after_breakeven() {
        let mut pos = long_pos();
        pos.tp_price = 0.0;
        pos.sl_price = 100.04; // 止损已上移到保本
        pos.peak_price = 101.8; // 0.9R（初始风险 2.0）
        pos.mark_price = 101.0;
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.breakeven_at_r = 0.0;
        config.trailing_pct = 0.8;
        config.trailing_arm_r = 1.0;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Hold,
            "保本后仍必须按初始风险算 R，0.9R 不能激活移动止损"
        );

        pos.peak_price = 102.2; // 1.1R
        pos.mark_price = 101.3; // 从峰值回撤约 0.88%
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::TrailingStopLockProfit.as_str().to_string()
            }
        );
    }

    #[test]
    fn partial_take_profit_uses_initial_risk_and_floors_to_step() {
        let mut pos = long_pos();
        pos.mark_price = 104.0; // 初始风险 2，浮盈 4，正好 2R
        pos.sl_price = 103.0; // 止损已上移，但 R 仍按初始止损算
        match manage(&pos, &cfg()) {
            ManageAction::PartialTakeProfit { qty } => assert!((qty - 0.5).abs() < 1e-9),
            other => panic!("应部分止盈，得到 {other:?}"),
        }

        let mut tiny = cfg();
        tiny.min_qty = 0.6;
        assert_eq!(
            manage(&pos, &tiny),
            ManageAction::Hold,
            "取整后低于最小量必须跳过，不能发必被拒的单"
        );
    }

    #[test]
    fn breakeven_move_only_tightens_the_stop() {
        let mut pos = long_pos();
        pos.mark_price = 102.5; // 浮盈 1.25R，超过保本门槛 1R
        pos.partial_taken = true; // 部分止盈已做过，本轮只看保本
        match manage(&pos, &cfg()) {
            ManageAction::MoveToBreakeven { new_sl } => assert!(
                new_sl > 100.0 && new_sl > pos.sl_price,
                "保本价应高于成本且收紧止损"
            ),
            other => panic!("应上移到保本，得到 {other:?}"),
        }

        pos.sl_price = 100.5; // 止损已经比保本价更紧
        assert_eq!(
            manage(&pos, &cfg()),
            ManageAction::Hold,
            "保本上移只能收紧止损，不能放宽"
        );
    }

    #[test]
    fn short_stop_loss_triggers_when_price_rises_through_it() {
        let mut pos = long_pos();
        pos.side = "short".to_string();
        pos.sl_price = 103.0;
        pos.mark_price = 103.5;
        assert_eq!(
            manage(&pos, &cfg()),
            ManageAction::Close {
                reason: ExitReason::StopLoss.as_str().to_string()
            }
        );
    }

    #[test]
    fn signal_flip_uses_the_fresh_score_not_the_entry_score() {
        let mut pos = long_pos();
        pos.score = -0.8; // 当轮重算后方向分翻到空头
        assert_eq!(
            manage(&pos, &cfg()),
            ManageAction::Close {
                reason: ExitReason::SignalFlip.as_str().to_string()
            }
        );

        pos.score = 0.9; // 开仓时的分数一直是正的，不会触发反转
        assert_eq!(manage(&pos, &cfg()), ManageAction::Hold);
    }

    #[test]
    fn max_hold_hours_closes_positions_that_outlive_the_limit() {
        let mut pos = long_pos();
        pos.age_sec = 13 * 3600;
        let mut config = cfg();
        config.max_hold_hours = 12.0;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::Timeout.as_str().to_string()
            },
            "超过最大持仓时长仍未止盈止损时必须市价离场"
        );

        pos.age_sec = 11 * 3600;
        assert_eq!(manage(&pos, &config), ManageAction::Hold);

        config.max_hold_hours = 0.0;
        pos.age_sec = 48 * 3600;
        assert_eq!(manage(&pos, &config), ManageAction::Hold, "0 表示关闭");
    }

    #[test]
    fn take_profit_still_wins_at_the_timeout_boundary() {
        let mut pos = long_pos();
        pos.age_sec = 13 * 3600;
        pos.mark_price = 106.0;
        let mut config = cfg();
        config.max_hold_hours = 12.0;
        config.partial_tp_at_r = 0.0;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::TakeProfit.as_str().to_string()
            },
            "同一轮同时满足止盈与超时时，止盈优先，避免把到手的利润按市价回吐"
        );
    }

    #[test]
    fn stale_position_moves_to_breakeven_only_when_slightly_profitable() {
        let mut pos = long_pos();
        pos.age_sec = 8 * 3600;
        pos.mark_price = 101.0; // 0.5R：超过 8h 但未到 1R
        let mut config = cfg();
        config.stale_exit_hours = 8.0;
        match manage(&pos, &config) {
            ManageAction::MoveToBreakeven { new_sl } => {
                assert!(new_sl > pos.entry_price, "应收到成本价上方")
            }
            other => panic!("应触发时间止损收紧，得到 {other:?}"),
        }
    }

    #[test]
    fn stale_underwater_position_is_not_force_closed() {
        let mut pos = long_pos();
        pos.age_sec = 8 * 3600;
        pos.mark_price = 99.0; // -0.5R：水下时不把止损放到市价上方
        let mut config = cfg();
        config.stale_exit_hours = 8.0;
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Hold,
            "水下仓位收紧到保本会变成立即市价平仓，与不直接全平的建议冲突"
        );
    }

    #[test]
    fn partial_take_profit_at_one_r_uses_half_ratio() {
        let mut pos = long_pos();
        pos.mark_price = 102.0;
        let mut config = cfg();
        config.partial_tp_at_r = 1.0;
        match manage(&pos, &config) {
            ManageAction::PartialTakeProfit { qty } => assert!((qty - 0.5).abs() < 1e-9),
            other => panic!("expected partial tp, got {other:?}"),
        }
    }

    #[test]
    fn time_ladder_closes_when_roi_reaches_threshold() {
        let mut pos = long_pos();
        pos.sl_price = 95.0;
        pos.initial_sl = 95.0;
        pos.tp_price = 0.0;
        pos.mark_price = 100.5; // 价格 +0.5% × 10x = 保证金 +5%
        pos.held_minutes = 31.0;
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.trailing_pct = 0.0;
        config.breakeven_at_r = 0.0;
        config.roi_table = vec![
            (0.0, 0.8),
            (15.0, 0.6),
            (30.0, 0.45),
            (60.0, 0.3),
            (120.0, 0.2),
        ];
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::RoiTarget.as_str().to_string()
            }
        );
    }

    #[test]
    fn time_ladder_holds_below_threshold() {
        let mut pos = long_pos();
        pos.sl_price = 95.0;
        pos.initial_sl = 95.0;
        pos.tp_price = 0.0;
        pos.mark_price = 100.05; // 保证金 +0.5%，低于 0.8% 档位
        pos.held_minutes = 10.0;
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.trailing_pct = 0.0;
        config.breakeven_at_r = 0.0;
        config.roi_table = vec![(0.0, 0.8), (15.0, 0.6), (30.0, 0.45)];
        assert_eq!(manage(&pos, &config), ManageAction::Hold);
    }

    #[test]
    fn roi_min_r_gates_the_time_ladder() {
        let mut pos = long_pos();
        pos.sl_price = 0.0;
        pos.initial_sl = 98.0;
        pos.tp_price = 0.0;
        pos.held_minutes = 31.0;
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.trailing_pct = 0.0;
        config.breakeven_at_r = 0.0;
        config.roi_table = vec![(0.0, 0.3)];
        config.roi_min_r = 1.0;

        pos.mark_price = 101.6; // 0.8R：ROI 已超 0.3%，但 R 门槛未到
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Hold,
            "r < roi_min_r 时不得触发时间阶梯止盈"
        );

        pos.mark_price = 102.0; // 1.0R
        assert_eq!(
            manage(&pos, &config),
            ManageAction::Close {
                reason: ExitReason::RoiTarget.as_str().to_string()
            },
            "r >= roi_min_r 后按 roi_table 执行"
        );
    }

    #[test]
    fn adl_priority_uses_positive_profit_times_leverage() {
        let mut pos = long_pos();
        pos.mark_price = 105.0;
        pos.leverage = 10.0;
        assert!((adl_priority_score_pct(&pos) - 50.0).abs() < 1e-9);
        pos.mark_price = 95.0;
        assert_eq!(adl_priority_score_pct(&pos), 0.0);
        let mut short = long_pos();
        short.side = "short".into();
        short.mark_price = 95.0;
        short.leverage = 8.0;
        assert!((adl_priority_score_pct(&short) - 40.0).abs() < 1e-9);
        short.mark_price = 105.0;
        assert_eq!(adl_priority_score_pct(&short), 0.0);
    }

    #[test]
    fn adl_reduce_triggers_above_threshold_and_respects_ratio() {
        let mut config = cfg();
        config.partial_tp_at_r = 0.0;
        config.breakeven_at_r = 0.0;
        config.trailing_pct = 0.0;
        config.adl_reduce_score_pct = 50.0;
        config.adl_reduce_ratio = 0.25;
        let mut pos = long_pos();
        pos.mark_price = 105.0; // 5% × 10x = 50%
        pos.tp_price = 0.0;
        match manage(&pos, &config) {
            ManageAction::AdlReduce { qty } => assert!((qty - 0.25).abs() < 1e-9),
            other => panic!("应触发 ADL 减仓，实际 {other:?}"),
        }
        pos.mark_price = 104.9;
        assert_eq!(manage(&pos, &config), ManageAction::Hold);
        config.adl_reduce_score_pct = 0.0;
        pos.mark_price = 110.0;
        assert_eq!(manage(&pos, &config), ManageAction::Hold);
    }

    #[test]
    fn roi_target_picks_the_latest_time_threshold() {
        let table = [(0.0, 0.8), (15.0, 0.6), (30.0, 0.45)];
        assert_eq!(roi_target(&table, 0.0), Some(0.8));
        assert_eq!(roi_target(&table, 20.0), Some(0.6));
        assert_eq!(roi_target(&table, 31.0), Some(0.45));
        assert_eq!(roi_target(&[], 31.0), None);
    }
}
