//! 运维 CLI：`nanoquant ops <command>`。
//!
//! 命令行只复用库代码与配置解析，**不启动 HTTP 监听**。每条命令输出可机读的
//! JSON（`--format json`）或逐行 PASS/FAIL，并以退出码表达结论：
//! 0 通过、1 业务失败、2 命令未实装/参数非法、3 运行时命中（zero-python）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::db::Db;
use crate::interpreter_refs::{archive, exceptions, report, scanner};
use crate::quant::{round2, round4};

pub const COMMANDS: &[(&str, &str)] = &[
    ("preflight", "环境只读预检：数据库、配置、凭证、磁盘、时钟"),
    ("reconcile", "回测与实盘对账（--self-test 使用内置样本）"),
    ("reset-password", "重置管理员密码 [--password <p>]"),
    (
        "backup-create",
        "创建备份包（更新前快照，默认加密；无 Python 可用）",
    ),
    ("backup-drill", "创建 → 校验 → 还原 → 失败回滚演练"),
    ("archive-replay", "回放归档 JSONL 到临时库"),
    (
        "backtest",
        "NQ-BT 回测：用本地历史 K 线跑最近 --bars 根（--symbols/--interval/--format json；可选 --max-trade-risk-pct/--max-portfolio-risk-pct/--max-daily-entries/--min-net-edge-bps/--trading-windows/--timezone-offset/--strategy-overrides/--only-strategy/--universe-file/--max-hold-hours/--exit-threshold/--model-flat-veto/--signal-snapshot）",
    ),
    (
        "xs-backtest",
        "截面多空回测：全池排名做多头部/做空尾部（--score-mode return/vol/residual）",
    ),
    (
        "signal-path",
        "单信号路径验证：1h 决策 + 5m 路径逐笔模拟（--geometry g3 --cost taker --inventory-only）",
    ),
    (
        "import-klines",
        "导入 Binance K 线 CSV/GZip/Zip 到本地行情库（--symbols/--interval/--file）",
    ),
    (
        "import-metrics",
        "导入 Binance metrics/fundingRate 历史（--symbols/--kind funding|oi/--file）",
    ),
    (
        "model-train",
        "训练序列信号模型：--stage 1 --timeframe 4h --days 730 [--audit|--dry-run] [--json-kline|--channel-version 2]",
    ),
    (
        "model-export",
        "导出 GPU 训练集：--days 1100 --end-days 90 --out <dir> [--symbols ...] [--json-kline|--channel-version 2] [--plugins <json>] [--no-evidence]",
    ),
    (
        "context-sync",
        "把上下文历史与新闻同步到训练库：--to <库路径> [--start-ts ms --end-ts ms] [--dry-run] [--migrate]",
    ),
    (
        "model-evolve",
        "进化控制器：判定触发并登记离线重训任务（不训练、不激活）：[--dry-run] [--drawdown-pct n] [--drift-alert] [--ece n]",
    ),
    (
        "model-gate",
        "权重门禁：候选与基线权重同区间 90 天回测对比：--weights <候选> [--baseline-weights <基线>] [--symbols ...] [--interval 1h]",
    ),
    (
        "model-weights-install",
        "权重安装/回滚：把候选权重装进 active 版本（--weights <候选> [--job-id <任务>]；--rollback 回滚；--dry-run 预览）",
    ),
    (
        "context-stats",
        "查看上下文历史与新闻的存量（各类行数、时间范围、标的数）",
    ),
    (
        "model-families",
        "导出 8 因子→6 族权重（族头训练用）：--days --end-days --out [--symbols ...]",
    ),
    (
        "model-schema",
        "为训练库补齐模型注册/门禁所需的表（model_versions/model_active 等）",
    ),
    (
        "model-health",
        "模型健康报告（T9）：样本外 AUC/ECE + 特征 PSI 漂移 --weights <path> --days 30 [--out]",
    ),
    (
        "model-input",
        "转储某一历史时刻的推理特征（--symbols/--ts/--weights），用于离线对齐审计",
    ),
    (
        "model-register",
        "用已有 weights.json 生成候选并跑 90 天门禁：--weights/--symbols/--timeframe",
    ),
    ("cleanup-history", "清理历史事件/信号（默认 dry-run）"),
    (
        "config-audit",
        "配置消费审计：列出未被 Rust 源码引用的默认配置叶子键 [--fail]",
    ),
    (
        "config-cleanup",
        "清理旧 AI 配置键、auto_apply_since 与历史 auto_apply 激活记录（默认执行；--dry-run 预览；--keep-history 保留记录）",
    ),

    ("bench-exec", "执行侧压测"),
    ("p99-bench", "签名 p99 基准"),
    ("p99-real", "实盘链路口径 p99"),
    ("rtt-probe", "RTT 探针"),
    ("verify-exec-core", "执行内核签名逐字节比对"),
    (
        "show-exec-secret",
        "输出当前交易环境的交易所 Secret（部署执行内核用，只打到标准输出）",
    ),
    (
        "set-exchange-credentials",
        "写入交易所 API Key/Secret 并切换交易环境（--api-key/--api-secret 或 --from-stdin 两行；默认 live）",
    ),

    ("rl-replay", "回放历史 orders/trades 训练 RL 执行 Q 表"),

    ("mock-exec-core", "模拟执行内核"),
    ("mock-exchange", "模拟交易所 /fapi/*"),
    ("verify-partial-tp", "部分止盈复核"),

    (
        "zero-python",
        "零解释器门禁：仓库/运行时/文本/归档分层检索",
    ),
];

#[derive(Default)]
struct Options {
    command: String,
    json: bool,
    /// 未识别的 `--flag`；非空时直接报错，避免旧二进制/拼写错误被静默忽略。
    unknown_flags: Vec<String>,
    db_path: String,
    password: Option<String>,
    apply: bool,
    vacuum: bool,
    force: bool,
    fail: bool,
    dry_run: bool,
    keep_history: bool,
    self_test: bool,
    keep: bool,
    plain: bool,
    name: Option<String>,
    backtest: Option<String>,
    live: Option<String>,
    mode: Option<String>,
    kind: Option<String>,
    checksum: Option<String>,
    file: Option<String>,
    scope: String,
    exceptions: Option<String>,
    archive_root: Option<String>,
    max_depth: Option<usize>,
    max_file_bytes: Option<u64>,
    max_hits: Option<usize>,
    changed_file_list: Option<String>,
    out: Option<String>,
    /// `model-health --dump <path>`：逐样本预测导出文件。
    dump: Option<String>,
    families: Option<String>,
    disable_families: Option<Vec<String>>,
    /// 信号模型序列通道版本：1=原 K 线，2=ASTRA JSON packet。
    channel_version: Option<u32>,
    /// O8：启用 available_at 严格因果过滤（默认关，保持黄金基准不变）。
    strict_available_at: bool,
    family_regime_weights_file: Option<String>,
    family_condition_weights_file: Option<String>,
    signal_snapshot: Option<String>,
    only_strategy: Option<String>,
    universe_file: Option<String>,
    no_flow_guard: bool,
    equal_vol_sleeves: bool,
    no_funding_tail_filter: bool,
    no_oi_deleverage_filter: bool,

    interval: Option<String>,
    entry_mode: Option<String>,
    symbols: Option<String>,
    bars: Option<i64>,
    equity: Option<f64>,
    margin_pct: Option<f64>,
    leverage: Option<f64>,
    /// 回测吃单费率（bps）；缺省用实盘默认 5。用于测 maker 挂单的费用敏感性。
    taker_bps: Option<f64>,
    /// 回测滑点（bps，单边）；缺省用实盘默认 1。
    slippage_bps: Option<f64>,
    /// 回测点差（bps，往返计一个点差）；缺省用实盘默认 2。
    spread_bps: Option<f64>,
    /// 随机入场孪生体运行次数；0 = 不跑。用于判断信号是否真的强过随机入场。
    random_entry_runs: Option<usize>,
    /// 随机入场孪生体的随机种子。
    random_entry_seed: Option<u64>,
    max_positions: Option<usize>,
    max_same_direction: Option<usize>,
    hold_bars: Option<usize>,
    max_hold_hours: Option<f64>,
    exit_threshold: Option<f64>,
    stop_pct: Option<f64>,
    /// ATR 止损倍数（覆盖 risk.stop_distance_atr_mult；仅在 --stop-pct 0 时生效）。
    stop_atr_mult: Option<f64>,
    tp_pct: Option<f64>,
    tp_rr: Option<f64>,
    max_stop_margin_loss_pct: Option<f64>,
    max_trade_risk_pct: Option<f64>,
    max_portfolio_risk_pct: Option<f64>,
    max_daily_entries: Option<usize>,
    symbol_cooldown_bars: Option<usize>,
    min_signal_margin: Option<f64>,
    /// 预期净边际门槛（bps）；0 = 关闭。
    min_net_edge_bps: Option<f64>,
    /// 入场时段列表（本地时间 `HH:MM-HH:MM`）。
    trading_windows: Option<Vec<String>>,
    timezone_offset: Option<i64>,
    /// 回测策略配置覆盖 JSON 文件（仅回测；递归合并到 strategy 配置）。
    strategy_overrides: Option<String>,
    btc_trend_filter: bool,
    model_veto: Option<f64>,
    model_flat_veto: Option<f64>,
    flat_prob: Option<String>,
    meta_prob: Option<String>,
    meta_min_prob: Option<f64>,
    flat_size_alpha: Option<f64>,
    label_horizon: Option<i64>,
    label_stop_atr: Option<f64>,
    plugins: Option<String>,
    no_evidence: bool,
    hedge: bool,
    hedge_trigger: Option<f64>,
    hedge_ratio: Option<f64>,
    start_ts: Option<i64>,
    end_ts: Option<i64>,
    to: Option<String>,
    migrate: bool,
    drawdown_pct: Option<f64>,
    ece: Option<f64>,
    drift_alert: bool,
    lookback_bars: Option<usize>,
    vol_window: Option<usize>,
    rebalance_bars: Option<usize>,
    decile: Option<f64>,
    gross: Option<f64>,
    fee_bps: Option<f64>,
    min_symbols: Option<usize>,
    reversal: bool,
    score_mode: Option<String>,
    target_vol: Option<f64>,
    market_symbol: Option<String>,
    market_ma_bars: Option<usize>,
    benchmark_symbol: Option<String>,
    decision_interval: Option<String>,
    path_interval: Option<String>,
    thresholds: Option<String>,
    geometry: Option<String>,
    cost: Option<String>,
    atr_period: Option<usize>,
    time_stop_bars: Option<usize>,
    window_label: Option<String>,
    bootstrap: Option<usize>,
    inventory_only: bool,
    trades_csv: bool,
    flat_baseline: bool,
    funding_on: bool,
    loss_hedge: bool,
    loss_hedge_trigger: Option<f64>,
    loss_hedge_ratio: Option<f64>,
    loss_hedge_stop_r: Option<f64>,

    symbol: Option<String>,
    orders: Option<i64>,
    delay_ms: Option<i64>,
    per_minute: Option<i64>,
    target: Option<String>,
    seconds: Option<i64>,
    port: Option<u16>,
    secret: Option<String>,
    api_key: Option<String>,
    api_secret: Option<String>,
    from_stdin: bool,

    episodes: Option<u32>,
    alpha: Option<f64>,
    gamma: Option<f64>,

    stage: Option<u32>,
    days: Option<i64>,
    end_days: Option<i64>,
    weights: Option<String>,
    /// `model-gate --baseline-weights`：基线权重；缺省取 active 版本的权重。
    baseline_weights: Option<String>,
    /// `model-evolve` / `model-weights-install --job-id`：进化任务 ID。
    job_id: Option<String>,
    /// `--decision`：进化任务的最终判定。
    decision: Option<String>,
    /// `--detail`：判定说明。
    detail: Option<String>,
    /// `model-weights-install --rollback`：回滚到上一份权重。
    rollback: bool,
    epochs: Option<usize>,
    hidden: Option<usize>,
    dilations: Option<Vec<usize>>,
    ensemble: Option<usize>,
    seed: Option<u64>,
    register: bool,
    audit: bool,
}

