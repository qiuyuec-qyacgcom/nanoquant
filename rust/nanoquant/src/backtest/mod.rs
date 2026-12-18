//! NQ-BT：与 NQ-QXQY 同源的事件驱动回测核心。
//!
//! 模块只做纯计算：数据切片、撮合、组合风控、指标；API/存储由上层接线。

pub mod api;
pub mod costs;
pub mod data;
pub mod engine;
pub mod grid;
pub mod import;
pub mod metrics;
pub mod runtime_replay;
pub mod signal_path;
pub mod store;
pub mod strategy;
pub mod walkforward;
pub mod xsection;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 按 CPU 核数并行映射；输出顺序与输入完全一致。
///
/// 只用于纯计算（不共享可变状态）。回测里单轮信号生成彼此独立，可以并行；
/// 校准器这类有顺序依赖的状态必须留在串行阶段，否则结果会变。
pub(crate) fn parallel_map<T, R, F>(items: &[T], f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.len() <= 1 {
        return items.iter().map(&f).collect();
    }
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .min(items.len());
    // 动态领取下标：单轮耗时不均时避免静态分块造成的尾延迟；
    // 结果按原下标回填，输出顺序与输入完全一致。
    let next = std::sync::atomic::AtomicUsize::new(0);
    let next_ref = &next;
    let f_ref = &f;
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let index = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if index >= items.len() {
                            break;
                        }
                        local.push((index, f_ref(&items[index])));
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(part) => part,
                Err(payload) => std::panic::resume_unwind(payload),
            })
            .collect::<Vec<Vec<(usize, R)>>>()
    });
    let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for part in parts {
        for (index, value) in part {
            slots[index] = Some(value);
        }
    }
    slots
        .into_iter()
        .map(|value| value.expect("parallel_map 结果缺失"))
        .collect()
}

/// 开仓信号来源：内置模型，或线上 runtime 的多策略竞争。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EntryMode {
    /// 只用 nq-qxqy 单模型方向（历史口径，需显式指定）。
    Model,
    /// 12 策略 + 综合因子竞争、分数校准、regime/入场闸门；与线上 runtime 一致，作为默认。
    #[default]
    Ensemble,
}

/// 方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub const fn sign(self) -> f64 {
        match self {
            Self::Long => 1.0,
            Self::Short => -1.0,
        }
    }
}

/// 执行时点。`NextOpen` 为默认；`CheatOnOpen` 仅用于研究并会在结果中标注。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    NextOpen,
    CheatOnOpen,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Execution {
    pub mode: ExecutionMode,
    /// 成交延迟 bar 数：0=下一根开盘，1=再延后一根。
    pub latency_bars: usize,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::NextOpen,
            latency_bars: 0,
        }
    }
}

/// 出场机制参数：与线上 `manage_config` / `quant::model_entry` 同源。
///
/// 回测此前只有裸止损/止盈/超时三件事，移动止损、分批止盈、保本上移、陈旧退出
/// 全部缺失，实盘的实际出场与回测不是同一套东西，参数扫描结论无法外推。
/// 这里按线上口径逐项建模：1R = 初始止损距离。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExitModel {
    /// 止损距离 = 该倍数 × ATR%；与线上 `stop_distance_atr_mult` 对齐。
    #[serde(default)]
    pub stop_distance_atr_mult: f64,
    /// 止盈距离 = 该倍数 × ATR%；与线上 `take_profit_atr_mult` 对齐。
    #[serde(default)]
    pub take_profit_atr_mult: f64,
    /// 盈亏比下限：止盈距离不得小于 止损距离 × 该值。
    #[serde(default)]
    pub min_reward_risk_ratio: f64,
    /// 分批止盈触发 R；≤0 = 关闭。
    #[serde(default)]
    pub partial_tp_at_r: f64,
    /// 分批止盈平仓比例（0..1）。
    #[serde(default)]
    pub partial_tp_ratio: f64,
    /// 移动止损启动 R；≤0 = 关闭。
    #[serde(default)]
    pub trailing_arm_r: f64,
    /// 移动止损回撤宽度（价格百分比，与杠杆无关）。
    #[serde(default)]
    pub trailing_pct: f64,
    /// 止损上移到成本线的触发 R；≤0 = 关闭。
    #[serde(default)]
    pub breakeven_at_r: f64,
    /// 陈旧退出：持仓超过该小时数且 R 仍低于 `stale_min_r` 时把止损收到成本线。
    #[serde(default)]
    pub stale_exit_hours: f64,
    /// 陈旧退出的 R 上限。
    #[serde(default)]
    pub stale_min_r: f64,
    /// 硬性最长持仓（小时）；≤0 = 不启用。
    #[serde(default)]
    pub max_hold_hours: f64,
    /// 信号翻转平仓阈值：持仓方向与最新信号方向相反且幅度 ≥ 该值时离场。
    /// 0 = 关闭。对应线上 `exit_threshold`。
    #[serde(default)]
    pub signal_flip_threshold: f64,
    /// 结算窗口回避（分钟）：结算前后该时长内不新开仓。
    /// 0 = 关闭。依据：结算前 15 分钟盘口顶部深度收缩，市价单滑点从 1–2bp
    /// 扩大到 6–8bp，结算后深度迅速回流 → 可交易的是成本，不是方向。
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub settlement_avoid_minutes: f64,
    /// 结算窗口内的额外滑点（bps）：深度收缩时市价单要吃更宽的价差。
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub settlement_extra_slippage_bps: f64,
}

