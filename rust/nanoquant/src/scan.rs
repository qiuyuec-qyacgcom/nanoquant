//! 扫描选标的。与 legacy 内核（已退役） `risk_gate_reason` / `candidate_strength` 一致。
//!
//! 风险闸门与方向无关：它只拦坏数据、波动率越界、没量和没深度的标的。
//! 方向判定是策略观点，不能拿它当「要不要送给 AI 看」的门槛，
//! 否则量化一给出 flat，AI 就永远不被调用。
//! 每轮送给 AI 的额度有限，候选按「离触发有多近」排序取前几个，
//! 而不是按扫描到的顺序，否则额度常年被最没机会的标的占掉。

/// 已退役策略参数的内部默认值：闸门仍生效，但不再暴露到配置页。
pub const ATR_PCT_MIN: f64 = 0.05;
pub const ATR_PCT_MAX: f64 = 4.0;
pub const VOLUME_RATIO_MIN: f64 = 0.8;
pub const MIN_24H_QUOTE_VOLUME: f64 = 3_000_000.0;
pub const SPREAD_BPS_MAX: f64 = 8.0;
pub const FUNDING_VETO_BPS: f64 = 5.0;

/// 一个标的本轮的特征，只保留筛选要看的字段。
pub struct Candidate {
    pub symbol: String,
    pub data_ok: bool,
    pub atr_pct: f64,
    pub vol_ratio: f64,
    pub quote_volume: f64,
    /// 盘口点差（bp）。
    pub spread_bps: f64,
    /// 当期资金费率（小数，0.001 = 10bps）。
    pub funding_rate: f64,
    /// 方向分的绝对值。均值回归模式下改传 |z|。
    pub strength: f64,
    /// 融合策略的预览方向，仅用于审计与排序，不参与下单决策。
    pub preview_side: Option<&'static str>,
}

/// 筛选门槛。
pub struct ScanGates {
    pub atr_pct_min: f64,
    pub atr_pct_max: f64,
    pub volume_ratio_min: f64,
    pub min_24h_quote_volume: f64,
    /// 盘口点差上限（bp）。
    pub spread_bps_max: f64,
    /// 资金费率否决阈值（bp）。费率绝对值超过它且方向不利时拒绝开仓；0 表示关闭。
    pub funding_veto_bps: f64,
}

/// 风险闸门。返回拒绝原因，空串表示可交易。
pub fn risk_gate(c: &Candidate, g: &ScanGates) -> String {
    if !c.data_ok {
        return "行情数据不完整".to_string();
    }
    if c.atr_pct < g.atr_pct_min {
        return format!("波动率过低 {:.3}% < {}%", c.atr_pct, g.atr_pct_min);
    }
    if c.atr_pct > g.atr_pct_max {
        return format!("波动率过高 {:.3}% > {}%", c.atr_pct, g.atr_pct_max);
    }
    if c.vol_ratio < g.volume_ratio_min {
        return format!("量能不足 {:.2} < {}", c.vol_ratio, g.volume_ratio_min);
    }
    if g.funding_veto_bps > 0.0 && c.funding_rate.abs() * 10000.0 > g.funding_veto_bps {
        let adverse = match c.preview_side {
            Some("long") => c.funding_rate > 0.0,
            Some("short") => c.funding_rate < 0.0,
            _ => false,
        };
        if adverse {
            return format!("资金费率不利 {:.2}bps", c.funding_rate * 10000.0);
        }
    }
    if c.quote_volume < g.min_24h_quote_volume {
        return "24h 成交额偏低".to_string();
    }
    if c.spread_bps > g.spread_bps_max {
        return format!(
            "盘口点差过大 {:.2}bp > {}bp",
            c.spread_bps, g.spread_bps_max
        );
    }
    String::new()
}

