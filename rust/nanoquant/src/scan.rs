//! 扫描选标的。与 legacy 内核（已退役） `risk_gate_reason` / `candidate_strength` 一致。
//!
//! 风险闸门与方向无关：它只拦坏数据、成交额不足和点差过大的标的。
//! 方向判定是策略观点，不能拿它当「要不要送给 AI 看」的门槛，
//! 否则量化一给出 flat，AI 就永远不被调用。
//! 每轮送给 AI 的额度有限，候选按「离触发有多近」排序取前几个，
//! 而不是按扫描到的顺序，否则额度常年被最没机会的标的占掉。

/// 已退役策略参数的内部默认值：闸门仍生效，但不再暴露到配置页。
pub const MIN_24H_QUOTE_VOLUME: f64 = 3_000_000.0;
pub const SPREAD_PCT_MAX: f64 = 0.08;

/// 一个标的本轮的特征，只保留筛选要看的字段。
pub struct Candidate {
    pub symbol: String,
    pub data_ok: bool,
    pub atr_pct: f64,
    pub vol_ratio: f64,
    pub quote_volume: f64,
    /// 盘口点差（%）。
    pub spread_pct: f64,
    /// 方向分的绝对值。均值回归模式下改传 |z|。
    pub strength: f64,
    /// 融合策略的预览方向，仅用于审计与排序，不参与下单决策。
    pub preview_side: Option<&'static str>,
}

/// 筛选门槛：只保留最低 24h 成交额与盘口点差上限两项。
/// 波动率区间、量比、资金费否决已整体移除（不再作为行情准入闸门）。
pub struct ScanGates {
    pub min_24h_quote_volume: f64,
    /// 盘口点差上限（%）。
    pub spread_pct_max: f64,
}

/// 风险闸门。返回拒绝原因，空串表示可交易。
pub fn risk_gate(c: &Candidate, g: &ScanGates) -> String {
    if !c.data_ok {
        return "行情数据不完整".to_string();
    }
    if c.quote_volume < g.min_24h_quote_volume {
        return "24h 成交额偏低".to_string();
    }
    if c.spread_pct > g.spread_pct_max {
        return format!("盘口点差过大 {:.4}% > {}%", c.spread_pct, g.spread_pct_max);
    }
    String::new()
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
        crate::test_support::scan_gates(3e6, 0.08)
    }

    fn candidate(symbol: &str, quote: f64, strength: f64) -> Candidate {
        Candidate {
            symbol: symbol.to_string(),
            data_ok: true,
            atr_pct: 1.0,
            vol_ratio: 1.0,
            quote_volume: quote,
            spread_pct: 0.02,
            strength,
            preview_side: None,
        }
    }

    #[test]
    fn risk_gate_rejects_bad_data_thin_volume_and_wide_spread() {
        let mut dead = candidate("BTCUSDT", 1e8, 0.4);
        dead.data_ok = false;
        assert_eq!(risk_gate(&dead, &gates()), "行情数据不完整");

        let thin = candidate("XRPUSDT", 1e5, 0.4);
        assert_eq!(risk_gate(&thin, &gates()), "24h 成交额偏低");

        let mut wide = candidate("ADAUSDT", 1e8, 0.4);
        wide.spread_pct = 0.09;
        assert!(risk_gate(&wide, &gates()).contains("盘口点差过大"));
    }

    #[test]
    fn removed_gates_no_longer_block_entries() {
        // 波动率、量比、资金费已从行情准入闸门整体移除：极端值也不能拦单。
        let mut quiet = candidate("ETHUSDT", 1e8, 0.4);
        quiet.atr_pct = 0.0;
        quiet.vol_ratio = 0.0;
        quiet.preview_side = Some("long");
        assert_eq!(risk_gate(&quiet, &gates()), "");
    }

    #[test]
    fn budget_goes_to_the_closest_setups_not_scan_order() {
        let rows = vec![
            candidate("AAAUSDT", 1e8, 0.1),
            candidate("BBBUSDT", 1e8, 0.45),
            candidate("CCCUSDT", 1e5, 0.9), // 最强但成交额不达标，应被剔除
            candidate("DDDUSDT", 1e8, 0.3),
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
}