fn parse(argv: &[String], config: &Config) -> Options {
    let mut command = String::new();
    let mut json = false;
    let mut unknown_flags: Vec<String> = Vec::new();
    let mut db_path = config.db_path.clone();
    let mut password = None;
    let mut apply = false;
    let mut vacuum = false;
    let mut force = false;
    let mut fail = false;
    let mut dry_run = false;
    let mut keep_history = false;
    let mut self_test = false;
    let mut keep = false;
    let mut plain = false;
    let mut name = None;
    let mut backtest = None;
    let mut live = None;
    let mut mode = None;
    let mut kind = None;
    let mut checksum = None;
    let mut file = None;
    let mut scope = "repo".to_string();

    let mut interval = None;
    let mut entry_mode = None;
    let mut symbols = None;
    let mut bars = None;
    let mut equity = None;
    let mut margin_pct = None;
    let mut leverage = None;
    let mut taker_bps: Option<f64> = None;
    let mut random_entry_runs: Option<usize> = None;
    let mut random_entry_seed: Option<u64> = None;
    let mut max_positions = None;
    let mut max_same_direction = None;
    let mut hold_bars = None;
    let mut max_hold_hours = None;
    let mut exit_threshold = None;
    let mut stop_pct = None;
    let mut stop_atr_mult = None;
    let mut tp_pct = None;
    let mut tp_rr = None;
    let mut max_stop_margin_loss_pct = None;
    let mut max_trade_risk_pct = None;
    let mut max_portfolio_risk_pct = None;
    let mut max_daily_entries = None;
    let mut symbol_cooldown_bars = None;
    let mut min_signal_margin = None;
    let mut min_net_edge_bps = None;
    let mut trading_windows: Option<Vec<String>> = None;
    let mut timezone_offset: Option<i64> = None;
    let mut strategy_overrides: Option<String> = None;
    let mut btc_trend_filter = false;
    let mut model_veto = None;
    let mut model_flat_veto = None;
    let mut flat_prob = None;
    let mut meta_prob = None;
    let mut meta_min_prob = None;
    let mut flat_size_alpha = None;
    let mut to = None;
    let mut migrate = false;
    let mut drawdown_pct = None;
    let mut ece = None;
    let mut drift_alert = false;
    let mut label_horizon = None;
    let mut label_stop_atr = None;
    let mut plugins = None;
    let mut no_evidence = false;
    let mut hedge = false;
    let mut hedge_trigger = None;
    let mut hedge_ratio = None;
    let mut start_ts = None;
    let mut end_ts = None;
    let mut lookback_bars = None;
    let mut vol_window = None;
    let mut rebalance_bars = None;
    let mut decile = None;
    let mut gross = None;
    let mut fee_bps = None;
    let mut slippage_bps = None;
    let mut spread_bps = None;
    let mut min_symbols = None;
    let mut reversal = false;
    let mut score_mode = None;
    let mut target_vol = None;
    let mut market_symbol = None;
    let mut market_ma_bars = None;
    let mut benchmark_symbol = None;
    let mut decision_interval = None;
    let mut path_interval = None;
    let mut thresholds = None;
    let mut geometry = None;
    let mut cost = None;
    let mut atr_period = None;
    let mut time_stop_bars = None;
    let mut window_label = None;
    let mut bootstrap = None;
    let mut inventory_only = false;
    let mut trades_csv = false;
    let mut flat_baseline = false;
    let mut funding_on = false;
    let mut loss_hedge = false;
    let mut loss_hedge_trigger = None;
    let mut loss_hedge_ratio = None;
    let mut loss_hedge_stop_r = None;

    let mut symbol = None;
    let mut orders = None;
    let mut delay_ms = None;
    let mut per_minute = None;
    let mut target = None;
    let mut seconds = None;
    let mut port = None;
    let mut secret = None;
    let mut api_key = None;
    let mut api_secret = None;
    let mut from_stdin = false;

    let mut episodes: Option<u32> = None;
    let mut alpha: Option<f64> = None;
    let mut gamma: Option<f64> = None;

    let mut stage: Option<u32> = None;
    let mut days: Option<i64> = None;
    let mut end_days: Option<i64> = None;
    let mut weights: Option<String> = None;
    let mut baseline_weights: Option<String> = None;
    let mut job_id: Option<String> = None;
    let mut decision: Option<String> = None;
    let mut detail: Option<String> = None;
    let mut rollback = false;
    let mut epochs: Option<usize> = None;
    let mut hidden: Option<usize> = None;
    let mut dilations: Option<Vec<usize>> = None;
    let mut ensemble: Option<usize> = None;
    let mut seed: Option<u64> = None;
    let mut families: Option<String> = None;
    let mut disable_families: Option<Vec<String>> = None;
    let mut channel_version: Option<u32> = None;
    let mut strict_available_at = false;
    let mut family_regime_weights_file = None;
    let mut family_condition_weights_file = None;
    let mut signal_snapshot = None;
    let mut only_strategy = None;
    let mut universe_file = None;
    let mut no_flow_guard = false;
    let mut equal_vol_sleeves = false;
    let mut no_funding_tail_filter = false;
    let mut no_oi_deleverage_filter = false;
    let mut register = false;
    let mut audit = false;

    let mut exceptions = None;
    let mut archive_root = None;
    let mut max_depth = None;
    let mut max_file_bytes = None;
    let mut max_hits = None;
    let mut changed_file_list = None;
    let mut out = None;
    let mut dump = None;
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        match arg.as_str() {
            "--format" => {
                index += 1;
                json = argv.get(index).map(String::as_str) == Some("json");
            }
            "--db" => {
                index += 1;
                if let Some(value) = argv.get(index) {
                    db_path = value.clone();
                }
            }
            "--password" => {
                index += 1;
                password = argv.get(index).cloned();
            }
            "--apply" => apply = true,
            "--vacuum" => vacuum = true,
            "--force" => force = true,
            "--fail" => fail = true,
            "--dry-run" => dry_run = true,
            "--keep-history" => keep_history = true,
            "--self-test" => self_test = true,
            "--keep" => keep = true,
            "--plain" => plain = true,
            "--name" => {
                index += 1;
                name = argv.get(index).cloned();
            }
            "--backtest" => {
                index += 1;
                backtest = argv.get(index).cloned();
            }
            "--live" => {
                index += 1;
                live = argv.get(index).cloned();
            }
            "--mode" => {
                index += 1;
                mode = argv.get(index).cloned();
            }
            "--kind" => {
                index += 1;
                kind = argv.get(index).cloned();
            }
            "--checksum" => {
                index += 1;
                checksum = argv.get(index).cloned();
            }
            "--file" => {
                index += 1;
                file = argv.get(index).cloned();
            }
            "--scope" => {
                index += 1;
                scope = argv
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| "repo".to_string());
            }
            "--exceptions" => {
                index += 1;
                exceptions = argv.get(index).cloned();
            }
            "--archive-root" => {
                index += 1;
                archive_root = argv.get(index).cloned();
            }
            "--max-depth" => {
                index += 1;
                max_depth = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-file-bytes" => {
                index += 1;
                max_file_bytes = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-hits" => {
                index += 1;
                max_hits = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--changed-file-list" => {
                index += 1;
                changed_file_list = argv.get(index).cloned();
            }
            "--out" => {
                index += 1;
                out = argv.get(index).cloned();
            }
            "--dump" => {
                index += 1;
                dump = argv.get(index).cloned();
            }
            "--interval" | "--timeframe" => {
                index += 1;
                interval = argv.get(index).cloned();
            }
            "--entry-mode" => {
                index += 1;
                entry_mode = argv.get(index).cloned();
            }
            "--symbols" => {
                index += 1;
                symbols = argv.get(index).cloned();
            }
            "--symbol" => {
                index += 1;
                symbol = argv.get(index).cloned();
            }
            "--bars" => {
                index += 1;
                bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--equity" => {
                index += 1;
                equity = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--margin-pct" => {
                index += 1;
                margin_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--leverage" => {
                index += 1;
                leverage = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--taker-bps" => {
                index += 1;
                taker_bps = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--random-entry-runs" => {
                index += 1;
                random_entry_runs = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--random-entry-seed" => {
                index += 1;
                random_entry_seed = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-positions" => {
                index += 1;
                max_positions = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-same-direction" => {
                index += 1;
                max_same_direction = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--hold-bars" => {
                index += 1;
                hold_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-hold-hours" => {
                index += 1;
                max_hold_hours = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--exit-threshold" => {
                index += 1;
                exit_threshold = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--stop-pct" => {
                index += 1;
                stop_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--stop-atr-mult" => {
                index += 1;
                stop_atr_mult = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--tp-pct" => {
                index += 1;
                tp_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--tp-rr" => {
                index += 1;
                tp_rr = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-stop-margin-loss-pct" => {
                index += 1;
                max_stop_margin_loss_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-trade-risk-pct" => {
                index += 1;
                max_trade_risk_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-portfolio-risk-pct" => {
                index += 1;
                max_portfolio_risk_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--max-daily-entries" => {
                index += 1;
                max_daily_entries = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--symbol-cooldown-bars" => {
                index += 1;
                symbol_cooldown_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--min-signal-margin" => {
                index += 1;
                min_signal_margin = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--min-net-edge-bps" => {
                index += 1;
                min_net_edge_bps = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--trading-windows" => {
                index += 1;
                trading_windows = argv.get(index).map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                        .collect()
                });
            }
            "--timezone-offset" => {
                index += 1;
                timezone_offset = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--strategy-overrides" => {
                index += 1;
                strategy_overrides = argv.get(index).cloned();
            }
            "--model-veto" => {
                index += 1;
                model_veto = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--model-flat-veto" => {
                index += 1;
                model_flat_veto = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--flat-prob-file" => {
                index += 1;
                flat_prob = argv.get(index).cloned();
            }
            "--meta-prob-file" => {
                index += 1;
                meta_prob = argv.get(index).cloned();
            }
            "--meta-min-prob" => {
                index += 1;
                meta_min_prob = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--flat-size-alpha" => {
                index += 1;
                flat_size_alpha = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--label-horizon" => {
                index += 1;
                label_horizon = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--label-stop-atr" => {
                index += 1;
                label_stop_atr = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--to" => {
                index += 1;
                to = argv.get(index).cloned();
            }
            "--migrate" => migrate = true,
            "--drawdown-pct" => {
                index += 1;
                drawdown_pct = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--ece" => {
                index += 1;
                ece = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--drift-alert" => drift_alert = true,
            "--plugins" => {
                index += 1;
                plugins = argv.get(index).cloned();
            }
            "--no-evidence" => no_evidence = true,
            "--btc-trend-filter" => btc_trend_filter = true,
            "--hedge" => hedge = true,
            "--hedge-trigger" => {
                index += 1;
                hedge_trigger = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--hedge-ratio" => {
                index += 1;
                hedge_ratio = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--start-ts" => {
                index += 1;
                start_ts = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--end-ts" => {
                index += 1;
                end_ts = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--lookback-bars" => {
                index += 1;
                lookback_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--vol-window" => {
                index += 1;
                vol_window = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--rebalance-bars" => {
                index += 1;
                rebalance_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--decile" => {
                index += 1;
                decile = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--gross" => {
                index += 1;
                gross = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--fee-bps" => {
                index += 1;
                fee_bps = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--slippage-bps" => {
                index += 1;
                slippage_bps = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--spread-bps" => {
                index += 1;
                spread_bps = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--min-symbols" => {
                index += 1;
                min_symbols = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--reversal" => reversal = true,
            "--score-mode" => {
                index += 1;
                score_mode = argv.get(index).cloned();
            }
            "--target-vol" => {
                index += 1;
                target_vol = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--market-symbol" => {
                index += 1;
                market_symbol = argv.get(index).cloned();
            }
            "--market-ma-bars" => {
                index += 1;
                market_ma_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--benchmark-symbol" => {
                index += 1;
                benchmark_symbol = argv.get(index).cloned();
            }
            "--decision-interval" => {
                index += 1;
                decision_interval = argv.get(index).cloned();
            }
            "--path-interval" => {
                index += 1;
                path_interval = argv.get(index).cloned();
            }
            "--thresholds" => {
                index += 1;
                thresholds = argv.get(index).cloned();
            }
            "--geometry" => {
                index += 1;
                geometry = argv.get(index).cloned();
            }
            "--cost" => {
                index += 1;
                cost = argv.get(index).cloned();
            }
            "--atr-period" => {
                index += 1;
                atr_period = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--time-stop-bars" => {
                index += 1;
                time_stop_bars = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--window-label" => {
                index += 1;
                window_label = argv.get(index).cloned();
            }
            "--bootstrap" => {
                index += 1;
                bootstrap = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--inventory-only" => inventory_only = true,
            "--trades-csv" => trades_csv = true,
            "--flat-baseline" => flat_baseline = true,
            "--funding" => {
                index += 1;
                funding_on = argv.get(index).map(|value| value == "on").unwrap_or(false);
            }
            "--loss-hedge" => loss_hedge = true,
            "--loss-hedge-trigger" => {
                index += 1;
                loss_hedge_trigger = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--loss-hedge-ratio" => {
                index += 1;
                loss_hedge_ratio = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--loss-hedge-stop-r" => {
                index += 1;
                loss_hedge_stop_r = argv.get(index).and_then(|value| value.parse().ok());
            }

            "--orders" => {
                index += 1;
                orders = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--delay-ms" => {
                index += 1;
                delay_ms = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--per-minute" => {
                index += 1;
                per_minute = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--target" => {
                index += 1;
                target = argv.get(index).cloned();
            }
            "--seconds" => {
                index += 1;
                seconds = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--port" => {
                index += 1;
                port = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--secret" => {
                index += 1;
                secret = argv.get(index).cloned();
            }
            "--api-key" => {
                index += 1;
                api_key = argv.get(index).cloned();
            }
            "--api-secret" => {
                index += 1;
                api_secret = argv.get(index).cloned();
            }
            "--from-stdin" => from_stdin = true,

            "--episodes" => {
                index += 1;
                episodes = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--alpha" => {
                index += 1;
                alpha = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--gamma" => {
                index += 1;
                gamma = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--stage" => {
                index += 1;
                stage = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--days" => {
                index += 1;
                days = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--end-days" => {
                index += 1;
                end_days = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--disable-families" => {
                index += 1;
                disable_families = argv.get(index).map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                        .collect()
                });
            }
            "--channel-version" => {
                index += 1;
                channel_version = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--json-kline" => channel_version = Some(2),
            "--strict-available-at" => strict_available_at = true,
            "--family-regime-weights-file" => {
                index += 1;
                family_regime_weights_file = argv.get(index).cloned();
            }
            "--family-condition-weights-file" => {
                index += 1;
                family_condition_weights_file = argv.get(index).cloned();
            }
            "--signal-snapshot" => {
                index += 1;
                signal_snapshot = argv.get(index).cloned();
            }
            "--only-strategy" => {
                index += 1;
                only_strategy = argv.get(index).cloned();
            }
            "--universe-file" => {
                index += 1;
                universe_file = argv.get(index).cloned();
            }
            "--no-flow-guard" => no_flow_guard = true,
            "--equal-vol-sleeves" => equal_vol_sleeves = true,
            "--no-funding-tail-filter" => no_funding_tail_filter = true,
            "--no-oi-deleveraging-filter" => no_oi_deleverage_filter = true,
            "--families" => {
                index += 1;
                families = argv.get(index).cloned();
            }
            "--weights" => {
                index += 1;
                weights = argv.get(index).cloned();
            }
            "--baseline-weights" => {
                index += 1;
                baseline_weights = argv.get(index).cloned();
            }
            "--job-id" => {
                index += 1;
                job_id = argv.get(index).cloned();
            }
            "--decision" => {
                index += 1;
                decision = argv.get(index).cloned();
            }
            "--detail" => {
                index += 1;
                detail = argv.get(index).cloned();
            }
            "--rollback" => rollback = true,
            "--epochs" => {
                index += 1;
                epochs = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--hidden" => {
                index += 1;
                hidden = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--dilations" => {
                index += 1;
                dilations = argv.get(index).map(|value| {
                    value
                        .split(',')
                        .filter_map(|item| item.trim().parse::<usize>().ok())
                        .filter(|item| *item > 0)
                        .collect::<Vec<_>>()
                });
            }
            "--ensemble" => {
                index += 1;
                ensemble = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--seed" => {
                index += 1;
                seed = argv.get(index).and_then(|value| value.parse().ok());
            }
            "--register" => register = true,
            "--audit" => audit = true,

            "--help" => {}
            other if other.starts_with("--") => unknown_flags.push(other.to_string()),
            other if command.is_empty() => command = other.to_string(),
            _ => {}
        }
        index += 1;
    }
    Options {
        command,
        json,
        unknown_flags,
        db_path,
        password,
        apply,
        vacuum,
        force,
        fail,
        dry_run,
        keep_history,
        self_test,
        keep,
        plain,
        name,
        backtest,
        live,
        mode,
        kind,
        checksum,
        file,
        scope,
        interval,
        entry_mode,
        symbols,
        bars,
        equity,
        margin_pct,
        leverage,
        taker_bps,
        slippage_bps,
        spread_bps,
        random_entry_runs,
        random_entry_seed,
        max_positions,
        max_same_direction,
        hold_bars,
        max_hold_hours,
        exit_threshold,
        stop_pct,
        stop_atr_mult,
        tp_pct,
        tp_rr,
        max_stop_margin_loss_pct,
        max_trade_risk_pct,
        max_portfolio_risk_pct,
        max_daily_entries,
        symbol_cooldown_bars,
        min_signal_margin,
        min_net_edge_bps,
        trading_windows,
        timezone_offset,
        strategy_overrides,
        btc_trend_filter,
        model_veto,
        model_flat_veto,
        flat_prob,
        meta_prob,
        meta_min_prob,
        flat_size_alpha,
        label_horizon,
        label_stop_atr,
        plugins,
        no_evidence,
        hedge,
        hedge_trigger,
        hedge_ratio,
        start_ts,
        end_ts,
        to,
        migrate,
        drawdown_pct,
        ece,
        drift_alert,
        lookback_bars,
        vol_window,
        rebalance_bars,
        decile,
        gross,
        fee_bps,
        min_symbols,
        reversal,
        score_mode,
        target_vol,
        market_symbol,
        market_ma_bars,
        benchmark_symbol,
        decision_interval,
        path_interval,
        thresholds,
        geometry,
        cost,
        atr_period,
        time_stop_bars,
        window_label,
        bootstrap,
        inventory_only,
        trades_csv,
        flat_baseline,
        funding_on,
        loss_hedge,
        loss_hedge_trigger,
        loss_hedge_ratio,
        loss_hedge_stop_r,

        symbol,
        orders,
        delay_ms,
        per_minute,
        target,
        seconds,
        port,
        secret,
        api_key,
        api_secret,
        from_stdin,

        episodes,
        alpha,
        gamma,

        stage,
        days,
        end_days,
        weights,
        baseline_weights,
        job_id,
        decision,
        detail,
        rollback,
        epochs,
        hidden,
        dilations,
        ensemble,
        seed,
        register,
        audit,

        exceptions,
        archive_root,
        max_depth,
        max_file_bytes,
        max_hits,
        changed_file_list,
        out,
        dump,
        families,
        disable_families,
        channel_version,
        strict_available_at,
        family_regime_weights_file,
        family_condition_weights_file,
        signal_snapshot,
        only_strategy,
        universe_file,
        no_flow_guard,
        equal_vol_sleeves,
        no_funding_tail_filter,
        no_oi_deleverage_filter,
    }
}

pub fn run(argv: &[String], config: &Config) -> i32 {
    let argv = if argv.first().map(String::as_str) == Some("ops") {
        &argv[1..]
    } else {
        argv
    };
    let wants_help = argv
        .iter()
        .any(|arg| arg == "--help" || arg == "-h" || arg.is_empty());
    let options = parse(argv, config);
    if wants_help && options.command.is_empty() {
        print_help();
        return 0;
    }
    if options.command.is_empty() {
        print_help();
        return 2;
    }
    if !COMMANDS.iter().any(|(name, _)| *name == options.command) {
        eprintln!("未知命令: {}", options.command);
        print_help();
        return 2;
    }
    if !options.unknown_flags.is_empty() {
        eprintln!("未知参数: {}", options.unknown_flags.join(", "));
        return 2;
    }
    let result = match options.command.as_str() {
        "preflight" => preflight(&options),
        "reconcile" => reconcile(&options),
        "reset-password" => reset_password(&options),
        "cleanup-history" => cleanup_history(&options),
        "config-audit" => config_audit_command(&options),
        "config-cleanup" => config_cleanup_command(&options),
        "archive-replay" => archive_replay(&options),
        "backtest" => backtest_command(&options),
        "xs-backtest" => xs_backtest_command(&options),
        "signal-path" => signal_path_command(&options),
        "import-klines" => import_klines_command(&options),
        "import-metrics" => import_metrics_command(&options),
        "model-train" => model_train_command(&options, config),
        "model-export" => model_export_command(&options),
        "context-sync" => context_sync_command(&options),
        "context-stats" => context_stats_command(&options),
        "model-evolve" => model_evolve_command(&options),
        "model-gate" => model_gate_command(&options),
        "model-weights-install" => model_weights_install_command(&options),
        "model-families" => model_families_command(&options),
        "model-health" => model_health_command(&options, config),
        "model-schema" => model_schema_command(&options),
        "model-input" => model_input_command(&options),
        "model-register" => model_register_command(&options, config),
        "backup-create" => backup_create(&options),
        "backup-drill" => backup_drill(&options),

        "verify-partial-tp" => verify_partial_tp(&options),
        "p99-bench" => p99_bench(&options),
        "rtt-probe" => rtt_probe_command(&options),
        "bench-exec" => bench_exec_command(&options),
        "p99-real" => p99_real_command(&options),
        "mock-exchange" => mock_service(&options, true),
        "mock-exec-core" => mock_service(&options, false),
        "verify-exec-core" => verify_exec_core_command(&options),
        "show-exec-secret" => show_exec_secret(&options, config),
        "set-exchange-credentials" => set_exchange_credentials(&options, config),

        "rl-replay" => rl_replay(&options),

        "zero-python" => zero_python(&options, config),
        _ => Err((
            2,
            format!(
                "命令 {} 尚未在本阶段实装（禁止用固定成功响应通过验收）",
                options.command
            ),
        )),
    };
    match result {
        Ok((code, value)) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                );
            } else {
                print_human(&value);
            }
            code
        }
        Err((code, detail)) => {
            if options.json {
                println!("{}", json!({"ok": false, "error": detail}));
            } else {
                eprintln!("FAIL: {detail}");
            }
            code
        }
    }
}

fn print_help() {
    println!("NanoQuant 运维 CLI（不启动 HTTP）");
    println!();
    println!("用法: nanoquant ops <command> [options]");
    println!();
    println!("命令:");
    for (name, help) in COMMANDS {
        println!("  {name:<20} {help}");
    }
    println!();
    println!("通用选项: --format json  --db <path>  --help");
}

