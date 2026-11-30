use serde_json::{json, Value};

pub const DYNAMICS_FIELDS: [&str; 18] = [
    "macd_hist",
    "macd_accel",
    "macd_momentum_state",
    "rsi_1h",
    "rsi_zone",
    "cvd_5m_usd",
    "cvd_1h_usd",
    "taker_buy_sell_ratio",
    "obi_pct",
    "bid_ask_depth_ratio",
    "spread_bps",
    "vwap_bias_pct",
    "value_area_position",
    "vpvr_poc",
    "funding_rate_pct",
    "oi_chg_1h_pct",
    "oi_price_quadrant",
    "elite_divergence",
];

pub const MIN_SAMPLE: usize = 8;

#[derive(Clone, Debug)]
pub struct QualityTrade {
    pub symbol: String,
    pub side: String,
    pub entry_price: f64,
    pub exit_price: f64,
    pub pnl: f64,
    pub hold_seconds: i64,
    pub exit_reason: String,
    pub features: Value,
}

fn number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    if value.is_boolean() {
        return None;
    }
    let parsed = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())?;
    if parsed.is_finite() {
        Some(parsed)
    } else {
        None
    }
}

fn feature_num(trade: &QualityTrade, key: &str) -> Option<f64> {
    number(trade.features.get(key))
}

fn side_of(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "多" | "long" | "buy" => "long".to_string(),
        "空" | "short" | "sell" => "short".to_string(),
        _ => String::new(),
    }
}

fn entry_snapshot(trade: &QualityTrade) -> Option<&Value> {
    trade
        .features
        .get("entry_snapshot")
        .or_else(|| trade.features.get("snapshot"))
        .filter(|value| value.is_object())
}

pub fn classify_snapshot_observability(trade: &QualityTrade) -> &'static str {
    if let Some(tag) = trade
        .features
        .get("snapshot_observability")
        .and_then(Value::as_str)
    {
        return match tag {
            "DYNAMICS_OBSERVED" | "PARTIAL" | "PRICE_ONLY" | "NONE" => match tag {
                "DYNAMICS_OBSERVED" => "DYNAMICS_OBSERVED",
                "PARTIAL" => "PARTIAL",
                "PRICE_ONLY" => "PRICE_ONLY",
                _ => "NONE",
            },
            _ => "NONE",
        };
    }
    let Some(snapshot) = entry_snapshot(trade) else {
        return "NONE";
    };
    if snapshot.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        return "NONE";
    }
    let observed = DYNAMICS_FIELDS
        .iter()
        .filter(|field| snapshot.get(**field).map(|v| !v.is_null()).unwrap_or(false))
        .count();
    if observed == 0 {
        "PRICE_ONLY"
    } else if observed >= (DYNAMICS_FIELDS.len() * 85 / 100 + 1) {
        "DYNAMICS_OBSERVED"
    } else {
        "PARTIAL"
    }
}

