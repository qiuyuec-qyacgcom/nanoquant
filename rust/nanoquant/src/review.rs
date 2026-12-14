#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewAction {
    Agree,

    Reject,
}

/// 一次 AI 复核的分段耗时（毫秒）。
/// `wall_ms` 由 runtime 在复核返回后补齐；`provider_ms` 来自供应商 HTTP 耗时，
/// `parse_ms` 来自解析响应文本的耗时。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AiLatency {
    pub provider_ms: Option<i64>,
    pub parse_ms: Option<i64>,
    pub wall_ms: Option<i64>,
}

impl AiLatency {
    /// 排队耗时 = 总耗时 - 供应商耗时 - 解析耗时，下限 0。
    pub fn queue_ms(&self) -> Option<i64> {
        let wall = self.wall_ms?;
        Some((wall - self.provider_ms.unwrap_or(0) - self.parse_ms.unwrap_or(0)).max(0))
    }
}

/// AI 复核默认只能同意/否决/降仓与补充审计信息；方向与保证金始终来自量化提案。
/// 只有震荡市允许 AI 下调杠杆并用 ATR 倍数覆盖止损止盈，且由引擎做最终合理性校验。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReviewDecision {
    pub action: ReviewAction,
    pub reason: String,
    /// AI 给出的最终开仓方向；None 表示沿用提案方向。
    pub side: Option<String>,

    /// AI 给出的失效价（ip）；用于持仓失效平仓。
    pub invalidation_price: Option<f64>,
    /// AI 估计的有效 K 线根数（vb）。
    pub valid_bars: Option<i64>,
    /// AI 自评的数据质量分（dq）。
    pub data_quality: Option<f64>,
    /// AI 估计的盈亏比（rr）。
    pub rr_target: Option<f64>,
    /// AI 建议的入场价（ep）。
    pub entry_price: Option<f64>,
    /// AI 给出的失效条件文本（inv）。
    pub invalidation_text: Option<String>,
    /// AI 给出的风险提示文本（risk）。
    pub risk_text: Option<String>,
    /// 下单数量缩放系数（0~1）；None 表示不缩放。
    pub scale: Option<f64>,
    /// AI 引用的败率特征编号（已按库内 active code 白名单过滤）。
    pub gate_hits: Vec<String>,
    /// 震荡市 AI 覆盖的止损/止盈价与杠杆；None=沿用量化提案。
    /// 杠杆只能下调，价格必须在开仓价的正确一侧。
    pub stop_price: Option<f64>,
    pub take_profit: Option<f64>,
    pub leverage: Option<f64>,
    /// 复核分段耗时；wall_ms 由 runtime 补齐。
    pub latency: AiLatency,
    /// 本次复核使用的提示词档位。
    pub prompt_profile: Option<String>,
    /// 实际执行复核的供应商与模型；fail-open 时为空。
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// 开仓 AI 元数据：落 positions / trades 的稳定字段，复盘与面板不再解析自由文本。
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AiEntryMeta {
    pub reviewed: bool,
    pub action: String,

    pub scale: Option<f64>,
    pub reason: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub prompt_profile: Option<String>,
    pub latency_ms: i64,
}

impl AiEntryMeta {
    pub(crate) fn from_reviewed(entry: &ReviewedEntry) -> Self {
        Self {
            reviewed: entry.reviewed,
            action: entry.action.clone(),

            scale: entry.scale,
            reason: entry.reason.clone(),
            provider: entry.provider.clone(),
            model: entry.model.clone(),
            prompt_profile: entry.prompt_profile.clone(),
            latency_ms: entry
                .latency
                .wall_ms
                .or(entry.latency.provider_ms)
                .unwrap_or(0),
        }
    }

