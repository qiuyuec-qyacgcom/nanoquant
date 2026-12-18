//! 序列训练数据集：按标的分块保存通道/上下文，样本只保存窗口结束位置。
//!
//! 训练与推理共用 `nq_qxqy::seq` 的通道计算，避免两套特征实现。

use std::collections::BTreeMap;

use nanoquant_model_sdk::{
    Bar as SdkBar, FeatureFrame, MarketContext, SymbolFeatures, MARKET_EXTRAS_KEY,
};
use nq_qxqy::seq::{self, CONTEXT_FEATURES, SEQ_LEN};
use nq_qxqy::timeframe::scale_horizon_bars;

use crate::backtest::data::{Bar, Dataset};
use crate::backtest::RunConfig;

/// 标签障碍倍数；与权重文件里的 `label.stop_atr` 保持一致。
pub const LABEL_STOP_ATR: f64 = 1.2;
/// 标签持有窗口（1h 基准）；与权重文件里的 `label.horizon_bars` 保持一致。
pub const LABEL_HORIZON_BARS: i64 = 8;

pub const LABEL_UP: u8 = 0;
pub const LABEL_DOWN: u8 = 1;
pub const LABEL_FLAT: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleIndex {
    pub symbol: usize,
    pub end: usize,
    pub ts: i64,
}