/// 回测运行参数。所有金额单位为 USDT，百分比用百分数（例如 20.0 = 20%）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub symbols: Vec<String>,
    pub start_ts: i64,
    pub end_ts: i64,
    pub timeframe: String,
    pub initial_equity: f64,
    /// 单仓保证金占当前权益的百分比。
    pub margin_pct: f64,
    pub leverage: f64,
    pub max_positions: usize,
    pub max_same_direction: usize,
    /// 0 = 不启用超时退出。
    pub max_hold_bars: usize,
    /// 0 = 使用模型止损距离；>0 强制使用全局止损百分比。
    pub global_stop_pct: f64,
    /// 0 = 不启用固定止盈（由模型止损/超时管理）。
    pub take_profit_pct: f64,
    /// >0 时按 `止损距离 × 该倍数` 设置止盈（与实盘 min_reward_risk_ratio 对齐）。
    #[serde(default)]
    pub take_profit_rr: f64,
    /// 单笔止损占保证金的上限（百分数）；超过则跳过该信号。100 = 不限制。
    #[serde(default = "default_max_stop_margin_loss")]
    pub max_stop_margin_loss_pct: f64,
    /// 单笔权益风险上限（百分比，按止损距离计）；0 = 不限制。
    #[serde(default)]
    pub max_trade_risk_pct: f64,
    /// 组合权益风险上限（百分比，按全部持仓止损距离计）；0 = 不限制。
    #[serde(default)]
    pub max_portfolio_risk_pct: f64,
    /// 每个 UTC 日最大新开仓笔数；0 = 不限制。与单笔风险上限共同约束仓位规模与交易频率。
    #[serde(default)]
    pub max_daily_entries: usize,
    /// 清算级联风控开关配置（risk 组）；默认值不参与配置回显以保持历史基准字节稳定。
    #[serde(default, skip_serializing_if = "crate::liquidation_risk::LiquidationRiskCfg::is_default")]
    pub liquidation_risk: crate::liquidation_risk::LiquidationRiskCfg,
    /// 同一标的离场后至少等待的 bar 数，0 = 允许下一根立即重入。
    #[serde(default)]
    pub symbol_cooldown_bars: usize,
    /// 只保留与当根最高分差距不超过该值的信号；0 = 不过滤。
    #[serde(default)]
    pub min_signal_margin: f64,
    /// 预测净边际门槛（bps）：0 = 关闭；开启后低于门槛的入场在成交前被跳过。
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub min_expected_net_edge_bps: f64,
    /// 回测入场时段（本地时间 `HH:MM-HH:MM` 列表）；空 = 全天。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trading_windows: Vec<String>,
    /// 入场时段使用的时区偏移（小时）；仅 `trading_windows` 非空时生效。
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub timezone_offset: i64,
    /// 只做与 BTC 24h 收益同向的信号（趋势 regime 过滤）。
    #[serde(default)]
    pub btc_trend_filter: bool,
    /// 模型否决阈值：其它策略的入场方向与模型相反、且模型方向概率 ≥ 该值时跳过。
    /// 0 = 关闭（保持既有行为）。仅在 `entry_mode = ensemble` 下生效。
    #[serde(default)]
    pub model_veto_threshold: f64,
    /// Flat 门控：模型 `seq.p_flat` ≥ 该值时跳过入场。
    /// 只读 flat 概率，不使用方向概率，属于 RETIRED.json 允许的 flat 门控研究。
    /// 0 = 关闭（保持既有行为）。仅在 `entry_mode = ensemble` 下生效。
    #[serde(default)]
    pub model_flat_veto: f64,
    /// 外部预计算的 p_flat JSONL（symbol/ts/p_flat）；提供时优先于模型内 p_flat。
    #[serde(default)]
    pub flat_prob_path: Option<String>,
    /// 外部预计算的 p_meta JSONL（symbol/ts/p_meta）；供元标签入场门控使用。
    #[serde(default)]
    pub meta_prob_path: Option<String>,
    /// 元标签门控：p_meta < 该值时跳过入场；0 = 关闭，查不到概率时不过滤。
    #[serde(default)]
    pub meta_min_prob: f64,
    /// Flat 仓位缩放：p_flat 从 0.25→0.50 时仓位从 1→1-alpha；0 = 关闭。
    #[serde(default)]
    pub flat_size_alpha: f64,
    /// T8：按族停用的旧策略（只接受六族可迁移族，事件类与模型不受影响）。
    #[serde(default)]
    pub disabled_families: Vec<String>,
    /// O8：严格可用时间语义。开启后回测只使用 `available_at <= as_of` 的事件；
    /// 默认关闭以保持既有黄金基准逐字节不变（关闭时不序列化该字段）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub strict_available_at: bool,
    /// P3：按 regime 调整六族分数（family -> regime -> multiplier）；空 = 原行为。
    #[serde(default)]
    pub family_regime_weights: BTreeMap<String, BTreeMap<String, f64>>,
    /// P3b：按连续条件调整六族分数（family -> rule）；空 = 原行为。
    #[serde(default)]
    pub family_condition_weights: BTreeMap<String, BTreeMap<String, f64>>,
    pub costs: costs::Costs,
    pub execution: Execution,
    pub model_version: String,
    /// 门禁使用的候选参数；空表示模型默认参数。
    #[serde(default)]
    pub model_params: BTreeMap<String, f64>,
    /// 序列模型权重文件；None 表示旧参数模型。
    #[serde(default)]
    pub model_weights_path: Option<String>,
    /// 开仓信号来源；缺省保持单模型口径。
    #[serde(default)]
    pub entry_mode: EntryMode,
    /// 允许历史 universe 未覆盖回测起点时继续（近似模式，结果会带幸存者偏差）。
    pub allow_partial_universe: bool,
    /// 决策周期 bar 数：5m 回测可设 12，只在每小时收盘后调模型。
    pub decision_interval: usize,
    /// 前视偏置体检：信号数据回退的 bar 数。
    pub signal_shift_bars: usize,
    /// 研究：全策略信号快照 JSONL 路径；None = 不记录。
    #[serde(default)]
    pub signal_snapshot_path: Option<String>,
    /// 参数/策略/模型试验次数，用于 Deflated Sharpe。
    pub trials: usize,
    /// 盈利对冲腿：接近止盈时反向开仓，与实盘 profit_hedge 对齐。
    #[serde(default)]
    pub profit_hedge_enabled: bool,
    #[serde(default = "default_hedge_trigger")]
    pub profit_hedge_trigger_ratio: f64,
    #[serde(default = "default_hedge_ratio")]
    pub profit_hedge_ratio: f64,
    /// 亏损对冲腿：接近止损时反向开部分仓位，与实盘 loss_hedge 对齐。
    #[serde(default)]
    pub loss_hedge_enabled: bool,
    #[serde(default = "default_loss_hedge_trigger")]
    pub loss_hedge_trigger_ratio: f64,
    #[serde(default = "default_loss_hedge_ratio")]
    pub loss_hedge_ratio: f64,
    /// 对冲腿自身止损距离，单位是主仓 R。
    #[serde(default = "default_loss_hedge_stop_r")]
    pub loss_hedge_stop_r: f64,
    /// 出场机制参数；默认全 0 = 只保留裸止损/止盈（历史行为）。
    #[serde(default)]
    pub exit: ExitModel,
    /// 随机入场孪生体的运行次数；0 = 不跑（默认输出与历史逐字节一致）。
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub random_entry_runs: usize,
    /// 随机入场孪生体的随机种子（同一种子必须给出同一结果）。
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub random_entry_seed: u64,
    /// 策略组设置（ensemble 与出场参数同源）；空 = 使用内置默认值。
    #[serde(default)]
    pub strategy: Value,
}