pub fn exit_cause_of(trade: &QualityTrade) -> String {
    trade
        .features
        .get("exit_cause")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn exit_reason_source_of(trade: &QualityTrade) -> String {
    trade
        .features
        .get("exit_reason_source")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn mfe_pct(trade: &QualityTrade) -> Option<f64> {
    feature_num(trade, "mfe_pct").or_else(|| {
        let peak = feature_num(trade, "peak_price")?;
        one_r_move_pct(trade, peak)
    })
}

fn mae_pct(trade: &QualityTrade) -> Option<f64> {
    feature_num(trade, "mae_pct").or_else(|| {
        let trough = feature_num(trade, "trough_price")?;
        one_r_move_pct(trade, trough).map(|value| -value.abs())
    })
}

fn one_r_move_pct(trade: &QualityTrade, price: f64) -> Option<f64> {
    let entry = trade.entry_price;
    if entry <= 0.0 || !price.is_finite() {
        return None;
    }
    let side = side_of(&trade.side);
    let move_pct = match side.as_str() {
        "long" => (price - entry) / entry * 100.0,
        "short" => (entry - price) / entry * 100.0,
        _ => return None,
    };
    Some(move_pct)
}

fn one_r_from_stop(trade: &QualityTrade) -> Option<f64> {
    let entry = trade.entry_price;
    let stop = feature_num(trade, "initial_stop_price")
        .or_else(|| feature_num(trade, "initial_sl_price"))?;
    if entry <= 0.0 || stop <= 0.0 {
        return None;
    }
    let distance = (entry - stop).abs();
    if distance <= 0.0 {
        None
    } else {
        Some(distance / entry * 100.0)
    }
}

fn realized_pct(trade: &QualityTrade) -> Option<f64> {
    let entry = trade.entry_price;
    if entry <= 0.0 || trade.exit_price <= 0.0 {
        return None;
    }
    match side_of(&trade.side).as_str() {
        "long" => Some((trade.exit_price - entry) / entry * 100.0),
        "short" => Some((entry - trade.exit_price) / entry * 100.0),
        _ => None,
    }
}

fn classify_row(trade: &QualityTrade) -> Option<Value> {
    let mfe_pct = mfe_pct(trade);
    let mae_pct = mae_pct(trade);
    if mfe_pct.is_none() && mae_pct.is_none() {
        return None;
    }
    let one_r = one_r_from_stop(trade);
    let realized_pct = realized_pct(trade);
    let realized_r = realized_pct.zip(one_r).map(|(value, stop)| value / stop);
    let mfe_r = mfe_pct.zip(one_r).map(|(value, stop)| value / stop);
    let mae_r = mae_pct.zip(one_r).map(|(value, stop)| value / stop);
    let give_back_pct = mfe_pct
        .zip(realized_pct)
        .map(|(mfe, realized)| mfe - realized);
    let give_back_r = mfe_r.zip(realized_r).map(|(mfe, realized)| mfe - realized);
    let efficiency = mfe_pct
        .zip(realized_pct)
        .filter(|(mfe, _)| *mfe > 0.0)
        .map(|(mfe, realized)| realized / mfe * 100.0);
    Some(json!({
        "inst": trade.symbol,
        "side": side_of(&trade.side),
        "exit_cause": exit_cause_of(trade),
        "exit_reason_source": exit_reason_source_of(trade),
        "net_pnl": trade.pnl,
        "hold_seconds": trade.hold_seconds,
        "mfe_pct": mfe_pct,
        "mae_pct": mae_pct,
        "mfe_r": mfe_r,
        "mae_r": mae_r,
        "realized_pct": realized_pct,
        "realized_r": realized_r,
        "one_r_pct": one_r,
        "give_back_pct": give_back_pct,
        "give_back_r": give_back_r,
        "exit_efficiency_pct": efficiency,
    }))
}

fn avg(values: Vec<Option<f64>>) -> Option<f64> {
    let clean: Vec<f64> = values.into_iter().flatten().collect();
    if clean.is_empty() {
        None
    } else {
        Some((clean.iter().sum::<f64>() / clean.len() as f64 * 10000.0).round() / 10000.0)
    }
}

fn median(values: Vec<Option<f64>>) -> Option<f64> {
    let mut clean: Vec<f64> = values.into_iter().flatten().collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = clean.len() / 2;
    let value = if clean.len() % 2 == 1 {
        clean[mid]
    } else {
        (clean[mid - 1] + clean[mid]) / 2.0
    };
    Some((value * 10000.0).round() / 10000.0)
}

fn group_stats(samples: &[Value]) -> Value {
    let pnls: Vec<f64> = samples
        .iter()
        .filter_map(|sample| sample.get("net_pnl").and_then(Value::as_f64))
        .collect();
    let wins = pnls.iter().filter(|pnl| **pnl > 0.0).count();
    json!({
        "n": samples.len(),
        "wins": wins,
        "win_rate_pct": if pnls.is_empty() { Value::Null } else { json!((wins as f64 / pnls.len() as f64 * 1000.0).round() / 10.0) },
        "net_pnl": if pnls.is_empty() { Value::Null } else { json!((pnls.iter().sum::<f64>() * 100.0).round() / 100.0) },
        "avg_mfe_r": avg(samples.iter().map(|s| s.get("mfe_r").and_then(Value::as_f64)).collect()),
        "avg_mae_r": avg(samples.iter().map(|s| s.get("mae_r").and_then(Value::as_f64)).collect()),
        "avg_give_back_r": avg(samples.iter().map(|s| s.get("give_back_r").and_then(Value::as_f64)).collect()),
        "median_give_back_r": median(samples.iter().map(|s| s.get("give_back_r").and_then(Value::as_f64)).collect()),
        "avg_efficiency_pct": avg(samples.iter().map(|s| s.get("exit_efficiency_pct").and_then(Value::as_f64)).collect()),
        "r_sample": samples.iter().filter(|s| s.get("mfe_r").map(|v| !v.is_null()).unwrap_or(false)).count(),
    })
}

pub fn analyze_exit_quality(trades: &[QualityTrade]) -> Value {
    let samples: Vec<Value> = trades.iter().filter_map(classify_row).collect();
    let mechanism: Vec<Value> = samples
        .iter()
        .filter(|sample| {
            sample.get("exit_reason_source").and_then(Value::as_str) == Some("mechanism")
                && sample
                    .get("exit_cause")
                    .and_then(Value::as_str)
                    .map(|cause| !cause.is_empty())
                    .unwrap_or(false)
        })
        .cloned()
        .collect();
    let mut insufficient: Vec<String> = Vec::new();
    let mut result = json!({
        "total_rows": trades.len(),
        "evidence_rows": samples.len(),
        "r_rows": samples.iter().filter(|s| s.get("mfe_r").map(|v| !v.is_null()).unwrap_or(false)).count(),
        "min_sample": MIN_SAMPLE,
        "overall": if samples.is_empty() { Value::Null } else { group_stats(&samples) },
        "by_mechanism": [],
        "per_symbol": [],
        "time_stop": Value::Null,
        "insufficient": insufficient.clone(),
    });
    if samples.is_empty() {
        insufficient.push("无任何行带离场证据（MFE/MAE）：离场质量不可评估".to_string());
        result["insufficient"] = json!(insufficient);
        return result;
    }
    if result["r_rows"].as_u64().unwrap_or(0) < MIN_SAMPLE as u64 {
        insufficient.push(format!(
            "仅 {} 行有 R 口径证据（< {}）：回吐/兑现的 R 值不可据以断言，请只看百分比口径",
            result["r_rows"], MIN_SAMPLE
        ));
    }
    let mut buckets: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    for sample in &mechanism {
        let cause = sample
            .get("exit_cause")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        buckets.entry(cause).or_default().push(sample.clone());
    }
    let mut by_mechanism: Vec<Value> = buckets
        .into_iter()
        .map(|(cause, group)| {
            let mut stats = group_stats(&group);
            stats["exit_cause"] = json!(cause);
            stats["label"] = json!(exit_cause_label(&cause));
            stats
        })
        .collect();
    by_mechanism.sort_by(|a, b| {
        b.get("net_pnl")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .partial_cmp(&a.get("net_pnl").and_then(Value::as_f64).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if !mechanism.is_empty() && mechanism.len() < MIN_SAMPLE {
        insufficient.push(format!(
            "机制确认的样本仅 {} 笔（< {}）：出场机制优劣暂不可断言",
            mechanism.len(),
            MIN_SAMPLE
        ));
    }
    if mechanism.is_empty() {
        insufficient.push("尚无机制确认的离场原因：出场机制效果表为空（不是'效果好'）".to_string());
    }
    let mut per_inst: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    for sample in &samples {
        let inst = sample.get("inst").and_then(Value::as_str).unwrap_or("");
        if !inst.is_empty() {
            per_inst
                .entry(inst.to_string())
                .or_default()
                .push(sample.clone());
        }
    }
    let mut per_symbol: Vec<Value> = per_inst
        .into_iter()
        .map(|(inst, group)| {
            let mut stats = group_stats(&group);
            stats["inst"] = json!(inst);
            stats
        })
        .collect();
    per_symbol.sort_by(|a, b| {
        a.get("net_pnl")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .partial_cmp(&b.get("net_pnl").and_then(Value::as_f64).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let time_stop_rows: Vec<Value> = mechanism
        .iter()
        .filter(|sample| sample.get("exit_cause").and_then(Value::as_str) == Some("time_stop"))
        .cloned()
        .collect();
    if !time_stop_rows.is_empty() {
        let mut stats = group_stats(&time_stop_rows);
        stats["avg_mfe_pct"] = json!(avg(time_stop_rows
            .iter()
            .map(|s| s.get("mfe_pct").and_then(Value::as_f64))
            .collect()));
        stats["avg_mae_pct"] = json!(avg(time_stop_rows
            .iter()
            .map(|s| s.get("mae_pct").and_then(Value::as_f64))
            .collect()));
        stats["cut_while_positive"] = json!(time_stop_rows
            .iter()
            .filter(
                |s| s.get("mfe_pct").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
                    && s.get("net_pnl").and_then(Value::as_f64).unwrap_or(0.0) < 0.0
            )
            .count());
        result["time_stop"] = stats;
    } else {
        insufficient.push("样本期内未发生时间止损：无法评估时间止损参数".to_string());
    }
    result["by_mechanism"] = json!(by_mechanism);
    result["per_symbol"] = json!(per_symbol);
    result["insufficient"] = json!(insufficient);
    result
}

fn exit_cause_label(cause: &str) -> &'static str {
    match cause {
        "hard_stop" => "硬止损",
        "protection_fail" => "保护失效退出",
        "time_stop" => "时间止损",
        "ratchet_lock" => "阶梯锁利",
        "momentum_tp" => "移动止盈",
        "scale_out" => "分批止盈",
        "breakeven" => "保本平仓",
        "ai_close" => "AI 主动退出",
        "close_failed" => "平仓失败",
        _ => "未识别",
    }
}

pub fn audit_snapshot(trades: &[QualityTrade]) -> Value {
    let mut counts = json!({
        "DYNAMICS_OBSERVED": 0,
        "PARTIAL": 0,
        "PRICE_ONLY": 0,
        "NONE": 0,
        "entry_snapshot_present": 0,
        "exit_mechanism": 0,
        "exit_inferred": 0,
        "exit_unlabeled": 0,
    });
    let mut observed = 0;
    let mut partial = 0;
    for trade in trades {
        let tag = classify_snapshot_observability(trade);
        let key = tag.to_string();
        let current = counts.get(&key).and_then(Value::as_i64).unwrap_or(0) + 1;
        counts[&key] = json!(current);
        if tag == "DYNAMICS_OBSERVED" {
            observed += 1;
        }
        if tag == "PARTIAL" {
            partial += 1;
        }
        if entry_snapshot(trade).is_some() {
            let present = counts["entry_snapshot_present"].as_i64().unwrap_or(0) + 1;
            counts["entry_snapshot_present"] = json!(present);
        }
        match exit_reason_source_of(trade).as_str() {
            "mechanism" => {
                let value = counts["exit_mechanism"].as_i64().unwrap_or(0) + 1;
                counts["exit_mechanism"] = json!(value);
            }
            "inferred" => {
                let value = counts["exit_inferred"].as_i64().unwrap_or(0) + 1;
                counts["exit_inferred"] = json!(value);
            }
            _ => {
                let value = counts["exit_unlabeled"].as_i64().unwrap_or(0) + 1;
                counts["exit_unlabeled"] = json!(value);
            }
        }
    }
    counts["total"] = json!(trades.len());
    counts["math_observable"] = json!(observed + partial);
    counts
}

pub fn render_observability_brief(audit: &Value) -> String {
    format!(
        "已平仓 {} 笔 | 开仓时刻数理快照：完全可观测 {} / 部分可观测 {} / 仅价格与普通观测 {} / 无快照 {}",
        audit.get("total").and_then(Value::as_i64).unwrap_or(0),
        audit.get("DYNAMICS_OBSERVED").and_then(Value::as_i64).unwrap_or(0),
        audit.get("PARTIAL").and_then(Value::as_i64).unwrap_or(0),
        audit.get("PRICE_ONLY").and_then(Value::as_i64).unwrap_or(0),
        audit.get("NONE").and_then(Value::as_i64).unwrap_or(0),
    )
}

fn pct(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 {
        return 0.0;
    }
    ((numerator as f64 / denominator as f64 * 1000.0).round() / 10.0).min(100.0)
}

pub fn derive_evidence_coverage(audit: &Value) -> (f64, f64, Vec<String>) {
    let total = audit.get("total").and_then(Value::as_i64).unwrap_or(0);
    let present = audit
        .get("entry_snapshot_present")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let observable = audit
        .get("math_observable")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exit_mechanism = audit
        .get("exit_mechanism")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exit_inferred = audit
        .get("exit_inferred")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exit_unlabeled = audit
        .get("exit_unlabeled")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut gaps = Vec::new();
    if total <= 0 {
        gaps.push("暂无平仓样本：证据链健康度不可评估".to_string());
    } else {
        if observable == 0 {
            if present > 0 {
                gaps.push(format!(
                    "梯队因子可观测 0/{total}：快照虽非空但只有价格类观测，18 个梯队因子一个都读不到（旧格式快照）"
                ));
            } else {
                gaps.push(format!(
                    "梯队因子可观测 0/{total}：平仓行完全没有开仓现场快照，逐标的/逐因子归因只能靠价格"
                ));
            }
        } else if observable < total {
            gaps.push(format!(
                "梯队因子可观测 {observable}/{total}：仍有行缺现场，追赶期数据不齐"
            ));
        }
        if exit_unlabeled > 0 {
            gaps.push(format!(
                "离场原因未标记 {exit_unlabeled}/{total}：属证据链改造前的历史行，只能读 exit_reason 散文"
            ));
        }
        if exit_inferred > 0 {
            gaps.push(format!(
                "离场原因属推断 {exit_inferred}/{total}（交易所侧 clOrdId/金额启发式）：不可当作机制事实引用"
            ));
        }
        if exit_mechanism == 0 && (exit_inferred > 0 || exit_unlabeled > 0) {
            gaps.push(
                "尚无一行离场原因来自机制确认：离场质量分析（回吐/效率）暂不可信".to_string(),
            );
        }
    }
    (pct(observable, total), pct(exit_mechanism, total), gaps)
}

pub fn render_exit_quality_brief(analysis: &Value) -> String {
    if analysis
        .get("evidence_rows")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 0
    {
        return "【离场质量】暂不可评估：本批平仓行没有任何 MFE/MAE 证据（平仓证据归档从部署后开始累积）。"
            .to_string();
    }
    let mut lines = vec![format!(
        "【离场质量】样本 {} 行（其中 R 口径 {} 行）",
        analysis
            .get("evidence_rows")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        analysis.get("r_rows").and_then(Value::as_u64).unwrap_or(0)
    )];
    if let Some(overall) = analysis.get("overall").filter(|v| !v.is_null()) {
        let mut pieces = Vec::new();
        if let Some(value) = overall.get("avg_mfe_r").and_then(Value::as_f64) {
            pieces.push(format!("平均最大浮盈 {value:+.2}R"));
        }
        if let Some(value) = overall.get("avg_mae_r").and_then(Value::as_f64) {
            pieces.push(format!("平均最大浮亏 {value:+.2}R"));
        }
        if let Some(value) = overall.get("avg_give_back_r").and_then(Value::as_f64) {
            pieces.push(format!("平均回吐 {value:+.2}R"));
        }
        if let Some(value) = overall.get("avg_efficiency_pct").and_then(Value::as_f64) {
            pieces.push(format!("平均兑现率 {value:.1}%"));
        }
        if !pieces.is_empty() {
            lines.push(format!("- 全样本：{}", pieces.join("，")));
        }
    }
    if let Some(items) = analysis.get("by_mechanism").and_then(Value::as_array) {
        if !items.is_empty() {
            lines.push("- 机制化出场（仅机制确认样本）：".to_string());
            for item in items {
                lines.push(format!(
                    "  • {}: {}笔 | 胜率 {}% | 净利 {:+.2} USDT",
                    item.get("label").and_then(Value::as_str).unwrap_or("--"),
                    item.get("n").and_then(Value::as_u64).unwrap_or(0),
                    item.get("win_rate_pct")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    item.get("net_pnl").and_then(Value::as_f64).unwrap_or(0.0)
                ));
            }
        }
    }
    if let Some(ts) = analysis.get("time_stop").filter(|v| !v.is_null()) {
        lines.push(format!(
            "- 时间止损：{} 笔，其中 {} 笔「曾有浮盈却亏损离场」",
            ts.get("n").and_then(Value::as_u64).unwrap_or(0),
            ts.get("cut_while_positive")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        ));
    }
    if let Some(items) = analysis.get("per_symbol").and_then(Value::as_array) {
        let worst: Vec<String> = items
            .iter()
            .take(3)
            .map(|item| {
                format!(
                    "{}（{}笔/净利 {:+.2} USDT/平均回吐 {}R）",
                    item.get("inst").and_then(Value::as_str).unwrap_or("?"),
                    item.get("n").and_then(Value::as_u64).unwrap_or(0),
                    item.get("net_pnl").and_then(Value::as_f64).unwrap_or(0.0),
                    item.get("avg_give_back_r")
                        .and_then(Value::as_f64)
                        .map(|value| format!("{value:+.2}"))
                        .unwrap_or_else(|| "--".to_string())
                )
            })
            .collect();
        if !worst.is_empty() {
            lines.push(format!("- 离场最差的标的：{}", worst.join("，")));
        }
    }
    if let Some(gaps) = analysis.get("insufficient").and_then(Value::as_array) {
        if !gaps.is_empty() {
            lines.push(format!(
                "- 不可据以断言：{}",
                gaps.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("；")
            ));
        }
    }
    lines.join("\n")
}

pub fn multi_dimensional_breakdown(trades: &[QualityTrade]) -> String {
    let total = trades.len();
    if total == 0 {
        return "无平仓样本".to_string();
    }
    let mut by_symbol: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
    let mut by_side: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
    let mut by_reason: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
    let mut wins = Vec::new();
    let mut losses = Vec::new();
    for trade in trades {
        let symbol = if trade.symbol.is_empty() {
            "?".to_string()
        } else {
            trade.symbol.clone()
        };
        let symbol_cell = by_symbol.entry(symbol).or_insert((0, 0.0));
        symbol_cell.0 += 1;
        symbol_cell.1 += trade.pnl;
        let side = side_of(&trade.side);
        let side_key = if side.is_empty() {
            "unknown".to_string()
        } else {
            side
        };
        let side_cell = by_side.entry(side_key).or_insert((0, 0.0));
        side_cell.0 += 1;
        side_cell.1 += trade.pnl;
        let reason = if trade.exit_reason.is_empty() {
            "unknown".to_string()
        } else {
            trade.exit_reason.clone()
        };
        let reason_cell = by_reason.entry(reason).or_insert((0, 0.0));
        reason_cell.0 += 1;
        reason_cell.1 += trade.pnl;
        if trade.pnl > 0.0 {
            wins.push(trade.pnl);
        } else {
            losses.push(trade.pnl.abs());
        }
    }
    let format_map = |map: &std::collections::BTreeMap<String, (usize, f64)>| {
        map.iter()
            .map(|(key, (n, pnl))| format!("{key} {n}笔/{pnl:+.2}U"))
            .collect::<Vec<_>>()
            .join("、")
    };
    let avg_win = if wins.is_empty() {
        0.0
    } else {
        wins.iter().sum::<f64>() / wins.len() as f64
    };
    let avg_loss = if losses.is_empty() {
        0.0
    } else {
        losses.iter().sum::<f64>() / losses.len() as f64
    };
    let pf = if losses.is_empty() {
        if wins.is_empty() {
            0.0
        } else {
            99.0
        }
    } else {
        wins.iter().sum::<f64>() / losses.iter().sum::<f64>()
    };
    format!(
        "样本 {total} 笔 | 胜率 {:.1}% | 盈亏比 {:.2} | 均盈 {avg_win:+.2} / 均亏 -{avg_loss:.2} | 分标的：{} | 分方向：{} | 分出场：{}",
        wins.len() as f64 / total as f64 * 100.0,
        pf,
        format_map(&by_symbol),
        format_map(&by_side),
        format_map(&by_reason)
    )
}
