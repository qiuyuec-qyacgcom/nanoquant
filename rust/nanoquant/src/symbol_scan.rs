//! 自动换池：全市场扫描 + TP 速度评分 + 换池滞后。
//!
//! `plan_with_speed` 根据当前池、持仓、扫描特征与闸门，输出「保留 / 删除 / 新增 / 持仓 / 候选」，
//! 不访问外部资源；`run` 负责拉取合约表、行情、K 线与深度，并在单事务内落库。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::scan::{risk_gate, Candidate, ScanGates};
use crate::symbol_speed::{SpeedParams, TpSpeed};

/// 全进程扫描防重入。手动 API 与后台调度可能并发触发同一轮扫描。
static SCAN_BUSY: AtomicBool = AtomicBool::new(false);

/// RAII 防重入 guard。获取失败表示已有扫描在跑；离开作用域自动释放，早退也不会卡死。
struct BusyGuard;

impl BusyGuard {
    fn acquire() -> Option<Self> {
        SCAN_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        SCAN_BUSY.store(false, Ordering::Release);
    }
}

/// 一个标的的本轮扫描特征，只保留换池要看的字段。
#[derive(Debug, Clone)]
pub struct ScannedSymbol {
    pub symbol: String,
    pub data_ok: bool,
    pub vol_ratio: f64,
    pub atr_pct: f64,
    pub quote_volume: f64,
    pub spread_bps: f64,
    /// 24h 涨跌幅百分比；只作诊断，不再参与候选排序。
    pub change_24h_pct: f64,
    /// 按当前 TP/SL 几何回放得到的持仓速度；缺失表示无法回放。
    pub speed: Option<TpSpeed>,
}

/// 一轮换池的计划。
#[derive(Debug, Clone, Default)]
pub struct ScanPlan {
    pub keep: Vec<String>,
    pub delete: Vec<String>,
    pub add: Vec<String>,
    /// 本轮有持仓的标的。恒为 `keep` 的子集（`held ⊆ keep`），下游不要重复计数。
    pub held: Vec<String>,
    /// 原池中的休市标的（股票/商品类永续 `BREAK`）。与 `held` 分开，避免把休市误当持仓。
    pub suspended: Vec<String>,
    pub candidates: Vec<String>,
    /// 与 `delete` 一一对应的删除原因（闸门失败原因，或缺少行情数据）。
    pub delete_reasons: Vec<(String, String)>,
    /// 原池中闸门未通过的标的及原因，不截断到可替换数量。
    ///
    /// 有持仓的标的会带「持仓保留；」前缀：它们不参与替换，但要让面板能看到
    /// 为什么信号审计说量能不足、换池扫描却仍把它留在池里。
    pub blocked: Vec<(String, String)>,
    /// 候选速度明细，供面板展示与审计。
    pub candidate_metrics: Vec<CandidateMetric>,
    /// 等待下一轮确认的候选：(symbol, 已有连续通过轮数, 需要轮数)。
    pub pending_confirm: Vec<(String, i64, i64)>,
    /// 本轮是否因为达标候选不足而放宽了速度死线。
    pub relaxed: bool,
    /// 需要写回 `candidate_streak` 的候选及新连续轮数。
    pub streak_updates: Vec<(String, i64)>,
}

/// 候选的速度明细。
#[derive(Debug, Clone, Default)]
pub struct CandidateMetric {
    pub symbol: String,
    /// 24h 涨跌幅只作诊断，不参与排序。
    pub change_24h_pct: f64,
    pub speed_score: f64,
    pub tp_rate: f64,
    pub median_bars_to_tp: f64,
    pub timeout_rate: f64,
    pub resolved: usize,
}

/// 入池速度死线。
#[derive(Debug, Clone)]
pub struct SpeedFloors {
    pub min_resolved: usize,
    pub min_tp_hits: usize,
    pub min_tp_rate: f64,
    pub max_timeout_rate: f64,
}

impl Default for SpeedFloors {
    fn default() -> Self {
        Self {
            min_resolved: 1,
            min_tp_hits: 0,
            min_tp_rate: 0.0,
            max_timeout_rate: 1.0,
        }
    }
}

impl SpeedFloors {
    /// 返回拒绝原因；空串表示通过。
    fn check(&self, row: &ScannedSymbol) -> String {
        let Some(speed) = row.speed.as_ref() else {
            return "缺少 TP 速度回放数据".to_string();
        };
        if speed.resolved < self.min_resolved {
            return format!("速度样本不足 {}/{}", speed.resolved, self.min_resolved);
        }
        if speed.tp_hits < self.min_tp_hits {
            return format!("TP 命中次数不足 {}/{}", speed.tp_hits, self.min_tp_hits);
        }
        if speed.tp_rate < self.min_tp_rate {
            return format!(
                "TP 命中率偏低 {:.2} < {:.2}",
                speed.tp_rate, self.min_tp_rate
            );
        }
        if speed.timeout_rate > self.max_timeout_rate {
            return format!(
                "超时率偏高 {:.2} > {:.2}",
                speed.timeout_rate, self.max_timeout_rate
            );
        }
        String::new()
    }
}

/// 换池滞后状态：跨轮保存在 engine_state。
#[derive(Debug, Clone, Default)]
pub struct RotationState {
    pub candidate_streak: HashMap<String, i64>,
    pub removed_until: HashMap<String, i64>,
    pub added_at: HashMap<String, i64>,
}

/// 换池滞后规则。
#[derive(Debug, Clone)]
pub struct RotationRules {
    pub confirm_rounds: i64,
    pub margin: f64,
    pub grace_sec: i64,
    pub cooldown_sec: i64,
}

impl Default for RotationRules {
    fn default() -> Self {
        Self {
            confirm_rounds: 1,
            margin: 0.0,
            grace_sec: 0,
            cooldown_sec: 0,
        }
    }
}

/// 换池计划输入。字段较多，用结构体避免函数参数膨胀。
pub struct PlanInput<'a> {
    pub current: &'a [String],
    pub held: &'a HashSet<String>,
    pub suspended: &'a HashSet<String>,
    pub scanned: &'a [ScannedSymbol],
    pub gates: &'a ScanGates,
    pub target: usize,
    pub listing_short: &'a HashSet<String>,
    pub min_listing_days: i64,
    pub floors: &'a SpeedFloors,
    pub depth_ok: Option<&'a HashSet<String>>,
    pub rotation: &'a RotationState,
    pub rules: &'a RotationRules,
    pub now: i64,
}

/// 把扫描特征转成闸门输入。强度用 `vol_ratio`，方向留空（换池只看能不能做）。
fn as_candidate(row: &ScannedSymbol) -> Candidate {
    Candidate {
        symbol: row.symbol.clone(),
        data_ok: row.data_ok,
        atr_pct: row.atr_pct,
        vol_ratio: row.vol_ratio,
        quote_volume: row.quote_volume,
        spread_bps: row.spread_bps,
        // 换池只判断「能不能做」，不带方向；资金费率否决依赖 preview_side，这里恒为空。
        funding_rate: 0.0,
        strength: row.vol_ratio,
        preview_side: None,
    }
}

fn median_bars(row: &ScannedSymbol) -> f64 {
    row.speed
        .as_ref()
        .map(|speed| speed.median_bars_to_tp)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(f64::INFINITY)
}