fn print_human(value: &Value) {
    // 密钥类命令要的是「纯文本一行」，脚本直接捕获就能用。
    if let Some(secret) = value.get("raw_secret").and_then(Value::as_str) {
        println!("{secret}");
        return;
    }
    if value.get("seeded").is_some() {
        if let Some(detail) = value.get("detail").and_then(Value::as_str) {
            println!("{detail}");
            return;
        }
    }
    if value.get("graded").is_some() {
        print_zero_python_human(value);
        return;
    }
    if let Some(checks) = value["checks"].as_array() {
        for check in checks {
            println!(
                "{}  {}: {}",
                if check["ok"] == true { "PASS" } else { "FAIL" },
                check["name"].as_str().unwrap_or(""),
                check["detail"].as_str().unwrap_or("")
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
        );
    }
}

fn print_zero_python_human(value: &Value) {
    println!("scope: {}", value["scope"].as_str().unwrap_or(""));
    println!("exit_code: {}", value["exit_code"].as_i64().unwrap_or(0));
    if let Some(graded) = value["graded"].as_object() {
        println!(
            "exec={} text={} naming={} artifact={} unregistered_text={}",
            graded.get("exec").and_then(Value::as_u64).unwrap_or(0),
            graded.get("text").and_then(Value::as_u64).unwrap_or(0),
            graded.get("naming").and_then(Value::as_u64).unwrap_or(0),
            graded.get("artifact").and_then(Value::as_u64).unwrap_or(0),
            value["unregistered_text"].as_u64().unwrap_or(0),
        );
    }
    if let Some(hits) = value["hits"].as_array() {
        for hit in hits {
            let waived = hit["waived_by"]
                .as_str()
                .map(|code| format!(" waived_by={code}"))
                .unwrap_or_default();
            println!(
                "{}:{}:{} [{}]{}",
                hit["file"].as_str().unwrap_or(""),
                hit["line"].as_u64().unwrap_or(0),
                hit["rule"].as_str().unwrap_or(""),
                hit["grade"].as_str().unwrap_or(""),
                waived
            );
        }
    }
    if value["archive"].is_object() {
        for (name, key) in [
            ("missing_marker", "missing_marker"),
            ("misplaced", "misplaced"),
            ("layer_conflict", "layer_conflict"),
            ("command_block", "command_block"),
        ] {
            if let Some(items) = value["archive"][key].as_array() {
                for item in items {
                    let summary = item
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| item.to_string());
                    println!("archive.{name}: {summary}");
                }
            }
        }
        println!(
            "archive.files={} exec_in_archive={}",
            value["archive"]["files"].as_u64().unwrap_or(0),
            value["archive"]["exec_in_archive"].as_u64().unwrap_or(0),
        );
    }
}

fn open_db(path: &str) -> Result<Db, (i32, String)> {
    Db::open(path).map_err(|error| (1, format!("无法打开数据库 {path}: {error}")))
}

/// 离线回放历史 orders/trades，训练 RL 执行 Q 表并落库。
fn rl_replay(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    let cfg = crate::rl_exec::config_from_conn(&conn);
    let episodes = options.episodes.unwrap_or(0);
    let alpha = options.alpha.unwrap_or(cfg.alpha);
    let gamma = options.gamma.unwrap_or(cfg.gamma);
    let stats = crate::rl_exec::run_replay(&conn, episodes, alpha, gamma)
        .map_err(|error| (1, format!("RL 回放失败: {error}")))?;
    Ok((
        0,
        json!({
            "ok": true,
            "samples": stats.samples,
            "trained_pairs": stats.trained_pairs,
            "baseline_slippage_bps": stats.baseline_slippage_bps,
            "avg_slippage_bps": stats.avg_slippage_bps,
            "improvement_pct": stats.improvement_pct,
            "insufficient": stats.insufficient,
            "detail": if stats.samples == 0 {
                "orders/trades 样本为空，未生成 Q 表".to_string()
            } else if stats.insufficient {
                format!("仅 {} 条样本，改善结果仅供参考", stats.samples)
            } else {
                format!("已用 {} 条样本训练并写入 {}", stats.samples, crate::rl_exec::Q_TABLE_KEY)
            },
        }),
    ))
}

fn preflight(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let security = db.setting("security").ok().flatten().unwrap_or(Value::Null);

    let mut checks: Vec<Value> = Vec::new();
    checks.push(json!({
        "name": "数据库",
        "ok": true,
        "detail": format!("{} 可读", options.db_path),
    }));
    let has_password = security["password_hash"]
        .as_str()
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    checks.push(json!({
        "name": "管理员",
        "ok": has_password,
        "detail": if has_password { "密码哈希存在".to_string() } else { "缺少密码哈希".to_string() },
    }));
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    checks.push(json!({
        "name": "表结构",
        "ok": tables >= 20,
        "detail": format!("{tables} 张表（基线 23）"),
    }));

    let mode: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='mode'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "demo".to_string());
    let master_ok = master_key_path(options).is_some_and(|path| path.is_file());
    checks.push(json!({
        "name": "主密钥",
        "ok": master_ok,
        "detail": if master_ok { "文件存在".to_string() } else { "未找到主密钥文件".to_string() },
    }));
    let data_dir = Path::new(&options.db_path)
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let writable = std::fs::create_dir_all(data_dir).is_ok()
        && std::fs::write(data_dir.join(".preflight.tmp"), b"ok")
            .map(|_| std::fs::remove_file(data_dir.join(".preflight.tmp")).is_ok())
            .unwrap_or(false);
    checks.push(json!({
        "name": "数据目录",
        "ok": writable,
        "detail": if writable { format!("{} 可写", data_dir.display()) } else { format!("{} 不可写", data_dir.display()) },
    }));
    let clock_ok = crate::now() > 1_600_000_000;
    checks.push(json!({
        "name": "时钟",
        "ok": clock_ok,
        "detail": format!("ts={}", crate::now()),
    }));
    checks.push(json!({
        "name": "交易环境",
        "ok": mode == "demo" || mode == "live",
        "detail": mode,
    }));
    let ok = checks.iter().all(|check| check["ok"] == true);
    Ok((
        if ok { 0 } else { 1 },
        json!({"ok": ok, "mode": mode, "checks": checks}),
    ))
}

fn master_key_path(options: &Options) -> Option<PathBuf> {
    let db = Path::new(&options.db_path);
    db.parent().map(|dir| dir.join(".master_key"))
}

/// 输出当前交易环境的交易所 Secret：执行内核部署脚本要它才能签名。
/// 只打到标准输出，不写日志、不进事件流。
fn show_exec_secret(options: &Options, config: &Config) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let mode = options
        .mode
        .clone()
        .filter(|value| value == "live" || value == "demo")
        .or_else(|| {
            db.conn.lock().ok().and_then(|conn| {
                conn.query_row(
                    "SELECT value FROM engine_state WHERE key='mode'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
        })
        .unwrap_or_else(|| "demo".to_string());
    let data = db
        .setting("data")
        .map_err(|error| (1, error.to_string()))?
        .unwrap_or(Value::Null);
    let field = if mode == "live" {
        "live_api_secret_enc"
    } else {
        "demo_api_secret_enc"
    };
    let ciphertext = data[field].as_str().unwrap_or("").trim().to_string();
    if ciphertext.is_empty() {
        return Err((
            1,
            format!("{mode} 环境没有配置交易所 Secret（先在参数页填写 API 凭证）"),
        ));
    }
    let key_raw = std::fs::read_to_string(&config.key_file)
        .map_err(|error| (1, format!("读取主密钥失败: {error}")))?;
    let secret =
        crate::secret::decrypt_secret(key_raw.trim(), &ciphertext).map_err(|error| (1, error))?;
    if secret.trim().is_empty() {
        return Err((
            1,
            format!("{mode} 环境没有配置交易所 Secret（先在参数页填写 API 凭证）"),
        ));
    }
    Ok((0, json!({"ok": true, "mode": mode, "raw_secret": secret})))
}

/// 写入指定交易环境的交易所 API 凭证，并把交易环境切过去。
///
/// 安装脚本在服务首次启动后调用：密钥走标准输入（`--from-stdin` 两行）或参数，
/// 加密后写入 `data` 配置组；不会打印明文。
fn set_exchange_credentials(
    options: &Options,
    config: &Config,
) -> Result<(i32, Value), (i32, String)> {
    let (raw_key, raw_secret) = if options.from_stdin {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        let key = lines.next().and_then(Result::ok).unwrap_or_default();
        let secret = lines.next().and_then(Result::ok).unwrap_or_default();
        (key, secret)
    } else {
        (
            options.api_key.clone().unwrap_or_default(),
            options.api_secret.clone().unwrap_or_default(),
        )
    };
    let api_key = raw_key.trim().to_string();
    let api_secret = raw_secret.trim().to_string();
    if api_key.is_empty() || api_secret.is_empty() {
        return Err((
            1,
            "需要同时提供 API Key 与 API Secret（--api-key/--api-secret，或 --from-stdin 读取两行）"
                .to_string(),
        ));
    }
    crate::sign::validate_api_key(&api_key).map_err(|error| (2, error))?;
    crate::sign::validate_api_secret(&api_secret).map_err(|error| (2, error))?;
    let mode = options
        .mode
        .clone()
        .unwrap_or_else(|| "live".to_string())
        .trim()
        .to_lowercase();
    if mode != "live" && mode != "demo" {
        return Err((1, "交易环境只能是 live 或 demo".to_string()));
    }
    let master_key = std::fs::read_to_string(&config.key_file)
        .map_err(|error| (1, format!("读取主密钥失败: {error}")))?;
    let master_key = master_key.trim();
    let key_enc = crate::secret::encrypt_secret(master_key, &api_key)
        .map_err(|error| (1, format!("加密 API Key 失败: {error}")))?;
    let secret_enc = crate::secret::encrypt_secret(master_key, &api_secret)
        .map_err(|error| (1, format!("加密 API Secret 失败: {error}")))?;

    let db = open_db(&options.db_path)?;
    let conn = db.lock();
    let mut data: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='data'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let object = data
        .as_object_mut()
        .ok_or((1, "data 配置不是对象".to_string()))?;
    object.insert(format!("{mode}_api_key_enc"), json!(key_enc));
    object.insert(format!("{mode}_api_secret_enc"), json!(secret_enc));
    let payload = serde_json::to_string(&data).map_err(|error| (1, error.to_string()))?;
    let now = crate::now();
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('data', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (&payload, now),
    )
    .map_err(|error| (1, format!("写入交易所凭证失败: {error}")))?;
    conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES('mode', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (&mode, now),
    )
    .map_err(|error| (1, format!("切换交易环境失败: {error}")))?;
    // 与面板的「交易环境」开关一致：engine 配置组同步 mode，公开站与状态页才不会仍显示 demo。
    let mut engine: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='engine'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(object) = engine.as_object_mut() {
        object.insert("mode".to_string(), json!(mode));
    } else {
        engine = json!({"mode": mode});
    }
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('engine', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (engine.to_string(), now),
    )
    .map_err(|error| (1, format!("同步交易环境配置失败: {error}")))?;
    let audit = json!({
        format!("{mode}_api_key_enc"): {"from": null, "to": "***"},
        format!("{mode}_api_secret_enc"): {"from": null, "to": "***"},
    });
    let _ = conn.execute(
        "INSERT INTO settings_audit(ts, user, group_name, changes, ip) \
         VALUES(?1, '', 'data', ?2, '')",
        (now, audit.to_string()),
    );
    Ok((
        0,
        json!({
            "ok": true,
            "mode": mode,
            "api_key_masked": crate::system::mask_secret(&api_key),
            "detail": format!("{mode} 环境凭证已保存，交易环境已切换为 {mode}"),
        }),
    ))
}

fn reset_password(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let password = match options.password.clone() {
        Some(value) if !value.trim().is_empty() => value,
        _ => {
            let length = 16usize;
            let alphabet: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789"
                .chars()
                .collect();
            let mut out = String::with_capacity(length);
            let mut seed = crate::now_millis() as u64;
            for _ in 0..length {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                out.push(alphabet[(seed >> 33) as usize % alphabet.len()]);
            }
            out
        }
    };
    let salt = crate::secret::random_hex(16);
    let hash = crate::auth::hash_password(&password, &salt);
    let mut security = db
        .setting("security")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let object = security
        .as_object_mut()
        .ok_or_else(|| (1, "security 配置不是对象".to_string()))?;
    object.insert("password_hash".to_string(), json!(hash));
    object.insert("password_is_default".to_string(), json!(false));
    let version = object
        .get("token_version")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;
    object.insert("token_version".to_string(), json!(version));
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('security', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (
            serde_json::to_string(&security).unwrap_or_else(|_| "{}".to_string()),
            crate::now(),
        ),
    )
    .map_err(|error| (1, error.to_string()))?;
    Ok((
        0,
        json!({
            "ok": true,
            "username": security["username"].as_str().unwrap_or("admin"),
            "password": password,
            "token_version": version,
            "notice": "新密码仅在本次终端输出，请立即保存并修改",
        }),
    ))
}

fn config_audit_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let report = crate::ops_tools::config_audit(&source, crate::ops_tools::CONFIG_AUDIT_ALLOWLIST)
        .map_err(|error| (1, error))?;
    if report["source_available"] != true {
        return Ok((if options.fail { 1 } else { 0 }, report));
    }
    let unreferenced = report["unreferenced"]
        .as_array()
        .map(|items| items.len())
        .unwrap_or(0);
    let code = if options.fail && unreferenced > 0 {
        1
    } else {
        0
    };
    Ok((code, report))
}

fn config_cleanup_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let report = crate::ops_tools::cleanup_legacy_ai(&db, options.dry_run, options.keep_history)
        .map_err(|error| (1, error))?;
    Ok((0, report))
}

fn cleanup_history(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let system = db.setting("system").ok().flatten().unwrap_or(Value::Null);
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库锁不可用".to_string()))?;
    let event_days = system["event_retention_days"].as_i64().unwrap_or(14).max(1);
    let signal_days = system["signal_retention_days"]
        .as_i64()
        .unwrap_or(14)
        .max(1);
    let equity_days = system["equity_retention_days"]
        .as_i64()
        .unwrap_or(30)
        .max(1);
    let now = crate::now();
    let event_cutoff = now - event_days * 86_400;
    let signal_cutoff = now - signal_days * 86_400;
    let equity_cutoff = now - equity_days * 86_400;
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE ts < ?1",
            [event_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let signals: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM signals WHERE ts < ?1",
            [signal_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let equity: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM equity_points WHERE ts < ?1",
            [equity_cutoff],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut deleted = json!({"engine_events": 0, "signals": 0, "equity_points": 0});
    if options.apply {
        if options.vacuum && !options.force && service_reachable() {
            return Err((
                1,
                "服务在线，--vacuum 被拒绝（需先停服或加 --force）".to_string(),
            ));
        }
        deleted["engine_events"] = json!(conn
            .execute("DELETE FROM engine_events WHERE ts < ?1", [event_cutoff])
            .unwrap_or(0));
        deleted["signals"] = json!(conn
            .execute("DELETE FROM signals WHERE ts < ?1", [signal_cutoff])
            .unwrap_or(0));
        deleted["equity_points"] = json!(conn
            .execute("DELETE FROM equity_points WHERE ts < ?1", [equity_cutoff])
            .unwrap_or(0));
        if options.vacuum {
            let _ = conn.execute_batch("VACUUM;");
        }
    }
    Ok((
        0,
        json!({
            "ok": true,
            "apply": options.apply,
            "dry_run": !options.apply,
            "cutoff": {
                "engine_events": event_cutoff,
                "signals": signal_cutoff,
                "equity_points": equity_cutoff
            },
            "matched": {
                "engine_events": events,
                "signals": signals,
                "equity_points": equity
            },
            "deleted": deleted,
            "vacuum": options.vacuum && options.apply,
        }),
    ))
}

fn backup_create(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let name = options.name.clone().unwrap_or_else(|| "manual".to_string());
    let output =
        crate::backup::create_standalone(&options.db_path, &key_file, &name, !options.plain)
            .map_err(|error| (1, error))?;
    Ok((0, output))
}

fn backup_drill(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let output = crate::backup::drill(&options.db_path, &key_file, options.keep)
        .map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn run_async<F, T>(future: F) -> Result<T, String>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("创建异步运行时失败: {error}"))
            .map(|runtime| runtime.block_on(future))
    })
    .join()
    .map_err(|_| "异步任务线程异常".to_string())?
}