/// 开仓语境：只使用入场时已知的 24h 区间位置与趋势，不引入未来数据。
pub struct EntryContext<'a> {
    pub side: &'a str,
    pub prior_24h_trend_pct: f64,
    pub range_pos_24h: f64,
    pub is_tradfi: bool,
    /// 最近 4h 持仓量变化（%）；None 表示数据不可用。
    pub oi_change_4h_pct: Option<f64>,
    /// 大户多空持仓比在最近窗口的分位（0-1）；None 表示数据不可用。
    pub top_position_ratio_pct: Option<f64>,
}

/// 开仓语境门禁配置。
pub struct EntryGuardCfg {
    /// 是否允许股票/商品类永续开仓；false 时只保留加密标的。
    pub tradfi_entry_enabled: bool,
    /// 0=关闭；|24h 涨跌| 达到该值即拒绝，避免在极端行情末端追单。
    pub extreme_move_pct: f64,
    pub chase_guard_enabled: bool,
    /// 前 24h 区间位置达到该值视为高位。
    pub chase_range_pos: f64,
    /// 前 24h 涨幅达到该值视为追高语境。
    pub chase_trend_pct: f64,
    /// OI 4h 暴增门禁：持仓量快速堆积往往对应拥挤交易。
    pub oi_surge_guard_enabled: bool,
    pub oi_surge_4h_pct: f64,
    /// 大户持仓比极端值门禁：空头看两端，多头只看高位拥挤。
    pub top_ratio_guard_enabled: bool,
    pub top_ratio_short_low_pct: f64,
    pub top_ratio_short_high_pct: f64,
    pub top_ratio_long_high_pct: f64,
}

/// 开仓语境门禁：TradFi 暂停 → 极端涨跌 → 高位追多 → OI 4h 暴增 → 大户持仓比极端。
/// 返回拒绝原因，空表示放行。
pub fn entry_context_veto(ctx: &EntryContext<'_>, cfg: &EntryGuardCfg) -> Option<String> {
    if ctx.is_tradfi && !cfg.tradfi_entry_enabled {
        return Some("TradFi 标的暂停开仓（股票/商品类永续）".to_string());
    }
    if !ctx.prior_24h_trend_pct.is_finite() || !ctx.range_pos_24h.is_finite() {
        // 语境数值不可用（行情脏数据）时必须拒单：原来的 `return None` 会把极端涨跌、
        // 高位追多、OI 暴增、大户持仓比四道门禁一起跳过，等于静默放行。
        return Some("24h 区间位置或涨跌不可用，无法判定开仓语境".to_string());
    }
    if cfg.extreme_move_pct > 0.0 && ctx.prior_24h_trend_pct.abs() >= cfg.extreme_move_pct {
        return Some(format!(
            "24h 涨跌 {:.1}% 达到极端阈值 {:.1}%，暂停追单",
            ctx.prior_24h_trend_pct, cfg.extreme_move_pct
        ));
    }
    if cfg.chase_guard_enabled
        && ctx.side == "long"
        && ctx.range_pos_24h >= cfg.chase_range_pos
        && ctx.prior_24h_trend_pct >= cfg.chase_trend_pct
    {
        return Some(format!(
            "高位追多：24h 区间位置 {:.2} ≥ {:.2} 且 24h 涨幅 {:.1}% ≥ {:.1}%",
            ctx.range_pos_24h, cfg.chase_range_pos, ctx.prior_24h_trend_pct, cfg.chase_trend_pct
        ));
    }
    if cfg.oi_surge_guard_enabled {
        if let Some(oi) = ctx.oi_change_4h_pct.filter(|value| value.is_finite()) {
            if cfg.oi_surge_4h_pct > 0.0 && oi >= cfg.oi_surge_4h_pct {
                return Some(format!(
                    "OI 4h 暴增 {:.1}% ≥ {:.1}%，拥挤风险",
                    oi, cfg.oi_surge_4h_pct
                ));
            }
        }
    }
    if cfg.top_ratio_guard_enabled {
        if let Some(pct) = ctx.top_position_ratio_pct.filter(|value| value.is_finite()) {
            let extreme = if ctx.side == "short" {
                pct <= cfg.top_ratio_short_low_pct || pct >= cfg.top_ratio_short_high_pct
            } else {
                pct >= cfg.top_ratio_long_high_pct
            };
            if extreme {
                return Some(format!(
                    "大户持仓比极端：分位 {:.0}%{}",
                    pct * 100.0,
                    if ctx.side == "short" {
                        "，空头拥挤"
                    } else {
                        "，多头拥挤"
                    }
                ));
            }
        }
    }
    None
}