fn speed_score(row: &ScannedSymbol) -> f64 {
    row.speed
        .as_ref()
        .map(|speed| speed.speed_score)
        .unwrap_or(0.0)
}

/// 候选是否比被替换者快出 `margin` 比例。
fn faster_than(candidate: &ScannedSymbol, incumbent_median: f64, margin: f64) -> bool {
    let candidate_median = median_bars(candidate);
    if !candidate_median.is_finite() {
        return false;
    }
    if !incumbent_median.is_finite() {
        return true;
    }
    candidate_median <= incumbent_median * (1.0 - margin.clamp(0.0, 0.9))
}

/// 计算一轮换池计划。纯函数，不产生副作用。
pub fn plan_with_speed(input: &PlanInput<'_>) -> ScanPlan {
    // `HashMap::collect` 对重复 symbol 保留最后一条扫描记录；原池判定与候选生成共用它，
    // 避免同一标的在两处采用不同行。如需首条优先，应在扫描层先去重。
    let by_symbol: HashMap<&str, &ScannedSymbol> = input
        .scanned
        .iter()
        .map(|s| (s.symbol.as_str(), s))
        .collect();

    // 原池输入可能重复（例如上游拼接了多个来源），按首次出现顺序去重，
    // 否则同一标的会重复进入 keep / delete / delete_reasons。
    let mut seen: HashSet<&str> = HashSet::new();
    let current_unique: Vec<&String> = input
        .current
        .iter()
        .filter(|symbol| seen.insert(symbol.as_str()))
        .collect();
    let current_set: HashSet<&str> = current_unique.iter().map(|s| s.as_str()).collect();

    let mut plan = ScanPlan::default();
    // (symbol, reason, 中位 TP 耗时)，按最慢优先替换。
    let mut to_replace: Vec<(String, String, f64)> = Vec::new();

    for symbol in current_unique.iter().copied() {
        // 休市优先于持仓：没有行情是预期状态，保留且只记一次。
        if input.suspended.contains(symbol) {
            plan.keep.push(symbol.clone());
            plan.suspended.push(symbol.clone());
            continue;
        }
        if input.listing_short.contains(symbol.as_str()) {
            let reason = format!("上线未满 {} 天", input.min_listing_days);
            if input.held.contains(symbol) {
                plan.keep.push(symbol.clone());
                plan.held.push(symbol.clone());
                plan.blocked
                    .push((symbol.clone(), format!("持仓保留；{reason}")));
            } else {
                plan.blocked.push((symbol.clone(), reason.clone()));
                to_replace.push((symbol.clone(), reason, f64::INFINITY));
            }
            continue;
        }
        let Some(row) = by_symbol.get(symbol.as_str()).copied() else {
            let reason = "缺少行情数据".to_string();
            if input.held.contains(symbol) {
                plan.keep.push(symbol.clone());
                plan.held.push(symbol.clone());
                plan.blocked
                    .push((symbol.clone(), format!("持仓保留；{reason}")));
            } else {
                plan.blocked.push((symbol.clone(), reason.clone()));
                to_replace.push((symbol.clone(), reason, f64::INFINITY));
            }
            continue;
        };
        // 闸门对持仓标的也照算：持仓不参与替换，但原因要留给面板解释。
        let gate_reason = risk_gate(&as_candidate(row), input.gates);
        let speed_reason = input.floors.check(row);
        let reason = if !gate_reason.is_empty() {
            gate_reason
        } else {
            speed_reason
        };
        if input.held.contains(symbol) {
            plan.keep.push(symbol.clone());
            plan.held.push(symbol.clone());
            if !reason.is_empty() {
                plan.blocked
                    .push((symbol.clone(), format!("持仓保留；{reason}")));
            }
            continue;
        }
        if reason.is_empty() {
            plan.keep.push(symbol.clone());
            continue;
        }
        // 新入池保护期：速度排名下滑不立即换出，但缺少行情等硬失败仍然替换。
        let grace_active = input.rules.grace_sec > 0
            && input
                .rotation
                .added_at
                .get(symbol)
                .is_some_and(|ts| input.now.saturating_sub(*ts) < input.rules.grace_sec);
        if grace_active {
            plan.keep.push(symbol.clone());
            plan.blocked
                .push((symbol.clone(), format!("新入池保护期；{reason}")));
        } else {
            plan.blocked.push((symbol.clone(), reason.clone()));
            to_replace.push((symbol.clone(), reason, median_bars(row)));
        }
    }

    // 候选：不在原池、未禁用、未在冷却期、通过硬闸门与深度检查。
    // strict 通过速度死线；loose 只通过硬闸门，用于达标候选不足时补位。
    let mut strict: Vec<&ScannedSymbol> = Vec::new();
    let mut loose: Vec<&ScannedSymbol> = Vec::new();
    for row in by_symbol.values().copied() {
        if current_set.contains(row.symbol.as_str()) {
            continue;
        }
        if input.listing_short.contains(row.symbol.as_str()) {
            continue;
        }
        if let Some(ok) = input.depth_ok {
            if !ok.contains(&row.symbol) {
                continue;
            }
        }
        if input
            .rotation
            .removed_until
            .get(&row.symbol)
            .is_some_and(|until| *until > input.now)
        {
            continue;
        }
        if !risk_gate(&as_candidate(row), input.gates).is_empty() {
            continue;
        }
        if row.speed.is_none() {
            continue;
        }
        loose.push(row);
        if input.floors.check(row).is_empty() {
            strict.push(row);
        }
    }
    let sort_rows = |rows: &mut Vec<&ScannedSymbol>| {
        rows.sort_by(|left, right| {
            speed_score(right)
                .total_cmp(&speed_score(left))
                .then(right.quote_volume.total_cmp(&left.quote_volume))
                .then(left.symbol.cmp(&right.symbol))
        });
    };
    sort_rows(&mut strict);
    sort_rows(&mut loose);
    let strict_set: HashSet<&str> = strict.iter().map(|row| row.symbol.as_str()).collect();
    let mut ordered: Vec<&ScannedSymbol> = strict.clone();
    ordered.extend(
        loose
            .iter()
            .copied()
            .filter(|row| !strict_set.contains(row.symbol.as_str())),
    );
    plan.candidates = ordered.iter().map(|row| row.symbol.clone()).collect();
    plan.candidate_metrics = ordered
        .iter()
        .filter_map(|row| {
            row.speed.as_ref().map(|speed| CandidateMetric {
                symbol: row.symbol.clone(),
                change_24h_pct: row.change_24h_pct,
                speed_score: speed.speed_score,
                tp_rate: speed.tp_rate,
                median_bars_to_tp: speed.median_bars_to_tp,
                timeout_rate: speed.timeout_rate,
                resolved: speed.resolved,
            })
        })
        .collect();

    // 最慢的原池标的优先被替换。
    to_replace.sort_by(|left, right| right.2.total_cmp(&left.2));
    let confirm_rounds = input.rules.confirm_rounds.max(1);
    let mut used: HashSet<&str> = HashSet::new();
    let mut replaced = 0usize;
    for row in &ordered {
        if replaced >= to_replace.len() {
            break;
        }
        let incumbent = &to_replace[replaced];
        if !faster_than(row, incumbent.2, input.rules.margin) {
            continue;
        }
        let is_strict = strict_set.contains(row.symbol.as_str());
        let prior = input
            .rotation
            .candidate_streak
            .get(&row.symbol)
            .copied()
            .unwrap_or(0);
        let streak = prior + 1;
        if is_strict && streak < confirm_rounds {
            plan.pending_confirm
                .push((row.symbol.clone(), streak, confirm_rounds));
            plan.streak_updates.push((row.symbol.clone(), streak));
            // 最快的候选还没确认时，不跳过去换更慢的候选，避免质量让位给轮次。
            break;
        }
        plan.delete.push(incumbent.0.clone());
        plan.delete_reasons
            .push((incumbent.0.clone(), incumbent.1.clone()));
        plan.add.push(row.symbol.clone());
        used.insert(row.symbol.as_str());
        replaced += 1;
        if !is_strict {
            plan.relaxed = true;
        }
    }

    // 空位 = 目标池 - 合格 keep - 待替换/待保留的原池标的。
    // 每个不达标标的无论最终被替换还是留在池里都占一个名额，不能只减 replaced，
    // 否则换入保证金拒绝替换时会把池子补到超过目标。
    let slots = input
        .target
        .saturating_sub(plan.keep.len() + to_replace.len());
    let mut filled = 0usize;
    for row in &ordered {
        if filled >= slots {
            break;
        }
        if used.contains(row.symbol.as_str()) {
            continue;
        }
        plan.add.push(row.symbol.clone());
        used.insert(row.symbol.as_str());
        filled += 1;
        if !strict_set.contains(row.symbol.as_str()) {
            plan.relaxed = true;
        }
    }

    // 候选不足时未替换成功的不达标标的实际留在池里，必须计入 keep，避免下游误删。
    plan.keep.extend(
        to_replace
            .iter()
            .skip(replaced)
            .map(|(symbol, _, _)| symbol.clone()),
    );

    plan
}