    /// live 开仓的复核结论先写进 features，成交时再从 JSON 还原。
    pub(crate) fn from_features(features: Option<&str>) -> Self {
        let value: serde_json::Value = features
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(serde_json::Value::Null);
        let review = &value["ai_review"];
        Self {
            reviewed: review["reviewed"].as_bool().unwrap_or(false),
            action: review["action"].as_str().unwrap_or("").to_string(),

            scale: review["scale"].as_f64(),
            reason: review["reason"].as_str().unwrap_or("").to_string(),
            provider: review["provider"].as_str().map(str::to_string),
            model: review["model"].as_str().map(str::to_string),
            prompt_profile: review["prompt_profile"].as_str().map(str::to_string),
            latency_ms: review["latency_ms"].as_i64().unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EntryProposal {
    pub symbol: String,
    pub side: String,
    pub quant_side: Option<String>,
    pub quant_score: Option<f64>,
    /// 量化杠杆；仅震荡市允许 AI 下调。
    pub leverage: f64,
    /// 全局建议保证金比例（量化中枢）；AI 不可改写。
    pub margin_pct: f64,
    pub stop_price: f64,
    pub take_profit: f64,
    pub mark_price: f64,
    /// 候选的全部数值特征；库条目的 feature_key 直接从这里取值。
    pub loss_values: std::collections::BTreeMap<String, f64>,
    /// MR/趋势语境：AI 只用来判断尾部风险，不得修改交易参数。
    pub strategy_type: String,
    pub regime: String,
    pub sub_regime: String,
    pub range_low: f64,
    pub range_high: f64,
    /// 当前价在 24h 区间内的位置（0=下沿，1=上沿）。
    pub range_pos: f64,
    pub breakout_risk: bool,
    pub lower_distance: f64,
    pub upper_distance: f64,
    /// 本轮主进程 K 线的收盘时间；复核侧用它校验行情快照没有落后。
    pub close_time: i64,
    /// 模型信号摘要（方向、评分、轨迹、计划）；只读参考，AI 不得据此改交易参数。
    pub model_signal: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReviewedEntry {
    pub side: String,
    pub leverage: f64,

    pub stop_price: f64,
    pub take_profit: f64,
    pub reason: String,
    /// 本次开仓是否真的经过 AI 复核（fail-open 未复核时为 false）。
    pub reviewed: bool,
    /// 归一化后的动作：open_long / open_short / hold。
    pub action: String,

    /// AI 给出的失效价（ip）；用于持仓失效平仓。
    pub invalidation_price: Option<f64>,
    /// AI 估计的有效 K 线根数（vb）。
    pub valid_bars: Option<i64>,
    /// AI 自评的数据质量分（dq）。
    pub data_quality: Option<f64>,
    /// AI 估计的盈亏比（rr）。
    pub rr_target: Option<f64>,
    /// AI 建议的入场价（ep）。
    pub entry_price: Option<f64>,
    /// AI 给出的失效条件文本（inv）。
    pub invalidation_text: Option<String>,
    /// AI 给出的风险提示文本（risk）。
    pub risk_text: Option<String>,
    /// 下单数量缩放系数（0~1）；None 表示不缩放。
    pub scale: Option<f64>,
    /// 复核分段耗时；wall_ms 由 runtime 补齐。
    pub latency: AiLatency,
    /// 本次复核使用的提示词档位。
    pub prompt_profile: Option<String>,
    /// 实际执行复核的供应商与模型；fail-open 时为空。
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// AI 自评字段的载体：拒单/观望也要把 dq、rr 等落进审计。
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AiMeta {
    pub invalidation_price: Option<f64>,
    pub valid_bars: Option<i64>,
    pub data_quality: Option<f64>,
    pub rr_target: Option<f64>,
    pub entry_price: Option<f64>,
    pub invalidation_text: Option<String>,
    pub risk_text: Option<String>,
    /// 下单数量缩放系数（0~1）；None 表示不缩放。
    pub scale: Option<f64>,
    /// 复核分段耗时；wall_ms 由 runtime 补齐。
    pub latency: AiLatency,
    /// 本次复核使用的提示词档位。
    pub prompt_profile: Option<String>,
    /// 实际执行复核的供应商与模型；fail-open 时为空。
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl From<&ReviewedEntry> for AiMeta {
    fn from(value: &ReviewedEntry) -> Self {
        Self {
            invalidation_price: value.invalidation_price,
            valid_bars: value.valid_bars,
            data_quality: value.data_quality,
            rr_target: value.rr_target,
            entry_price: value.entry_price,
            invalidation_text: value.invalidation_text.clone(),
            risk_text: value.risk_text.clone(),
            scale: value.scale,
            latency: value.latency,
            prompt_profile: value.prompt_profile.clone(),
            provider: value.provider.clone(),
            model: value.model.clone(),
        }
    }
}

impl From<&ReviewDecision> for AiMeta {
    fn from(value: &ReviewDecision) -> Self {
        Self {
            invalidation_price: value.invalidation_price,
            valid_bars: value.valid_bars,
            data_quality: value.data_quality,
            rr_target: value.rr_target,
            entry_price: value.entry_price,
            invalidation_text: value.invalidation_text.clone(),
            risk_text: value.risk_text.clone(),
            scale: value.scale,
            latency: value.latency,
            prompt_profile: value.prompt_profile.clone(),
            provider: value.provider.clone(),
            model: value.model.clone(),
        }
    }
}

impl From<&ReviewError> for AiMeta {
    fn from(value: &ReviewError) -> Self {
        Self {
            invalidation_price: value.invalidation_price,
            valid_bars: value.valid_bars,
            data_quality: value.data_quality,
            rr_target: value.rr_target,
            entry_price: value.entry_price,
            invalidation_text: value.invalidation_text.clone(),
            risk_text: value.risk_text.clone(),
            scale: value.scale,
            latency: value.latency,
            prompt_profile: value.prompt_profile.clone(),
            provider: value.provider.clone(),
            model: value.model.clone(),
        }
    }
}

/// AI 复核没给出可执行结论：原因、动作都要留痕，
/// 信号审计要能回答「为什么这一刀没开」。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReviewError {
    pub reason: String,
    /// none / reject / error。
    pub action: String,
    pub invalidation_price: Option<f64>,
    pub valid_bars: Option<i64>,
    pub data_quality: Option<f64>,
    pub rr_target: Option<f64>,
    pub entry_price: Option<f64>,
    /// AI 给出的失效条件文本（inv）。
    pub invalidation_text: Option<String>,
    /// AI 给出的风险提示文本（risk）。
    pub risk_text: Option<String>,
    /// 下单数量缩放系数（0~1）；拒绝/观望时也留痕。
    pub scale: Option<f64>,
    /// AI 引用的败率特征编号；仅白名单内的 code 会落库。
    pub gate_hits: Vec<String>,
    /// 复核分段耗时；wall_ms 由 runtime 补齐。
    pub latency: AiLatency,
    /// 本次复核使用的提示词档位。
    pub prompt_profile: Option<String>,
    /// 实际执行复核的供应商与模型；拒单审计也要能归因。
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl ReviewError {
    fn new(reason: impl Into<String>, action: &str) -> Self {
        Self {
            reason: reason.into(),
            action: action.to_string(),

            invalidation_price: None,
            valid_bars: None,
            data_quality: None,
            rr_target: None,
            entry_price: None,
            invalidation_text: None,
            risk_text: None,
            scale: None,
            gate_hits: Vec::new(),
            latency: AiLatency::default(),
            prompt_profile: None,
            provider: None,
            model: None,
        }
    }

    /// 把原始 ReviewDecision 的 AI 自评字段带进错误，避免拒单审计丢失 dq/rr。
    fn with_meta(mut self, decision: &ReviewDecision) -> Self {
        let meta = AiMeta::from(decision);
        self.invalidation_price = meta.invalidation_price;
        self.valid_bars = meta.valid_bars;
        self.data_quality = meta.data_quality;
        self.rr_target = meta.rr_target;
        self.entry_price = meta.entry_price;
        self.invalidation_text = meta.invalidation_text;
        self.risk_text = meta.risk_text;
        self.scale = decision
            .scale
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.clamp(0.5, 1.0));
        self.gate_hits = decision.gate_hits.clone();
        self.latency = decision.latency;
        self.prompt_profile = meta.prompt_profile;
        self.provider = meta.provider;
        self.model = meta.model;
        self
    }
}

/// 方向 → AI 动作名。信号审计按这个字段还原「AI 站在哪一边」。
fn action_for(side: &str) -> String {
    match side {
        "long" => "open_long".to_string(),
        "short" => "open_short".to_string(),
        _ => "hold".to_string(),
    }
}

/// 止损必须在开仓价的亏损侧、止盈必须在盈利侧；方向错误一律拒绝。
fn prices_aligned(proposal: &EntryProposal) -> bool {
    prices_aligned_values(
        &proposal.side,
        proposal.mark_price,
        proposal.stop_price,
        proposal.take_profit,
    )
}

/// 同上，但用于 AI 覆盖后的价格：任何非法价格都不得进入执行层。
fn prices_aligned_values(side: &str, mark: f64, stop: f64, take_profit: f64) -> bool {
    mark.is_finite()
        && mark > 0.0
        && stop.is_finite()
        && stop > 0.0
        && take_profit.is_finite()
        && take_profit > 0.0
        && match side {
            "long" => stop < mark && take_profit > mark,
            "short" => stop > mark && take_profit < mark,
            _ => false,
        }
}

pub(crate) trait AiReviewer: Send + Sync {
    fn review(&self, proposal: &EntryProposal) -> Result<ReviewDecision, String>;
}

#[allow(clippy::result_large_err)]
pub(crate) fn apply_review(
    proposal: &EntryProposal,
    reviewer: Option<&dyn AiReviewer>,
    required: bool,
) -> Result<ReviewedEntry, ReviewError> {
    if !proposal.leverage.is_finite() || proposal.leverage <= 0.0 {
        return Err(ReviewError::new("原始杠杆无效", "reject"));
    }
    if !proposal.stop_price.is_finite() || proposal.stop_price < 0.0 {
        return Err(ReviewError::new("原始止损价无效", "reject"));
    }
    let Some(reviewer) = reviewer else {
        if required {
            return Err(ReviewError::new(
                "AI 复核不可用，按 fail-closed 跳过",
                "none",
            ));
        }
        if proposal.stop_price <= 0.0 {
            return Err(ReviewError::new("缺少有效止损价，无法开仓", "reject"));
        }
        if !prices_aligned(proposal) {
            return Err(ReviewError::new(
                "止损/止盈方向与开仓方向不一致，拒绝开仓",
                "reject",
            ));
        }
        return Ok(ReviewedEntry {
            side: proposal.side.clone(),
            leverage: proposal.leverage,

            stop_price: proposal.stop_price,
            take_profit: proposal.take_profit,
            reason: "AI 复核未启用".to_string(),
            reviewed: false,
            action: action_for(&proposal.side),

            invalidation_price: None,
            valid_bars: None,
            data_quality: None,
            rr_target: None,
            entry_price: None,
            invalidation_text: None,
            risk_text: None,
            scale: None,
            latency: AiLatency::default(),
            prompt_profile: None,
            provider: None,
            model: None,
        });
    };
    let decision = reviewer.review(proposal).map_err(|error| {
        ReviewError::new(
            format!("AI 不可用：复核失败（fail-closed）: {error}"),
            "error",
        )
    })?;
    apply_decision(proposal, decision)
}

/// AI 默认只能同意/否决/降仓；震荡市可由复核层携带覆盖后的杠杆与止损止盈价，
/// 但杠杆只能下调，价格必须在开仓价的正确一侧，否则拒绝。
#[allow(clippy::result_large_err)]
fn apply_decision(
    proposal: &EntryProposal,
    decision: ReviewDecision,
) -> Result<ReviewedEntry, ReviewError> {
    let meta = AiMeta::from(&decision);
    let latency = decision.latency;
    let scale = decision
        .scale
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.clamp(0.5, 1.0));
    if proposal.stop_price <= 0.0 {
        return Err(ReviewError::new("缺少有效止损价，无法开仓", "reject").with_meta(&decision));
    }
    let side = proposal.side.clone();
    let stop_price = decision.stop_price.unwrap_or(proposal.stop_price);
    let take_profit = decision.take_profit.unwrap_or(proposal.take_profit);
    let leverage = decision.leverage.unwrap_or(proposal.leverage);
    let prices_ok = prices_aligned_values(&side, proposal.mark_price, stop_price, take_profit);
    let leverage_ok =
        leverage.is_finite() && leverage > 0.0 && leverage <= proposal.leverage + 1e-9;
    match decision.action {
        ReviewAction::Agree if !leverage_ok => Err(ReviewError::new(
            "AI 杠杆只能下调且必须大于 0，拒绝开仓",
            "reject",
        )
        .with_meta(&decision)),
        ReviewAction::Agree if !prices_ok => Err(ReviewError::new(
            "止损/止盈方向与开仓方向不一致，拒绝开仓",
            "reject",
        )
        .with_meta(&decision)),
        ReviewAction::Agree => Ok(ReviewedEntry {
            side: side.clone(),
            leverage,

            stop_price,
            take_profit,
            invalidation_price: decision.invalidation_price,
            valid_bars: decision.valid_bars,
            data_quality: decision.data_quality,
            rr_target: decision.rr_target,
            entry_price: decision.entry_price,
            invalidation_text: decision.invalidation_text,
            risk_text: decision.risk_text,
            reason: decision.reason,
            reviewed: true,
            action: action_for(&side),

            scale,
            latency,
            prompt_profile: meta.prompt_profile.clone(),
            provider: meta.provider.clone(),
            model: meta.model.clone(),
        }),

        ReviewAction::Reject => Err(ReviewError {
            reason: if decision.reason.is_empty() {
                "AI 拒绝".to_string()
            } else {
                decision.reason
            },
            action: "reject".to_string(),

            invalidation_price: meta.invalidation_price,
            valid_bars: meta.valid_bars,
            data_quality: meta.data_quality,
            rr_target: meta.rr_target,
            entry_price: meta.entry_price,
            invalidation_text: meta.invalidation_text,
            risk_text: meta.risk_text,
            scale,
            gate_hits: decision.gate_hits.clone(),
            latency,
            prompt_profile: meta.prompt_profile.clone(),
            provider: meta.provider.clone(),
            model: meta.model.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeReviewer(Result<ReviewDecision, String>);

    impl AiReviewer for FakeReviewer {
        fn review(&self, _proposal: &EntryProposal) -> Result<ReviewDecision, String> {
            self.0.clone()
        }
    }

    fn proposal() -> EntryProposal {
        EntryProposal {
            symbol: "BTCUSDT".to_string(),
            side: "long".to_string(),
            quant_side: Some("long".to_string()),
            quant_score: Some(0.8),
            leverage: 10.0,
            margin_pct: 20.0,
            stop_price: 95.0,
            take_profit: 110.0,
            mark_price: 100.0,
            loss_values: std::collections::BTreeMap::from([
                ("atr_pct".to_string(), 2.0),
                ("expected_edge_bps".to_string(), 20.0),
                ("chase_distance_pct".to_string(), 0.2),
                ("trend_consistency".to_string(), 0.2),
                ("spread_bps".to_string(), 10.0),
                ("volume_impact".to_string(), 0.5),
                ("vol_ratio".to_string(), 0.9),
            ]),
            strategy_type: "nq_qxqy".to_string(),
            regime: "range".to_string(),
            sub_regime: "volatile_range".to_string(),
            range_low: 95.0,
            range_high: 110.0,
            range_pos: 0.2,
            breakout_risk: false,
            lower_distance: 0.2,
            upper_distance: 0.2,
            close_time: 0,
            model_signal: None,
        }
    }

    fn decision(action: ReviewAction) -> ReviewDecision {
        ReviewDecision {
            action,
            side: None,
            reason: String::new(),

            invalidation_price: None,
            valid_bars: None,
            data_quality: None,
            rr_target: None,
            entry_price: None,
            invalidation_text: None,
            risk_text: None,
            scale: None,
            gate_hits: Vec::new(),
            stop_price: None,
            take_profit: None,
            leverage: None,
            latency: AiLatency::default(),
            prompt_profile: None,
            provider: None,
            model: None,
        }
    }

    #[test]
    fn agree_keeps_the_original_plan() {
        let reviewer = FakeReviewer(Ok(decision(ReviewAction::Agree)));
        let reviewed = apply_review(&proposal(), Some(&reviewer), true).unwrap();
        assert_eq!(reviewed.leverage, 10.0);
        assert_eq!(reviewed.stop_price, 95.0);
        assert!(reviewed.reviewed, "真实复核结果必须标记 reviewed");
    }

    #[test]
    fn ai_can_only_approve_reject_or_scale() {
        let mut approved = decision(ReviewAction::Agree);

        approved.scale = Some(0.7);
        approved.reason = "AI 同意并降仓".to_string();
        let reviewed = apply_review(&proposal(), Some(&FakeReviewer(Ok(approved))), true).unwrap();
        assert_eq!(reviewed.side, "long");
        assert_eq!(reviewed.leverage, 10.0);

        assert_eq!(reviewed.stop_price, 95.0);
        assert_eq!(reviewed.take_profit, 110.0);
        assert_eq!(
            reviewed.scale,
            Some(0.7),
            "scale 是 AI 唯一能调整的仓位口径"
        );
        assert_eq!(reviewed.action, "open_long");

        assert_eq!(reviewed.reason, "AI 同意并降仓");
    }

    #[test]
    fn provider_and_model_survive_review_conversion() {
        let mut approved = decision(ReviewAction::Agree);
        approved.provider = Some("deepseek".to_string());
        approved.model = Some("deepseek-chat".to_string());
        approved.prompt_profile = Some("full".to_string());
        let reviewed = apply_review(&proposal(), Some(&FakeReviewer(Ok(approved))), true).unwrap();
        assert_eq!(reviewed.provider.as_deref(), Some("deepseek"));
        assert_eq!(reviewed.model.as_deref(), Some("deepseek-chat"));
        let meta = AiEntryMeta::from_reviewed(&reviewed);
        assert_eq!(meta.provider.as_deref(), Some("deepseek"));
        assert_eq!(meta.model.as_deref(), Some("deepseek-chat"));
    }

    #[test]
    fn range_override_applies_when_decision_carries_prices() {
        let mut approved = decision(ReviewAction::Agree);
        approved.leverage = Some(6.0);
        approved.stop_price = Some(94.0);
        approved.take_profit = Some(108.0);
        let reviewed = apply_review(&proposal(), Some(&FakeReviewer(Ok(approved))), true).unwrap();
        assert_eq!(reviewed.leverage, 6.0);
        assert_eq!(reviewed.stop_price, 94.0);
        assert_eq!(reviewed.take_profit, 108.0);
    }

    #[test]
    fn ai_leverage_cannot_be_raised_in_range() {
        let mut approved = decision(ReviewAction::Agree);
        approved.leverage = Some(20.0);
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(approved))), true).unwrap_err();
        assert!(error.reason.contains("杠杆"), "{}", error.reason);
    }

    #[test]
    fn rejected_review_keeps_provider_and_model_for_audit() {
        let mut rejected = decision(ReviewAction::Reject);
        rejected.reason = "行情不匹配".to_string();
        rejected.provider = Some("deepseek".to_string());
        rejected.model = Some("deepseek-chat".to_string());
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(rejected))), true).unwrap_err();
        assert_eq!(error.provider.as_deref(), Some("deepseek"));
        assert_eq!(error.model.as_deref(), Some("deepseek-chat"));
    }

    #[test]
    fn ai_cannot_change_side_leverage_margin_stop_or_take_profit() {
        let reviewed = apply_review(
            &proposal(),
            Some(&FakeReviewer(Ok(decision(ReviewAction::Agree)))),
            true,
        )
        .unwrap();
        assert_eq!(reviewed.side, "long", "AI 不得改变方向");
        assert_eq!(reviewed.leverage, 10.0, "AI 不得改变杠杆");

        assert_eq!(reviewed.stop_price, 95.0, "AI 不得改变止损");
        assert_eq!(reviewed.take_profit, 110.0, "AI 不得改变止盈");
        assert_eq!(reviewed.scale, None, "AI 未给 scale 时不缩放");
    }

    #[test]
    fn reject_timeout_and_missing_reviewer_are_fail_closed() {
        let reject = FakeReviewer(Ok(ReviewDecision {
            action: ReviewAction::Reject,
            side: None,
            reason: "行情不匹配".to_string(),

            invalidation_price: None,
            valid_bars: None,
            data_quality: None,
            rr_target: None,
            entry_price: None,
            invalidation_text: None,
            risk_text: None,
            scale: None,
            gate_hits: Vec::new(),
            stop_price: None,
            take_profit: None,
            leverage: None,
            latency: AiLatency::default(),
            prompt_profile: None,
            provider: None,
            model: None,
        }));
        assert!(apply_review(&proposal(), Some(&reject), false).is_err());
        let timeout = FakeReviewer(Err("timeout".to_string()));
        assert!(apply_review(&proposal(), Some(&timeout), false).is_err());
        assert!(apply_review(&proposal(), None, true).is_err());
        assert!(apply_review(&proposal(), None, false).is_ok());
    }

    #[test]

    fn missing_stop_is_rejected() {
        let mut bad = proposal();
        bad.stop_price = 0.0;
        let error = apply_review(
            &bad,
            Some(&FakeReviewer(Ok(decision(ReviewAction::Agree)))),
            true,
        )
        .unwrap_err();
        assert_eq!(error.action, "reject");
    }

    #[test]
    fn missing_take_profit_is_rejected() {
        // TP 已改为 ATR 同源，必须与止损一起构成有效区间；
        // 缺少止盈价视为方向校验失败，不允许开仓。
        let mut no_tp = proposal();
        no_tp.take_profit = 0.0;
        let error = apply_review(
            &no_tp,
            Some(&FakeReviewer(Ok(decision(ReviewAction::Agree)))),
            true,
        )
        .unwrap_err();
        assert_eq!(error.action, "reject");
    }

    #[test]
    fn fail_open_branch_also_rejects_missing_take_profit() {
        let mut no_tp = proposal();
        no_tp.take_profit = 0.0;
        let error =
            apply_review(&no_tp, None, false).expect_err("fail-open 分支同样要求止损/止盈方向有效");
        assert_eq!(error.action, "reject");
    }

    #[test]
    fn unreviewed_entry_keeps_quant_plan() {
        let unreviewed = apply_review(&proposal(), None, false).unwrap();
        assert_eq!(unreviewed.side, "long");
        assert_eq!(unreviewed.leverage, 10.0);
        assert_eq!(unreviewed.stop_price, 95.0);
        assert_eq!(unreviewed.take_profit, 110.0);
        assert!(
            !unreviewed.reviewed,
            "fail-open 未复核必须标记 reviewed=false"
        );
    }

    #[test]
    fn queue_ms_never_negative() {
        let latency = AiLatency {
            provider_ms: Some(120),
            parse_ms: Some(10),
            wall_ms: Some(100),
        };
        assert_eq!(latency.queue_ms(), Some(0), "扣减超过总耗时时必须夹到 0");

        let normal = AiLatency {
            provider_ms: Some(60),
            parse_ms: Some(10),
            wall_ms: Some(100),
        };
        assert_eq!(normal.queue_ms(), Some(30), "排队 = 总耗时 - 供应商 - 解析");

        assert_eq!(
            AiLatency::default().queue_ms(),
            None,
            "无总耗时不产出排队值"
        );
    }

    #[test]
    fn rejected_review_carries_ai_meta() {
        let mut rejected = decision(ReviewAction::Reject);

        rejected.data_quality = Some(0.3);
        rejected.rr_target = Some(0.5);
        rejected.invalidation_price = Some(97.5);
        rejected.valid_bars = Some(6);
        rejected.entry_price = Some(99.8);
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(rejected))), true)
            .expect_err("Reject 必须转成错误");
        assert_eq!(error.action, "reject");
        assert_eq!(error.data_quality, Some(0.3));
        assert_eq!(error.rr_target, Some(0.5));
        assert_eq!(error.invalidation_price, Some(97.5));
        assert_eq!(error.valid_bars, Some(6));
        assert_eq!(error.entry_price, Some(99.8));
        let meta = AiMeta::from(&error);
        assert_eq!(meta.data_quality, Some(0.3));
        assert_eq!(meta.rr_target, Some(0.5));
        assert_eq!(meta.invalidation_price, Some(97.5));
        assert_eq!(meta.valid_bars, Some(6));
        assert_eq!(meta.entry_price, Some(99.8));
    }

    #[test]
    fn rejected_review_carries_ai_scale() {
        let mut rejected = decision(ReviewAction::Reject);
        rejected.scale = Some(1.5);
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(rejected))), true)
            .expect_err("Reject 必须转成错误");
        assert_eq!(error.scale, Some(1.0), "scale 必须夹到 0.5~1");
        assert_eq!(AiMeta::from(&error).scale, Some(1.0));

        let mut tiny = decision(ReviewAction::Reject);
        tiny.scale = Some(0.05);
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(tiny))), true)
            .expect_err("Reject 必须转成错误");
        assert_eq!(error.scale, Some(0.5), "AI 最低只能把仓位降到 50%");
    }

    #[test]
    fn rejected_signal_persists_ai_meta_in_features() {
        let mut rejected = decision(ReviewAction::Reject);
        rejected.data_quality = Some(0.3);
        rejected.rr_target = Some(0.5);
        let error = apply_review(&proposal(), Some(&FakeReviewer(Ok(rejected))), true).unwrap_err();
        let mut row = crate::signal_audit::AuditSignal::new("BTCUSDT");
        let meta = AiMeta::from(&error);
        row.data_quality = meta.data_quality;
        row.rr_target = meta.rr_target;
        row.valid_bars = meta.valid_bars;
        row.invalidation_price = meta.invalidation_price;
        row.entry_price = meta.entry_price;
        let features = row.features_with_meta();
        assert_eq!(features["ai_dq"], 0.3);
        assert_eq!(features["ai_rr"], 0.5);
    }
}