fn verify_partial_tp(options: &Options) -> Result<(i32, Value), (i32, String)> {
    use crate::manage::{manage, ManageAction, ManagedPosition};

    let db = open_db(&options.db_path)?;
    let strategy = db
        .setting("strategy")
        .ok()
        .flatten()
        .unwrap_or_else(|| crate::settings_api::defaults_of("strategy"));
    let risk = db
        .setting("risk")
        .ok()
        .flatten()
        .unwrap_or_else(|| crate::settings_api::defaults_of("risk"));
    let mut cfg = crate::runtime::EngineRuntime::manage_config(&strategy, &risk);
    let symbol = options
        .symbol
        .clone()
        .unwrap_or_else(|| "BTCUSDT".to_string())
        .to_uppercase();
    let mut checks: Vec<Value> = Vec::new();

    if cfg.partial_tp_at_r <= 0.0 {
        cfg.partial_tp_at_r = 1.0;
    }
    // 这个自检只验证部分止盈/保本链路；时间阶梯止盈有独立用例，
    // 不能让它在同一组固定输入里抢先命中。
    cfg.roi_table.clear();
    let risk = 5.0;
    let entry = 100.0;
    let mut base = ManagedPosition {
        side: "long".to_string(),
        entry_price: entry,
        mark_price: entry + cfg.partial_tp_at_r * risk,
        peak_price: entry + cfg.partial_tp_at_r * risk,
        sl_price: entry - risk,
        initial_sl: entry - risk,
        tp_price: 0.0,
        qty: 1.0,
        partial_taken: false,
        score: 0.0,
        age_sec: 0,
        leverage: 10.0,
        held_minutes: 0.0,
    };
    let expected_qty = {
        let raw = base.qty * cfg.partial_tp_ratio;
        let stepped = if cfg.qty_step > 0.0 {
            (raw / cfg.qty_step + 1e-12).floor() * cfg.qty_step
        } else {
            raw
        };
        if stepped < cfg.min_qty - 1e-12 {
            0.0
        } else {
            stepped
        }
    };
    let action = manage(&base, &cfg);
    let partial_qty = match action {
        ManageAction::PartialTakeProfit { qty } => Some(qty),
        _ => None,
    };
    checks.push(json!({
        "name": "R 达到阈值触发部分止盈",
        "ok": partial_qty.is_some_and(|qty| (qty - expected_qty).abs() < 1e-9),
        "detail": format!("R={} qty={:?} expect={expected_qty}", cfg.partial_tp_at_r, partial_qty),
    }));

    base.partial_taken = true;
    let action = manage(&base, &cfg);
    let breakeven_ok = matches!(
        action,
        ManageAction::MoveToBreakeven { new_sl } if (new_sl - entry * 1.0004).abs() < 1e-9
    );
    checks.push(json!({
        "name": "剩余仓位止损上移保本",
        "ok": breakeven_ok,
        "detail": format!("{:?}", action).replace('\n', " "),
    }));

    let mut doubled = base.clone();
    doubled.mark_price = entry + cfg.partial_tp_at_r * risk * 2.0;
    doubled.peak_price = doubled.mark_price;
    let action = manage(&doubled, &cfg);
    checks.push(json!({
        "name": "已部分止盈不再触发第二次",
        "ok": !matches!(action, ManageAction::PartialTakeProfit { .. }),
        "detail": format!("{:?}", action).replace('\n', " "),
    }));

    let pool = db
        .conn
        .lock()
        .ok()
        .and_then(|conn| {
            let total: i64 = conn
                .query_row("SELECT COUNT(*) FROM trading_symbols", [], |row| row.get(0))
                .ok()?;
            let present: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM trading_symbols WHERE symbol=?1",
                    [&symbol],
                    |row| row.get(0),
                )
                .ok()?;
            Some((total, present))
        })
        .unwrap_or((0, 0));
    if pool.0 > 0 && pool.1 == 0 {
        checks.push(json!({
            "name": "标的在池",
            "ok": false,
            "detail": format!("{symbol} 不在标的池（仅用于标注，未发起实盘下单）"),
        }));
    }

    let ok = checks.iter().all(|check| check["ok"] == true);
    Ok((
        if ok { 0 } else { 1 },
        json!({
            "ok": ok,
            "symbol": symbol,
            "source": "内置固定输入，复用 manage 同口径规则（不下单）",
            "checks": checks,

        }),
    ))
}

fn p99_bench(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let orders = options.orders.unwrap_or(3000).max(1) as usize;
    let output = crate::ops_tools::p99_bench(orders).map_err(|error| (1, error))?;
    Ok((0, output))
}

fn rtt_probe_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| "testnet".to_string());
    let seconds = options.seconds.unwrap_or(60).max(1) as u64;
    let result = run_async(async move {
        crate::ops_tools::rtt_probe(&target, seconds, 4.0, "/fapi/v1/time").await
    })
    .map_err(|error| (1, error))?;
    result.map_err(|error| (1, error)).map(|output| (0, output))
}

fn bench_exec_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let orders = options.orders.unwrap_or(200).max(1) as usize;
    let delay = options.delay_ms.unwrap_or(0).max(0) as u64;
    let result = run_async(async move { crate::ops_tools::bench_exec(orders, delay).await })
        .map_err(|error| (1, error))?;
    let output = result.map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn p99_real_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let key_file = master_key_path(options).ok_or((1, "无法定位主密钥路径".to_string()))?;
    let db_path = options.db_path.clone();
    let orders = options.orders.unwrap_or(15).max(1) as usize;
    let per_minute = options.per_minute.unwrap_or(5).max(1) as f64;
    let result = run_async(async move {
        crate::ops_tools::p99_real(&db_path, &key_file, orders, per_minute).await
    })
    .map_err(|error| (1, error))?;
    let output = result.map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn mock_service(options: &Options, exchange: bool) -> Result<(i32, Value), (i32, String)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let running = Arc::new(AtomicBool::new(true));
    if let Some(seconds) = options.seconds {
        if seconds > 0 {
            let flag = running.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(seconds as u64));
                flag.store(false, Ordering::Relaxed);
            });
        }
    }
    let port = options.port.unwrap_or(0);
    if exchange {
        let delay = options.delay_ms.unwrap_or(0).max(0) as u64;
        let output =
            crate::ops_tools::mock_exchange(port, delay, running).map_err(|error| (1, error))?;
        Ok((0, output))
    } else {
        let secret = options
            .secret
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or((2, "缺少 --secret".to_string()))?;
        let output =
            crate::ops_tools::mock_exec_core(port, &secret, running).map_err(|error| (1, error))?;
        Ok((0, output))
    }
}

fn verify_exec_core_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let output =
        crate::ops_tools::verify_exec_core(options.target.as_deref(), options.secret.as_deref())
            .map_err(|error| (1, error))?;
    let ok = output["ok"].as_bool().unwrap_or(false);
    Ok((if ok { 0 } else { 1 }, output))
}

fn service_reachable() -> bool {
    use std::net::ToSocketAddrs;
    let Ok(mut addresses) = "127.0.0.1:8899".to_socket_addrs() else {
        return false;
    };
    addresses.any(|address| {
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(200))
            .is_ok()
    })
}

#[derive(Clone, Debug)]
struct ReconcileRow {
    symbol: String,
    side: String,
    entry: f64,
    exit: f64,
    pnl: f64,
}

fn parse_csv(path: &str) -> Result<Vec<ReconcileRow>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("读取 {path} 失败: {error}"))?;
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts
            .first()
            .is_some_and(|value| value.eq_ignore_ascii_case("symbol"))
        {
            continue;
        }
        if parts.len() < 5 {
            return Err(format!(
                "第 {} 行列数不足（需要 symbol,side,entry,exit,pnl）",
                index + 1
            ));
        }
        let number = |position: usize| -> Result<f64, String> {
            parts[position]
                .parse::<f64>()
                .map_err(|_| format!("第 {} 行第 {} 列不是数字", index + 1, position + 1))
        };
        rows.push(ReconcileRow {
            symbol: parts[0].to_uppercase(),
            side: parts[1].to_lowercase(),
            entry: number(2)?,
            exit: number(3)?,
            pnl: number(4)?,
        });
    }
    Ok(rows)
}

fn reconcile(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let (backtest, live) = if options.self_test {
        let rows = vec![
            ReconcileRow {
                symbol: "BTCUSDT".to_string(),
                side: "long".to_string(),
                entry: 100.0,
                exit: 110.0,
                pnl: 10.0,
            },
            ReconcileRow {
                symbol: "ETHUSDT".to_string(),
                side: "short".to_string(),
                entry: 200.0,
                exit: 190.0,
                pnl: 10.0,
            },
        ];
        (rows.clone(), rows)
    } else {
        let backtest = options
            .backtest
            .as_deref()
            .ok_or((2, "缺少 --backtest <csv>".to_string()))?;
        let live = options
            .live
            .as_deref()
            .ok_or((2, "缺少 --live <csv>".to_string()))?;
        (
            parse_csv(backtest).map_err(|error| (1, error))?,
            parse_csv(live).map_err(|error| (1, error))?,
        )
    };
    let mut matched = 0usize;
    let mut unmatched = 0usize;
    let mut bps_sum = 0.0;
    let mut bps_count = 0usize;
    let mut reason_mismatch = 0usize;
    for row in &backtest {
        match live
            .iter()
            .find(|live| live.symbol == row.symbol && live.side == row.side)
        {
            Some(live) => {
                matched += 1;
                for (backtest_price, live_price) in [(row.entry, live.entry), (row.exit, live.exit)]
                {
                    if live_price.abs() > 0.0 {
                        bps_sum += ((backtest_price - live_price) / live_price * 10_000.0).abs();
                        bps_count += 1;
                    }
                }
                if row.pnl.signum() != live.pnl.signum() {
                    reason_mismatch += 1;
                }
            }
            None => unmatched += 1,
        }
    }
    let live_only = live
        .iter()
        .filter(|live| {
            !backtest
                .iter()
                .any(|row| row.symbol == live.symbol && row.side == live.side)
        })
        .count();
    unmatched += live_only;
    let spread_bps = if bps_count > 0 {
        bps_sum / bps_count as f64
    } else {
        0.0
    };
    let match_rate = if backtest.is_empty() {
        0.0
    } else {
        matched as f64 / backtest.len() as f64 * 100.0
    };
    let ok = unmatched == 0 && reason_mismatch == 0 && spread_bps <= 5.0;
    Ok((
        if ok { 0 } else { 1 },
        json!({
            "ok": ok,
            "match_rate_pct": round2(match_rate),
            "spread_bps": round2(spread_bps),
            "reason_mismatch": reason_mismatch,
            "unmatched": unmatched,
            "backtest_rows": backtest.len(),
            "live_rows": live.len(),
        }),
    ))
}

fn verify_checksum(path: &std::path::Path, expected: &str) -> Result<(), (i32, String)> {
    let bytes = std::fs::read(path).map_err(|error| (1, error.to_string()))?;
    use sha2::Digest;
    let actual = hex::encode(sha2::Sha256::digest(&bytes));
    if actual.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err((
            1,
            format!("checksum 不匹配: 期望 {expected}, 实际 {actual}"),
        ))
    }
}

/// 解析逗号分隔的标的列表：去空白、丢弃空项、统一大写。
fn split_symbols(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_uppercase)
        .collect()
}

/// 解析 --symbols 里的第一个标的。
fn first_symbol(options: &Options) -> Result<String, (i32, String)> {
    let symbol = options
        .symbols
        .clone()
        .unwrap_or_default()
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_uppercase();
    if symbol.is_empty() {
        return Err((2, "缺少 --symbols".to_string()));
    }
    Ok(symbol)
}

fn import_metrics_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let file = options
        .file
        .as_deref()
        .ok_or_else(|| (2, "缺少 --file".to_string()))?;
    let symbol = first_symbol(options)?;
    let kind = options.kind.as_deref().unwrap_or("").to_ascii_lowercase();
    if kind != "funding" && kind != "oi" {
        return Err((2, "--kind 必须是 funding 或 oi".to_string()));
    }
    let path = std::path::Path::new(file);
    if !path.is_file() {
        return Err((2, format!("文件不存在: {file}")));
    }
    let conn = db.lock();
    if let Some(expected) = options.checksum.as_deref() {
        verify_checksum(path, expected)?;
    }
    let imported = if options.dry_run {
        crate::backtest::import::count_metrics(path, &kind).map_err(|error| (1, error))?
    } else {
        crate::backtest::import::import_metrics(&conn, &symbol, &kind, path)
            .map_err(|error| (1, error))?
    };
    Ok((
        0,
        serde_json::json!({
            "symbol": symbol,
            "kind": kind,
            "imported": imported,
            "dry_run": options.dry_run,
        }),
    ))
}

fn model_evolve_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    use crate::signal_model::evolve::{self, Decision, DriftSnapshot, EvolutionConfig};

    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    evolve::ensure_tables(&conn).map_err(|error| (1, error))?;
    if let Some(job_id) = options.job_id.as_deref() {
        let decision = parse_evolution_decision(options.decision.as_deref())?;
        let detail = options.detail.clone().unwrap_or_default();
        evolve::record_outcome(&conn, job_id, decision, &detail, None)
            .map_err(|error| (1, error))?;
        return Ok((
            0,
            serde_json::json!({"recorded": true, "job_id": job_id, "decision": decision.as_str(), "detail": detail}),
        ));
    }
    let mut state = evolve::load_state(&conn).map_err(|error| (1, error))?;
    let now_ms = crate::now_millis();
    // 上次运行之后的平仓笔数；trades.closed_at 以秒计。
    let since_sec = state.last_run_ms.div_euclid(1_000);
    let closed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM trades WHERE closed_at IS NOT NULL AND closed_at > ?1",
            rusqlite::params![since_sec],
            |row| row.get(0),
        )
        .unwrap_or(0);
    state.closed_trades_since_last = closed;
    if let Some(value) = options.drawdown_pct {
        state.last_drawdown_pct = value;
    }
    let drift = DriftSnapshot {
        alert: options.drift_alert,
        ece: options.ece,
    };
    state.last_drift_alert = drift.alert;
    state.last_ece = drift.ece;
    if let Ok(Some((version, _))) =
        crate::signal_model::registry::active(&conn, crate::signal_model::MODEL_NAME)
    {
        state.active_version = format!("{}-{}", version.model_name, version.version);
    }
    let config = EvolutionConfig::default();
    let reasons = evolve::evaluate_triggers(&state, now_ms, &drift, &config);
    let reason_names: Vec<&str> = reasons.iter().map(|reason| reason.as_str()).collect();
    if reasons.is_empty() {
        if !options.dry_run {
            evolve::save_state(&conn, &state).map_err(|error| (1, error))?;
        }
        return Ok((
            0,
            serde_json::json!({
                "triggered": false,
                "reasons": [],
                "closed_trades_since_last": closed,
                "state": state,
                "dry_run": options.dry_run,
            }),
        ));
    }
    let job = evolve::plan_job(&state, now_ms, &reasons, &config);
    if options.dry_run {
        return Ok((
            0,
            serde_json::json!({
                "triggered": true,
                "reasons": reason_names,
                "job": job,
                "recorded": false,
                "dry_run": true,
            }),
        ));
    }
    evolve::record_run(
        &conn,
        &job,
        Decision::Shadow,
        "进化任务已登记；候选待离线重训（ops model-train）后走门禁（ops model-register）",
        None,
    )
    .map_err(|error| (1, error))?;
    Ok((
        0,
        serde_json::json!({
            "triggered": true,
            "reasons": reason_names,
            "job": job,
            "recorded": true,
            "decision": Decision::Shadow.as_str(),
            "dry_run": false,
        }),
    ))
}

fn context_stats_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    Ok((0, crate::signal_model::context_history::overview(&conn)))
}

fn context_sync_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let to = options
        .to
        .clone()
        .ok_or((2, "缺少 --to <训练库路径>".to_string()))?;
    let target = PathBuf::from(&to);
    if !target.is_file() {
        return Err((2, format!("目标库不存在: {to}（不会新建文件）")));
    }
    let source = std::fs::canonicalize(&options.db_path)
        .map_err(|error| (1, format!("解析源库路径失败: {error}")))?;
    let target_canonical = std::fs::canonicalize(&target)
        .map_err(|error| (1, format!("解析目标库路径失败: {error}")))?;
    if source == target_canonical {
        return Err((2, "目标库不能与源库相同".to_string()));
    }
    let range = match (options.start_ts, options.end_ts) {
        (Some(start), Some(end)) if start <= end => Some((start, end)),
        (None, None) => None,
        _ => {
            return Err((
                2,
                "--start-ts 与 --end-ts 必须同时提供且 start <= end".to_string(),
            ))
        }
    };
    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    if options.migrate {
        crate::schema::migrate(&conn).map_err(|error| (1, format!("主库迁移失败: {error}")))?;
    }
    let report = crate::signal_model::context_history::sync_to(&conn, &to, range, options.dry_run)
        .map_err(|error| (1, error))?;
    let mut output = serde_json::to_value(&report).unwrap_or(Value::Null);
    output["source_migrated"] = Value::Bool(options.migrate);
    Ok((0, output))
}

fn model_export_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let timeframe = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let days = options.days.unwrap_or(1100);
    let end_days = options.end_days.unwrap_or(90);
    let out_dir = options
        .out
        .clone()
        .map(PathBuf::from)
        .ok_or((2, "缺少 --out <dir>".to_string()))?;
    let symbols = options.symbols.clone().map(|value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| item.to_uppercase())
            .collect::<Vec<_>>()
    });
    let fixed_window = match (options.start_ts, options.end_ts) {
        (Some(start), Some(end)) if start < end => Some((start, end)),
        (None, None) => None,
        _ => return Err((2, "--start-ts 与 --end-ts 必须同时提供且 start < end".into())),
    };
    let summary = crate::signal_model::seq_train::export_dataset(
        &db,
        symbols,
        &timeframe,
        days,
        end_days,
        fixed_window,
        options
            .label_horizon
            .unwrap_or(crate::signal_model::seq_dataset::LABEL_HORIZON_BARS),
        options
            .label_stop_atr
            .unwrap_or(crate::signal_model::seq_dataset::LABEL_STOP_ATR),
        &out_dir,
        &crate::signal_model::seq_train::ExportOptions {
            channel_version: options.channel_version.unwrap_or(1),
            evidence: !options.no_evidence,
            plugins: options.plugins.clone().map(PathBuf::from),
        },
    )
    .map_err(|error| (1, error))?;
    Ok((
        0,
        serde_json::json!({
            "symbols": summary.symbols,
            "bars": summary.bars,
            "samples": summary.samples,
            "dataset": summary.dataset_path.display().to_string(),
            "header": summary.header_path.display().to_string(),
            "evidence": summary.evidence_path.as_ref().map(|path| path.display().to_string()),
            "plan": summary.plan_path.as_ref().map(|path| path.display().to_string()),
            "evidence_dim": summary.evidence_dim,
        }),
    ))
}