/// 计算一轮换池计划。纯函数，不产生副作用。
#[cfg(test)]
pub fn plan(
    current: &[String],
    held: &HashSet<String>,
    suspended: &HashSet<String>,
    scanned: &[ScannedSymbol],
    gates: &ScanGates,
    target: usize,
) -> ScanPlan {
    plan_with_listing(
        current,
        held,
        suspended,
        scanned,
        gates,
        target,
        &HashSet::new(),
        0,
    )
}

/// 测试辅助：带上线天数规则，使用宽松速度死线与无滞后状态。
#[cfg(test)]
pub fn plan_with_listing(
    current: &[String],
    held: &HashSet<String>,
    suspended: &HashSet<String>,
    scanned: &[ScannedSymbol],
    gates: &ScanGates,
    target: usize,
    listing_short: &HashSet<String>,
    min_listing_days: i64,
) -> ScanPlan {
    let floors = SpeedFloors::default();
    let rotation = RotationState::default();
    let rules = RotationRules::default();
    plan_with_speed(&PlanInput {
        current,
        held,
        suspended,
        scanned,
        gates,
        target,
        listing_short,
        min_listing_days,
        floors: &floors,
        depth_ok: None,
        rotation: &rotation,
        rules: &rules,
        now: 0,
    })
}
/// 当前可交易（含休市）的 USDT 永续合约。规则与标的池写入共用 `symbols::valid_contract`，
/// 避免扫描层与写入层各有一套口径。
pub(crate) fn tradable_symbols(contracts: &[Value]) -> HashSet<String> {
    contracts
        .iter()
        .filter_map(|row| {
            let symbol = row["symbol"].as_str()?;
            crate::symbols::valid_contract(row, symbol).then_some(symbol.to_string())
        })
        .collect()
}

/// 合约是否已上线满 `min_listing_days` 天。0=关闭；缺失/非法日期按未知放行，避免误杀。
fn listed_long_enough(row: &Value, now: i64, min_listing_days: i64) -> bool {
    if min_listing_days <= 0 {
        return true;
    }
    let Some(onboard_ms) = row["onboardDate"].as_i64().filter(|value| *value > 0) else {
        return true;
    };
    let onboard = onboard_ms / 1000;
    if onboard > now {
        return false;
    }
    now.saturating_sub(onboard) >= min_listing_days.saturating_mul(86_400)
}

/// 当前可交易但上线未满 `min_listing_days` 天的 USDT 永续。
pub(crate) fn listing_short_symbols(
    contracts: &[Value],
    now: i64,
    min_listing_days: i64,
) -> HashSet<String> {
    if min_listing_days <= 0 {
        return HashSet::new();
    }
    contracts
        .iter()
        .filter(|row| {
            let Some(symbol) = row["symbol"].as_str() else {
                return false;
            };
            crate::symbols::valid_contract(row, symbol)
                && !listed_long_enough(row, now, min_listing_days)
        })
        .filter_map(|row| row["symbol"].as_str().map(str::to_string))
        .collect()
}

/// 休市中的股票/商品类永续。行情缺失是预期状态，本轮必须保留在池中。
pub(crate) fn suspended_symbols(contracts: &[Value]) -> HashSet<String> {
    contracts
        .iter()
        .filter(|row| row["status"].as_str() == Some("BREAK"))
        .filter_map(|row| {
            let symbol = row["symbol"].as_str()?;
            crate::symbols::valid_contract(row, symbol).then_some(symbol.to_string())
        })
        .collect()
}

/// 全市场休市集合与当前池求交，结果排序以便稳定输出。
fn suspended_in_pool(contracts: &[Value], current: &HashSet<String>) -> Vec<String> {
    let mut suspended: Vec<String> = suspended_symbols(contracts)
        .into_iter()
        .filter(|symbol| current.contains(symbol))
        .collect();
    suspended.sort();
    suspended
}

/// 全市场资格过滤参数。
pub(crate) struct Eligibility<'a> {
    pub tradable: &'a HashSet<String>,
    pub suspended: &'a HashSet<String>,
    pub listing_short: &'a HashSet<String>,
    pub blocked: &'a HashSet<String>,
    pub tradfi: &'a HashSet<String>,
    pub skip_tradfi: bool,
    pub gates: &'a ScanGates,
    pub books: &'a HashMap<String, f64>,
    /// 0 = 不限制；>0 时按 24h 成交额截断，仅作为请求保护。
    pub max_scan: usize,
}

/// 从全市场 ticker 里筛出可扫描的合约，不再默认截 TopN。
/// 成交额/点差在这里先做便宜过滤；ATR/量比/深度仍交给后续闸门。
pub(crate) fn eligible_tickers<'a>(
    tickers: &'a [crate::providers::ExchangeTicker],
    rules: &Eligibility<'a>,
) -> Vec<&'a crate::providers::ExchangeTicker> {
    let mut eligible: Vec<&crate::providers::ExchangeTicker> = tickers
        .iter()
        .filter(|ticker| {
            let spread = rules
                .books
                .get(&ticker.symbol)
                .copied()
                .unwrap_or(f64::INFINITY);
            rules.tradable.contains(&ticker.symbol)
                && !rules.suspended.contains(&ticker.symbol)
                && !rules.listing_short.contains(&ticker.symbol)
                && !rules.blocked.contains(&ticker.symbol)
                && !(rules.skip_tradfi && rules.tradfi.contains(&ticker.symbol))
                && ticker.quote_volume > 0.0
                && ticker.quote_volume >= rules.gates.min_24h_quote_volume
                && spread.is_finite()
                && spread <= rules.gates.spread_bps_max
        })
        .collect();
    if rules.max_scan > 0 {
        eligible.sort_by(|left, right| right.quote_volume.total_cmp(&left.quote_volume));
        eligible.truncate(rules.max_scan);
    }
    eligible
}
/// 剔除用户手动禁用（enabled=0）的标的。它们仍在池表里，若进入候选会在新增时主键冲突。
pub(crate) fn exclude_blocked(
    scanned: Vec<ScannedSymbol>,
    blocked: &HashSet<String>,
) -> Vec<ScannedSymbol> {
    scanned
        .into_iter()
        .filter(|row| !blocked.contains(&row.symbol))
        .collect()
}