/// 配置回显只在非零时输出：新参数默认不改变既有基准文件的字节。
fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn default_max_stop_margin_loss() -> f64 {
    100.0
}

fn default_hedge_trigger() -> f64 {
    0.2
}
fn default_hedge_ratio() -> f64 {
    0.5
}
fn default_loss_hedge_trigger() -> f64 {
    0.15
}
fn default_loss_hedge_ratio() -> f64 {
    0.5
}
fn default_loss_hedge_stop_r() -> f64 {
    0.5
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            symbols: Vec::new(),
            start_ts: 0,
            end_ts: i64::MAX,
            timeframe: "1h".into(),
            initial_equity: 10_000.0,
            margin_pct: 20.0,
            leverage: 3.0,
            max_positions: 3,
            max_same_direction: 2,
            max_hold_bars: 0,
            global_stop_pct: 0.0,
            take_profit_pct: 0.0,
            take_profit_rr: 0.0,
            max_stop_margin_loss_pct: default_max_stop_margin_loss(),
            max_trade_risk_pct: 0.0,
            max_portfolio_risk_pct: 0.0,
            max_daily_entries: 0,
            liquidation_risk: crate::liquidation_risk::LiquidationRiskCfg::default(),
            symbol_cooldown_bars: 0,
            min_signal_margin: 0.0,
            min_expected_net_edge_bps: 0.0,
            trading_windows: Vec::new(),
            timezone_offset: 0,
            btc_trend_filter: false,
            model_veto_threshold: 0.0,
            model_flat_veto: 0.0,
            flat_prob_path: None,
            meta_prob_path: None,
            meta_min_prob: 0.0,
            flat_size_alpha: 0.0,
            disabled_families: Vec::new(),
            strict_available_at: false,
            family_regime_weights: BTreeMap::new(),
            family_condition_weights: BTreeMap::new(),
            costs: costs::Costs::default(),
            execution: Execution::default(),
            model_version: "nq-qxqy-1.0.0".into(),
            model_params: BTreeMap::new(),
            model_weights_path: None,
            entry_mode: EntryMode::Ensemble,
            allow_partial_universe: true,
            decision_interval: 1,
            signal_shift_bars: 0,
            signal_snapshot_path: None,
            trials: 1,
            profit_hedge_enabled: false,
            profit_hedge_trigger_ratio: default_hedge_trigger(),
            profit_hedge_ratio: default_hedge_ratio(),
            loss_hedge_enabled: false,
            loss_hedge_trigger_ratio: default_loss_hedge_trigger(),
            loss_hedge_ratio: default_loss_hedge_ratio(),
            loss_hedge_stop_r: default_loss_hedge_stop_r(),
            exit: ExitModel::default(),
            strategy: Value::Null,
            random_entry_runs: 0,
            random_entry_seed: 0,
        }
    }
}