#[derive(Debug, Clone)]
pub struct SeqDataset {
    pub symbols: Vec<String>,
    /// 每标的逐 bar 的动态通道；v1 为 7 维，v2 JSON packet 为 63 维。
    pub channels: Vec<Vec<Vec<f32>>>,
    pub channel_version: u32,
    pub channel_dim: usize,
    pub contexts: Vec<Vec<[f32; CONTEXT_FEATURES]>>,
    pub labels: Vec<Vec<Option<u8>>>,
    /// 前向收益标签（ATR 单位，带符号）；与 `labels` 同形，缺失为 `None`。
    pub returns: Vec<Vec<Option<f32>>>,
    pub indices: Vec<SampleIndex>,
    pub interval_ms: i64,
    /// 前向收益使用的持有窗口（bar 数），按周期换算后的值。
    pub label_horizon: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormStats {
    pub seq_mean: Vec<f32>,
    pub seq_std: Vec<f32>,
    pub context_mean: Vec<f32>,
    pub context_std: Vec<f32>,
    pub context_median: Vec<f32>,
    pub clip: f32,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AuditReport {
    pub symbols: usize,
    pub samples: usize,
    pub class_counts: [usize; 3],
    pub missing_rates: [f64; CONTEXT_FEATURES],
    pub interval_ms: i64,
    pub seq_len: usize,
    /// 带前向收益标签的样本数；应等于 `samples`。
    pub return_samples: usize,
}

pub fn sdk_bar(bar: &Bar) -> SdkBar {
    SdkBar {
        open_time: bar.open_time,
        close_time: bar.close_time,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        volume: bar.volume,
    }
}

/// triple-barrier 标签：下一根开盘入场，同根双触保守记为 flat。
pub fn label_at(bars: &[SdkBar], index: usize, stop_atr: f64, horizon: usize) -> Option<u8> {
    if horizon == 0 || index + 1 >= bars.len() || index + horizon >= bars.len() {
        return None;
    }
    let atr = nq_qxqy::indicators::atr_pct(&bars[..=index], 14)?;
    if !atr.is_finite() || atr <= 0.0 || !stop_atr.is_finite() || stop_atr <= 0.0 {
        return None;
    }
    let entry = bars[index + 1].open;
    if !entry.is_finite() || entry <= 0.0 {
        return None;
    }
    let upper = entry * (1.0 + stop_atr * atr / 100.0);
    let lower = entry * (1.0 - stop_atr * atr / 100.0);
    for bar in &bars[index + 1..=index + horizon] {
        let hit_up = bar.high >= upper;
        let hit_down = bar.low <= lower;
        if hit_up && hit_down {
            return Some(LABEL_FLAT);
        }
        if hit_up {
            return Some(LABEL_UP);
        }
        if hit_down {
            return Some(LABEL_DOWN);
        }
    }
    Some(LABEL_FLAT)
}

/// 前向收益标签：`close_{t+h}/close_t − 1` 除以 `t` 收盘的 ATR14 百分比，单位为 ATR。
///
/// 与设计文档 §15 的 `r_{t,h}` 定义一致；缺失或非有限时返回 `None`。
pub fn forward_return_atr(bars: &[SdkBar], index: usize, horizon: usize) -> Option<f32> {
    if horizon == 0 {
        return None;
    }
    let base = bars.get(index)?;
    let target = bars.get(index + horizon)?;
    if base.close <= 0.0 || target.close <= 0.0 {
        return None;
    }
    let atr = nq_qxqy::indicators::atr_pct(&bars[..=index], 14)?;
    if !atr.is_finite() || atr <= 0.0 {
        return None;
    }
    let value = (target.close / base.close - 1.0) / (atr / 100.0);
    if value.is_finite() {
        Some(value as f32)
    } else {
        None
    }
}

/// 计划标签的列顺序（冻结）；`plan.bin` 每行按此顺序写 4 个小端 f32。
pub const PLAN_FIELDS: [&str; 4] = ["target_atr", "eta_bars", "entry_offset_atr", "timing"];
/// `target_atr` 的上限：单笔计划最多按 10 ATR 计。
pub const PLAN_TARGET_ATR_CAP: f64 = 10.0;
/// 计划标签的 ATR 周期；与标签（`label_at`）保持一致。
const PLAN_ATR_PERIOD: usize = 14;

/// 计划标签：把三重障碍标签翻译成「目标 / 到达时间 / 入场偏移 / 时效」四个回归目标。
///
/// 记 `t = index`（最后一根已收盘 bar），`close_t = bars[t].close`，
/// `atr_t = atr_pct(&bars[..=t], 14)`（百分比），`entry = bars[t+1].open`，`h = horizon`，
/// `k = max(1, min(4, h / 2))`：
/// - 标签 up：`target_atr = max_j (high_j − entry) / entry / (atr_t / 100)`（上限 10）；
///   `eta_bars` = 首个 `high_j ≥ entry × (1 + stop_atr × atr_t / 100)` 的 j，没有则 h；
///   `entry_offset_atr = (min_{j≤k} low_j − close_t) / close_t / (atr_t / 100)`。
/// - 标签 down：`target_atr = max_j (entry − low_j) / entry / (atr_t / 100)`（上限 10）；
///   `eta_bars` = 首个 `low_j ≤ entry × (1 − stop_atr × atr_t / 100)` 的 j，没有则 h；
///   `entry_offset_atr = −(max_{j≤k} high_j − close_t) / close_t / (atr_t / 100)`。
/// - `timing = 1 if eta_bars ≤ h / 2 else 0`。
///
/// 标签为 flat 或缺失、horizon 不足、ATR 非法或 ≤ 0、入场价 ≤ 0 时四列全部写 NaN；
/// 任何一列算出非有限值时整行写 NaN，保证行级有效性一致。
pub fn plan_at(
    bars: &[SdkBar],
    index: usize,
    horizon: usize,
    stop_atr: f64,
    label: Option<u8>,
) -> [f32; 4] {
    const NAN_ROW: [f32; 4] = [f32::NAN; 4];
    let Some(direction @ (LABEL_UP | LABEL_DOWN)) = label else {
        return NAN_ROW;
    };
    if horizon == 0 || !stop_atr.is_finite() || stop_atr <= 0.0 {
        return NAN_ROW;
    }
    if index + 1 >= bars.len() || index + horizon >= bars.len() {
        return NAN_ROW;
    }
    let Some(atr) = nq_qxqy::indicators::atr_pct(&bars[..=index], PLAN_ATR_PERIOD) else {
        return NAN_ROW;
    };
    let close = bars[index].close;
    let entry = bars[index + 1].open;
    if !atr.is_finite() || atr <= 0.0 || !close.is_finite() || close <= 0.0 {
        return NAN_ROW;
    }
    if !entry.is_finite() || entry <= 0.0 {
        return NAN_ROW;
    }
    let atr_fraction = atr / 100.0;
    let window = &bars[index + 1..=index + horizon];
    // k = max(1, min(4, h / 2))；任何 h ≥ 1 都有 k ≤ h。
    let near = &window[..(horizon / 2).clamp(1, 4)];
    let (target, eta, offset) = if direction == LABEL_UP {
        let upper = entry * (1.0 + stop_atr * atr_fraction);
        let target = window
            .iter()
            .map(|bar| (bar.high - entry) / entry / atr_fraction)
            .fold(f64::NEG_INFINITY, f64::max);
        let eta = window
            .iter()
            .position(|bar| bar.high >= upper)
            .map_or(horizon, |position| position + 1);
        let lowest = near.iter().map(|bar| bar.low).fold(f64::INFINITY, f64::min);
        (target, eta, (lowest - close) / close / atr_fraction)
    } else {
        let lower = entry * (1.0 - stop_atr * atr_fraction);
        let target = window
            .iter()
            .map(|bar| (entry - bar.low) / entry / atr_fraction)
            .fold(f64::NEG_INFINITY, f64::max);
        let eta = window
            .iter()
            .position(|bar| bar.low <= lower)
            .map_or(horizon, |position| position + 1);
        let highest = near
            .iter()
            .map(|bar| bar.high)
            .fold(f64::NEG_INFINITY, f64::max);
        (target, eta, -((highest - close) / close / atr_fraction))
    };
    let row = [
        target.min(PLAN_TARGET_ATR_CAP) as f32,
        eta as f32,
        offset as f32,
        if eta <= horizon / 2 { 1.0 } else { 0.0 },
    ];
    if row.iter().all(|value| value.is_finite()) {
        row
    } else {
        NAN_ROW
    }
}

/// 逐 bar 的原始上下文（未经特征变换），与 `SeqDataset` 的各分块等长。
///
/// 字段与推理侧 `SymbolFeatures` / `MarketContext` 一一对应，缺失保持 `None`；
/// 数据集构建器没有的输入（盘口、CVD、深度、上市天数、截面 z-score）不在这里。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SampleInputs {
    pub funding_rate: Option<f64>,
    pub funding_percentile: Option<f64>,
    pub oi_change_pct: Option<f64>,
    pub spread_bps: Option<f64>,
    pub quote_volume_24h: Option<f64>,
    pub cross_section_rank: Option<f64>,
    pub taker_delta: Option<f64>,
    pub btc_return_24h: Option<f64>,
    pub universe_size: i64,
    pub median_spread_bps: Option<f64>,
    /// 市场级：同一时间点 24h 收益高于 BTC 的标的占比。
    pub breadth_pct: Option<f64>,
    /// 标的级：同一截面内按 ATR% 升序的名次，归一到 `[0,1]`。
    pub vol_rank: Option<f64>,
    /// 按该 bar 时点取回的扩展输入（上下文历史 + 新闻）；没有读取器时为空。
    pub extras: crate::signal_model::extras::FrameExtras,
}

/// 旁路文件（证据 / 计划标签）需要的原始输入，按 `SeqDataset::symbols` 顺序分块。
#[derive(Debug, Clone, Default)]
pub struct SideInputs {
    /// 各标的的 SDK K 线，与 `SeqDataset::channels` 等长同下标。
    pub bars: Vec<Vec<SdkBar>>,
    /// 各标的逐 bar 的原始上下文。
    pub inputs: Vec<Vec<SampleInputs>>,
}

/// 证据帧的 K 线窗口；与模型 crate 的 `MAX_EVIDENCE_BARS` 一致。
pub const EVIDENCE_WINDOW_BARS: usize = nq_qxqy::evidence::MAX_EVIDENCE_BARS;

/// 单标的证据帧的复用缓冲区：每个样本只改写内容，不重新分配 K 线与帧结构。
pub struct EvidenceFrameBuilder {
    frame: FeatureFrame,
}

impl Default for EvidenceFrameBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl EvidenceFrameBuilder {
    pub fn new() -> Self {
        let frame = FeatureFrame {
            as_of: 0,
            mode: "replay".into(),
            symbols: vec![SymbolFeatures {
                symbol: String::new(),
                candles_1h: Vec::with_capacity(EVIDENCE_WINDOW_BARS),
                ..Default::default()
            }],
            market: MarketContext {
                regime: "unknown".into(),
                universe_size: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        Self { frame }
    }

    /// 装入样本（`end` = 最后一根已收盘 bar 的下标）并返回特征帧。
    ///
    /// `as_of` 取该 bar 的收盘时间；`candles_1h` 取最近 `EVIDENCE_WINDOW_BARS` 根，
    /// 4h/1d 留空；市场状态保持 `unknown`。
    pub fn load(
        &mut self,
        symbol: &str,
        bars: &[SdkBar],
        end: usize,
        inputs: &SampleInputs,
    ) -> &FeatureFrame {
        let start = (end + 1).saturating_sub(EVIDENCE_WINDOW_BARS);
        let features = &mut self.frame.symbols[0];
        features.symbol.clear();
        features.symbol.push_str(symbol);
        features.candles_1h.clear();
        features.candles_1h.extend_from_slice(&bars[start..=end]);
        features.funding_rate = inputs.funding_rate;
        features.funding_percentile = inputs.funding_percentile;
        features.oi_change_pct = inputs.oi_change_pct;
        features.taker_buy_sell_delta = inputs.taker_delta;
        features.spread_bps = inputs.spread_bps;
        features.quote_volume_24h = inputs.quote_volume_24h;
        features.cross_section_rank = inputs.cross_section_rank;
        self.frame.as_of = bars[end].close_time;
        self.frame.market.btc_return_24h = inputs.btc_return_24h;
        self.frame.market.universe_size = inputs.universe_size.max(1);
        self.frame.market.median_spread_bps = inputs.median_spread_bps;
        // 引擎会从单标的帧自行推导广度/波动名次；这里用真实截面值覆盖。
        self.frame.extras.clear();
        if let Some(value) = inputs.vol_rank {
            let mut map = BTreeMap::new();
            map.insert("vol_rank".to_string(), value);
            self.frame.extras.insert(symbol.to_string(), map);
        }
        if let Some(value) = inputs.breadth_pct {
            let mut map = BTreeMap::new();
            map.insert("breadth_pct".to_string(), value);
            self.frame.extras.insert(MARKET_EXTRAS_KEY.to_string(), map);
        }
        // 上下文历史与新闻：按该 bar 收盘时刻取回的扩展输入。
        inputs.extras.apply(&mut self.frame);
        &self.frame
    }
}

/// 与推理侧 `cross_section_rank` 一致：已排序序列里并列值取中点名次，再按 `[0,1]` 归一。
fn assign_midpoint_ranks<T>(sorted: &[T], value: impl Fn(&T) -> f64, mut assign: impl FnMut(&T, f64)) {
    let count = sorted.len();
    let mut cursor = 0usize;
    while cursor < count {
        let mut end = cursor + 1;
        while end < count && value(&sorted[end]) == value(&sorted[cursor]) {
            end += 1;
        }
        let rank = if count <= 1 {
            0.5
        } else {
            let midpoint = (cursor as f64 + (end - 1) as f64) / 2.0;
            midpoint / (count - 1) as f64
        };
        for item in &sorted[cursor..end] {
            assign(item, rank);
        }
        cursor = end;
    }
}

struct SymbolWork {
    symbol: String,
    bars: Vec<Bar>,
    sdk: Vec<SdkBar>,
    channels: Vec<Vec<f32>>,
    contexts: Vec<[f32; CONTEXT_FEATURES]>,
    labels: Vec<Option<u8>>,
    returns: Vec<Option<f32>>,
    inputs: Vec<SampleInputs>,
}

pub fn build(
    dataset: &Dataset,
    config: &RunConfig,
    start_ts: i64,
    end_ts: i64,
    label_horizon: i64,
    label_stop_atr: f64,
) -> Result<SeqDataset, String> {
    build_with_channel_version(
        dataset,
        config,
        start_ts,
        end_ts,
        label_horizon,
        label_stop_atr,
        nq_qxqy::seq::CHANNEL_VERSION,
    )
}

/// 指定通道版本构建训练集；v2 使用 ASTRA JSON packet 特征。
pub fn build_with_channel_version(
    dataset: &Dataset,
    config: &RunConfig,
    start_ts: i64,
    end_ts: i64,
    label_horizon: i64,
    label_stop_atr: f64,
    channel_version: u32,
) -> Result<SeqDataset, String> {
    build_inner(
        dataset,
        config,
        start_ts,
        end_ts,
        label_horizon,
        label_stop_atr,
        false,
        channel_version,
    )
    .map(|(data, _)| data)
}

/// 指定通道版本的旁路构建；v2 使用 ASTRA JSON packet 特征。
pub fn build_with_side_and_channel_version(
    dataset: &Dataset,
    config: &RunConfig,
    start_ts: i64,
    end_ts: i64,
    label_horizon: i64,
    label_stop_atr: f64,
    channel_version: u32,
) -> Result<(SeqDataset, SideInputs), String> {
    let (data, side) = build_inner(
        dataset,
        config,
        start_ts,
        end_ts,
        label_horizon,
        label_stop_atr,
        true,
        channel_version,
    )?;
    let side = side.ok_or_else(|| "旁路输入未生成".to_string())?;
    Ok((data, side))
}

/// 按样本时点取扩展输入：上下文历史逐条取，新闻用预加载的行聚合。
fn sample_extras(
    dataset: &Dataset,
    news_rows: &[crate::news::NewsRow],
    symbol: &str,
    ts: i64,
) -> crate::signal_model::extras::FrameExtras {
    let Some(loader) = &dataset.context_loader else {
        return crate::signal_model::extras::FrameExtras::new();
    };
    let symbols = vec![symbol.to_string()];
    let mut extras = loader.context_at(&symbols, ts);
    crate::signal_model::context_history::add_news(
        &mut extras,
        news_rows,
        &symbols,
        ts,
        crate::signal_model::context_history::DEFAULT_NEWS_WINDOW_MIN,
        crate::signal_model::context_history::DEFAULT_NEWS_MIN_IMPORTANCE,
    );
    extras
}

fn build_inner(
    dataset: &Dataset,
    config: &RunConfig,
    start_ts: i64,
    end_ts: i64,
    label_horizon: i64,
    label_stop_atr: f64,
    with_side: bool,
    channel_version: u32,
) -> Result<(SeqDataset, Option<SideInputs>), String> {
    if channel_version != nq_qxqy::seq::CHANNEL_VERSION
        && channel_version != nq_qxqy::json::JSON_CHANNEL_VERSION
    {
        return Err(format!("不支持的通道版本: {channel_version}"));
    }
    let interval_ms = crate::history::interval_ms(&config.timeframe)
        .ok_or_else(|| format!("未知周期: {}", config.timeframe))?;
    let channel_count = seq::channel_count(channel_version);
    let horizon = scale_horizon_bars(label_horizon.max(1), interval_ms).max(1) as usize;
    let bars_24h = ((24 * 3_600_000) / interval_ms.max(1)).max(1) as usize;

    // 旁路导出：新闻一次性取窗口内的全部行，上下文历史按样本时点逐条取。
    let news_rows = if with_side {
        dataset
            .context_loader
            .as_ref()
            .map(|loader| {
                loader.news_rows(
                    start_ts - crate::signal_model::context_history::DEFAULT_NEWS_WINDOW_MIN * 60_000,
                    end_ts,
                )
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut works: Vec<SymbolWork> = Vec::new();
    for symbol in &config.symbols {
        let Some(bars) = dataset.bars.get(symbol) else {
            continue;
        };
        if bars.len() < SEQ_LEN + horizon + 1 {
            continue;
        }
        let sdk: Vec<SdkBar> = bars.iter().map(sdk_bar).collect();
        let channels: Vec<Vec<f32>> = if channel_version == nq_qxqy::json::JSON_CHANNEL_VERSION {
            nq_qxqy::json::json_channels(&sdk)
        } else {
            (0..sdk.len())
                .map(|index| {
                    seq::channel_at(&sdk, index)
                        .map(|row| row.to_vec())
                        .unwrap_or_else(|| vec![f32::NAN; nq_qxqy::seq::SEQ_CHANNELS])
                })
                .collect()
        };
        works.push(SymbolWork {
            symbol: symbol.clone(),
            bars: bars.clone(),
            sdk,
            channels,
            contexts: Vec::new(),
            labels: Vec::new(),
            returns: Vec::new(),
            inputs: Vec::new(),
        });
    }
    if works.is_empty() {
        return Err("没有满足 128 根历史的标的".into());
    }

    // 每个时间点的 24h 收益，用于截面排名和 BTC 上下文；附带 bar 下标供波动名次复用。
    let mut returns_by_ts: BTreeMap<i64, Vec<(usize, usize, f64)>> = BTreeMap::new();
    let mut btc_returns: BTreeMap<i64, f64> = BTreeMap::new();
    for (symbol_index, work) in works.iter().enumerate() {
        for index in bars_24h..work.sdk.len() {
            let current = work.sdk[index].close;
            let base = work.sdk[index - bars_24h].close;
            if base <= 0.0 || current <= 0.0 {
                continue;
            }
            let value = (current / base - 1.0) * 100.0;
            if !value.is_finite() {
                continue;
            }
            returns_by_ts
                .entry(work.sdk[index].close_time)
                .or_default()
                .push((symbol_index, index, value));
            if work.symbol == "BTCUSDT" {
                btc_returns.insert(work.sdk[index].close_time, value);
            }
        }
    }
    let mut ranks: Vec<BTreeMap<i64, f64>> = vec![BTreeMap::new(); works.len()];
    // 旁路输入：波动名次按 bar 下标存，广度按时间点存。
    let mut vol_ranks: Vec<Vec<Option<f64>>> = if with_side {
        works
            .iter()
            .map(|work| vec![None; work.sdk.len()])
            .collect()
    } else {
        Vec::new()
    };
    let mut breadth_by_ts: BTreeMap<i64, f64> = BTreeMap::new();
    let mut universe_by_ts: BTreeMap<i64, i64> = BTreeMap::new();
    for (ts, mut values) in returns_by_ts {
        universe_by_ts.insert(ts, values.len() as i64);
        if with_side {
            if let Some(btc) = btc_returns.get(&ts) {
                let above = values.iter().filter(|(_, _, value)| value > btc).count();
                breadth_by_ts.insert(ts, above as f64 / values.len() as f64);
            }
        }
        values.sort_by(|left, right| left.2.total_cmp(&right.2));
        // 与推理侧 `cross_section_rank` 完全一致：并列值取中点名次。
        assign_midpoint_ranks(&values, |item| item.2, |(symbol_index, _, _), rank| {
            ranks[*symbol_index].insert(ts, rank);
        });
        if with_side {
            // 同一截面内按 ATR% 升序取名次，口径与 `cross_section_rank` 一致；无 ATR 的标的不入列。
            let mut by_atr: Vec<(usize, usize, f64)> = values
                .iter()
                .filter_map(|(symbol_index, index, _)| {
                    nq_qxqy::indicators::atr_pct(&works[*symbol_index].sdk[..=*index], PLAN_ATR_PERIOD)
                        .filter(|value| value.is_finite())
                        .map(|value| (*symbol_index, *index, value))
                })
                .collect();
            by_atr.sort_by(|left, right| left.2.total_cmp(&right.2));
            assign_midpoint_ranks(&by_atr, |item| item.2, |(symbol_index, index, _), rank| {
                vol_ranks[*symbol_index][*index] = Some(rank);
            });
        }
    }

    let spread = config.costs.spread_bps;
    let symbol_count = works.len() as i64;
    let mut indices = Vec::new();
    for (symbol_index, work) in works.iter_mut().enumerate() {
        let mut contexts = Vec::with_capacity(work.sdk.len());
        let mut labels = Vec::with_capacity(work.sdk.len());
        let mut returns = Vec::with_capacity(work.sdk.len());
        let mut inputs = if with_side {
            Vec::with_capacity(work.sdk.len())
        } else {
            Vec::new()
        };
        let mut oi_cursor = 0usize;
        let oi_points = dataset.open_interest.get(&work.symbol);
        // v2 上下文：taker 流与资金费分位也按游标推进，避免逐 bar 线性查找。
        let funding_points = dataset.funding.get(&work.symbol);
        let funding_normalized: Vec<f64> = funding_points
            .map(|points| {
                (0..points.len())
                    .map(|index| crate::funding::rate_8h_at(points, index))
                    .collect()
            })
            .unwrap_or_default();
        let mut funding_cursor = 0usize;
        let flow_points = dataset.flow.get(&work.symbol);
        let mut flow_cursor = 0usize;
        let mut quote_prefix = vec![0.0f64; work.bars.len() + 1];
        for index in 0..work.bars.len() {
            quote_prefix[index + 1] =
                quote_prefix[index] + work.bars[index].close * work.bars[index].volume;
        }
        for index in 0..work.sdk.len() {
            let ts = work.sdk[index].close_time;
            let oi_change = if let Some(points) = oi_points {
                while oi_cursor + 1 < points.len() && points[oi_cursor + 1].ts <= ts {
                    oi_cursor += 1;
                }
                points
                    .get(oi_cursor)
                    .filter(|point| point.ts <= ts)
                    .map(|point| point.change_pct)
            } else {
                None
            };
            let (funding_rate, funding_percentile) = if let Some(points) = funding_points {
                while funding_cursor + 1 < points.len() && points[funding_cursor + 1].ts <= ts {
                    funding_cursor += 1;
                }
                if points.get(funding_cursor).is_some_and(|point| point.ts <= ts) {
                    // 与实盘/回测同一口径：先按各自结算周期折算到 8h，再按固定 30 天时间窗取分位。
                    let current = funding_normalized[funding_cursor];
                    let percentile = crate::funding::percentile_30d_precomputed(
                        points,
                        &funding_normalized,
                        ts,
                        Some(current),
                    );
                    (Some(current), percentile)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
            let taker_delta = if let Some(points) = flow_points {
                while flow_cursor + 1 < points.len() && points[flow_cursor + 1].ts <= ts {
                    flow_cursor += 1;
                }
                points
                    .get(flow_cursor)
                    .filter(|point| point.ts <= ts)
                    .and_then(|point| {
                        let total = point.buy_volume + point.sell_volume;
                        if total > 0.0 {
                            Some((point.buy_volume - point.sell_volume) / total)
                        } else {
                            None
                        }
                    })
            } else {
                None
            };
            // 与推理侧 `quote_volume_24h` 完全一致：取最近 bars_24h 根（不含更早）。
            let start = (index + 1).saturating_sub(bars_24h);
            let quote_volume = quote_prefix[index + 1] - quote_prefix[start];
            let market = MarketContext {
                regime: "unknown".into(),
                btc_return_24h: btc_returns.get(&ts).copied(),
                universe_size: universe_by_ts
                    .get(&ts)
                    .copied()
                    .unwrap_or(symbol_count)
                    .max(1),
                median_spread_bps: Some(spread),
            };
            contexts.push(seq::context_at_v2(
                &work.sdk[..=index],
                funding_rate,
                oi_change,
                Some(spread),
                Some(quote_volume),
                ranks[symbol_index].get(&ts).copied(),
                taker_delta,
                funding_percentile,
                &market,
            ));
            labels.push(label_at(&work.sdk, index, label_stop_atr, horizon));
            returns.push(forward_return_atr(&work.sdk, index, horizon));
            if with_side {
                inputs.push(SampleInputs {
                    funding_rate,
                    funding_percentile,
                    oi_change_pct: oi_change,
                    spread_bps: Some(spread),
                    quote_volume_24h: Some(quote_volume),
                    cross_section_rank: ranks[symbol_index].get(&ts).copied(),
                    taker_delta,
                    btc_return_24h: market.btc_return_24h,
                    universe_size: market.universe_size,
                    median_spread_bps: market.median_spread_bps,
                    breadth_pct: breadth_by_ts.get(&ts).copied(),
                    vol_rank: vol_ranks
                        .get(symbol_index)
                        .and_then(|values| values.get(index).copied().flatten()),
                    extras: sample_extras(dataset, &news_rows, &work.symbol, ts),
                });
            }
        }

        for index in 0..work.sdk.len() {
            if index + 1 < SEQ_LEN {
                continue;
            }
            let ts = work.sdk[index].close_time;
            if ts < start_ts || ts > end_ts {
                continue;
            }
            if index + horizon >= work.sdk.len() || work.sdk[index + horizon].close_time > end_ts {
                continue;
            }
            let Some(label) = labels[index] else {
                continue;
            };
            let window = &work.channels[index + 1 - SEQ_LEN..=index];
            if window
                .iter()
                .any(|row| row.iter().any(|value| !value.is_finite()))
            {
                continue;
            }
            let _ = label;
            indices.push(SampleIndex {
                symbol: symbol_index,
                end: index,
                ts,
            });
        }
        work.contexts = contexts;
        work.labels = labels;
        work.returns = returns;
        work.inputs = inputs;
    }

    let symbols = works.iter().map(|work| work.symbol.clone()).collect();
    let mut channels = Vec::with_capacity(works.len());
    let mut contexts = Vec::with_capacity(works.len());
    let mut labels = Vec::with_capacity(works.len());
    let mut returns = Vec::with_capacity(works.len());
    let mut side_bars = Vec::with_capacity(if with_side { works.len() } else { 0 });
    let mut side_inputs = Vec::with_capacity(if with_side { works.len() } else { 0 });
    for work in works {
        channels.push(work.channels);
        contexts.push(work.contexts);
        labels.push(work.labels);
        returns.push(work.returns);
        if with_side {
            side_bars.push(work.sdk);
            side_inputs.push(work.inputs);
        }
    }
    let side = with_side.then_some(SideInputs {
        bars: side_bars,
        inputs: side_inputs,
    });
    Ok((
        SeqDataset {
            symbols,
            channels,
            channel_version,
            channel_dim: channel_count,
            contexts,
            labels,
            returns,
            indices,
            interval_ms,
            label_horizon: horizon,
        },
        side,
    ))
}

impl SeqDataset {
    pub fn sample(
        &self,
        index: SampleIndex,
    ) -> (&[Vec<f32>], &[f32; CONTEXT_FEATURES], u8) {
        let start = index.end + 1 - SEQ_LEN;
        let window = &self.channels[index.symbol][start..=index.end];
        let context = &self.contexts[index.symbol][index.end];
        let label = self.labels[index.symbol][index.end].unwrap_or(LABEL_FLAT);
        (window, context, label)
    }

    /// 样本的前向收益标签（ATR 单位）。
    pub fn return_at(&self, index: SampleIndex) -> Option<f32> {
        self.returns[index.symbol].get(index.end).copied().flatten()
    }

    pub fn class_counts(&self) -> [usize; 3] {
        let mut counts = [0usize; 3];
        for index in &self.indices {
            let label = self.labels[index.symbol][index.end].unwrap_or(LABEL_FLAT) as usize;
            if label < counts.len() {
                counts[label] += 1;
            }
        }
        counts
    }

    pub fn missing_rates(&self) -> [f64; CONTEXT_FEATURES] {
        let mut missing = [0usize; CONTEXT_FEATURES];
        let mut total = 0usize;
        for index in &self.indices {
            let context = &self.contexts[index.symbol][index.end];
            for (feature, value) in context.iter().enumerate() {
                if !value.is_finite() {
                    missing[feature] += 1;
                }
            }
            total += 1;
        }
        let mut rates = [0.0f64; CONTEXT_FEATURES];
        if total > 0 {
            for (rate, count) in rates.iter_mut().zip(missing.iter()) {
                *rate = *count as f64 / total as f64;
            }
        }
        rates
    }

    pub fn audit(&self) -> AuditReport {
        AuditReport {
            symbols: self.symbols.len(),
            samples: self.indices.len(),
            class_counts: self.class_counts(),
            missing_rates: self.missing_rates(),
            interval_ms: self.interval_ms,
            seq_len: SEQ_LEN,
            return_samples: self
                .indices
                .iter()
                .filter(|index| self.return_at(**index).is_some())
                .count(),
        }
    }

    pub fn norm_stats(&self) -> NormStats {
        let mut seq_sum = vec![0.0f64; self.channel_dim];
        let mut seq_sq = vec![0.0f64; self.channel_dim];
        let mut seq_count = vec![0usize; self.channel_dim];
        let mut context_sum = [0.0f64; CONTEXT_FEATURES];
        let mut context_sq = [0.0f64; CONTEXT_FEATURES];
        let mut context_count = [0usize; CONTEXT_FEATURES];
        let mut context_values: Vec<Vec<f32>> = vec![Vec::new(); CONTEXT_FEATURES];

        for index in &self.indices {
            let (window, context, _) = self.sample(*index);
            for row in window {
                for (feature, value) in row.iter().enumerate() {
                    if value.is_finite() {
                        seq_sum[feature] += *value as f64;
                        seq_sq[feature] += (*value as f64) * (*value as f64);
                        seq_count[feature] += 1;
                    }
                }
            }
            for (feature, value) in context.iter().enumerate() {
                if value.is_finite() {
                    context_sum[feature] += *value as f64;
                    context_sq[feature] += (*value as f64) * (*value as f64);
                    context_count[feature] += 1;
                    context_values[feature].push(*value);
                }
            }
        }

        let mut seq_mean = vec![0.0f32; self.channel_dim];
        let mut seq_std = vec![1.0f32; self.channel_dim];
        for feature in 0..self.channel_dim {
            if seq_count[feature] > 0 {
                let mean = seq_sum[feature] / seq_count[feature] as f64;
                let variance = (seq_sq[feature] / seq_count[feature] as f64 - mean * mean).max(0.0);
                seq_mean[feature] = mean as f32;
                seq_std[feature] = variance.sqrt().max(1e-6) as f32;
            }
        }
        let mut context_mean = vec![0.0f32; CONTEXT_FEATURES];
        let mut context_std = vec![1.0f32; CONTEXT_FEATURES];
        let mut context_median = vec![0.0f32; CONTEXT_FEATURES];
        for feature in 0..CONTEXT_FEATURES {
            if context_count[feature] > 0 {
                let mean = context_sum[feature] / context_count[feature] as f64;
                let variance =
                    (context_sq[feature] / context_count[feature] as f64 - mean * mean).max(0.0);
                context_mean[feature] = mean as f32;
                context_std[feature] = variance.sqrt().max(1e-6) as f32;
                let values = &mut context_values[feature];
                values.sort_by(f32::total_cmp);
                let middle = values.len() / 2;
                context_median[feature] = if values.len().is_multiple_of(2) {
                    (values[middle - 1] + values[middle]) / 2.0
                } else {
                    values[middle]
                };
            }
        }
        NormStats {
            seq_mean,
            seq_std,
            context_mean,
            context_std,
            context_median,
            clip: 5.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::data::Dataset;
    use crate::backtest::RunConfig;

    const HOUR_MS: i64 = 3_600_000;

    fn bars(count: usize, start: f64, step: f64) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = start + index as f64 * step;
                Bar {
                    open_time: index as i64 * HOUR_MS,
                    close_time: (index as i64 + 1) * HOUR_MS,
                    open: close,
                    high: close * 1.01,
                    low: close * 0.99,
                    close,
                    volume: 10.0,
                }
            })
            .collect()
    }

    fn sdk_bars(count: usize, start: f64, step: f64) -> Vec<SdkBar> {
        bars(count, start, step).iter().map(sdk_bar).collect()
    }

    #[test]
    fn label_up_down_flat_and_timeout() {
        let mut up = sdk_bars(20, 100.0, 0.0);
        up[16].high = 103.0;
        up[16].low = 99.0;
        assert_eq!(label_at(&up, 15, 1.0, 3), Some(LABEL_UP));

        let mut down = sdk_bars(20, 100.0, 0.0);
        down[16].high = 101.0;
        down[16].low = 97.0;
        assert_eq!(label_at(&down, 15, 1.0, 3), Some(LABEL_DOWN));

        let mut both = sdk_bars(20, 100.0, 0.0);
        both[16].high = 103.0;
        both[16].low = 97.0;
        assert_eq!(label_at(&both, 15, 1.0, 3), Some(LABEL_FLAT));

        let timeout = sdk_bars(20, 100.0, 0.0);
        assert_eq!(label_at(&timeout, 15, 1.0, 3), Some(LABEL_FLAT));
    }

    #[test]
    fn label_needs_full_horizon() {
        assert!(label_at(&sdk_bars(12, 100.0, 0.0), 10, 1.0, 3).is_none());
    }

    #[test]
    fn forward_return_matches_manual_atr_conversion() {
        let sdk = sdk_bars(30, 100.0, 1.0);
        let atr = nq_qxqy::indicators::atr_pct(&sdk[..=20], 14).expect("应能算出 ATR");
        let expected = ((sdk[23].close / sdk[20].close - 1.0) / (atr / 100.0)) as f32;
        let value = forward_return_atr(&sdk, 20, 3).expect("应能算出前向收益");
        assert!((value - expected).abs() < 1e-5, "{value} vs {expected}");
        assert!(value > 0.0);
        assert!(forward_return_atr(&sdk, 28, 3).is_none());
        assert!(forward_return_atr(&sdk, 20, 0).is_none());
    }

    #[test]
    fn build_produces_samples_with_expected_shapes() {
        let mut bars_map = BTreeMap::new();
        bars_map.insert("BTCUSDT".to_string(), bars(260, 100.0, 0.1));
        bars_map.insert("ETHUSDT".to_string(), bars(260, 50.0, 0.05));
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 260 * HOUR_MS, "test"),
            bars_map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into(), "ETHUSDT".into()],
            timeframe: "1h".into(),
            ..RunConfig::default()
        };
        let data = build(&dataset, &config, 0, 260 * HOUR_MS, LABEL_HORIZON_BARS, LABEL_STOP_ATR)
            .unwrap();
        assert!(!data.indices.is_empty());
        let index = data.indices[0];
        let (window, context, label) = data.sample(index);
        assert_eq!(window.len(), SEQ_LEN);
        assert_eq!(context.len(), CONTEXT_FEATURES);
        assert!(label <= LABEL_FLAT);
        let audit = data.audit();
        assert_eq!(audit.samples, data.indices.len());
        assert_eq!(audit.class_counts.iter().sum::<usize>(), data.indices.len());
        assert_eq!(audit.return_samples, data.indices.len());
        assert_eq!(data.returns.len(), data.symbols.len());
        assert!(data.return_at(index).is_some());
        assert!(data.label_horizon > 0);
    }

    #[test]
    fn short_history_is_skipped() {
        let mut bars_map = BTreeMap::new();
        bars_map.insert("BTCUSDT".to_string(), bars(50, 100.0, 0.1));
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 50 * HOUR_MS, "test"),
            bars_map,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            timeframe: "1h".into(),
            ..RunConfig::default()
        };
        assert!(build(&dataset, &config, 0, 50 * HOUR_MS, LABEL_HORIZON_BARS, LABEL_STOP_ATR)
            .is_err());
    }
}