/// 扫描配置。每轮从 app_settings 现读，缺项按内置默认值补齐。
#[derive(Debug, Clone)]
struct Config {
    enabled: bool,
    interval_hours: i64,
    /// 0 = 全市场扫描；>0 时按成交额截断，仅作为请求保护。
    max_scan_symbols: usize,
    min_listing_days: i64,
    /// universe 快照的盘口 ±1% 最低深度（USD）；0=关闭。
    min_depth_usd: f64,
    /// universe 快照保留天数；0=永久保留。
    universe_retention_days: i64,
    target: usize,
    concurrency: usize,
    kline_limit: usize,
    atr_period: usize,
    timeframe: String,
    gates: ScanGates,
    /// TP 速度回放参数。
    speed: SpeedParams,
    /// 入池速度死线。
    floors: SpeedFloors,
    /// 换池滞后规则。
    rules: RotationRules,
    /// 是否允许股票/商品类永续进入标的池；默认关闭，只保留加密标的。
    tradfi_entry_enabled: bool,
    base_url: String,
    backup_urls: Vec<String>,
}

// `ScanGates` 定义在 scan 模块且未 derive；受本任务改动范围限制不能改 scan.rs，
// 这里为同 crate 类型补齐 Clone/Debug，供 Config 直接 derive。
impl Clone for ScanGates {
    fn clone(&self) -> Self {
        Self {
            atr_pct_min: self.atr_pct_min,
            atr_pct_max: self.atr_pct_max,
            volume_ratio_min: self.volume_ratio_min,
            min_24h_quote_volume: self.min_24h_quote_volume,
            spread_bps_max: self.spread_bps_max,
            funding_veto_bps: self.funding_veto_bps,
        }
    }
}

impl std::fmt::Debug for ScanGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanGates")
            .field("atr_pct_min", &self.atr_pct_min)
            .field("atr_pct_max", &self.atr_pct_max)
            .field("volume_ratio_min", &self.volume_ratio_min)
            .field("min_24h_quote_volume", &self.min_24h_quote_volume)
            .field("spread_bps_max", &self.spread_bps_max)
            .field("funding_veto_bps", &self.funding_veto_bps)
            .finish()
    }
}

/// 读取一个配置组；组缺失或不是对象时按空对象处理，让默认值接管。
fn setting_group(db: &crate::db::Db, name: &str) -> Result<Value, String> {
    let value = db
        .setting(name)
        .map_err(|error| format!("读取配置 {name} 失败: {error}"))?;
    Ok(match value {
        Some(value) if value.is_object() => value,
        _ => json!({}),
    })
}

fn load_config(db: &crate::db::Db) -> Result<Config, String> {
    let scan = setting_group(db, "symbol_scan")?;
    let engine = setting_group(db, "engine")?;
    let strategy = setting_group(db, "strategy")?;
    let risk = setting_group(db, "risk")?;
    let data = setting_group(db, "data")?;
    let mode = crate::symbols::current_mode(db);

    // 扫描闸门从 strategy 组读取，缺失时使用内部默认值。
    let gates = ScanGates {
        atr_pct_min: strategy["atr_pct_min"]
            .as_f64()
            .unwrap_or(crate::scan::ATR_PCT_MIN),
        atr_pct_max: strategy["atr_pct_max"]
            .as_f64()
            .unwrap_or(crate::scan::ATR_PCT_MAX),
        volume_ratio_min: strategy["volume_ratio_min"]
            .as_f64()
            .unwrap_or(crate::scan::VOLUME_RATIO_MIN),
        min_24h_quote_volume: strategy["min_24h_quote_volume"]
            .as_f64()
            .unwrap_or(crate::scan::MIN_24H_QUOTE_VOLUME),
        spread_bps_max: strategy["max_spread_bps"]
            .as_f64()
            .unwrap_or(crate::scan::SPREAD_BPS_MAX),
        funding_veto_bps: strategy["funding_veto_bps"]
            .as_f64()
            .unwrap_or(crate::scan::FUNDING_VETO_BPS),
    };
    let (endpoint, fallback) = if mode == "live" {
        ("live_base_url", "https://fapi.binance.com")
    } else {
        ("demo_base_url", "https://testnet.binancefuture.com")
    };

    // K 线周期必须跟随策略周期，且与 with_timeframe 白名单保持一致；
    // 非法/缺失值回退 4h，避免 provider 初始化直接失败。
    let timeframe = match strategy["timeframe"].as_str() {
        Some("1m" | "3m" | "5m") => "15m".to_string(),
        Some(tf @ ("15m" | "30m" | "1h" | "4h" | "1d")) => tf.to_string(),
        _ => "4h".to_string(),
    };
    // 目标池大小同时受每轮上限与手动添加池上限约束，前后端 full 判定必须一致。
    let pool_max = data["max_pool_size"].as_i64().unwrap_or(20).clamp(1, 200) as usize;
    let target = (engine["max_symbols_per_cycle"]
        .as_i64()
        .unwrap_or(12)
        .clamp(1, 100) as usize)
        .min(pool_max)
        .max(1);

    // TP 速度回放沿用实盘出场几何：TP/SL 倍数、最长持仓与时间止损都从现有配置读。
    let timeframe_hours = crate::history::interval_ms(&timeframe)
        .map(|ms| ms.max(1) as f64 / 3_600_000.0)
        .unwrap_or(4.0);
    let atr_period = crate::ai_analysis::atr_period_of(&strategy);
    let max_hold_hours = strategy["max_hold_hours"].as_f64().unwrap_or(12.0);
    let max_hold_bars = if max_hold_hours > 0.0 {
        (max_hold_hours / timeframe_hours).ceil().max(1.0) as usize
    } else {
        24
    };
    let stale_exit_hours = strategy["stale_exit_hours"].as_f64().unwrap_or(8.0);
    let stale_bars = if stale_exit_hours > 0.0 {
        (stale_exit_hours / timeframe_hours).ceil().max(1.0) as usize
    } else {
        0
    };
    let speed = SpeedParams {
        atr_period,
        take_profit_mult: strategy["take_profit_atr_mult"].as_f64().unwrap_or(2.5),
        stop_mult: risk["stop_distance_atr_mult"].as_f64().unwrap_or(2.0),
        max_hold_bars,
        stale_bars,
    };
    let floors = SpeedFloors {
        min_resolved: scan["min_resolved_samples"]
            .as_i64()
            .unwrap_or(20)
            .clamp(1, 500) as usize,
        min_tp_hits: scan["min_tp_hits"].as_i64().unwrap_or(5).clamp(0, 500) as usize,
        min_tp_rate: scan["min_tp_hit_rate"]
            .as_f64()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0),
        max_timeout_rate: scan["max_timeout_rate"]
            .as_f64()
            .unwrap_or(0.6)
            .clamp(0.0, 1.0),
    };
    let rules = RotationRules {
        confirm_rounds: scan["confirm_rounds"].as_i64().unwrap_or(2).clamp(1, 10),
        margin: scan["rotation_margin"]
            .as_f64()
            .unwrap_or(0.1)
            .clamp(0.0, 0.9),
        grace_sec: scan["grace_hours"].as_i64().unwrap_or(24).clamp(0, 168) * 3600,
        cooldown_sec: scan["cooldown_days"].as_i64().unwrap_or(7).clamp(0, 90) * 86_400,
    };

    Ok(Config {
        enabled: scan["enabled"].as_bool().unwrap_or(true),
        interval_hours: scan["interval_hours"].as_i64().unwrap_or(3).clamp(1, 24),
        // 0=全市场；默认不截断，广度和请求保护由成交额/点差门槛控制。
        max_scan_symbols: scan["max_scan_symbols"].as_i64().unwrap_or(0).clamp(0, 800) as usize,
        // 0=不限制；默认 30 天，避免把新上线合约的高波动当成可交易机会。
        min_listing_days: scan["min_listing_days"]
            .as_i64()
            .unwrap_or(30)
            .clamp(0, 365),
        // 0=关闭深度过滤；默认 5 万美元，避免把只有薄盘口的标当成可交易。
        min_depth_usd: scan["min_depth_usd"]
            .as_f64()
            .unwrap_or(50_000.0)
            .clamp(0.0, 1.0e9),
        // 0=永久保留；默认 365 天，保证长区间回测有历史 universe。
        universe_retention_days: scan["universe_retention_days"]
            .as_i64()
            .unwrap_or(365)
            .clamp(0, 3_650),
        target,
        concurrency: engine["scan_concurrency"]
            .as_i64()
            .unwrap_or(8)
            .clamp(1, 20) as usize,
        kline_limit: data["kline_limit"].as_i64().unwrap_or(200).clamp(20, 500) as usize,
        // ATR 周期与实盘扫描、特征快照、回测同源：范围取注册表，非法值回退 14。
        atr_period,
        timeframe,
        gates,
        speed,
        floors,
        rules,
        tradfi_entry_enabled: risk["tradfi_entry_enabled"].as_bool().unwrap_or(false),
        base_url: data[endpoint]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| fallback.to_string()),
        backup_urls: crate::providers::configured_backup_urls(&data, &mode),
    })
}