/// 过闸门的候选按强度降序取前 `budget` 个。
pub fn select<'a>(candidates: &'a [Candidate], g: &ScanGates, budget: usize) -> Vec<&'a Candidate> {
    let mut passed: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| risk_gate(c, g).is_empty())
        .collect();
    passed.sort_by(|a, b| {
        b.strength
            .partial_cmp(&a.strength)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    passed.truncate(budget);
    passed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gates() -> ScanGates {
        crate::test_support::scan_gates(0.3, 5.0, 0.8, 3e6, 8.0, 5.0)
    }

    fn candidate(symbol: &str, atr: f64, vol: f64, quote: f64, strength: f64) -> Candidate {
        Candidate {
            symbol: symbol.to_string(),
            data_ok: true,
            atr_pct: atr,
            vol_ratio: vol,
            quote_volume: quote,
            spread_bps: 2.0,
            funding_rate: 0.0,
            strength,
            preview_side: None,
        }
    }

    #[test]
    fn risk_gate_rejects_bad_data_and_out_of_range_volatility() {
        let mut dead = candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.4);
        dead.data_ok = false;
        assert_eq!(risk_gate(&dead, &gates()), "行情数据不完整");

        let quiet = candidate("ETHUSDT", 0.1, 1.0, 1e8, 0.4);
        assert!(risk_gate(&quiet, &gates()).contains("波动率过低"));

        let wild = candidate("SOLUSDT", 9.0, 1.0, 1e8, 0.4);
        assert!(risk_gate(&wild, &gates()).contains("波动率过高"));

        let thin = candidate("XRPUSDT", 1.0, 0.2, 1e8, 0.4);
        assert!(risk_gate(&thin, &gates()).contains("量能不足"));

        let mut wide = candidate("ADAUSDT", 1.0, 1.0, 1e8, 0.4);
        wide.spread_bps = 9.0;
        assert!(risk_gate(&wide, &gates()).contains("盘口点差过大"));
    }

    #[test]
    fn budget_goes_to_the_closest_setups_not_scan_order() {
        let rows = vec![
            candidate("AAAUSDT", 1.0, 1.0, 1e8, 0.1),
            candidate("BBBUSDT", 1.0, 1.0, 1e8, 0.45),
            candidate("CCCUSDT", 0.05, 1.0, 1e8, 0.9), // 最强但波动率不达标，应被剔除
            candidate("DDDUSDT", 1.0, 1.0, 1e8, 0.3),
        ];
        let picked: Vec<&str> = select(&rows, &gates(), 2)
            .iter()
            .map(|c| c.symbol.as_str())
            .collect();
        assert_eq!(
            picked,
            ["BBBUSDT", "DDDUSDT"],
            "额度应给离触发最近的，而不是扫描顺序靠前的"
        );
    }

    #[test]
    fn funding_rate_veto_blocks_expensive_long() {
        let mut c = candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.9);
        c.preview_side = Some("long");
        c.funding_rate = 0.001;
        assert!(
            risk_gate(&c, &gates()).contains("资金费率不利"),
            "正费率 10bps 超过 5bps 阈值，禁止开多"
        );
    }

    #[test]
    fn funding_rate_veto_blocks_expensive_short() {
        let mut c = candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.9);
        c.preview_side = Some("short");
        c.funding_rate = -0.001;
        assert!(
            risk_gate(&c, &gates()).contains("资金费率不利"),
            "负费率 -10bps 超过 5bps 阈值，禁止开空"
        );
    }

    #[test]
    fn funding_rate_veto_ignores_reverse_side() {
        let mut c = candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.9);
        c.preview_side = Some("long");
        c.funding_rate = -0.001;
        assert_eq!(
            risk_gate(&c, &gates()),
            "",
            "负费率对空头不利、对多头有利，不能拦做多"
        );
    }

    #[test]
    fn funding_veto_zero_disables_filter() {
        let mut g = gates();
        g.funding_veto_bps = 0.0;
        let mut c = candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.9);
        c.preview_side = Some("long");
        c.funding_rate = 0.01;
        assert_eq!(risk_gate(&c, &g), "", "阈值 0 表示关闭资金费率否决");
    }

    fn guard_cfg() -> EntryGuardCfg {
        EntryGuardCfg {
            tradfi_entry_enabled: false,
            extreme_move_pct: 15.0,
            chase_guard_enabled: true,
            chase_range_pos: 0.75,
            chase_trend_pct: 5.0,
            oi_surge_guard_enabled: true,
            oi_surge_4h_pct: 20.0,
            top_ratio_guard_enabled: true,
            top_ratio_short_low_pct: 0.10,
            top_ratio_short_high_pct: 0.85,
            top_ratio_long_high_pct: 0.90,
        }
    }

    fn context<'a>(side: &'a str, trend: f64, range: f64, tradfi: bool) -> EntryContext<'a> {
        EntryContext {
            side,
            prior_24h_trend_pct: trend,
            range_pos_24h: range,
            is_tradfi: tradfi,
            oi_change_4h_pct: None,
            top_position_ratio_pct: None,
        }
    }

    fn with_indicators<'a>(
        mut ctx: EntryContext<'a>,
        oi: Option<f64>,
        top: Option<f64>,
    ) -> EntryContext<'a> {
        ctx.oi_change_4h_pct = oi;
        ctx.top_position_ratio_pct = top;
        ctx
    }

    #[test]
    fn tradfi_is_paused_unless_explicitly_enabled() {
        let ctx = context("long", 1.0, 0.5, true);
        assert!(entry_context_veto(&ctx, &guard_cfg())
            .unwrap()
            .contains("TradFi"));
        let mut cfg = guard_cfg();
        cfg.tradfi_entry_enabled = true;
        assert_eq!(entry_context_veto(&ctx, &cfg), None);
    }

    #[test]
    fn extreme_24h_move_is_rejected_for_both_sides() {
        for side in ["long", "short"] {
            for trend in [15.0, -15.0, 25.0] {
                assert!(
                    entry_context_veto(&context(side, trend, 0.5, false), &guard_cfg())
                        .unwrap()
                        .contains("极端阈值"),
                    "{side} {trend} 应被极端行情门禁拒绝"
                );
            }
        }
        assert_eq!(
            entry_context_veto(&context("long", 14.9, 0.5, false), &guard_cfg()),
            None
        );
        let mut cfg = guard_cfg();
        cfg.extreme_move_pct = 0.0;
        assert_eq!(
            entry_context_veto(&context("long", 50.0, 0.5, false), &cfg),
            None,
            "阈值 0 表示关闭极端行情门禁"
        );
    }

    #[test]
    fn high_range_long_after_a_pump_is_rejected() {
        assert!(
            entry_context_veto(&context("long", 6.0, 0.8, false), &guard_cfg())
                .unwrap()
                .contains("高位追多")
        );
        // 区间位置不足 / 涨幅不足 / 空头方向都不属于该规则。
        assert_eq!(
            entry_context_veto(&context("long", 6.0, 0.7, false), &guard_cfg()),
            None
        );
        assert_eq!(
            entry_context_veto(&context("long", 4.0, 0.9, false), &guard_cfg()),
            None
        );
        assert_eq!(
            entry_context_veto(&context("short", 6.0, 0.9, false), &guard_cfg()),
            None
        );
        let mut cfg = guard_cfg();
        cfg.chase_guard_enabled = false;
        assert_eq!(
            entry_context_veto(&context("long", 6.0, 0.9, false), &cfg),
            None,
            "开关关闭时高位追多规则不生效"
        );
    }

    #[test]
    fn non_finite_context_is_rejected_instead_of_skipping_every_gate() {
        // 语境数值不可用时必须拒单：放行等于把极端涨跌、高位追多、OI 暴增、大户持仓比四道门禁一起跳过。
        for ctx in [
            context("long", f64::NAN, 0.9, false),
            context("long", 20.0, f64::NAN, false),
        ] {
            let veto = entry_context_veto(&ctx, &guard_cfg()).expect("非有限语境必须拒单");
            assert!(veto.contains("不可用"), "{veto}");
        }
    }

    #[test]
    fn oi_surge_rejects_both_sides_at_the_threshold() {
        for side in ["long", "short"] {
            let ctx = with_indicators(context(side, 1.0, 0.5, false), Some(20.0), None);
            assert!(
                entry_context_veto(&ctx, &guard_cfg())
                    .unwrap()
                    .contains("OI 4h 暴增"),
                "{side} 在 OI 4h 暴增 20% 时应被拒绝"
            );
        }
        let ctx = with_indicators(context("long", 1.0, 0.5, false), Some(19.9), None);
        assert_eq!(entry_context_veto(&ctx, &guard_cfg()), None);
        let ctx = with_indicators(context("long", 1.0, 0.5, false), None, None);
        assert_eq!(
            entry_context_veto(&ctx, &guard_cfg()),
            None,
            "数据缺失必须放行"
        );
        let mut cfg = guard_cfg();
        cfg.oi_surge_guard_enabled = false;
        let ctx = with_indicators(context("long", 1.0, 0.5, false), Some(50.0), None);
        assert_eq!(entry_context_veto(&ctx, &cfg), None);
        cfg.oi_surge_guard_enabled = true;
        cfg.oi_surge_4h_pct = 0.0;
        assert_eq!(entry_context_veto(&ctx, &cfg), None, "阈值 0 表示关闭");
    }

    #[test]
    fn top_position_ratio_extremes_reject_the_evidence_backed_sides() {
        // 空头：大户极端看多或极端看空都亏，两端都拒绝。
        for pct in [0.05, 0.90] {
            let ctx = with_indicators(context("short", 1.0, 0.5, false), None, Some(pct));
            assert!(
                entry_context_veto(&ctx, &guard_cfg())
                    .unwrap()
                    .contains("大户持仓比极端"),
                "空头在分位 {pct} 应被拒绝"
            );
        }
        // 空头中段放行。
        let ctx = with_indicators(context("short", 1.0, 0.5, false), None, Some(0.5));
        assert_eq!(entry_context_veto(&ctx, &guard_cfg()), None);
        // 多头只拒绝高位拥挤，低位极端不拦。
        let ctx = with_indicators(context("long", 1.0, 0.5, false), None, Some(0.95));
        assert!(entry_context_veto(&ctx, &guard_cfg())
            .unwrap()
            .contains("多头拥挤"));
        let ctx = with_indicators(context("long", 1.0, 0.5, false), None, Some(0.05));
        assert_eq!(entry_context_veto(&ctx, &guard_cfg()), None);
        // 数据缺失或开关关闭时放行。
        let ctx = with_indicators(context("short", 1.0, 0.5, false), None, None);
        assert_eq!(entry_context_veto(&ctx, &guard_cfg()), None);
        let mut cfg = guard_cfg();
        cfg.top_ratio_guard_enabled = false;
        let ctx = with_indicators(context("short", 1.0, 0.5, false), None, Some(0.05));
        assert_eq!(entry_context_veto(&ctx, &cfg), None);
    }

    #[test]
    fn thin_market_is_rejected_and_zero_budget_sends_nothing() {
        let illiquid = candidate("DOGEUSDT", 1.0, 1.0, 2e6, 0.9);
        assert_eq!(risk_gate(&illiquid, &gates()), "24h 成交额偏低");

        let rows = vec![candidate("BTCUSDT", 1.0, 1.0, 1e8, 0.9)];
        assert!(
            select(&rows, &gates(), 0).is_empty(),
            "额度为 0 表示本轮不送 AI"
        );
    }
}