fn model_health_command(
    options: &Options,
    _config: &Config,
) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let weights_path = options
        .weights
        .clone()
        .ok_or((2, "缺少 --weights <path>".to_string()))?;
    let timeframe = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let days = options.days.unwrap_or(30).clamp(7, 730);
    let interval = crate::history::interval_ms(&timeframe)
        .ok_or((2, format!("不支持的周期: {timeframe}")))?;
    let end = options.end_ts.unwrap_or_else(crate::now_millis);
    let start = options
        .start_ts
        .unwrap_or_else(|| end - days * 86_400_000);
    let load_start = start - interval * 160;
    if nq_qxqy::xs_rank::is_xs_rank_file(std::path::Path::new(&weights_path)) {
        return Err((2, "nq-xs-rank-v1 模型暂不支持 TCN 健康报告".to_string()));
    }
    let weights = nq_qxqy::weights::Weights::load(std::path::Path::new(&weights_path))
        .map_err(|error| (1, format!("加载权重失败: {error}")))?;
    let symbols: Vec<String> = match options.symbols.clone() {
        Some(value) => split_symbols(&value),
        None => {
            let conn = db
                .conn
                .lock()
                .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT symbol FROM market_candles \
                     WHERE interval=?1 AND close_time>=?2 ORDER BY symbol LIMIT 100",
                )
                .map_err(|error| (1, error.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![timeframe, start], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|error| (1, error.to_string()))?;
            rows.filter_map(Result::ok).collect()
        }
    };
    if symbols.is_empty() {
        return Err((1, "没有可用标的".to_string()));
    }
    let dataset =
        crate::signal_model::seq_train::load_dataset(&db, &symbols, &timeframe, load_start, end)
            .map_err(|error| (1, error))?;
    let run_config = crate::backtest::RunConfig {
        symbols: symbols.clone(),
        timeframe: timeframe.clone(),
        start_ts: start,
        end_ts: end,
        ..Default::default()
    };
    let data = crate::signal_model::seq_dataset::build(
        &dataset,
        &run_config,
        start,
        end,
        crate::signal_model::seq_dataset::LABEL_HORIZON_BARS,
        crate::signal_model::seq_dataset::LABEL_STOP_ATR,
    )
    .map_err(|error| (1, error))?;
    let dump_rows = match options.dump.as_deref() {
        Some(path) => Some(
            crate::signal_model::health::dump_predictions(
                &data,
                &weights,
                &data.indices,
                std::path::Path::new(path),
            )
            .map_err(|error| (1, error))?,
        ),
        None => None,
    };
    let report = crate::signal_model::health::build(
        &data,
        &weights,
        &data.indices,
        crate::signal_model::health::PSI_ALERT_THRESHOLD,
    );
    let text = serde_json::to_string_pretty(&report)
        .map_err(|error| (1, format!("序列化健康报告失败: {error}")))?;
    if let Some(out) = options.out.clone() {
        std::fs::write(&out, &text).map_err(|error| (1, format!("写报告失败: {error}")))?;
    }
    let alert_count = report.alerts.len();
    Ok((
        0,
        serde_json::json!({
            "weights": weights_path,
            "start_ts": start,
            "end_ts": end,
            "symbols": symbols.len(),
            "samples": report.samples,
            "predictions": report.predictions,
            "auc": report.auc,
            "accuracy": report.accuracy,
            "ece": report.ece,
            "alert_count": alert_count,
            "alerts": report.alerts,
            "top_drift": report.drift.iter().take(5).cloned().collect::<Vec<_>>(),
            "gate_weights": report.gate_weights,
            "report_file": options.out,
            "dump_file": options.dump,
            "dump_rows": dump_rows,
        }),
    ))
}

fn model_families_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let timeframe = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let days = options.days.unwrap_or(1100);
    let end_days = options.end_days.unwrap_or(90);
    let out_dir = options
        .out
        .clone()
        .map(PathBuf::from)
        .ok_or((2, "缺少 --out <dir>".to_string()))?;
    let symbols = options.symbols.clone().map(|value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| item.to_uppercase())
            .collect::<Vec<_>>()
    });
    let summary = crate::signal_model::seq_train::export_family_weights(
        &db, symbols, &timeframe, days, end_days, &out_dir,
    )
    .map_err(|error| (1, error))?;
    Ok((
        0,
        serde_json::json!({
            "rows": summary.rows,
            "symbols": summary.symbols,
            "families": summary.path.display().to_string(),
            "header": summary.header_path.display().to_string(),
        }),
    ))
}

fn model_train_should_register(options: &Options) -> bool {
    options.register && !options.dry_run
}

fn model_train_command(options: &Options, config: &Config) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let timeframe = options.interval.clone().unwrap_or_else(|| "4h".to_string());
    let days = options.days.unwrap_or(730);
    let symbols = options.symbols.clone().map(|value| split_symbols(&value));
    let out_dir = options.out.clone().map(PathBuf::from).unwrap_or_else(|| {
        config
            .data_dir
            .join("training")
            .join(format!("seq-{}", crate::now()))
    });
    let channel_version = options.channel_version.unwrap_or(1);
    if channel_version != 1 && channel_version != 2 {
        return Err((2, format!("不支持的通道版本: {channel_version}（可选 1 原 K 线 / 2 JSON packet）")));
    }
    let request = crate::signal_model::seq_train::TrainRequest {
        mode: options.mode.clone().unwrap_or_else(|| "live".to_string()),
        timeframe,
        days,
        stage: options.stage.unwrap_or(1),
        audit_only: options.audit,
        out_dir,
        symbols,
        threshold: 0.55,
        epochs: options.epochs.unwrap_or(20),
        hidden: options.hidden,
        dilations: options.dilations.clone(),
        seed: options.seed.unwrap_or(42),
        ensemble: options.ensemble.unwrap_or(1),
        enforce_quality: !options.force,
        channel_version,
        families_dir: options.families.as_ref().map(std::path::PathBuf::from),
    };
    let outcome = crate::signal_model::seq_train::run(&db, &request).map_err(|error| (1, error))?;
    let registration = if model_train_should_register(options) {
        let weights = outcome
            .weights_path
            .clone()
            .ok_or_else(|| (1, "训练没有产出权重文件，无法注册".to_string()))?;
        let models_root = config.data_dir.join("models");
        let build = run_async(crate::signal_model::forge::activate_trained_candidate(
            db.clone(),
            models_root,
            weights,
            outcome.symbols.clone(),
            request.timeframe.clone(),
            "manual".into(),
            request.mode.clone(),
        ))
        .map_err(|error| (1, error))?
        .map_err(|error| (1, error))?;
        Some(json!({
            "success": build.success,
            "version": build.version,
            "version_id": build.version_id,
            "log": build.log,
        }))
    } else {
        None
    };
    Ok((
        0,
        json!({
            "ok": true,
            "audit": outcome.audit,
            "report": outcome.report,
            "weights": outcome.weights_path.map(|path| path.display().to_string()),
            "report_path": outcome.report_path.map(|path| path.display().to_string()),
            "registration": registration,
        }),
    ))
}

fn model_input_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let interval = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let step = crate::history::interval_ms(&interval)
        .ok_or_else(|| (2, format!("不支持的周期: {interval}")))?;
    let symbols: Vec<String> = split_symbols(&options.symbols.clone().unwrap_or_default());
    if symbols.is_empty() {
        return Err((2, "缺少 --symbols".to_string()));
    }
    let ts = options
        .start_ts
        .or(options.end_ts)
        .ok_or_else(|| (2, "缺少 --ts（用 --start-ts 传入）".to_string()))?;
    let context_version = match options.weights.as_deref() {
        Some(path) => nq_qxqy::weights::Weights::load(std::path::Path::new(path))
            .map_err(|error| (2, format!("权重文件非法: {error}")))?
            .context_version,
        None => 1,
    };
    let warmup = 400;
    let mut dataset = {
        let conn = db.lock();
        crate::backtest::api::load_dataset(
            &conn,
            &symbols,
            &interval,
            ts - warmup as i64 * step,
            ts,
        )
        .map_err(|error| (1, error))?
    };
    crate::backtest::api::attach_context(&mut dataset, &db);
    let config = crate::backtest::RunConfig {
        symbols: symbols.clone(),
        start_ts: ts - warmup as i64 * step,
        end_ts: ts,
        timeframe: interval,
        ..crate::backtest::RunConfig::default()
    };
    let Some(frame) = crate::backtest::strategy::build_frame(&dataset, &config, ts)
        .map_err(|error| (1, error))?
    else {
        return Err((1, "该时刻没有可交易标的或历史不足".to_string()));
    };
    let mut out = serde_json::Map::new();
    for symbol in &frame.symbols {
        let Some(sequence) = nq_qxqy::seq::sequence_from_bars(&symbol.candles_1h) else {
            continue;
        };
        let context = nq_qxqy::seq::context_from_features(symbol, &frame.market, context_version);
        let channels: Vec<Vec<f64>> = sequence
            .iter()
            .map(|row| row.iter().map(|value| *value as f64).collect())
            .collect();
        out.insert(
            symbol.symbol.clone(),
            serde_json::json!({
                "bars": symbol.candles_1h.len(),
                "channels": channels,
                "context": context.iter().map(|value| *value as f64).collect::<Vec<_>>(),
            }),
        );
    }
    Ok((
        0,
        serde_json::json!({
            "ts": ts,
            "symbols": out,
            "btc_return_24h": frame.market.btc_return_24h,
            "universe_size": frame.market.universe_size,
        }),
    ))
}

fn model_schema_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    crate::schema::ensure_signal_model(&conn).map_err(|error| (1, error))?;
    Ok((
        0,
        json!({
            "ok": true,
            "db": options.db_path,
            "ensured": ["model_versions", "model_active"],
        }),
    ))
}

fn model_register_command(
    options: &Options,
    config: &Config,
) -> Result<(i32, Value), (i32, String)> {
    let weights = options
        .weights
        .as_deref()
        .ok_or_else(|| (2, "缺少 --weights <weights.json>".to_string()))?;
    let db = open_db(&options.db_path)?;
    let symbols = options
        .symbols
        .clone()
        .map(|value| split_symbols(&value))
        .unwrap_or_default();
    let timeframe = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let mode = options.mode.clone().unwrap_or_else(|| "live".to_string());
    let models_root = config.data_dir.join("models");
    let build = run_async(crate::signal_model::forge::activate_trained_candidate(
        db,
        models_root,
        PathBuf::from(weights),
        symbols,
        timeframe,
        "manual".into(),
        mode,
    ))
    .map_err(|error| (2, error))?
    .map_err(|error| (1, error))?;
    Ok((
        0,
        json!({
            "ok": build.success,
            "version": build.version,
            "version_id": build.version_id,
            "log": build.log,
        }),
    ))
}

fn import_klines_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let file = options
        .file
        .as_deref()
        .ok_or_else(|| (2, "缺少 --file".to_string()))?;
    let interval = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let symbol = first_symbol(options)?;
    let path = std::path::Path::new(file);
    if !path.is_file() {
        return Err((2, format!("文件不存在: {file}")));
    }
    if let Some(expected) = options.checksum.as_deref() {
        verify_checksum(path, expected)?;
    }
    let conn = db.lock();
    let imported = if options.dry_run {
        crate::backtest::import::count_klines(path).map_err(|error| (1, error))?
    } else {
        crate::backtest::import::import_klines(&conn, &symbol, &interval, path)
            .map_err(|error| (1, error))?
    };
    Ok((
        0,
        serde_json::json!({
            "symbol": symbol,
            "interval": interval,
            "imported": imported,
            "dry_run": options.dry_run,
        }),
    ))
}

fn merge_json_object(target: &mut Value, patch: &Value) {
    let (Some(target_object), Some(patch_object)) = (target.as_object_mut(), patch.as_object())
    else {
        return;
    };
    for (key, value) in patch_object {
        if let Some(slot) = target_object.get_mut(key) {
            if slot.is_object() && value.is_object() {
                merge_json_object(slot, value);
                continue;
            }
        }
        target_object.insert(key.clone(), value.clone());
    }
}