fn current_pool(db: &crate::db::Db) -> Result<Vec<String>, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let mut stmt = conn
        .prepare("SELECT symbol FROM trading_symbols WHERE enabled=1 ORDER BY sort_order, symbol")
        .map_err(|error| format!("读取标的池失败: {error}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取标的池失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取标的池失败: {error}"))
}

fn all_pool_symbols(db: &crate::db::Db) -> Result<HashSet<String>, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let mut stmt = conn
        .prepare("SELECT symbol FROM trading_symbols")
        .map_err(|error| format!("读取全部标的失败: {error}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取全部标的失败: {error}"))?;
    rows.collect::<Result<HashSet<_>, _>>()
        .map_err(|error| format!("读取全部标的失败: {error}"))
}

fn held_symbols(db: &crate::db::Db, mode: &str) -> Result<HashSet<String>, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let mut stmt = conn
        .prepare("SELECT DISTINCT symbol FROM positions WHERE mode=?1 AND status='open'")
        .map_err(|error| format!("读取持仓失败: {error}"))?;
    let rows = stmt
        .query_map([mode], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取持仓失败: {error}"))?;
    rows.collect::<Result<HashSet<_>, _>>()
        .map_err(|error| format!("读取持仓失败: {error}"))
}

fn last_run_ts(db: &crate::db::Db) -> Result<i64, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            ["symbol_scan.last_run_ts"],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取上次换池时间失败: {error}"))?;
    Ok(raw
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0))
}

fn set_last_run_ts(db: &crate::db::Db, ts: i64) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    upsert_state(&conn, "symbol_scan.last_run_ts", &ts.to_string())
}

/// 是否到期换池。`last_run_ts <= 0` 表示尚未建立基线（含历史负值），不能算到期。
pub fn due(last_run_ts: i64, now: i64, interval_hours: i64) -> bool {
    last_run_ts > 0 && now.saturating_sub(last_run_ts) >= interval_hours.max(1).saturating_mul(3600)
}

fn record_event(db: &crate::db::Db, level: &str, message: &str, payload: Value) {
    let conn = match db.conn.lock() {
        Ok(conn) => conn,
        Err(error) => {
            tracing::debug!(%error, "获取数据库锁失败，丢弃 symbol_scan 事件");
            return;
        }
    };
    if let Err(error) = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) VALUES(?1,?2,'symbol_scan',?3,?4)",
        (crate::now(), level, message, payload.to_string()),
    ) {
        tracing::debug!(%error, "写入 symbol_scan 事件失败");
    }
}

fn record_scan_failure(
    db: &crate::db::Db,
    error: &str,
    interval_hours: Option<i64>,
    last_run_ts: i64,
    retry_at: i64,
) {
    record_event(
        db,
        "warn",
        "自动换池失败",
        json!({
            "error": error,
            "interval_hours": interval_hours,
            "last_run_ts": last_run_ts,
            "retry_at": retry_at,
        }),
    );
}

/// 后台循环的检查周期（秒）。
const CHECK_INTERVAL_SECS: i64 = 60;
/// 失败后的退避时长（秒）。连续失败期间不再重试、不再写事件。
const RETRY_BACKOFF_SECS: i64 = 900;
/// `run` 因手动 API 正在扫描而拒绝执行时的错误文案，属于正常并发而非故障。
/// 手动 API 需要按文案把它映射成 409，因此对外可见。
pub(crate) const BUSY_ERROR: &str = "自动换池正在执行";

/// universe 快照深度采集并发度：与 K 线扫描分开，避免把单轮拉长。
const DEPTH_CONCURRENCY: usize = 8;