/// 单笔成交记录。`pnl_pct` 以保证金为分母，`roi_pct` 以名义额为分母。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Trade {
    pub symbol: String,
    pub side: Side,
    pub entry_ts: i64,
    pub exit_ts: i64,
    pub entry: f64,
    pub exit: f64,
    pub qty: f64,
    pub notional: f64,
    pub leverage: f64,
    pub margin: f64,
    pub pnl: f64,
    pub pnl_pct: f64,
    pub roi_pct: f64,
    pub fees: f64,
    pub funding: f64,
    /// 入场时信号给出的预期边际（bps，未扣实际成交成本）。
    #[serde(default)]
    pub expected_edge_bps: f64,
    /// 入场时按结算槽历史画像预估的资金费成本（bps；正=净支出，负=净收取）。
    #[serde(default)]
    pub estimated_funding_cost_bps: f64,
    /// 预估持仓窗口内跨过的结算槽数。
    #[serde(default)]
    pub estimated_funding_slots: usize,
    /// 预期净边际：expected_edge_bps - estimated_funding_cost_bps。
    #[serde(default)]
    pub estimated_net_edge_bps: f64,
    /// 策略边际（ROI 百分数）：按**参考价**（未含滑点与点差）计算的价格变动。
    /// 与 `roi_pct` 的差额 = 执行成本（滑点 + 点差）+ 手续费 + 资金费。
    #[serde(default)]
    pub gross_roi_pct: f64,
    /// 执行成本（滑点 + 点差，ROI 百分数）：成交价与参考价之间的逆向差。
    #[serde(default)]
    pub execution_cost_roi_pct: f64,
    pub bars: usize,
    pub exit_reason: String,
    pub stop_pct: f64,
    pub tp_pct: f64,
    pub model_version: String,
    /// 是否为反向对冲子腿。
    #[serde(default)]
    pub hedge_leg: bool,

    pub factor_scores: Vec<(String, f64)>,
    pub mfe_pct: f64,
    pub mae_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub data_hash: String,
    pub model_version: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub initial_equity: f64,
    pub final_equity: f64,
    pub metrics: serde_json::Value,
    pub equity_curve: Vec<(i64, f64)>,
    pub trades: Vec<Trade>,
    pub warnings: Vec<String>,
    /// 与实盘的口径差异：回测没有建模的部分，看结果前必须先看这几条。
    #[serde(default)]
    pub caliber_notes: Vec<String>,
    /// 随机入场孪生体对照；未跑时为 None（不写进输出）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub random_entry_baseline: Option<RandomEntryBaseline>,
    /// 信号层固定三列对照：策略 / 随机入场 / 等权买入持有（始终输出）。
    pub signal_baselines: SignalBaselines,
}