fn backtest_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let interval = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let step = crate::history::interval_ms(&interval)
        .ok_or_else(|| (2, format!("不支持的周期: {interval}")))?;
    let decision_interval_bars = match options.decision_interval.as_deref() {
        Some(raw) => {
            let decision_ms = crate::history::interval_ms(raw)
                .ok_or_else(|| (2, format!("不支持的决策周期: {raw}")))?;
            (decision_ms / step).max(1) as usize
        }
        None => 1,
    };
    let bars = options.bars.unwrap_or(500).clamp(50, 5_000);
    if let Some(names) = options.disable_families.as_deref() {
        for name in names {
            if crate::entry_strategies::StrategyFamily::from_name(name).is_none() {
                return Err((
                    2,
                    format!(
                        "不支持的策略族: {name}（可选 momentum/breakout/mean_reversion/relative_value/carry/flow）"
                    ),
                ));
            }
        }
    }
    let symbols: Vec<String> =
        split_symbols(&options.symbols.clone().unwrap_or_else(|| "BTCUSDT".to_string()));
    if symbols.is_empty() {
        return Err((2, "缺少 --symbols".to_string()));
    }
    let end_ts = options.end_ts.unwrap_or_else(crate::now_millis);
    let start_ts = options.start_ts.unwrap_or_else(|| end_ts - bars * step);
    if start_ts >= end_ts {
        return Err((2, "--start-ts 必须早于 --end-ts".to_string()));
    }
    let mut dataset = {
        let conn = db.lock();
        crate::backtest::api::load_dataset_with_causality(
            &conn,
            &symbols,
            &interval,
            start_ts,
            end_ts,
            options.strict_available_at,
        )
        .map_err(|error| (1, error))?
    };
    crate::backtest::api::attach_context(&mut dataset, &db);
    if let Some(path) = options.universe_file.as_deref() {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| (2, format!("读取点时标的池文件失败: {error}")))?;
        let universe: std::collections::BTreeMap<i64, Vec<String>> =
            serde_json::from_str(&raw)
                .map_err(|error| (2, format!("点时标的池文件非法: {error}")))?;
        dataset = dataset.with_universe(universe);
    }
    // 出场与入场参数同源：读线上同一份设置（DB 优先、默认值兜底），
    // 回测的出场机制才能代表实盘，而不是另一套裸止损/止盈。
    let (mut strategy_cfg, risk_cfg) = {
        let conn = db.lock();
        (
            crate::settings_api::group_value_public(&conn, "strategy"),
            crate::settings_api::group_value_public(&conn, "risk"),
        )
    };
    if let Some(value) = options.max_hold_hours {
        strategy_cfg["max_hold_hours"] = serde_json::json!(value.max(0.0));
    }
    if let Some(value) = options.exit_threshold {
        strategy_cfg["exit_threshold"] = serde_json::json!(value.clamp(0.0, 1.0));
    }
    if let Some(only) = options.only_strategy.as_deref() {
        if !crate::entry_strategies::StrategyKind::ALL
            .iter()
            .any(|kind| kind.name() == only)
        {
            return Err((2, format!("不支持的策略: {only}")));
        }
        if !strategy_cfg.get("ensemble").is_some_and(Value::is_object) {
            strategy_cfg["ensemble"] = serde_json::json!({});
        }
        let root = strategy_cfg["ensemble"]
            .as_object_mut()
            .ok_or((2, "strategy.ensemble 不是对象".to_string()))?;
        root.insert("enabled".to_string(), serde_json::json!(true));
        for kind in crate::entry_strategies::StrategyKind::ALL {
            let name = kind.name();
            let item = root
                .entry(name.to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(map) = item.as_object_mut() {
                map.insert(
                    "enabled".to_string(),
                    serde_json::json!(name == only),
                );
            } else {
                *item = serde_json::json!({"enabled": name == only});
            }
        }
    }
    if options.no_flow_guard {
        if !strategy_cfg.get("ensemble").is_some_and(Value::is_object) {
            strategy_cfg["ensemble"] = serde_json::json!({});
        }
        if let Some(root) = strategy_cfg["ensemble"].as_object_mut() {
            root.insert(
                "flow_guard_enabled".to_string(),
                serde_json::json!(false),
            );
        }
    }
    if options.equal_vol_sleeves
        || options.no_funding_tail_filter
        || options.no_oi_deleverage_filter
    {
        if !strategy_cfg.get("ensemble").is_some_and(Value::is_object) {
            strategy_cfg["ensemble"] = serde_json::json!({});
        }
        if let Some(root) = strategy_cfg["ensemble"].as_object_mut() {
            if options.equal_vol_sleeves {
                root.insert(
                    "sleeve_weights".to_string(),
                    serde_json::json!({"momentum": 1.0, "relative_value": 1.0, "carry": 1.0}),
                );
                root.insert("sleeve_vol_scaling".to_string(), serde_json::json!(true));
            }
            if options.no_funding_tail_filter {
                root.insert(
                    "funding_tail_filter_enabled".to_string(),
                    serde_json::json!(false),
                );
            }
            if options.no_oi_deleverage_filter {
                root.insert(
                    "oi_deleverage_filter_enabled".to_string(),
                    serde_json::json!(false),
                );
            }
        }
    }
    if let Some(path) = options.strategy_overrides.as_deref() {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| (2, format!("读取策略覆盖文件失败: {error}")))?;
        let patch: Value = serde_json::from_str(&raw)
            .map_err(|error| (2, format!("策略覆盖文件非法: {error}")))?;
        if !patch.is_object() {
            return Err((2, "策略覆盖文件必须是 JSON 对象".to_string()));
        }
        merge_json_object(&mut strategy_cfg, &patch);
    }
    let exit_model = crate::backtest::ExitModel {
        stop_distance_atr_mult: options.stop_atr_mult.unwrap_or_else(|| {
            risk_cfg["stop_distance_atr_mult"].as_f64().unwrap_or(0.0)
        }),
        take_profit_atr_mult: strategy_cfg["take_profit_atr_mult"].as_f64().unwrap_or(0.0),
        min_reward_risk_ratio: risk_cfg["min_reward_risk_ratio"].as_f64().unwrap_or(0.0),
        partial_tp_at_r: strategy_cfg["partial_tp_at_r"].as_f64().unwrap_or(0.0),
        partial_tp_ratio: strategy_cfg["partial_tp_ratio"].as_f64().unwrap_or(0.0),
        trailing_arm_r: strategy_cfg["trailing_arm_r"].as_f64().unwrap_or(0.0),
        trailing_pct: strategy_cfg["trailing_pct"].as_f64().unwrap_or(0.0),
        // 线上 manage_config：保本上移与陈旧退出共用首个目标 R。
        breakeven_at_r: strategy_cfg["partial_tp_at_r"].as_f64().unwrap_or(0.0),
        stale_exit_hours: strategy_cfg["stale_exit_hours"].as_f64().unwrap_or(0.0),
        stale_min_r: strategy_cfg["partial_tp_at_r"].as_f64().unwrap_or(0.0),
        max_hold_hours: strategy_cfg["max_hold_hours"].as_f64().unwrap_or(0.0),
        // 信号翻转平仓阈值与线上 manage 同源（strategy.exit_threshold）。
        signal_flip_threshold: strategy_cfg["exit_threshold"].as_f64().unwrap_or(0.0),
        // 结算窗口：回避新开仓 + 深度收缩时的额外滑点（risk 组，与费率同处）。
        settlement_avoid_minutes: risk_cfg["settlement_avoid_minutes"].as_f64().unwrap_or(0.0),
        settlement_extra_slippage_bps: risk_cfg["settlement_extra_slippage_bps"]
            .as_f64()
            .unwrap_or(0.0),
    };
    let weights_meta = match options.weights.as_deref() {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|error| (2, format!("读取权重文件失败: {error}")))?;
            if raw.contains("nq-xs-rank-v1") {
                None
            } else {
                Some(
                    nq_qxqy::weights::Weights::load(std::path::Path::new(path))
                        .map_err(|error| (2, format!("权重文件非法: {error}")))?,
                )
            }
        }
        None => None,
    };
    if let Some(weights) = &weights_meta {
        if weights.interval_ms != step {
            return Err((
                2,
                format!(
                    "权重周期 {}ms 与回测周期 {}ms 不一致",
                    weights.interval_ms, step
                ),
            ));
        }
    }
    let default_hold_bars = weights_meta
        .as_ref()
        .map(|weights| {
            nq_qxqy::timeframe::scale_horizon_bars(weights.label.horizon_bars, weights.interval_ms)
                .max(1) as usize
        })
        .unwrap_or(0);
    // 止盈倍数只认显式 `--tp-rr`：权重不再隐式塞 1.0，否则会盖掉线上口径
    // （take_profit_atr_mult + 盈亏比下限），回测与实盘又变成两套几何。
    let take_profit_rr = options.tp_rr.unwrap_or(0.0);
    let family_regime_weights = match options.family_regime_weights_file.as_deref() {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|error| (2, format!("读取族 regime 权重文件失败: {error}")))?;
            serde_json::from_str::<BTreeMap<String, BTreeMap<String, f64>>>(&raw)
                .map_err(|error| (2, format!("族 regime 权重文件非法: {error}")))?
        }
        None => BTreeMap::new(),
    };
    let family_condition_weights = match options.family_condition_weights_file.as_deref() {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|error| (2, format!("读取族条件权重文件失败: {error}")))?;
            serde_json::from_str::<BTreeMap<String, BTreeMap<String, f64>>>(&raw)
                .map_err(|error| (2, format!("族条件权重文件非法: {error}")))?
        }
        None => BTreeMap::new(),
    };
    let config = crate::backtest::RunConfig {
        symbols,
        start_ts,
        end_ts,
        timeframe: interval,
        decision_interval: decision_interval_bars,
        entry_mode: match options.entry_mode.as_deref() {
            // 缺省跟随 `EntryMode::default()`（ensemble，与线上 runtime 一致）；
            // 显式 `model` 才回到单模型历史口径。
            None => crate::backtest::EntryMode::default(),
            Some("model") => crate::backtest::EntryMode::Model,
            Some("ensemble") => crate::backtest::EntryMode::Ensemble,
            Some(other) => {
                return Err((2, format!("不支持的开仓模式: {other}，可选 model/ensemble")))
            }
        },
        initial_equity: options.equity.unwrap_or(45.0),
        margin_pct: options.margin_pct.unwrap_or(20.0),
        leverage: options.leverage.unwrap_or(10.0),
        max_positions: options.max_positions.unwrap_or(4),
        max_same_direction: options
            .max_same_direction
            .unwrap_or_else(|| options.max_positions.unwrap_or(4)),
        max_hold_bars: options.hold_bars.unwrap_or(default_hold_bars),
        global_stop_pct: options.stop_pct.unwrap_or(0.0),
        take_profit_pct: options.tp_pct.unwrap_or(0.0),
        take_profit_rr,
        max_stop_margin_loss_pct: options.max_stop_margin_loss_pct.unwrap_or(100.0),
        max_trade_risk_pct: options.max_trade_risk_pct.unwrap_or_else(|| {
            risk_cfg["max_trade_risk_pct"].as_f64().unwrap_or(0.0)
        }),
        max_portfolio_risk_pct: options.max_portfolio_risk_pct.unwrap_or(0.0),
        max_daily_entries: options.max_daily_entries.unwrap_or(0),
        liquidation_risk: crate::liquidation_risk::LiquidationRiskCfg::from_risk(&risk_cfg),
        symbol_cooldown_bars: options.symbol_cooldown_bars.unwrap_or(0),
        min_signal_margin: options.min_signal_margin.unwrap_or(0.0),
        min_expected_net_edge_bps: options.min_net_edge_bps.unwrap_or(0.0),
        trading_windows: options.trading_windows.clone().unwrap_or_default(),
        timezone_offset: options.timezone_offset.unwrap_or(0),
        btc_trend_filter: options.btc_trend_filter,
        model_veto_threshold: options.model_veto.unwrap_or(0.0),
        model_flat_veto: options.model_flat_veto.unwrap_or(0.0),
        flat_prob_path: options.flat_prob.clone(),
        meta_prob_path: options.meta_prob.clone(),
        meta_min_prob: options.meta_min_prob.unwrap_or(0.0),
        flat_size_alpha: options.flat_size_alpha.unwrap_or(0.0),
        disabled_families: options.disable_families.clone().unwrap_or_default(),
        strict_available_at: options.strict_available_at,
        family_regime_weights,
        family_condition_weights,
        signal_snapshot_path: options.signal_snapshot.clone(),
        profit_hedge_enabled: options.hedge,
        profit_hedge_trigger_ratio: options.hedge_trigger.unwrap_or(0.2),
        profit_hedge_ratio: options.hedge_ratio.unwrap_or(0.5),
        loss_hedge_enabled: options.loss_hedge,
        loss_hedge_trigger_ratio: options.loss_hedge_trigger.unwrap_or(0.15),
        loss_hedge_ratio: options.loss_hedge_ratio.unwrap_or(0.5),
        loss_hedge_stop_r: options.loss_hedge_stop_r.unwrap_or(0.5),
        model_weights_path: options.weights.clone(),
        exit: exit_model,
        strategy: strategy_cfg,
        random_entry_runs: options.random_entry_runs.unwrap_or(0),
        random_entry_seed: options.random_entry_seed.unwrap_or(0),
        ..crate::backtest::RunConfig::default()
    };
    let config = crate::backtest::RunConfig {
        costs: crate::backtest::costs::Costs {
            taker_bps: options.taker_bps.unwrap_or(config.costs.taker_bps),
            slippage_bps: options.slippage_bps.unwrap_or(config.costs.slippage_bps),
            spread_bps: options.spread_bps.unwrap_or(config.costs.spread_bps),
            ..config.costs
        },
        ..config
    };
    let result = crate::backtest::run(&dataset, &config).map_err(|error| (1, error))?;
    let mut value = serde_json::to_value(&result).map_err(|error| (1, error.to_string()))?;
    // 把完整配置写进报告，避免只有 data_hash 而无法自证 margin/杠杆/风险预算等参数。
    if let Value::Object(ref mut map) = value {
        map.insert(
            "config".to_string(),
            serde_json::to_value(&config).map_err(|error| (1, error.to_string()))?,
        );
    }
    Ok((0, value))
}