/// 独立后台换池循环：与交易引擎解耦，仅共享 SQLite 锁。
///
/// 首次启用不立即扫描，只落基线时间；满一个间隔后才自动换池。
/// 失败后进入退避期，避免持续抖动时每分钟重跑全市场扫描。
pub async fn run_loop(db: crate::db::Db, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut next_retry_ts = crate::now().saturating_add(CHECK_INTERVAL_SECS);
    loop {
        if *stop.borrow() {
            break;
        }
        let now = crate::now();
        if now >= next_retry_ts {
            match load_config(&db) {
                Ok(cfg) if cfg.enabled => {
                    let last = last_run_ts(&db).unwrap_or(0);
                    if last <= 0 {
                        if let Err(error) = set_last_run_ts(&db, now) {
                            next_retry_ts = now.saturating_add(RETRY_BACKOFF_SECS);
                            record_scan_failure(
                                &db,
                                &error,
                                Some(cfg.interval_hours),
                                last,
                                next_retry_ts,
                            );
                        } else {
                            next_retry_ts = 0;
                        }
                    } else if due(last, now, cfg.interval_hours) {
                        match run(&db, true).await {
                            Ok(_) => next_retry_ts = 0,
                            Err(error) if error == BUSY_ERROR => {
                                next_retry_ts = now.saturating_add(CHECK_INTERVAL_SECS);
                            }
                            Err(error) => {
                                next_retry_ts = now.saturating_add(RETRY_BACKOFF_SECS);
                                record_scan_failure(
                                    &db,
                                    &error,
                                    Some(cfg.interval_hours),
                                    last,
                                    next_retry_ts,
                                );
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    next_retry_ts = now.saturating_add(RETRY_BACKOFF_SECS);
                    record_scan_failure(&db, &error, None, 0, next_retry_ts);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(CHECK_INTERVAL_SECS as u64)) => {}
            _ = stop.changed() => break,
        }
    }
}

fn upsert_state(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,?3) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (key, value, crate::now()),
    )
    .map(|_| ())
    .map_err(|error| format!("写入 engine_state.{key} 失败: {error}"))
}

const STREAK_KEY: &str = "symbol_scan.candidate_streak";
const REMOVED_KEY: &str = "symbol_scan.removed_until";
const ADDED_KEY: &str = "symbol_scan.added_at";

fn load_int_map(db: &crate::db::Db, key: &str) -> Result<HashMap<String, i64>, String> {
    let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取 {key} 失败: {error}"))?;
    Ok(raw
        .and_then(|value| serde_json::from_str::<HashMap<String, i64>>(&value).ok())
        .unwrap_or_default())
}

fn load_rotation_state(db: &crate::db::Db) -> Result<RotationState, String> {
    Ok(RotationState {
        candidate_streak: load_int_map(db, STREAK_KEY)?,
        removed_until: load_int_map(db, REMOVED_KEY)?,
        added_at: load_int_map(db, ADDED_KEY)?,
    })
}

fn save_rotation_state(conn: &Connection, state: &RotationState) -> Result<(), String> {
    for (key, map) in [
        (STREAK_KEY, &state.candidate_streak),
        (REMOVED_KEY, &state.removed_until),
        (ADDED_KEY, &state.added_at),
    ] {
        let payload =
            serde_json::to_string(map).map_err(|error| format!("序列化 {key} 失败: {error}"))?;
        upsert_state(conn, key, &payload)?;
    }
    Ok(())
}

/// 根据本轮实际执行结果推进滞后状态。
///
/// 只有真正替换成功的标的才进入冷却；删除被持仓保护跳过时不进入冷却。
/// 确认轮次只记录本轮仍在等待的候选，选中的候选从 streak 中移除。
fn next_rotation_state(
    previous: &RotationState,
    plan: &ScanPlan,
    applied: &AppliedPlan,
    rules: &RotationRules,
    now: i64,
    final_pool: &HashSet<String>,
) -> RotationState {
    let mut state = RotationState::default();
    for (symbol, streak) in &plan.streak_updates {
        if *streak > 0 && !final_pool.contains(symbol) {
            state.candidate_streak.insert(symbol.clone(), *streak);
        }
    }
    let mut removed = previous.removed_until.clone();
    removed.retain(|_, until| *until > now);
    for symbol in &applied.deleted {
        removed.insert(symbol.clone(), now.saturating_add(rules.cooldown_sec));
    }
    removed.retain(|symbol, _| !final_pool.contains(symbol));
    state.removed_until = removed;

    let mut added = previous.added_at.clone();
    added.retain(|symbol, _| final_pool.contains(symbol));
    for symbol in &applied.added {
        added.insert(symbol.clone(), now);
    }
    state.added_at = added;
    state
}

fn plan_result(plan: &ScanPlan, scanned: usize, applied: bool) -> Value {
    json!({
        "scanned": scanned,
        "candidates": plan.candidates.clone(),
        "candidate_metrics": plan
            .candidate_metrics
            .iter()
            .map(|metric| json!({
                "symbol": metric.symbol,
                "change_24h_pct": metric.change_24h_pct,
                "speed_score": metric.speed_score,
                "tp_rate": metric.tp_rate,
                "median_bars_to_tp": metric.median_bars_to_tp,
                "timeout_rate": metric.timeout_rate,
                "resolved": metric.resolved,
            }))
            .collect::<Vec<_>>(),
        "pending_confirm": plan
            .pending_confirm
            .iter()
            .map(|(symbol, streak, required)| json!({
                "symbol": symbol,
                "streak": streak,
                "required": required,
            }))
            .collect::<Vec<_>>(),
        "relaxed": plan.relaxed,
        "keep": plan.keep.clone(),
        "held": plan.held.clone(),
        "suspended": plan.suspended.clone(),
        "delete": plan.delete.clone(),
        // dry-run 无法预知二次持仓检查；null 表示不适用，apply 时由 merge_applied_result 写入。
        "delete_skipped": Value::Null,
        "add_skipped": Value::Null,
        "add": plan.add.clone(),
        "delete_reasons": plan
            .delete_reasons
            .iter()
            .map(|(symbol, reason)| json!({"symbol": symbol, "reason": reason}))
            .collect::<Vec<_>>(),
        "blocked": plan
            .blocked
            .iter()
            .map(|(symbol, reason)| json!({"symbol": symbol, "reason": reason}))
            .collect::<Vec<_>>(),
        "applied": applied,
    })
}

/// 用实际执行结果校正对外结果：删除原因只保留真正删除的标的，
/// 被二次持仓检查跳过的标的并入 keep，保证 keep ∪ delete ∪ add 可重建最终池。
fn merge_applied_result(mut result: Value, plan: &ScanPlan, applied: &AppliedPlan) -> Value {
    let deleted: HashSet<&str> = applied.deleted.iter().map(String::as_str).collect();
    let reasons: Vec<Value> = plan
        .delete_reasons
        .iter()
        .filter(|(symbol, _)| deleted.contains(symbol.as_str()))
        .map(|(symbol, reason)| json!({"symbol": symbol, "reason": reason}))
        .collect();
    let mut keep = plan.keep.clone();
    for symbol in &applied.skipped {
        if !keep.contains(symbol) {
            keep.push(symbol.clone());
        }
    }
    result["keep"] = json!(keep);
    result["delete"] = json!(applied.deleted);
    result["delete_reasons"] = json!(reasons);
    result["delete_skipped"] = json!(applied.skipped);
    result["add_skipped"] = json!(applied.add_skipped);
    result["add"] = json!(applied.added);
    result
}

/// `apply_plan` 的实际执行结果。删除前的二次持仓检查可能让计划落空，
/// 调用方应以本结果覆盖对外结果，避免宣称已删除。
#[derive(Debug, Clone, Default)]
struct AppliedPlan {
    deleted: Vec<String>,
    added: Vec<String>,
    /// 删除时因持仓被二次检查跳过的标的。
    skipped: Vec<String>,
    /// 新增时因已在池中（含手动禁用）而跳过的标的，与删除跳过分开。
    add_skipped: Vec<String>,
}

/// 把计划落到库里。删除前再查一次持仓，持仓标的跳过；写入新增标的。
/// 状态与事件由调用方在同一事务内负责，本函数不写。
fn apply_plan(
    conn: &Connection,
    mode: &str,
    plan: &ScanPlan,
    contracts: &[Value],
) -> Result<AppliedPlan, String> {
    let mut applied = AppliedPlan::default();
    for symbol in &plan.delete {
        let open: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM positions WHERE symbol=?1 AND mode=?2 AND status='open'",
                (symbol.as_str(), mode),
                |row| row.get(0),
            )
            .map_err(|error| format!("检查 {symbol} 持仓失败: {error}"))?;
        if open > 0 {
            applied.skipped.push(symbol.clone());
            continue;
        }
        // dry-run→apply 期间用户可能把标的设为 enabled=0 并保留自定义配置，
        // 此时不能物理删除；行不存在同样按跳过处理。
        let enabled: Option<i64> = conn
            .query_row(
                "SELECT enabled FROM trading_symbols WHERE symbol=?1",
                [symbol.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("检查 {symbol} 启用状态失败: {error}"))?;
        if !matches!(enabled, Some(value) if value != 0) {
            applied.skipped.push(symbol.clone());
            continue;
        }
        let changes = conn
            .execute(
                "DELETE FROM trading_symbols WHERE symbol=?1",
                [symbol.as_str()],
            )
            .map_err(|error| format!("删除标的 {symbol} 失败: {error}"))?;
        if changes == 0 {
            applied.skipped.push(symbol.clone());
        } else {
            applied.deleted.push(symbol.clone());
        }
    }
    for symbol in &plan.add {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trading_symbols WHERE symbol=?1",
                [symbol.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| format!("检查 {symbol} 是否已在池中失败: {error}"))?;
        if exists > 0 {
            applied.add_skipped.push(symbol.clone());
            continue;
        }
        match crate::symbols::upsert_contract_row_conn(conn, contracts, symbol) {
            Ok(_) => applied.added.push(symbol.clone()),
            // 并发窗口内被别的写入抢先时，同样按已存在跳过，不整轮回滚。
            Err(error) if error.contains("已在交易池中") => {
                applied.add_skipped.push(symbol.clone());
            }
            Err(error) => return Err(error),
        }
    }
    Ok(applied)
}

/// 执行一轮换池扫描。`apply=false` 只返回计划，不写库、不更新上次运行时间。
/// 行情或合约表读取失败直接返回错误，不修改标的池。
pub async fn run(db: &crate::db::Db, apply: bool) -> Result<Value, String> {
    let _busy = BusyGuard::acquire().ok_or_else(|| BUSY_ERROR.to_string())?;
    let cfg = load_config(db)?;
    let mode = crate::symbols::current_mode(db);

    let contracts = crate::symbols::exchange_contracts(db)
        .await
        .map_err(|(_, Json(body))| {
            body.get("detail")
                .and_then(Value::as_str)
                .unwrap_or("无法读取币安合约表")
                .to_string()
        })?;
    // TradFi 暂停时，股票/商品类永续不进入本轮扫描与候选；池内无持仓的
    // TradFi 会因缺行情被替换，有持仓的仍由换池计划保留。
    let tradfi = crate::symbols::tradfi_symbols(&contracts);
    let skip_tradfi = !cfg.tradfi_entry_enabled;

    let provider = crate::providers::BinanceProvider::public(cfg.base_url.clone())
        .and_then(|provider| provider.with_timeframe(&cfg.timeframe))
        .map(|provider| provider.with_backups(cfg.backup_urls.clone()))
        .map_err(|error| format!("初始化行情客户端失败: {error:?}"))?;

    let current = current_pool(db)?;
    let current_set: HashSet<String> = current.iter().cloned().collect();
    // 上线未满 N 天的合约不参与新增，池内无持仓的也会被替换。
    let listing_short = listing_short_symbols(&contracts, crate::now(), cfg.min_listing_days);
    // 持仓标的即使未满 N 天也保留，提前读取以便跳过无意义的 K 线扫描。
    let held = held_symbols(db, &mode)?;
    let all_pool = all_pool_symbols(db)?;
    // 用户手动禁用的标的仍在池表里，不能进入候选，否则新增会主键冲突。
    let blocked: HashSet<String> = all_pool.difference(&current_set).cloned().collect();
    // 休市保护只针对当前池：全市场休市标的与池求交后才是本轮要保留的。
    let suspended: HashSet<String> = suspended_in_pool(&contracts, &current_set)
        .into_iter()
        .collect();

    let tickers = provider
        .tickers_24h()
        .await
        .map_err(|error| format!("读取 24h 成交额失败: {error:?}"))?;
    let books = provider
        .book_tops()
        .await
        .map_err(|error| format!("读取盘口失败: {error:?}"))?;

    let ticker_map: HashMap<String, f64> = tickers
        .iter()
        .map(|ticker| (ticker.symbol.clone(), ticker.quote_volume))
        .collect();
    let ticker_change_map: HashMap<String, f64> = tickers
        .iter()
        .map(|ticker| (ticker.symbol.clone(), ticker.price_change_pct))
        .collect();
    let book_map: HashMap<String, f64> = books
        .iter()
        .map(|book| (book.symbol.clone(), book.spread_bps))
        .collect();

    // 全市场资格过滤：不再按成交额截 TopN，成交额/点差只做便宜门槛。
    let tradable = tradable_symbols(&contracts);
    let all_suspended = suspended_symbols(&contracts);
    let eligible = eligible_tickers(
        &tickers,
        &Eligibility {
            tradable: &tradable,
            suspended: &all_suspended,
            listing_short: &listing_short,
            blocked: &blocked,
            tradfi: &tradfi,
            skip_tradfi,
            gates: &cfg.gates,
            books: &book_map,
            max_scan: cfg.max_scan_symbols,
        },
    );

    let mut scan_symbols: Vec<String> = Vec::with_capacity(eligible.len() + current.len());
    let mut seen: HashSet<String> = HashSet::new();
    for ticker in &eligible {
        if seen.insert(ticker.symbol.clone()) {
            scan_symbols.push(ticker.symbol.clone());
        }
    }
    // 原池标的即使暂时跌出全市场门槛也要扫描，否则会被当作缺行情误删。
    for symbol in &current {
        if suspended.contains(symbol) {
            continue;
        }
        if skip_tradfi && tradfi.contains(symbol) {
            continue;
        }
        // 未满 N 天且无持仓：计划会直接替换，不必为它拉 K 线。
        if listing_short.contains(symbol) && !held.contains(symbol) {
            continue;
        }
        if seen.insert(symbol.clone()) {
            scan_symbols.push(symbol.clone());
        }
    }

    let mut scanned: Vec<ScannedSymbol> = Vec::with_capacity(scan_symbols.len());
    let mut queue = scan_symbols.into_iter();
    let mut set = tokio::task::JoinSet::new();
    loop {
        while set.len() < cfg.concurrency {
            let Some(symbol) = queue.next() else { break };
            let provider = provider.clone();
            let kline_limit = cfg.kline_limit;
            let atr_period = cfg.atr_period;
            let speed_params = cfg.speed.clone();
            let quote_volume = ticker_map.get(&symbol).copied().unwrap_or(0.0);
            let spread_bps = book_map.get(&symbol).copied().unwrap_or(f64::INFINITY);
            let change_24h_pct = ticker_change_map.get(&symbol).copied().unwrap_or(0.0);
            set.spawn(async move {
                let klines = provider.klines(&symbol, kline_limit).await;
                (
                    symbol,
                    klines,
                    quote_volume,
                    spread_bps,
                    atr_period,
                    change_24h_pct,
                    speed_params,
                )
            });
        }
        let Some(joined) = set.join_next().await else {
            break;
        };
        let (symbol, klines, quote_volume, spread_bps, atr_period, change_24h_pct, speed_params) =
            match joined {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(%error, "扫描任务异常退出");
                    continue;
                }
            };
        // 单只标的失败不中断整轮，按缺数据处理后交给闸门。
        let (metrics, speed) = match klines {
            Ok(rows) => (
                crate::providers::candle_metrics(&rows, atr_period),
                crate::symbol_speed::metrics(&rows, &speed_params),
            ),
            Err(_) => (None, None),
        };
        scanned.push(match metrics {
            Some(metrics) => ScannedSymbol {
                symbol,
                data_ok: true,
                vol_ratio: metrics.vol_ratio,
                atr_pct: metrics.atr_pct,
                quote_volume,
                spread_bps,
                change_24h_pct,
                speed,
            },
            None => ScannedSymbol {
                symbol,
                data_ok: false,
                vol_ratio: 0.0,
                atr_pct: 0.0,
                quote_volume,
                spread_bps,
                change_24h_pct,
                speed: None,
            },
        });
    }

    let scanned = exclude_blocked(scanned, &blocked);

    // 深度只覆盖原池 + 速度排名靠前的候选；dry-run 也取，保证预览与实际一致。
    let mut depth_symbols: Vec<String> = current.clone();
    let mut speed_ranked: Vec<&ScannedSymbol> = scanned
        .iter()
        .filter(|row| row.data_ok && row.speed.is_some() && !current_set.contains(&row.symbol))
        .collect();
    speed_ranked.sort_by(|left, right| {
        speed_score(right)
            .total_cmp(&speed_score(left))
            .then(right.quote_volume.total_cmp(&left.quote_volume))
            .then(left.symbol.cmp(&right.symbol))
    });
    let depth_limit = cfg.target.saturating_mul(4).max(24);
    for row in speed_ranked.iter().take(depth_limit) {
        if !depth_symbols.contains(&row.symbol) {
            depth_symbols.push(row.symbol.clone());
        }
    }
    let mut depth_map: HashMap<String, Option<f64>> = HashMap::with_capacity(depth_symbols.len());
    if cfg.min_depth_usd > 0.0 {
        let mut queue = depth_symbols.into_iter();
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            while tasks.len() < DEPTH_CONCURRENCY {
                let Some(symbol) = queue.next() else { break };
                let provider = provider.clone();
                tasks.spawn(async move {
                    let depth = provider.depth_usd(&symbol, 100.0).await.ok();
                    (symbol, depth)
                });
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            if let Ok((symbol, depth)) = joined {
                depth_map.insert(symbol, depth);
            }
        }
    }
    let depth_ok: Option<HashSet<String>> = if cfg.min_depth_usd > 0.0 {
        Some(
            depth_map
                .iter()
                .filter_map(|(symbol, depth)| {
                    depth
                        .filter(|value| value.is_finite() && *value >= cfg.min_depth_usd)
                        .map(|_| symbol.clone())
                })
                .collect(),
        )
    } else {
        None
    };

    let now = crate::now();
    let rotation = load_rotation_state(db)?;
    let plan = plan_with_speed(&PlanInput {
        current: &current,
        held: &held,
        suspended: &suspended,
        scanned: &scanned,
        gates: &cfg.gates,
        target: cfg.target,
        listing_short: &listing_short,
        min_listing_days: cfg.min_listing_days,
        floors: &cfg.floors,
        depth_ok: depth_ok.as_ref(),
        rotation: &rotation,
        rules: &cfg.rules,
        now,
    });

    if !apply {
        return Ok(plan_result(&plan, scanned.len(), false));
    }
    // 用最新合约表回填池内 TradFi 标记；开仓语境门禁依赖 note 判定类别。
    {
        if let Ok(conn) = db.conn.lock() {
            if let Err(error) = crate::symbols::refresh_pool_notes(&conn, &contracts) {
                tracing::warn!(%error, "刷新交易池 TradFi 备注失败");
            }
        }
    }
    let universe_policy = crate::signal_model::policy::UniversePolicy {
        min_listing_days: cfg.min_listing_days,
        min_quote_volume_24h: cfg.gates.min_24h_quote_volume,
        max_spread_bps: cfg.gates.spread_bps_max,
        min_depth_usd: cfg.min_depth_usd,
    };
    let universe_rows = crate::signal_model::universe::build_rows(
        &contracts,
        &ticker_map,
        &book_map,
        &depth_map,
        &universe_policy,
        now,
    );

    let result = {
        // 锁只覆盖同步落库段，不跨 await，避免 future 失去 Send。
        let conn = db.conn.lock().map_err(|_| "数据库锁不可用".to_string())?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|error| format!("开启换池事务失败: {error}"))?;
        // 二次持仓检查可能跳过删除，对外结果以实际执行列表为准。
        let applied = apply_plan(&tx, &mode, &plan, &contracts)?;
        let mut final_pool: HashSet<String> = plan.keep.iter().cloned().collect();
        final_pool.extend(applied.skipped.iter().cloned());
        final_pool.extend(applied.added.iter().cloned());
        let next_state =
            next_rotation_state(&rotation, &plan, &applied, &cfg.rules, now, &final_pool);
        save_rotation_state(&tx, &next_state)?;
        let replaced = applied.deleted.len();
        let added = applied.added.len();
        let result = merge_applied_result(plan_result(&plan, scanned.len(), true), &plan, &applied);
        let level = if plan.relaxed { "warn" } else { "info" };
        let message = if plan.relaxed {
            format!(
                "自动换池：替换 {replaced} 个，新增 {added} 个（TP 速度达标不足，已按速度补位）"
            )
        } else {
            format!("自动换池：替换 {replaced} 个，新增 {added} 个")
        };
        // last_result 保留完整结果供前端读取；事件表只存精简版，避免候选数组累积膨胀。
        let payload = result.to_string();
        let mut event_payload = result.clone();
        if let Some(map) = event_payload.as_object_mut() {
            let candidate_count = map
                .remove("candidates")
                .as_ref()
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            map.insert("candidate_count".into(), json!(candidate_count));
            // blocked 是面板诊断字段，事件里只留数量，避免每轮把整份原因表塞进事件表。
            let blocked_count = map
                .remove("blocked")
                .as_ref()
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            map.insert("blocked_count".into(), json!(blocked_count));
            let metric_count = map
                .remove("candidate_metrics")
                .as_ref()
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            map.insert("candidate_metric_count".into(), json!(metric_count));
            let pending_count = map
                .remove("pending_confirm")
                .as_ref()
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            map.insert("pending_confirm_count".into(), json!(pending_count));
        }
        // 同一轮落 universe 快照：与换池结果同事务，池与快照不会错位。
        crate::signal_model::universe::persist(&tx, now, &mode, &universe_rows)?;
        if cfg.universe_retention_days > 0 {
            let prune_before =
                now.saturating_sub(cfg.universe_retention_days.saturating_mul(86_400));
            crate::signal_model::universe::prune(&tx, prune_before)?;
        }
        upsert_state(&tx, "symbol_scan.last_run_ts", &now.to_string())?;
        upsert_state(&tx, "symbol_scan.last_result", &payload)?;
        tx.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) VALUES(?1,?2,'symbol_scan',?3,?4)",
            (now, level, message, event_payload.to_string()),
        )
        .map_err(|error| format!("写入换池事件失败: {error}"))?;
        tx.commit()
            .map_err(|error| format!("提交换池事务失败: {error}"))?;
        result
    };
    Ok(result)
}

#[cfg(test)]
mod tests;