/// 信号层固定三列对照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalBaselines {
    pub strategy: StrategyBaseline,
    pub random_entry: RandomEntryBaselineSummary,
    pub buy_and_hold: BuyAndHoldBaseline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyBaseline {
    pub trades: usize,
    /// 单笔 ROI 均值（%），与随机孪生体的单笔期望同口径。
    pub expectancy_roi_pct: f64,
    pub final_equity: f64,
    pub total_return_pct: f64,
}

/// 随机入场列摘要；未跑孪生体时 `runs=0`，数值字段为 null，但固定列始终存在。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RandomEntryBaselineSummary {
    pub runs: usize,
    pub median_expectancy_roi_pct: Option<f64>,
    pub best_expectancy_roi_pct: Option<f64>,
    pub worst_expectancy_roi_pct: Option<f64>,
    pub median_final_equity: Option<f64>,
    pub beat_probability: Option<f64>,
}

/// 等权买入持有列：同一窗口、同一标的池，首根收盘买入、末根收盘卖出，不含交易成本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuyAndHoldBaseline {
    pub symbols: usize,
    /// 池内标的等权收益（%）。
    pub return_pct: f64,
    pub final_equity: f64,
    /// BTCUSDT 单标的同期收益（%），池内无数据时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btc_return_pct: Option<f64>,
}

/// 随机入场孪生体对照：同窗口、同出场机制、同成本，只有入场是随机的。
///
/// 用来回答「这套信号到底比随机入场强多少」：外部评估机构把"要胜过 95% 的
/// 随机入场孪生体"当作硬门槛，只给一条净值曲线而不给随机基准的策略一律不认。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RandomEntryBaseline {
    /// 孪生体运行次数。
    pub runs: usize,
    /// 主策略单笔期望（ROI 百分比），与交易笔数无关，可直接横向比。
    pub strategy_expectancy_roi: f64,
    /// 孪生体单笔期望（ROI 百分比）。
    pub random_expectancy_roi: Vec<f64>,
    /// 主策略胜过孪生体单笔期望的概率（0..1）。
    pub beat_probability: f64,
    /// 主策略最终权益。
    pub strategy_final_equity: f64,
    /// 孪生体最终权益。
    pub random_final_equity: Vec<f64>,
    /// 主策略成交笔数（与孪生体对比时看，避免用笔数差异掩盖单笔质量）。
    pub strategy_trades: usize,
    /// 孪生体成交笔数。
    pub random_trades: Vec<usize>,
}

/// 事件驱动引擎入口。
pub use engine::{run, run_with_cancel};