fn signal_path_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let decision_interval = options
        .decision_interval
        .clone()
        .unwrap_or_else(|| "1h".to_string());
    let path_interval = options.path_interval.clone().unwrap_or_else(|| "5m".to_string());
    let decision_step = crate::history::interval_ms(&decision_interval)
        .ok_or_else(|| (2, format!("不支持的决策周期: {decision_interval}")))?;
    let path_step = crate::history::interval_ms(&path_interval)
        .ok_or_else(|| (2, format!("不支持的路径周期: {path_interval}")))?;
    let symbols: Vec<String> = split_symbols(&options.symbols.clone().unwrap_or_default());
    if symbols.len() < 2 {
        return Err((2, "缺少 --symbols（至少两个标的）".to_string()));
    }
    let end_ts = options.end_ts.unwrap_or_else(crate::now_millis);
    let start_ts = options
        .start_ts
        .unwrap_or_else(|| end_ts - 45 * 86_400_000);
    if start_ts >= end_ts {
        return Err((2, "--start-ts 必须早于 --end-ts".to_string()));
    }
    let out_dir = options
        .out
        .clone()
        .map(PathBuf::from)
        .ok_or_else(|| (2, "缺少 --out <dir>".to_string()))?;
    std::fs::create_dir_all(&out_dir).map_err(|error| (2, format!("创建输出目录失败: {error}")))?;

    let warmup_bars = 240;
    let mut decision = {
        let conn = db.lock();
        crate::backtest::api::load_dataset(
            &conn,
            &symbols,
            &decision_interval,
            start_ts - warmup_bars * decision_step,
            end_ts,
        )
        .map_err(|error| (1, error))?
    };
    crate::backtest::api::attach_context(&mut decision, &db);
    let path = {
        let conn = db.lock();
        crate::backtest::api::load_bars_window(
            &conn,
            &symbols,
            &path_interval,
            start_ts - 86_400_000,
            end_ts + 86_400_000,
        )
        .map_err(|error| (1, error))?
    };

    let mut inventory_symbols = Vec::new();
    let mut eligible = Vec::new();
    for symbol in &symbols {
        let bars = path.bars.get(symbol).map(Vec::as_slice).unwrap_or(&[]);
        let expected = ((end_ts - start_ts) / path_step).max(1) as f64;
        let mut count = 0usize;
        let mut max_gap = 0i64;
        let mut zero_run = 0usize;
        let mut max_zero_run = 0usize;
        let mut previous: Option<i64> = None;
        for bar in bars {
            if bar.close_time < start_ts || bar.close_time > end_ts {
                continue;
            }
            count += 1;
            if let Some(last) = previous {
                let gap = (bar.close_time - last) / path_step - 1;
                max_gap = max_gap.max(gap.max(0));
            }
            previous = Some(bar.close_time);
            if bar.volume <= 0.0 {
                zero_run += 1;
                max_zero_run = max_zero_run.max(zero_run);
            } else {
                zero_run = 0;
            }
        }
        let coverage = count as f64 / expected;
        let ok = coverage >= 0.95 && max_gap < 3 && max_zero_run <= 30;
        if ok {
            eligible.push(symbol.clone());
        }
        inventory_symbols.push(serde_json::json!({
            "symbol": symbol,
            "bars": count,
            "expected": expected.round() as i64,
            "coverage": round4(coverage),
            "max_gap_periods": max_gap,
            "max_zero_volume_run": max_zero_run,
            "ok": ok,
        }));
    }
    let inventory = serde_json::json!({
        "generated_at": crate::now_millis(),
        "data_hash": decision.hash(),
        "decision_interval": decision_interval,
        "path_interval": path_interval,
        "window": {"start_ts": start_ts, "end_ts": end_ts,
                   "start": format_ts(start_ts), "end": format_ts(end_ts)},
        "symbols_requested": symbols.len(),
        "symbols_eligible": eligible.len(),
        "coverage_rule": {"min_coverage": 0.95, "max_gap_periods": 3, "max_zero_volume_run": 30},
        "details": inventory_symbols,
    });
    std::fs::write(
        out_dir.join("inventory.json"),
        serde_json::to_string_pretty(&inventory).map_err(|error| (1, error.to_string()))?,
    )
    .map_err(|error| (1, format!("写 inventory 失败: {error}")))?;
    if options.inventory_only {
        return Ok((0, inventory));
    }
    if eligible.is_empty() {
        return Err((1, "没有标的满足 5m 覆盖要求（见 inventory.json）".to_string()));
    }
    let weights = match options.weights.as_deref() {
        Some(path) => Some(
            nq_qxqy::weights::Weights::load(std::path::Path::new(path))
                .map_err(|error| (2, format!("权重文件非法: {error}")))?,
        ),
        None => None,
    };
    let weights_sha = match options.weights.as_deref() {
        Some(path) => std::fs::read(path)
            .map(|bytes| {
                use sha2::Digest;
                let mut hasher = sha2::Sha256::new();
                hasher.update(&bytes);
                format!("{:x}", hasher.finalize())
            })
            .unwrap_or_default(),
        None => String::new(),
    };
    let thresholds: Vec<f64> = options
        .thresholds
        .clone()
        .unwrap_or_else(|| "0.48,0.52,0.56,0.60".into())
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .collect();
    if thresholds.is_empty() {
        return Err((2, "--thresholds 非法".to_string()));
    }
    let geometries: Vec<crate::backtest::signal_path::GeometrySpec> = options
        .geometry
        .clone()
        .unwrap_or_else(|| "g3".into())
        .split(',')
        .map(|name| {
            crate::backtest::signal_path::GeometrySpec::from_name(name.trim())
                .ok_or_else(|| (2, format!("未知几何: {name}，可选 g1/g2/g3")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let costs: Vec<crate::backtest::signal_path::CostPreset> = options
        .cost
        .clone()
        .unwrap_or_else(|| "taker".into())
        .split(',')
        .map(|name| {
            crate::backtest::signal_path::CostPreset::from_name(name.trim())
                .ok_or_else(|| (2, format!("未知成本档案: {name}，可选 taker/maker/maker_stress")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let low_threshold = thresholds
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let config = crate::backtest::signal_path::SignalPathConfig {
        start_ts,
        end_ts,
        thresholds: thresholds.clone(),
        geometries: geometries.clone(),
        costs: costs.clone(),
        atr_period: options.atr_period.unwrap_or(14),
        time_stop_bars: options.time_stop_bars.unwrap_or(8),
        decision_interval_ms: decision_step,
        window_label: options.window_label.clone().unwrap_or_else(|| "unlabeled".into()),
        bootstrap_iters: options.bootstrap.unwrap_or(2000),
        seed: options.seed.unwrap_or(42),
        funding: options.funding_on,
        flat_baseline: options.flat_baseline,
        low_threshold,
    };
    let run_config = crate::backtest::RunConfig {
        symbols: eligible.clone(),
        start_ts,
        end_ts,
        timeframe: decision_interval.clone(),
        ..crate::backtest::RunConfig::default()
    };
    let plugins_path = options
        .weights
        .as_deref()
        .and_then(|path| crate::backtest::strategy::plugins_beside(std::path::Path::new(path)));
    let outcome = crate::backtest::signal_path::run(
        &decision, &path, &config, &run_config, weights.as_ref(), plugins_path.as_deref(),
    )
    .map_err(|error| (1, error))?;

    let cell_count = outcome.cells.len();
    let summary = serde_json::json!({
        "window_label": config.window_label,
        "window": {"start_ts": start_ts, "end_ts": end_ts,
                   "start": format_ts(start_ts), "end": format_ts(end_ts)},
        "meta": {
            "data_hash": decision.hash(),
            "weights_sha256": weights_sha,
            "symbols": eligible.len(),
            "cells": cell_count,
            "trials": cell_count,
            "thresholds": thresholds,
            "geometries": geometries,
            "costs": costs,
            "atr_period": config.atr_period,
            "time_stop_bars": config.time_stop_bars,
            "bootstrap_iters": config.bootstrap_iters,
            "seed": config.seed,
            "funding": config.funding,
        },
        "cells": outcome.cells,
        "flat_baseline": outcome.flat_baseline,
    });
    std::fs::write(
        out_dir.join("summary.json"),
        serde_json::to_string_pretty(&summary).map_err(|error| (1, error.to_string()))?,
    )
    .map_err(|error| (1, format!("写 summary 失败: {error}")))?;
    if options.trades_csv {
        use std::io::Write;
        let mut file = std::io::BufWriter::new(
            std::fs::File::create(out_dir.join("trades.csv"))
                .map_err(|error| (1, format!("创建 trades.csv 失败: {error}")))?,
        );
        writeln!(file, "window,symbol,side,score,geometry,cost,entry_ts,exit_ts,entry,exit,atr_pct,risk_pct,gross_r,cost_r,net_r,mfe_r,mae_r,bars,exit_reason,filled")
            .map_err(|error| (1, error.to_string()))?;
        for row in &outcome.trades {
            writeln!(
                file,
                "{},{},{},{:.6},{},{},{},{},{:.8},{:.8},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{},{},{}",
                row.window, row.symbol, row.side, row.score, row.geometry, row.cost,
                row.entry_ts, row.exit_ts, row.entry, row.exit, row.atr_pct, row.risk_pct,
                row.gross_r, row.cost_r, row.net_r, row.mfe_r, row.mae_r, row.bars,
                row.exit_reason, row.filled
            )
            .map_err(|error| (1, error.to_string()))?;
        }
    }
    Ok((0, summary))
}

fn format_ts(ts: i64) -> String {
    // 仅用于报表可读性：把毫秒时间戳换成 UTC 日期时间。
    let seconds = ts.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        remainder / 3600,
        (remainder % 3600) / 60
    )
}

fn xs_backtest_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let db = open_db(&options.db_path)?;
    let interval = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let step = crate::history::interval_ms(&interval)
        .ok_or_else(|| (2, format!("不支持的周期: {interval}")))?;
    let symbols: Vec<String> = split_symbols(&options.symbols.clone().unwrap_or_default());
    if symbols.len() < 2 {
        return Err((2, "缺少 --symbols（至少两个标的）".to_string()));
    }
    let market_lookback = options.lookback_bars.unwrap_or(24);
    let vol_window = options.vol_window.unwrap_or(24).max(3);
    let rebalance_bars = options.rebalance_bars.unwrap_or(24).max(1);
    let warmup = market_lookback.max(vol_window) + 5;
    let end_ts = options.end_ts.unwrap_or_else(crate::now_millis);
    let start_ts = options
        .start_ts
        .unwrap_or_else(|| end_ts - 365 * 86_400_000);
    if start_ts >= end_ts {
        return Err((2, "--start-ts 必须早于 --end-ts".to_string()));
    }
    let mut dataset = {
        let conn = db.lock();
        crate::backtest::api::load_dataset(
            &conn,
            &symbols,
            &interval,
            start_ts - warmup as i64 * step,
            end_ts,
        )
        .map_err(|error| (1, error))?
    };
    crate::backtest::api::attach_context(&mut dataset, &db);
    let config = crate::backtest::xsection::XsConfig {
        symbols: symbols.clone(),
        start_ts,
        end_ts,
        initial_equity: options.equity.unwrap_or(1000.0),
        lookback_bars: market_lookback,
        vol_window,
        rebalance_bars,
        decile: options.decile.unwrap_or(0.1),
        gross: options.gross.unwrap_or(2.0),
        fee_bps: options.fee_bps.unwrap_or(5.0),
        slippage_bps: options.slippage_bps.unwrap_or(1.0),
        min_symbols: options.min_symbols.unwrap_or(40),
        momentum: !options.reversal,
        score: match options.score_mode.as_deref() {
            None | Some("return") => crate::backtest::xsection::XsScore::Return,
            Some("vol") | Some("vol_adjusted") => {
                crate::backtest::xsection::XsScore::VolAdjusted
            }
            Some("residual") => crate::backtest::xsection::XsScore::Residual,
            Some(other) => {
                return Err((
                    2,
                    format!("不支持的打分方式: {other}，可选 return/vol/residual"),
                ))
            }
        },
        target_vol_annual: options.target_vol.unwrap_or(0.0),
        market_symbol: options.market_symbol.clone(),
        market_ma_bars: options.market_ma_bars.unwrap_or(0),
        benchmark_symbol: options.benchmark_symbol.clone(),
    };
    let report = crate::backtest::xsection::run(&dataset, &config)
        .map_err(|error| (1, error))?;
    let value = serde_json::to_value(&report).map_err(|error| (1, error.to_string()))?;
    Ok((0, value))
}

fn archive_replay(options: &Options) -> Result<(i32, Value), (i32, String)> {
    let file = options
        .file
        .clone()
        .ok_or((2, "缺少 --file <archive.jsonl.gz>".to_string()))?;
    let raw = std::fs::read(&file).map_err(|error| (1, format!("读取归档失败: {error}")))?;
    let mut decoder = flate2::read::GzDecoder::new(&raw[..]);
    let mut content = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut content)
        .map_err(|error| (1, format!("解压归档失败: {error}")))?;
    let name = Path::new(&file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let table = if name.starts_with("engine_events-") {
        "engine_events"
    } else if name.starts_with("signals-") {
        "signals"
    } else {
        return Err((2, "归档文件名无法识别表类型".to_string()));
    };
    let conn = rusqlite::Connection::open(&options.db_path)
        .map_err(|error| (1, format!("打开临时库 {} 失败: {error}", options.db_path)))?;
    let mut columns_stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| (1, error.to_string()))?;
    let columns: Vec<String> = columns_stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| (1, error.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| (1, error.to_string()))?;
    let mut imported = 0usize;
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    let mut sample = Vec::new();
    for line in content.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(object) = row.as_object() else {
            continue;
        };
        let fields: Vec<&String> = columns
            .iter()
            .filter(|column| object.contains_key(column.as_str()))
            .collect();
        if fields.is_empty() {
            continue;
        }
        let names = fields
            .iter()
            .map(|column| column.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let placeholders = (1..=fields.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("INSERT OR REPLACE INTO {table}({names}) VALUES({placeholders})");
        let values: Vec<rusqlite::types::Value> = fields
            .iter()
            .map(|column| crate::db::json_to_sql(&object[column.as_str()]))
            .collect();
        if conn
            .execute(&sql, rusqlite::params_from_iter(values))
            .is_ok()
        {
            imported += 1;
            if sample.len() < 3 {
                sample.push(row.clone());
            }
            if let Some(ts) = object.get("ts").and_then(Value::as_i64) {
                min_ts = min_ts.min(ts);
                max_ts = max_ts.max(ts);
            }
        }
    }
    Ok((
        0,
        json!({
            "ok": true,
            "table": table,
            "imported": imported,
            "time_range": if imported > 0 {
                json!({"from": min_ts, "to": max_ts})
            } else {
                json!(null)
            },
            "sample": sample,
        }),
    ))
}

fn zero_python(options: &Options, config: &Config) -> Result<(i32, Value), (i32, String)> {
    let scope = options.scope.as_str();
    const VALID_SCOPES: &[&str] = &["repo", "runtime", "text", "docs", "all"];
    if !VALID_SCOPES.contains(&scope) {
        return Ok((
            2,
            json!({
                "ok": false,
                "scope": scope,
                "rules_version": crate::interpreter_refs::rules::rules_version(),
                "error": format!("非法 scope：{scope}（允许 repo/runtime/text/docs/all）"),
                "result": "hit",
                "exit_code": 2,
            }),
        ));
    }
    let root = config.home.clone();
    let archive_root_value = options
        .archive_root
        .clone()
        .unwrap_or_else(|| "docs/archive/history".to_string());
    let mut checks = Vec::new();
    let mut repo_hits: Vec<Value> = Vec::new();
    let mut process: Vec<String> = Vec::new();
    let mut scan_report = scanner::ScanReport::default();
    let mut registry = exceptions::Registry::default();
    let mut archive_report = archive::ArchiveReport::default();

    if matches!(scope, "repo" | "all") {
        repo_hits = scan_repo(&root);
        checks
            .push(json!({"check": "repo", "exit_code": if repo_hits.is_empty() { 0 } else { 2 }}));
    }
    if matches!(scope, "runtime" | "all") {
        process = python_processes();
        checks
            .push(json!({"check": "runtime", "exit_code": if process.is_empty() { 0 } else { 3 }}));
    }
    if matches!(scope, "text" | "all") {
        let exceptions_path = options
            .exceptions
            .clone()
            .unwrap_or_else(|| ".github/ci/python-refs-exceptions.json".to_string());
        registry = exceptions::load(&root, Path::new(&exceptions_path));
        let mut scan_options = scanner::ScanOptions::new(&root);
        if let Some(value) = options.max_depth {
            scan_options.max_depth = value;
        }
        if let Some(value) = options.max_hits {
            scan_options.max_hits = value;
        }
        if let Some(value) = options.max_file_bytes {
            scan_options.max_file_bytes = value;
        }
        scan_options.archive_root = Some(root.join(&archive_root_value));
        scan_report = match options.changed_file_list.as_deref() {
            Some(list) => scanner::scan_changed_files(&scan_options, Path::new(list)),
            None => scanner::scan(&scan_options),
        };
        exceptions::apply(&registry, &mut scan_report);
        let unregistered = scan_report
            .hits
            .iter()
            .filter(|hit| hit.waived_by.is_none())
            .count();
        let text_code = if unregistered > 0 || !scan_report.unreadable.is_empty() {
            5
        } else if !registry.is_valid() {
            6
        } else {
            0
        };
        checks.push(json!({"check": "text", "exit_code": text_code, "unregistered": unregistered}));
    }
    if matches!(scope, "docs" | "all") {
        archive_report = archive::validate(&root, &root.join(&archive_root_value));
        let docs_code = if archive_report.exec_in_archive > 0 {
            5
        } else if archive_report.is_valid() {
            0
        } else {
            7
        };
        checks.push(json!({"check": "docs", "exit_code": docs_code}));
    }

    let mut code: i32 = 0;
    for candidate in [2_i32, 3, 5, 6, 7] {
        if checks
            .iter()
            .any(|check| check["exit_code"].as_i64() == Some(i64::from(candidate)))
        {
            code = candidate;
            break;
        }
    }

    if let Some(out) = options.out.as_deref() {
        if !scanner::out_path_is_allowed(&root, Path::new(out)) {
            return Ok((
                2,
                json!({
                    "ok": false,
                    "scope": scope,
                    "error": format!("--out 不得位于扫描根内的交付面：{out}"),
                    "result": "hit",
                    "exit_code": 2,
                }),
            ));
        }
    }

    let scan_hits = serde_json::to_value(&scan_report.hits).unwrap_or_else(|_| json!([]));
    let hits_value = match scope {
        "text" => scan_hits,
        "all" => merge_repo_and_text_hits(&repo_hits, &scan_hits),
        _ => json!(repo_hits),
    };
    let report_value = report::build(
        scope,
        &hits_value,
        &scan_report,
        &process,
        &registry.to_json(),
        &archive_report.to_json(),
        &json!(checks),
        code,
    );

    if let Some(out) = options.out.as_deref() {
        let text = serde_json::to_string_pretty(&report_value)
            .unwrap_or_else(|_| report_value.to_string());
        if let Err(error) = std::fs::write(out, text) {
            return Err((1, format!("写入 {out} 失败: {error}")));
        }
    }
    Ok((code, report_value))
}

fn hit_value(root: &Path, path: &Path, rule: &str, line: usize) -> Value {
    let file = path
        .strip_prefix(root)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().to_string());
    json!({
        "file": file,
        "line": line,
        "rule": rule,
        "grade": "exec",
        "matched_rules": [rule],
        "snippet_hash": "",
        "waived_by": null
    })
}

fn hit_key(hit: &Value) -> (String, u64, String) {
    (
        hit["file"].as_str().unwrap_or("").to_string(),
        hit["line"].as_u64().unwrap_or(0),
        hit["rule"].as_str().unwrap_or("").to_string(),
    )
}

fn merge_repo_and_text_hits(repo: &[Value], text: &Value) -> Value {
    let mut merged = std::collections::BTreeMap::new();
    for hit in repo {
        merged.insert(hit_key(hit), hit.clone());
    }
    if let Some(hits) = text.as_array() {
        for hit in hits {
            merged.entry(hit_key(hit)).or_insert_with(|| hit.clone());
        }
    }
    json!(merged.into_values().collect::<Vec<_>>())
}

fn scan_repo(root: &Path) -> Vec<Value> {
    let mut hits = Vec::new();
    walk_repo(root, root, 0, &mut hits);
    hits
}

fn walk_repo(root: &Path, dir: &Path, depth: usize, hits: &mut Vec<Value>) {
    if depth > 8 || hits.len() >= 500 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "target" | "node_modules" | "dist" | "data" | ".codeartsdoer"
        ) {
            continue;
        }
        if path.is_dir() {
            if matches!(name.as_str(), ".venv" | "__pycache__") {
                hits.push(hit_value(root, &path, "python_env", 0));
                continue;
            }
            walk_repo(root, &path, depth + 1, hits);
        } else if name.ends_with(".py") {
            hits.push(hit_value(root, &path, "python_script", 0));
        } else if name.starts_with("requirements") && name.ends_with(".txt") {
            hits.push(hit_value(root, &path, "requirements", 0));
        } else if is_scannable(&name) {
            scan_text_file(root, &path, hits);
        }
    }
}

fn is_scannable(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".sh")
        || lower.ends_with(".yml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".service")
        || lower.ends_with(".toml")
        || lower.ends_with(".cfg")
        || lower.ends_with(".ini")
        || lower == "makefile"
        || name == "README.md"
        || lower == "runbook.md"
        || lower == "mainnet_drill.md"
}

fn scan_text_file(root: &Path, path: &Path, hits: &mut Vec<Value>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for (index, line) in text.lines().enumerate() {
        if hits.len() >= 500 {
            return;
        }
        let lower = line.to_lowercase();
        let rules: &[(&str, &str)] = &[
            ("python -m nanoquant", "python_module"),
            ("python -c", "python_inline"),
            ("python3 -c", "python_inline"),
            ("pip install", "pip_install"),
            ("pip3 install", "pip_install"),
            ("import nanoquant", "import_nanoquant"),
            ("NANOQUANT_ROLLBACK_KERNEL", "rollback_switch"),
        ];
        for (needle, rule) in rules {
            if lower.contains(&needle.to_lowercase()) {
                hits.push(hit_value(root, path, rule, index + 1));
                break;
            }
        }
    }
}

fn python_processes() -> Vec<String> {
    {
        let output = std::process::Command::new("ps")
            .args(["-eo", "comm="])
            .output();
        let Ok(output) = output else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .map(str::trim)
            .filter(|line| line.starts_with("python"))
            .take(20)
            .map(str::to_string)
            .collect()
    }
}

/// 权重门禁：候选权重与基线权重在同一 90 天窗口回测对比（复用 forge 的候选门禁）。
///
/// `--weights` 是候选；`--baseline-weights` 缺省时取库里 active 版本的权重。
/// 只读数据库，不注册、不激活；退出码恒为 0，判定看 `pass`。
fn model_gate_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    use crate::signal_model::forge::{gate_metrics_json, GateDecision};

    let candidate = options
        .weights
        .clone()
        .ok_or((2, "缺少 --weights <候选权重>".to_string()))?;
    let candidate_path = PathBuf::from(&candidate);
    if !candidate_path.is_file() {
        return Err((2, format!("候选权重不存在: {candidate}")));
    }
    let db = open_db(&options.db_path)?;
    let (baseline_path, params, active_version) = {
        let conn = db
            .conn
            .lock()
            .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
        crate::schema::ensure_signal_model(&conn).map_err(|error| (1, error))?;
        let active = crate::signal_model::registry::active(&conn, crate::signal_model::MODEL_NAME)
            .map_err(|error| (1, error))?;
        let explicit = options.baseline_weights.clone().map(PathBuf::from);
        match active {
            Some((version, _)) => {
                let manifest: nanoquant_model_sdk::ModelManifest =
                    serde_json::from_str(&version.manifest_json)
                        .map_err(|error| (1, format!("active manifest 非法: {error}")))?;
                let params = if manifest.parameters.is_empty() {
                    nq_qxqy::meta::MetaParams::default().to_map()
                } else {
                    manifest.parameters.clone()
                };
                let baseline = explicit.or_else(|| {
                    manifest.weights.as_ref().and_then(|reference| {
                        Path::new(&version.binary_path)
                            .parent()
                            .map(|directory| directory.join(&reference.file))
                    })
                });
                (
                    baseline,
                    params,
                    Some(format!("{}-{}", version.model_name, version.version)),
                )
            }
            None => (
                explicit,
                nq_qxqy::meta::MetaParams::default().to_map(),
                None,
            ),
        }
    };
    if let Some(path) = &baseline_path {
        if !path.is_file() {
            return Err((2, format!("基线权重不存在: {}", path.display())));
        }
    }
    let symbols: Vec<String> = options
        .symbols
        .as_deref()
        .map(|value| split_symbols(&value))
        .unwrap_or_default();
    let mode = options.mode.clone().unwrap_or_else(|| "live".to_string());
    let timeframe = options.interval.clone().unwrap_or_else(|| "1h".to_string());
    let out_baseline = baseline_path.as_ref().map(|path| path.display().to_string());
    let out_candidate = candidate_path.display().to_string();
    let out_symbols = symbols.len();
    let out_timeframe = timeframe.clone();
    // 命令入口本身在异步上下文里，门禁放到独立线程的运行时中执行。
    let gate_db = db.clone();
    let decision = std::thread::spawn(move || -> Result<_, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("创建运行时失败: {error}"))?;
        Ok(runtime.block_on(crate::signal_model::forge::run_candidate_gate(
            &gate_db,
            &mode,
            &params,
            &params,
            baseline_path.as_deref(),
            Some(&candidate_path),
            &symbols,
            Some(&timeframe),
        )))
    })
    .join()
    .map_err(|_| (1, "门禁线程异常".to_string()))?
    .map_err(|error| (1, error))?;
    let (name, pass, reason, baseline, candidate_metrics) = match decision {
        GateDecision::Pass(baseline, candidate_metrics) => (
            "pass",
            true,
            String::new(),
            Some(gate_metrics_json(&baseline)),
            Some(gate_metrics_json(&candidate_metrics)),
        ),
        GateDecision::Rejected(reason) => ("rejected", false, reason, None, None),
        GateDecision::Skip(reason) => ("skipped", false, reason, None, None),
    };
    Ok((
        0,
        serde_json::json!({
            "decision": name,
            "pass": pass,
            "reason": reason,
            "baseline": baseline,
            "candidate": candidate_metrics,
            "baseline_weights": out_baseline,
            "candidate_weights": out_candidate,
            "active_version": active_version,
            "window_days": 90,
            "timeframe": out_timeframe,
            "symbols": out_symbols,
        }),
    ))
}

fn parse_evolution_decision(
    text: Option<&str>,
) -> Result<crate::signal_model::evolve::Decision, (i32, String)> {
    use crate::signal_model::evolve::Decision;
    match text {
        Some("promote") => Ok(Decision::Promote),
        Some("rejected") => Ok(Decision::Rejected),
        Some("skipped") => Ok(Decision::Skipped),
        Some("await_approval") => Ok(Decision::AwaitApproval),
        Some("shadow") => Ok(Decision::Shadow),
        Some("no_trigger") => Ok(Decision::NoTrigger),
        _ => Err((
            2,
            "--decision 必须是 promote/rejected/skipped/await_approval/shadow/no_trigger".to_string(),
        )),
    }
}

/// 权重安装/回滚：把候选权重装进 active 版本（`--rollback` 回滚到上一份）。
///
/// 权重不原地覆盖，manifest 指向新文件；带 `--job-id` 时把进化任务的最终判定一并登记。
fn model_weights_install_command(options: &Options) -> Result<(i32, Value), (i32, String)> {
    use crate::signal_model::evolve;
    use crate::signal_model::weights_install;

    let db = open_db(&options.db_path)?;
    let conn = db
        .conn
        .lock()
        .map_err(|_| (1, "数据库连接锁被占用".to_string()))?;
    crate::schema::ensure_signal_model(&conn).map_err(|error| (1, error))?;
    let (version, _) = crate::signal_model::registry::active(&conn, crate::signal_model::MODEL_NAME)
        .map_err(|error| (1, error))?
        .ok_or((1, "没有 active 模型版本".to_string()))?;
    let now_ms = crate::now_millis();
    let result = if options.rollback {
        weights_install::rollback(&conn, &version, now_ms, options.dry_run)
    } else {
        let candidate = options
            .weights
            .clone()
            .ok_or((2, "缺少 --weights <候选权重>".to_string()))?;
        weights_install::install(
            &conn,
            &version,
            std::path::Path::new(&candidate),
            now_ms,
            options.dry_run,
        )
    }
    .map_err(|error| (1, error))?;
    if let Some(job_id) = options.job_id.as_deref() {
        if !options.dry_run {
            let decision = parse_evolution_decision(options.decision.as_deref().or(if options.rollback {
                None
            } else {
                Some("promote")
            }))?;
            let detail = options.detail.clone().unwrap_or_else(|| {
                if options.rollback {
                    "已回滚到上一份权重".to_string()
                } else {
                    "门禁通过，权重已替换".to_string()
                }
            });
            evolve::ensure_tables(&conn).map_err(|error| (1, error))?;
            evolve::record_outcome(
                &conn,
                job_id,
                decision,
                &detail,
                Some(&format!("{}-{}", version.model_name, version.version)),
            )
            .map_err(|error| (1, error))?;
        }
    }
    Ok((0, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            home: PathBuf::from("."),
            data_dir: PathBuf::from("."),
            db_path: String::new(),
            key_file: PathBuf::from(".master_key"),
            host: "127.0.0.1".to_string(),
            port: 8899,
            admin_password: None,
            frontend: None,
        }
    }

    fn evolve_db(tag: &str) -> (crate::db::Db, String) {
        let path = std::env::temp_dir()
            .join(format!("nq-model-evolve-{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            crate::schema::migrate(&conn).unwrap();
        }
        let text = path.to_str().unwrap().to_string();
        let db = crate::db::Db::open(&text).unwrap();
        (db, text)
    }

    fn evolve_options(db_path: &str, extra: &[&str]) -> Options {
        let mut argv = vec![
            "ops".to_string(),
            "model-evolve".to_string(),
            "--db".to_string(),
            db_path.to_string(),
        ];
        argv.extend(extra.iter().map(|value| value.to_string()));
        parse(&argv, &config())
    }

    #[test]
    fn model_evolve_dry_run_does_not_record() {
        let (db, path) = evolve_db("dry");
        let options = evolve_options(&path, &["--dry-run", "--drift-alert"]);
        let (code, value) = model_evolve_command(&options).unwrap();
        assert_eq!(code, 0);
        assert_eq!(value["triggered"], true);
        assert_eq!(value["recorded"], false);
        assert_eq!(value["reasons"][0], "feature_drift");
        let conn = db.conn.lock().unwrap();
        let runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM model_evolution_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(runs, 0, "dry-run 不得登记");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn model_evolve_records_job_and_resets_cooldown() {
        let (db, path) = evolve_db("record");
        // 无触发：不登记，只更新状态。
        let options = evolve_options(&path, &[]);
        let (_, value) = model_evolve_command(&options).unwrap();
        assert_eq!(value["triggered"], false);
        // 漂移与校准告警触发：登记一条影子任务。
        let options = evolve_options(&path, &["--drift-alert", "--ece", "0.12"]);
        let (_, value) = model_evolve_command(&options).unwrap();
        assert_eq!(value["triggered"], true);
        assert_eq!(value["recorded"], true);
        assert_eq!(value["decision"], "shadow");
        let reasons: Vec<&str> = value["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert!(
            reasons.contains(&"feature_drift") && reasons.contains(&"calibration_drift"),
            "{reasons:?}"
        );
        // 登记后进入冷却：再次判定不再触发。
        let (_, value) = model_evolve_command(&options).unwrap();
        assert_eq!(value["triggered"], false);
        let conn = db.conn.lock().unwrap();
        let runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM model_evolution_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(runs, 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn help_lists_all_commands() {
        let text = COMMANDS.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        assert_eq!(text.len(), 38);
        for name in [
            "preflight",
            "reconcile",
            "reset-password",
            "backup-create",
            "backup-drill",
            "archive-replay",
            "backtest",
            "xs-backtest",
            "signal-path",
            "import-klines",
            "import-metrics",
            "model-train",
            "model-input",
            "model-families",
            "model-health",
            "model-schema",
            "model-register",
            "cleanup-history",
            "config-audit",
            "config-cleanup",
            "bench-exec",
            "p99-bench",
            "p99-real",
            "rtt-probe",
            "verify-exec-core",
            "show-exec-secret",
            "set-exchange-credentials",
            "rl-replay",
            "mock-exec-core",
            "mock-exchange",
            "verify-partial-tp",
            "zero-python",
        ] {
            assert!(text.contains(&name), "缺少命令 {name}");
        }
        assert_eq!(
            run(&["ops".to_string(), "--help".to_string()], &config()),
            0
        );
    }

    #[test]
    fn model_train_accepts_timeframe_alias() {
        let options = parse(
            &[
                "model-train".to_string(),
                "--timeframe".to_string(),
                "1h".to_string(),
            ],
            &config(),
        );
        assert_eq!(options.command, "model-train");
        assert_eq!(options.interval.as_deref(), Some("1h"));
    }

    #[test]
    fn backtest_min_net_edge_flag_parses() {
        let options = parse(
            &[
                "backtest".to_string(),
                "--min-net-edge-bps".to_string(),
                "12.5".to_string(),
            ],
            &config(),
        );
        assert_eq!(options.min_net_edge_bps, Some(12.5));
    }

    #[test]
    fn backtest_strategy_overrides_flag_parses() {
        let options = parse(
            &[
                "backtest".to_string(),
                "--strategy-overrides".to_string(),
                "override.json".to_string(),
            ],
            &config(),
        );
        assert_eq!(options.strategy_overrides.as_deref(), Some("override.json"));
    }

    #[test]
    fn backtest_trading_window_flags_parse() {
        let options = parse(
            &[
                "backtest".to_string(),
                "--trading-windows".to_string(),
                "13:00-14:00,18:00-19:00".to_string(),
                "--timezone-offset".to_string(),
                "0".to_string(),
            ],
            &config(),
        );
        assert_eq!(
            options.trading_windows,
            Some(vec!["13:00-14:00".to_string(), "18:00-19:00".to_string()])
        );
        assert_eq!(options.timezone_offset, Some(0));
    }

    #[test]
    fn backtest_exit_override_flags_parse() {
        let options = parse(
            &[
                "backtest".to_string(),
                "--max-hold-hours".to_string(),
                "24".to_string(),
                "--exit-threshold".to_string(),
                "0".to_string(),
            ],
            &config(),
        );
        assert_eq!(options.max_hold_hours, Some(24.0));
        assert_eq!(options.exit_threshold, Some(0.0));
    }

    #[test]
    fn model_train_dry_run_overrides_register() {
        let options = parse(
            &[
                "model-train".to_string(),
                "--register".to_string(),
                "--dry-run".to_string(),
            ],
            &config(),
        );
        assert!(options.register && options.dry_run);
        assert!(!model_train_should_register(&options));
        let options = parse(
            &["model-train".to_string(), "--register".to_string()],
            &config(),
        );
        assert!(model_train_should_register(&options));
    }

    #[test]
    fn unknown_command_returns_2() {
        let code = run(&["ops".to_string(), "not-a-command".to_string()], &config());
        assert_eq!(code, 2);
    }

    #[test]
    fn unknown_flag_is_rejected_instead_of_silently_ignored() {
        let code = run(
            &[
                "ops".to_string(),
                "backtest".to_string(),
                "--max-trade-risk-pc".to_string(),
            ],
            &config(),
        );
        assert_eq!(code, 2);
    }

    #[test]
    fn help_flag_is_not_treated_as_unknown() {
        let options = parse(&["--help".to_string()], &config());
        assert!(options.unknown_flags.is_empty());
    }

    #[test]
    fn reset_password_updates_hash_and_bumps_token_version() {
        let dir = std::env::temp_dir().join(format!("nq-cli-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("old-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "reset-password".to_string(),
                "--password".to_string(),
                "new-password".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
        let db = Db::open(&cfg.db_path).unwrap();
        let security = db.setting("security").unwrap().unwrap();
        assert!(crate::auth::verify_password(
            "new-password",
            security["password_hash"].as_str().unwrap()
        ));
        assert_eq!(security["token_version"], 1);
        assert_eq!(security["password_is_default"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_exchange_credentials_encrypts_and_switches_mode() {
        let dir = std::env::temp_dir().join(format!("nq-cli-credentials-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        let key_path = dir.join(".master_key");
        crate::bootstrap::initialize(&db_path, &key_path, Some("test-password")).unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        cfg.key_file = key_path.clone();
        let api_key = "k".repeat(64);
        let api_secret = "s".repeat(64);
        let code = run(
            &[
                "ops".to_string(),
                "set-exchange-credentials".to_string(),
                "--api-key".to_string(),
                api_key.clone(),
                "--api-secret".to_string(),
                api_secret.clone(),
                "--mode".to_string(),
                "live".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
        let db = Db::open(&cfg.db_path).unwrap();
        let data = db.setting("data").unwrap().unwrap();
        let master = std::fs::read_to_string(&key_path).unwrap();
        assert_eq!(
            crate::secret::decrypt_secret(
                master.trim(),
                data["live_api_key_enc"].as_str().unwrap()
            )
            .unwrap(),
            api_key
        );
        assert_eq!(
            crate::secret::decrypt_secret(
                master.trim(),
                data["live_api_secret_enc"].as_str().unwrap()
            )
            .unwrap(),
            api_secret
        );
        let conn = db.lock();
        let mode: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mode, "live");
        let engine: Value = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key='engine'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap();
        assert_eq!(engine["mode"], "live", "engine 配置组应同步为 live");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]

    fn preflight_passes_on_a_bootstrapped_database() {
        let dir = std::env::temp_dir().join(format!("nq-cli-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "preflight".to_string(),
                "--db".to_string(),
                cfg.db_path.clone(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "空库首启后预检应全部 PASS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_self_test_matches_perfectly() {
        let cfg = config();
        let code = run(
            &[
                "ops".to_string(),
                "reconcile".to_string(),
                "--self-test".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn archive_replay_imports_gzip_rows() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("nq-cli-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("replay.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, \
             category TEXT, message TEXT, payload TEXT);",
        )
        .unwrap();
        drop(conn);
        let file = dir.join("engine_events-20260101.jsonl.gz");
        let file_handle = std::fs::File::create(&file).unwrap();
        let mut encoder =
            flate2::write::GzEncoder::new(file_handle, flate2::Compression::default());
        for (id, ts) in [(1, 100), (2, 200)] {
            writeln!(
                encoder,
                "{}",
                json!({"id": id, "ts": ts, "level": "info", "category": "engine", "message": "m", "payload": "{}"})
            )
            .unwrap();
        }
        encoder.finish().unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "archive-replay".to_string(),
                "--file".to_string(),
                file.to_string_lossy().into_owned(),
                "--db".to_string(),
                cfg.db_path.clone(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0);
        let conn = rusqlite::Connection::open(&cfg.db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM engine_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_partial_tp_passes_with_fixed_inputs() {
        let dir = std::env::temp_dir().join(format!("nq-cli-vtp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "verify-partial-tp".to_string(),
                "--symbol".to_string(),
                "BTCUSDT".to_string(),
                "--db".to_string(),
                cfg.db_path.clone(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "四项固定输入断言应全部通过");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]

    fn zero_python_repo_scope_finds_python_and_clean_repo_passes() {
        let dir = std::env::temp_dir().join(format!("nq-cli-zero-python-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/start.py"), "print('x')").unwrap();
        let mut cfg = config();
        cfg.home = dir.clone();
        let args = [
            "ops".to_string(),
            "zero-python".to_string(),
            "--scope".to_string(),
            "repo".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ];
        assert_eq!(run(&args, &cfg), 2, "存在 .py 脚本必须命中");
        std::fs::remove_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("README.md"), "# clean\nno executable references").unwrap();
        assert_eq!(run(&args, &cfg), 0, "干净仓库应通过");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_python_repo_scope_skips_agent_metadata() {
        let dir =
            std::env::temp_dir().join(format!("nq-cli-zero-python-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".codeartsdoer/temp/accept")).unwrap();
        std::fs::write(
            dir.join(".codeartsdoer/temp/accept/x.original.sh"),
            "pip install nanoquant\npython -m nanoquant\n",
        )
        .unwrap();
        let mut cfg = config();
        cfg.home = dir.clone();
        let args = [
            "ops".to_string(),
            "zero-python".to_string(),
            "--scope".to_string(),
            "repo".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ];
        assert_eq!(run(&args, &cfg), 0, "流程元数据目录不属于仓库可执行引用");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/ops.py"), "print('x')").unwrap();
        assert_eq!(run(&args, &cfg), 2, "真实 .py 资产仍必须命中");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_create_writes_encrypted_package_without_master_key() {
        let dir = std::env::temp_dir().join(format!("nq-cli-backup-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("nanoquant.db");
        crate::bootstrap::initialize(&db_path, &dir.join(".master_key"), Some("test-password"))
            .unwrap();
        let mut cfg = config();
        cfg.db_path = db_path.to_string_lossy().into_owned();
        let code = run(
            &[
                "ops".to_string(),
                "backup-create".to_string(),
                "--name".to_string(),
                "pre-update".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            &cfg,
        );
        assert_eq!(code, 0, "无 Python 的更新前备份必须由 Rust 独立完成");
        let backups = dir.join("backups");
        let files: Vec<PathBuf> = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file())
            .collect();
        assert!(
            files
                .iter()
                .any(|path| path.extension().is_some_and(|ext| ext == "enc")),
            "默认应生成加密备份包: {files:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn zero_python_args(scope: &str, extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "ops".to_string(),
            "zero-python".to_string(),
            "--scope".to_string(),
            scope.to_string(),
            "--format".to_string(),
            "json".to_string(),
        ];
        args.extend(extra.iter().map(|value| value.to_string()));
        args
    }

    fn write_archive(root: &Path, name: &str, body: &str) {
        let path = root.join("docs/archive/history").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = format!(
            "> 历史记录：已退役，不可执行\n> 源路径：docs/{name}\n> 归档时间：2026-11-20T00:00:00Z\n\n{body}\n"
        );
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn zero_python_text_scope_returns_5_for_unregistered_module_command() {
        let dir = std::env::temp_dir().join(format!("nq-cli-zero-text-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "python -m nanoquant\n").unwrap();
        let mut cfg = config();
        cfg.home = dir.clone();
        assert_eq!(run(&zero_python_args("text", &[]), &cfg), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_python_text_scope_returns_6_for_over_budget_exceptions() {
        let dir = std::env::temp_dir().join(format!("nq-cli-zero-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::create_dir_all(dir.join(".codeartsdoer")).unwrap();
        std::fs::write(dir.join("README.md"), "# clean\n").unwrap();
        let grades = ["exec", "text", "naming", "artifact"];
        let entries = (1..=13)
            .map(|index| {
                json!({
                    "code": format!("EX-{index:02}"),
                    "scopes": ["docs/"],
                    "rules": [grades[(index - 1) % grades.len()]],
                    "reason": "测试条目",
                    "owner": "maintainer",
                    "expires_when": "never",
                    "verify": {"kind": "path_exists", "target": "docs"},
                })
            })
            .collect::<Vec<_>>();
        let registry = json!({
            "schema_version": "1.0",
            "budget": {"total": 12, "per_grade": 6},
            "entries": entries,
        });
        let exceptions = dir.join(".codeartsdoer/exceptions.json");
        std::fs::write(
            &exceptions,
            serde_json::to_string_pretty(&registry).unwrap(),
        )
        .unwrap();
        let mut cfg = config();
        cfg.home = dir.clone();
        let exceptions_arg = exceptions.to_string_lossy().into_owned();
        assert_eq!(
            run(
                &zero_python_args("text", &["--exceptions", exceptions_arg.as_str()]),
                &cfg
            ),
            6
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_python_docs_scope_returns_5_for_unmarked_archive_command() {
        let dir = std::env::temp_dir().join(format!("nq-cli-zero-docs5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_archive(&dir, "docs/a.md", "~~~text\npython -m nanoquant\n~~~");
        let mut cfg = config();
        cfg.home = dir.clone();
        assert_eq!(run(&zero_python_args("docs", &[]), &cfg), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_python_docs_scope_returns_7_for_missing_marker() {
        let dir = std::env::temp_dir().join(format!("nq-cli-zero-docs7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs/archive/history")).unwrap();
        std::fs::write(dir.join("docs/archive/history/a.md"), "# no marker\n").unwrap();
        let mut cfg = config();
        cfg.home = dir.clone();
        assert_eq!(run(&zero_python_args("docs", &[]), &cfg), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_python_invalid_scope_returns_2() {
        assert_eq!(
            run(&zero_python_args("bogus", &[]), &config()),
            2,
            "非法 scope 必须退出 2"
        );
    }
}
