//! `ops model-train` 的编排：数据审计、训练、报告与候选文件。
//!
//! 第一期只支持单头 TCN；候选注册/门禁在 T4 接入。

use std::path::PathBuf;

use crate::backtest::RunConfig;
use crate::db::Db;
use crate::signal_model::forge;
use crate::signal_model::seq_dataset::{self, AuditReport};
use crate::signal_model::tcn_train::{self, TrainConfig, TrainReport};

const GATE_DAYS: i64 = 90;
const WARMUP_BARS: i64 = 200;

#[derive(Debug, Clone)]
pub struct TrainRequest {
    pub mode: String,
    pub timeframe: String,
    pub days: i64,
    pub stage: u32,
    pub audit_only: bool,
    pub out_dir: PathBuf,
    pub symbols: Option<Vec<String>>,
    pub threshold: f32,
    pub epochs: usize,
    pub hidden: Option<usize>,
    pub dilations: Option<Vec<usize>>,
    pub seed: u64,
    /// 集成 TCN 数量；1 = 单模型，>1 时各成员用不同 dilation/种子并行训练。
    pub ensemble: usize,
    pub enforce_quality: bool,
    /// 序列通道版本：1 = 原 K 线，2 = ASTRA JSON packet。
    pub channel_version: u32,
    /// `--stage 2` 时读取的族权重目录（含 `families.bin` / `families.json`）。
    pub families_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TrainOutcome {
    pub audit: AuditReport,
    pub symbols: Vec<String>,
    pub report: Option<TrainReport>,
    pub weights_path: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
}

fn resolve_symbols(db: &Db, request: &TrainRequest) -> Result<Vec<String>, String> {
    let conn = db
        .conn
        .lock()
        .map_err(|_| "数据库连接锁被占用".to_string())?;
    let symbols = request
        .symbols
        .clone()
        .unwrap_or_else(|| forge::gate_symbols(&conn, &request.mode));
    let symbols = forge::filter_symbols_with_candles(&conn, symbols, &request.timeframe);
    if symbols.len() < 2 {
        return Err(format!(
            "有效历史标的不足 2 个（{}），请先补充 {} K 线",
            symbols.len(),
            request.timeframe
        ));
    }
    Ok(symbols)
}

pub(crate) fn load_dataset(
    db: &Db,
    symbols: &[String],
    timeframe: &str,
    load_start: i64,
    end: i64,
) -> Result<crate::backtest::data::Dataset, String> {
    let mut dataset = {
        let conn = db
            .conn
            .lock()
            .map_err(|_| "数据库连接锁被占用".to_string())?;
        crate::backtest::api::load_dataset(&conn, symbols, timeframe, load_start, end)?
    };
    crate::backtest::api::attach_context(&mut dataset, db);
    Ok(dataset)
}

pub fn run(db: &Db, request: &TrainRequest) -> Result<TrainOutcome, String> {
    if request.stage != 1 && request.stage != 2 {
        return Err("只支持 --stage 1（单头）或 --stage 2（族头 + 门控）".into());
    }
    let interval = crate::history::interval_ms(&request.timeframe)
        .ok_or_else(|| format!("不支持的周期: {}", request.timeframe))?;
    let symbols = resolve_symbols(db, request)?;
    let now = crate::now_millis();
    // 允许 120 天 = 30 天训练 + 90 天门禁，用于扩展新标的/短历史实验。
    let days = request.days.clamp(120, 3650);
    let end = now - GATE_DAYS * 86_400_000;
    let start = now - days * 86_400_000;
    if start >= end {
        return Err("训练窗口为空：--days 太小".into());
    }
    let load_start = start - interval * WARMUP_BARS;
    let dataset = load_dataset(db, &symbols, &request.timeframe, load_start, now)?;
    let config = RunConfig {
        symbols: symbols.clone(),
        timeframe: request.timeframe.clone(),
        start_ts: start,
        end_ts: end,
        ..RunConfig::default()
    };
    let data = seq_dataset::build_with_channel_version(
        &dataset,
        &config,
        start,
        end,
        seq_dataset::LABEL_HORIZON_BARS,
        seq_dataset::LABEL_STOP_ATR,
        request.channel_version,
    )?;
    let audit = data.audit();
    if request.audit_only {
        return Ok(TrainOutcome {
            audit,
            symbols,
            report: None,
            weights_path: None,
            report_path: None,
        });
    }
    if data.indices.len() < 32 {
        return Err(format!(
            "样本不足：{} 条，至少需要 32 条",
            data.indices.len()
        ));
    }
    let hidden = request.hidden.unwrap_or(24);
    let epochs = request.epochs.max(1);
    let member_count = request.ensemble.max(1);
    let base_seed = request.seed.max(1);
    let dilations = member_dilations(request.dilations.as_deref(), member_count);
    // stage 1：单头 + 可选集成；stage 2：6 族头 + 门控（T7b）。
    let (weights, report, family_reports, gate_report) = if request.stage == 2 {
        let families_dir = request
            .families_dir
            .as_ref()
            .ok_or_else(|| "--stage 2 需要 --families <dir>（先跑 ops model-families）".to_string())?;
        let families = load_families(families_dir, &data.symbols)?;
        let config = TrainConfig {
            hidden,
            epochs,
            dilations: dilations[0].clone(),
            seed: base_seed,
            family_count: 6,
            ..TrainConfig::default()
        };
        let trained = tcn_train::train_families(&data, &config, &families)?;
        let weights = trained.to_weights(request.threshold)?;
        let family_json = serde_json::to_value(&trained.family_reports)
            .map_err(|error| format!("序列化族头报告失败: {error}"))?;
        let gate_json = serde_json::json!({
            "validation_loss": trained.gate.validation_loss,
            "validation_accuracy": trained.gate.validation_accuracy,
        });
        (weights, trained.report, family_json, gate_json)
    } else {
        let (trained_members, report) =
            train_members(&data, hidden, epochs, member_count, base_seed, &dilations)?;
        let mut weights = trained_members[0].to_weights(request.threshold)?;
        weights.members = trained_members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                member
                    .model
                    .to_member(base_seed + index as u64, dilations[index].clone())
            })
            .collect();
        (weights, report, serde_json::Value::Null, serde_json::Value::Null)
    };
    if request.enforce_quality {
        if report.val_auc < 0.55 {
            return Err(format!(
                "样本外 AUC {:.3} 低于 0.55，未生成候选",
                report.val_auc
            ));
        }
        if report.val_ece > 0.05 {
            return Err(format!(
                "样本外 ECE {:.3} 高于 0.05，未生成候选",
                report.val_ece
            ));
        }
        if report.val_samples < 10 {
            return Err(format!(
                "验证样本 {} 条不足 10 条，未生成候选",
                report.val_samples
            ));
        }
    }
    weights
        .validate()
        .map_err(|error| format!("集成权重非法: {error}"))?;
    std::fs::create_dir_all(&request.out_dir)
        .map_err(|error| format!("创建输出目录失败: {error}"))?;
    let weights_path = request.out_dir.join("weights.json");
    let report_path = request.out_dir.join("report.json");
    let weights_text = serde_json::to_string_pretty(&weights)
        .map_err(|error| format!("序列化权重失败: {error}"))?;
    std::fs::write(&weights_path, weights_text)
        .map_err(|error| format!("写入权重失败: {error}"))?;
    let report_json = serde_json::json!({
        "audit": audit,
        "train": report,
        "symbols": symbols,
        "timeframe": request.timeframe,
        "stage": request.stage,
        "threshold": request.threshold,
        "families": family_reports,
        "gate": gate_report,
        "weights_file": weights_path.display().to_string(),
    });
    let report_text = serde_json::to_string_pretty(&report_json)
        .map_err(|error| format!("序列化训练报告失败: {error}"))?;
    std::fs::write(&report_path, report_text)
        .map_err(|error| format!("写入训练报告失败: {error}"))?;
    Ok(TrainOutcome {
        audit,
        symbols,
        report: Some(report),
        weights_path: Some(weights_path),
        report_path: Some(report_path),
    })
}

/// 集成成员的 dilation 组合：第 0 个沿用命令行，其余轮流使用更宽的感受野。
const ENSEMBLE_DILATIONS: [&[usize]; 4] = [
    &[1, 2, 4, 8],
    &[1, 2, 4, 16],
    &[1, 2, 8, 16],
    &[1, 4, 8, 16],
];

fn member_dilations(base: Option<&[usize]>, members: usize) -> Vec<Vec<usize>> {
    if members <= 1 {
        return vec![base
            .map(|values| values.to_vec())
            .unwrap_or_else(|| vec![1, 2, 4])];
    }
    (0..members)
        .map(|index| {
            if index == 0 {
                base.map(|values| values.to_vec())
                    .unwrap_or_else(|| ENSEMBLE_DILATIONS[0].to_vec())
            } else {
                ENSEMBLE_DILATIONS[index % ENSEMBLE_DILATIONS.len()].to_vec()
            }
        })
        .collect()
}

fn train_members(
    data: &seq_dataset::SeqDataset,
    hidden: usize,
    epochs: usize,
    member_count: usize,
    base_seed: u64,
    dilations: &[Vec<usize>],
) -> Result<(Vec<tcn_train::Trained>, TrainReport), String> {
    let trained_members = if member_count <= 1 {
        vec![tcn_train::train(
            data,
            &TrainConfig {
                epochs,
                hidden,
                dilations: dilations[0].clone(),
                seed: base_seed,
                ..TrainConfig::default()
            },
        )?]
    } else {
        // 各成员独立训练，互不共享梯度；并行跑满物理核。
        std::thread::scope(|scope| -> Result<Vec<tcn_train::Trained>, String> {
            let mut handles = Vec::with_capacity(member_count);
            for (index, member_dilations) in dilations.iter().enumerate().take(member_count) {
                let config = TrainConfig {
                    epochs,
                    hidden,
                    dilations: member_dilations.clone(),
                    seed: base_seed + index as u64,
                    ..TrainConfig::default()
                };
                handles.push(scope.spawn(move || tcn_train::train(data, &config)));
            }
            let mut members = Vec::with_capacity(member_count);
            for handle in handles {
                match handle.join() {
                    Ok(Ok(trained)) => members.push(trained),
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err("集成成员训练线程异常退出".into()),
                }
            }
            Ok(members)
        })?
    };
    let mut report = trained_members[0].report.clone();
    if member_count > 1 {
        let (train_indices, val_indices) = tcn_train::split_indices(data, 0.15);
        let class_weights = tcn_train::class_weights_for(data, &train_indices);
        let members: Vec<&tcn_train::Trained> = trained_members.iter().collect();
        let ensemble = tcn_train::evaluate_ensemble(&members, data, &val_indices, &class_weights);
        report.val_loss = ensemble.loss;
        report.val_accuracy = ensemble.accuracy;
        report.val_auc = ensemble.auc;
        report.val_ece = ensemble.ece;
        report.ensemble = member_count;
        report.members_reports = trained_members
            .iter()
            .map(|member| member.report.clone())
            .collect();
    }
    // 阈值/质量门禁只读 ensemble 指标，避免成员平均后指标被单成员覆盖。
    Ok((trained_members, report))
}

/// 文档 §8.4 的六个策略族，顺序固定，写入权重文件与族权重导出。
pub const FAMILY_NAMES: [&str; 6] = [
    "momentum",
    "breakout",
    "mean_reversion",
    "relative_value",
    "carry",
    "flow",
];

/// 8 因子 → 6 族的映射；未列出的因子不参与族权重。
fn family_of(factor: &str) -> Option<usize> {
    match factor {
        "trend" => Some(0),
        "breakout" | "volume_vol" => Some(1),
        "mean_reversion" | "reversal" => Some(2),
        "cross_section" => Some(3),
        "carry" | "carry_funding" => Some(4),
        "flow" => Some(5),
        _ => None,
    }
}

pub struct FamilySummary {
    pub rows: usize,
    pub symbols: usize,
    pub path: std::path::PathBuf,
    pub header_path: std::path::PathBuf,
}

/// 读取 `families.bin` 并按数据集标的顺序重排键，供 `train_families` 对齐样本。
///
/// 落盘格式：`symbol_index(u32) + close_ts(i64) + 6 × f32`（36 字节），symbol_index 是
/// 导出时的 `symbols` 顺序；这里按标的名称映射到训练数据集的下标，避免两次导出的顺序不一致。
pub fn load_families(
    dir: &std::path::Path,
    dataset_symbols: &[String],
) -> Result<crate::signal_model::tcn_train::FamilyWeightMap, String> {
    use std::collections::HashMap;

    let header_text = std::fs::read_to_string(dir.join("families.json"))
        .map_err(|error| format!("读取 families.json 失败: {error}"))?;
    let header: serde_json::Value =
        serde_json::from_str(&header_text).map_err(|error| format!("解析 families.json 失败: {error}"))?;
    let names: Vec<String> = header
        .get("symbols")
        .and_then(|value| value.as_array())
        .ok_or_else(|| "families.json 缺少 symbols".to_string())?
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    let position: HashMap<&str, usize> = dataset_symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| (symbol.as_str(), index))
        .collect();
    let remap: Vec<Option<usize>> = names
        .iter()
        .map(|name| position.get(name.as_str()).copied())
        .collect();

    let raw = std::fs::read(dir.join("families.bin"))
        .map_err(|error| format!("读取 families.bin 失败: {error}"))?;
    let record = 4 + 8 + 6 * 4;
    if raw.len() % record != 0 {
        return Err(format!(
            "families.bin 长度 {} 不是记录大小 {} 的整数倍",
            raw.len(),
            record
        ));
    }
    let mut map = HashMap::with_capacity(raw.len() / record);
    for chunk in raw.chunks_exact(record) {
        let symbol_index = u32::from_le_bytes(chunk[0..4].try_into().unwrap()) as usize;
        let ts = i64::from_le_bytes(chunk[4..12].try_into().unwrap());
        let Some(Some(target)) = remap.get(symbol_index) else {
            continue;
        };
        let mut weights = [0.0f64; 6];
        for (slot, weight) in weights.iter_mut().enumerate() {
            let offset = 12 + slot * 4;
            *weight = f32::from_le_bytes(chunk[offset..offset + 4].try_into().unwrap()) as f64;
        }
        map.insert((*target, ts), weights);
    }
    if map.is_empty() {
        return Err("families.bin 与数据集标的无交集".into());
    }
    Ok(map)
}

/// 导出每个决策点的 6 族权重（文档 §7.3/§8.4）。
///
/// 复用 `backtest::strategy::build_frame` 与模型自身的因子实现，
/// 不另写一套因子逻辑；族权重 = 该族对应因子分的绝对值，下限 0.05。
pub fn export_family_weights(
    db: &Db,
    symbols: Option<Vec<String>>,
    timeframe: &str,
    days: i64,
    end_days: i64,
    out_dir: &std::path::Path,
) -> Result<FamilySummary, String> {
    use std::io::Write;

    let interval = crate::history::interval_ms(timeframe)
        .ok_or_else(|| format!("不支持的周期: {timeframe}"))?;
    let now = crate::now_millis();
    // 下限 20 天：留出短窗口导出（按月滚动重训 / 样本外验证）的空间；
    // 训练器自己有最小样本校验，不靠这里兜底。
    let days = days.clamp(20, 3650);
    let end_days = end_days.clamp(0, days - 1);
    let end = now - end_days * 86_400_000;
    let start = now - days * 86_400_000;
    let symbols = match symbols {
        Some(list) if !list.is_empty() => list,
        _ => {
            let conn = db
                .conn
                .lock()
                .map_err(|_| "数据库连接锁被占用".to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT symbol FROM market_candles \
                     WHERE interval=?1 AND close_time>=?2 AND close_time<=?3 ORDER BY symbol",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![timeframe, start, end], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|error| error.to_string())?;
            rows.filter_map(Result::ok).collect()
        }
    };
    if symbols.is_empty() {
        return Err("导出窗口内没有标的".into());
    }
    let load_start = start - interval * WARMUP_BARS;
    let dataset = load_dataset(db, &symbols, timeframe, load_start, now)?;
    let config = RunConfig {
        symbols: symbols.clone(),
        timeframe: timeframe.to_string(),
        start_ts: start,
        end_ts: end,
        ..RunConfig::default()
    };
    let index_of: std::collections::BTreeMap<&str, u32> = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| (symbol.as_str(), index as u32))
        .collect();
    let params = nq_qxqy::meta::MetaParams::default();
    let mut rows: Vec<(u32, i64, [f32; 6])> = Vec::new();
    for ts in dataset.timeline(start, end) {
        let Some(frame) = crate::backtest::strategy::build_frame(&dataset, &config, ts)? else {
            continue;
        };
        let context =
            nq_qxqy::model::Context::build(&frame.symbols, frame.market.btc_return_24h);
        for symbol in &frame.symbols {
            let Some(symbol_index) = index_of.get(symbol.symbol.as_str()).copied() else {
                continue;
            };
            let mut weights = [0.0f32; 6];
            for factor in
                nq_qxqy::model::evaluate_factors_with_params(symbol, &context, &params)
            {
                if let Some(family) = family_of(factor.name) {
                    weights[family] = weights[family].max(factor.score.abs() as f32);
                }
            }
            for weight in weights.iter_mut() {
                *weight = weight.clamp(0.05, 1.0);
            }
            rows.push((symbol_index, ts, weights));
        }
    }
    if rows.is_empty() {
        return Err("族权重导出为空：检查窗口与标的历史".into());
    }
    std::fs::create_dir_all(out_dir).map_err(|error| format!("创建目录失败: {error}"))?;
    let path = out_dir.join("families.bin");
    let header_path = out_dir.join("families.json");
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(&path).map_err(|error| format!("创建族权重失败: {error}"))?,
    );
    rows.sort_by_key(|(symbol_index, ts, _)| (*symbol_index, *ts));
    for (symbol_index, ts, weights) in &rows {
        file.write_all(&symbol_index.to_le_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(&ts.to_le_bytes())
            .map_err(|error| error.to_string())?;
        for weight in weights {
            file.write_all(&weight.to_le_bytes())
                .map_err(|error| error.to_string())?;
        }
    }
    file.flush().map_err(|error| error.to_string())?;
    let header = serde_json::json!({
        "version": 1,
        "families": FAMILY_NAMES,
        "symbols": symbols,
        "rows": rows.len(),
        "start_ts": start,
        "end_ts": end,
        "floor": 0.05,
        "mapping": {
            "trend": "momentum",
            "breakout": "breakout",
            "volume_vol": "breakout",
            "mean_reversion": "mean_reversion",
            "reversal": "mean_reversion",
            "cross_section": "relative_value",
            "carry_funding": "carry",
            "flow": "flow",
        },
    });
    std::fs::write(
        &header_path,
        serde_json::to_string_pretty(&header).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("写族权重 header 失败: {error}"))?;
    Ok(FamilySummary {
        rows: rows.len(),
        symbols: symbols.len(),
        path,
        header_path,
    })
}

/// 导出训练集的落盘摘要。
#[derive(Debug)]
pub struct ExportSummary {
    pub symbols: usize,
    /// 旁路文件的行数（= 各标的分块长度之和；样本行号 = 块偏移 + `SampleIndex.end`）。
    pub bars: usize,
    pub samples: usize,
    pub dataset_path: std::path::PathBuf,
    pub header_path: std::path::PathBuf,
    pub evidence_path: Option<std::path::PathBuf>,
    pub plan_path: Option<std::path::PathBuf>,
    pub evidence_dim: Option<usize>,
}

/// 旁路文件（证据 / 计划标签）的导出选项。
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// 序列通道版本：1 = 原 K 线，2 = ASTRA JSON packet。
    pub channel_version: u32,
    /// 写出 `evidence.bin` 与 `plan.bin`，`dataset.json` 升到 version 3。
    pub evidence: bool,
    /// 声明式插件文件；给出时始终校验（即使 `evidence=false`）。
    pub plugins: Option<PathBuf>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            channel_version: nq_qxqy::seq::CHANNEL_VERSION,
            evidence: false,
            plugins: None,
        }
    }
}

/// 把序列/上下文/标签导出为二进制，供 GPU 训练器读取。
///
/// 布局：按标的分块写 `channels(f32,N×7)`、`contexts(f32,N×12)`、`labels(i8,N)`，
/// 最后写样本索引 `(u32 symbol, u32 end, i64 ts)`；各块长度在 `dataset.json` 里。
pub fn export_dataset(
    db: &Db,
    symbols: Option<Vec<String>>,
    timeframe: &str,
    days: i64,
    end_days: i64,
    fixed_window: Option<(i64, i64)>,
    label_horizon: i64,
    label_stop_atr: f64,
    out_dir: &std::path::Path,
    options: &ExportOptions,
) -> Result<ExportSummary, String> {
    use std::io::Write;

    // 声明式插件：给出路径就校验，失败即报错（即使不写旁路文件）。
    let engine = match &options.plugins {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读取插件声明 {} 失败: {error}", path.display()))?;
            let spec = nanoquant_signals::declarative::DeclarativeSpec::from_json(&text)?;
            nq_qxqy::evidence::EvidenceEngine::with_declarative(
                nq_qxqy::meta::MetaParams::default(),
                spec,
            )?
        }
        None => nq_qxqy::evidence::EvidenceEngine::builtin(nq_qxqy::meta::MetaParams::default()),
    };

    let interval = crate::history::interval_ms(timeframe)
        .ok_or_else(|| format!("不支持的周期: {timeframe}"))?;
    let now = crate::now_millis();
    // 固定窗口用于预注册的样本外验证；否则按「最近 days 天、提前 end_days 天」滚动。
    let (start, end) = match fixed_window {
        Some((start_ts, end_ts)) if start_ts < end_ts => (start_ts, end_ts),
        _ => {
            // 下限 20 天：留出短窗口导出（按月滚动重训 / 样本外验证）的空间；
            // 训练器自己有最小样本校验，不靠这里兜底。
            let days = days.clamp(20, 3650);
            let end_days = end_days.clamp(0, days - 1);
            (now - days * 86_400_000, now - end_days * 86_400_000)
        }
    };
    let symbols = match symbols {
        Some(list) if !list.is_empty() => list
            .into_iter()
            .map(|symbol| symbol.trim().to_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect::<Vec<_>>(),
        _ => {
            let conn = db
                .conn
                .lock()
                .map_err(|_| "数据库连接锁被占用".to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT symbol FROM market_candles \
                     WHERE interval=?1 AND close_time>=?2 AND close_time<=?3 ORDER BY symbol",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![timeframe, start, end], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|error| error.to_string())?;
            rows.filter_map(Result::ok).collect()
        }
    };
    if symbols.is_empty() {
        return Err("导出窗口内没有标的".into());
    }
    let load_start = start - interval * WARMUP_BARS;
    let dataset = load_dataset(db, &symbols, timeframe, load_start, now)?;
    let config = RunConfig {
        symbols: symbols.clone(),
        timeframe: timeframe.to_string(),
        start_ts: start,
        end_ts: end,
        ..RunConfig::default()
    };
    let (data, side) = if options.evidence {
        let (data, side) = seq_dataset::build_with_side_and_channel_version(
            &dataset,
            &config,
            start,
            end,
            label_horizon,
            label_stop_atr,
            options.channel_version,
        )?;
        (data, Some(side))
    } else {
        (
            seq_dataset::build_with_channel_version(
                &dataset,
                &config,
                start,
                end,
                label_horizon,
                label_stop_atr,
                options.channel_version,
            )?,
            None,
        )
    };
    std::fs::create_dir_all(out_dir).map_err(|error| format!("创建目录失败: {error}"))?;

    let dataset_path = out_dir.join("dataset.bin");
    let header_path = out_dir.join("dataset.json");
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(&dataset_path).map_err(|error| format!("创建数据集失败: {error}"))?,
    );
    let mut bars = Vec::with_capacity(data.symbols.len());
    let mut total_bars = 0usize;
    for (symbol_index, symbol) in data.symbols.iter().enumerate() {
        let channels = &data.channels[symbol_index];
        let contexts = &data.contexts[symbol_index];
        let labels = &data.labels[symbol_index];
        let returns = &data.returns[symbol_index];
        if channels.len() != contexts.len()
            || channels.len() != labels.len()
            || channels.len() != returns.len()
        {
            return Err(format!("{symbol} 通道/上下文/标签/收益长度不一致"));
        }
        bars.push(channels.len());
        total_bars += channels.len();
        for row in channels {
            for value in row {
                file.write_all(&value.to_le_bytes())
                    .map_err(|error| error.to_string())?;
            }
        }
        for row in contexts {
            for value in row {
                file.write_all(&value.to_le_bytes())
                    .map_err(|error| error.to_string())?;
            }
        }
        for label in labels {
            file.write_all(&[label.unwrap_or(255)])
                .map_err(|error| error.to_string())?;
        }
        // 前向收益块：与 labels 同形，缺失写 NaN，样本索引内必然非 NaN。
        for value in returns {
            file.write_all(&value.unwrap_or(f32::NAN).to_le_bytes())
                .map_err(|error| error.to_string())?;
        }
    }
    for index in &data.indices {
        file.write_all(&(index.symbol as u32).to_le_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(&(index.end as u32).to_le_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(&index.ts.to_le_bytes())
            .map_err(|error| error.to_string())?;
    }
    file.flush().map_err(|error| error.to_string())?;

    // 旁路文件：行序与 dataset.bin 的分块一致（块内按 bar 下标升序）。
    let mut sidecar: Option<(std::path::PathBuf, std::path::PathBuf, usize, usize, Vec<usize>)> = None;
    if let Some(side) = &side {
        let names = engine.names();
        let dim = names.len() * 2;
        let evidence_path = out_dir.join("evidence.bin");
        let plan_path = out_dir.join("plan.bin");
        let mut evidence_file = std::io::BufWriter::new(
            std::fs::File::create(&evidence_path)
                .map_err(|error| format!("创建证据文件失败: {error}"))?,
        );
        let mut plan_file = std::io::BufWriter::new(
            std::fs::File::create(&plan_path)
                .map_err(|error| format!("创建计划文件失败: {error}"))?,
        );
        let mut builder = seq_dataset::EvidenceFrameBuilder::new();
        let horizon = data.label_horizon.max(1);
        let mut rows = 0usize;
        // 每条证据带观点的行数：训练侧据此决定哪些证据名可以写进 weights.evidence.names。
        let mut support = vec![0usize; names.len()];
        for (symbol_index, symbol) in data.symbols.iter().enumerate() {
            let symbol_bars = &side.bars[symbol_index];
            let inputs = &side.inputs[symbol_index];
            let labels = &data.labels[symbol_index];
            if symbol_bars.len() != labels.len() || inputs.len() != labels.len() {
                return Err(format!("{symbol} 旁路输入与标签长度不一致"));
            }
            for end in 0..labels.len() {
                let frame = builder.load(symbol, symbol_bars, end, &inputs[end]);
                let map = engine.evaluate_frame(frame);
                let per_symbol = map.get(symbol);
                for (index, name) in names.iter().enumerate() {
                    let (score, confidence) = match per_symbol.and_then(|m| m.get(name)) {
                        Some(output) if output.has_opinion() => {
                            support[index] += 1;
                            (output.score as f32, output.confidence as f32)
                        }
                        _ => (0.0, 0.0),
                    };
                    evidence_file
                        .write_all(&score.to_le_bytes())
                        .map_err(|error| error.to_string())?;
                    evidence_file
                        .write_all(&confidence.to_le_bytes())
                        .map_err(|error| error.to_string())?;
                }
                let row = seq_dataset::plan_at(symbol_bars, end, horizon, label_stop_atr, labels[end]);
                for value in row {
                    plan_file
                        .write_all(&value.to_le_bytes())
                        .map_err(|error| error.to_string())?;
                }
                rows += 1;
            }
        }
        evidence_file.flush().map_err(|error| error.to_string())?;
        plan_file.flush().map_err(|error| error.to_string())?;
        sidecar = Some((evidence_path, plan_path, dim, rows, support));
    }

    let norm = data.norm_stats();
    let mut header = serde_json::json!({
        "version": if sidecar.is_some() { 3 } else { 2 },
        "has_returns": true,
        "label_version": nq_qxqy::seq::LABEL_VERSION,
        "label_horizon": data.label_horizon,
        "context_version": nq_qxqy::seq::CONTEXT_VERSION,
        "interval_ms": data.interval_ms,
        "seq_len": nq_qxqy::seq::SEQ_LEN,
        "channel_version": data.channel_version,
        "seq_channels": nq_qxqy::seq::channel_names(data.channel_version),
        "context_features": nq_qxqy::seq::CONTEXT_NAMES,
        "label_stop_atr": label_stop_atr,
        "label_horizon_bars": data.label_horizon,
        "symbols": data.symbols,
        "bars": bars,
        "samples": data.indices.len(),
        "norm": {
            "seq_mean": norm.seq_mean,
            "seq_std": norm.seq_std,
            "context_mean": norm.context_mean,
            "context_std": norm.context_std,
            "context_median": norm.context_median,
            "clip": norm.clip,
        },
        "start_ts": start,
        "end_ts": end,
    });
    if let Some((_, _, dim, rows, support)) = &sidecar {
        let names = engine.names();
        let support: std::collections::BTreeMap<String, f64> = names
            .iter()
            .zip(support.iter())
            .map(|(name, count)| (name.clone(), *count as f64 / (*rows).max(1) as f64))
            .collect();
        header["evidence"] = serde_json::json!({
            "file": "evidence.bin",
            "dim": dim,
            "names": names,
            "counts": bars.clone(),
            "rows": rows,
            "row_index": "block offset + sample.end",
            "bytes": rows * dim * 4,
            "support": support,
        });
        header["plan"] = serde_json::json!({
            "file": "plan.bin",
            "fields": seq_dataset::PLAN_FIELDS,
            "counts": bars.clone(),
            "rows": rows,
            "row_index": "block offset + sample.end",
            "version": 1,
            "bytes": rows * 4 * 4,
        });
    }
    std::fs::write(
        &header_path,
        serde_json::to_string_pretty(&header).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("写 header 失败: {error}"))?;
    Ok(ExportSummary {
        symbols: data.symbols.len(),
        bars: total_bars,
        samples: data.indices.len(),
        dataset_path,
        header_path,
        evidence_path: sidecar.as_ref().map(|item| item.0.clone()),
        plan_path: sidecar.as_ref().map(|item| item.1.clone()),
        evidence_dim: sidecar.as_ref().map(|item| item.2),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn insert_bars(db: &Db, symbol: &str, count: usize, end_ms: i64) {
        let conn = db.conn.lock().unwrap();
        for index in 0..count {
            let close_time = end_ms - (count - 1 - index) as i64 * HOUR_MS;
            let close = 100.0 + index as f64 * 0.01;
            conn.execute(
                "INSERT INTO market_candles(symbol, interval, close_time, open, high, low, close, volume) \
                 VALUES(?1, '1h', ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    symbol,
                    close_time,
                    close * 0.999,
                    close * 1.002,
                    close * 0.998,
                    close,
                    10.0
                ],
            )
            .unwrap();
        }
    }

    #[test]
    fn load_families_remaps_symbol_order() {
        let dir = std::env::temp_dir().join(format!("nq-families-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 导出顺序 ETH,BTC；训练数据集顺序 BTC,ETH —— 必须按名字重排。
        let header = serde_json::json!({"symbols": ["ETHUSDT", "BTCUSDT"], "rows": 2});
        std::fs::write(dir.join("families.json"), header.to_string()).unwrap();
        let mut bin = Vec::new();
        for (symbol_index, ts) in [(0u32, 100i64), (1u32, 200i64)] {
            bin.extend_from_slice(&symbol_index.to_le_bytes());
            bin.extend_from_slice(&ts.to_le_bytes());
            for slot in 0..6u8 {
                bin.extend_from_slice(&(slot as f32).to_le_bytes());
            }
        }
        std::fs::write(dir.join("families.bin"), &bin).unwrap();
        let dataset_symbols = vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()];
        let map = load_families(&dir, &dataset_symbols).unwrap();
        assert_eq!(map.get(&(1, 100)).unwrap()[0], 0.0);
        assert_eq!(map.get(&(1, 100)).unwrap()[5], 5.0);
        assert_eq!(map.get(&(0, 200)).unwrap()[3], 3.0);
        assert!(!map.contains_key(&(0, 100)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn audit_builds_samples_from_local_candles() {
        let path =
            std::env::temp_dir().join(format!("nq-seq-train-audit-{}.db", std::process::id()));
        let sql = format!(
            "{}\n{}",
            crate::test_support::AI_SCHEMA,
            crate::market_store::CREATE_TABLE
        );
        let db = crate::test_support::temp_db(&path, &sql);
        let end = crate::now_millis() - 91 * 86_400_000;
        insert_bars(&db, "BTCUSDT", 2_000, end);
        insert_bars(&db, "ETHUSDT", 2_000, end);
        let request = TrainRequest {
            mode: "live".into(),
            timeframe: "1h".into(),
            days: 180,
            stage: 1,
            audit_only: true,
            out_dir: std::env::temp_dir().join("nq-seq-train-out"),
            symbols: Some(vec!["BTCUSDT".into(), "ETHUSDT".into()]),
            threshold: 0.55,
            epochs: 1,
            hidden: Some(2),
            dilations: Some(vec![1]),
            seed: 42,
            ensemble: 1,
            enforce_quality: false,
            channel_version: 1,
            families_dir: None,
        };
        let outcome = run(&db, &request).unwrap();
        assert_eq!(outcome.audit.symbols, 2);
        assert!(outcome.audit.samples > 0, "{:?}", outcome.audit);
        assert!(outcome.report.is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn train_writes_valid_weights_and_report() {
        let path =
            std::env::temp_dir().join(format!("nq-seq-train-write-{}.db", std::process::id()));
        let sql = format!(
            "{}\n{}",
            crate::test_support::AI_SCHEMA,
            crate::market_store::CREATE_TABLE
        );
        let db = crate::test_support::temp_db(&path, &sql);
        let end = crate::now_millis() - 91 * 86_400_000;
        insert_bars(&db, "BTCUSDT", 400, end);
        insert_bars(&db, "ETHUSDT", 400, end);
        let out_dir = std::env::temp_dir().join(format!("nq-seq-train-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let request = TrainRequest {
            mode: "live".into(),
            timeframe: "1h".into(),
            days: 180,
            stage: 1,
            audit_only: false,
            out_dir: out_dir.clone(),
            symbols: Some(vec!["BTCUSDT".into(), "ETHUSDT".into()]),
            threshold: 0.55,
            epochs: 2,
            hidden: Some(2),
            dilations: Some(vec![1]),
            seed: 42,
            ensemble: 2,
            enforce_quality: false,
            channel_version: 1,
            families_dir: None,
        };
        let outcome = run(&db, &request).unwrap();
        assert!(outcome.report.is_some());
        let report = outcome.report.as_ref().unwrap();
        assert_eq!(report.ensemble, 2);
        assert_eq!(report.members_reports.len(), 2);
        let weights_path = outcome.weights_path.expect("必须写出权重");
        assert!(weights_path.is_file());
        let weights = nq_qxqy::weights::Weights::load(&weights_path).unwrap();
        assert_eq!(weights.encoder.blocks.len(), 1);
        assert_eq!(weights.members.len(), 2);
        assert!(!weights.members[1].encoder.blocks.is_empty());
        assert!(outcome.report_path.expect("必须写出报告").is_file());
        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_file(&path);
    }

    fn insert_trend_bars(db: &Db, symbol: &str, count: usize, end_ms: i64, up: bool) {
        let conn = db.conn.lock().unwrap();
        let step = if up { 1.01f64 } else { 0.99f64 };
        for index in 0..count {
            let close_time = end_ms - (count - 1 - index) as i64 * HOUR_MS;
            let close = 100.0 * step.powi(index as i32);
            conn.execute(
                "INSERT INTO market_candles(symbol, interval, close_time, open, high, low, close, volume) \
                 VALUES(?1, '1h', ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    symbol,
                    close_time,
                    close / step,
                    close * 1.004,
                    close * 0.996,
                    close,
                    10.0 + index as f64
                ],
            )
            .unwrap();
        }
    }

    fn export_fixture(tag: &str) -> (Db, std::path::PathBuf, i64) {
        let path =
            std::env::temp_dir().join(format!("nq-seq-export-{tag}-{}.db", std::process::id()));
        let sql = format!(
            "{}\n{}",
            crate::test_support::AI_SCHEMA,
            crate::market_store::CREATE_TABLE
        );
        let db = crate::test_support::temp_db(&path, &sql);
        let end = crate::now_millis() - HOUR_MS;
        (db, path, end)
    }

    fn f32_at(bytes: &[u8]) -> f32 {
        f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    #[test]
    fn export_writes_evidence_and_plan_sidecars() {
        let (db, path, end) = export_fixture("sidecar");
        insert_trend_bars(&db, "BTCUSDT", 400, end, true);
        insert_trend_bars(&db, "ETHUSDT", 400, end, false);
        let out_dir = std::env::temp_dir().join(format!("nq-seq-export-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let summary = export_dataset(
            &db,
            None,
            "1h",
            30,
            0,
            Some((end - 300 * HOUR_MS, end)),
            8,
            1.2,
            &out_dir,
            &ExportOptions {
                channel_version: 1,
                evidence: true,
                plugins: None,
            },
        )
        .unwrap();
        let header: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary.header_path).unwrap()).unwrap();
        assert_eq!(header["version"], 3);
        let dim = header["evidence"]["dim"].as_u64().unwrap() as usize;
        let names = header["evidence"]["names"].as_array().unwrap();
        assert_eq!(names.len(), 18, "内置 8 因子 + 10 策略（Flow 三策略与清算反转已降级）");
        assert_eq!(names.len() * 2, dim);
        assert_eq!(header["plan"]["fields"].as_array().unwrap().len(), 4);
        let support = header["evidence"]["support"].as_object().unwrap();
        assert_eq!(support.len(), names.len());
        assert!(support.values().all(|value| (0.0..=1.0).contains(&value.as_f64().unwrap())));
        assert!(support.values().any(|value| value.as_f64().unwrap() > 0.0));
        assert_eq!(header["evidence"]["rows"].as_u64().unwrap() as usize, summary.bars);
        assert!(summary.samples > 0);

        let evidence = std::fs::read(summary.evidence_path.as_ref().unwrap()).unwrap();
        assert_eq!(evidence.len(), summary.bars * dim * 4);
        for chunk in evidence.as_chunks::<4>().0 {
            let value = f32_at(chunk);
            assert!(value.is_finite() && (-1.0..=1.0).contains(&value), "{value}");
        }
        let plan = std::fs::read(summary.plan_path.as_ref().unwrap()).unwrap();
        assert_eq!(plan.len(), summary.bars * 4 * 4);
        let mut finite_rows = 0usize;
        for row in plan.as_chunks::<16>().0 {
            let values: Vec<f32> = row
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32_at(bytes))
                .collect();
            if values[0].is_nan() {
                assert!(values.iter().all(|value| value.is_nan()), "{values:?}");
                continue;
            }
            finite_rows += 1;
            assert!(values[0] > 0.0 && values[0] <= 10.0, "{values:?}");
            assert!(values[1] >= 1.0 && values[1] <= 8.0, "{values:?}");
            assert!(values[3] == 0.0 || values[3] == 1.0, "{values:?}");
        }
        assert!(finite_rows > 0, "趋势样本应产出计划标签");
        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn export_sidecar_includes_context_and_news_evidence() {
        let (db, path, end) = export_fixture("context");
        insert_trend_bars(&db, "BTCUSDT", 400, end, true);
        {
            let conn = db.conn.lock().unwrap();
            // 测试夹具只建了行情表；这里按正式迁移补齐新闻与上下文历史表。
            crate::schema::migrate(&conn).unwrap();
            // 收盘前 30 分钟的看多新闻（重要度 3）。
            conn.execute(
                "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
                 VALUES(1,?1,'t','up',3,'[\"BTCUSDT\"]',?1)",
                rusqlite::params![end - 30 * 60_000],
            )
            .unwrap();
            // 收盘前 1 分钟的订单流快照。
            conn.execute(
                "INSERT INTO context_history(kind,symbol,as_of_ms,payload) \
                 VALUES('flow','BTCUSDT',?1,'{\"taker_delta_usd\":35.0,\"vpin\":0.4}')",
                rusqlite::params![end - 60_000],
            )
            .unwrap();
        }
        let out_dir = std::env::temp_dir().join(format!("nq-seq-export-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let summary = export_dataset(
            &db,
            None,
            "1h",
            30,
            0,
            Some((end - 300 * HOUR_MS, end)),
            8,
            1.2,
            &out_dir,
            &ExportOptions {
                channel_version: 1,
                evidence: true,
                plugins: None,
            },
        )
        .unwrap();
        let header: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary.header_path).unwrap()).unwrap();
        let names: Vec<String> = header["evidence"]["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        let dim = header["evidence"]["dim"].as_u64().unwrap() as usize;
        let news_score_col = names
            .iter()
            .position(|name| name == "strategy.news_event")
            .expect("news_event 证据名")
            * 2;
        let evidence = std::fs::read(summary.evidence_path.as_ref().unwrap()).unwrap();
        let mut news_rows = 0usize;
        for row in evidence.chunks_exact(dim * 4) {
            let score = f32_at(&row[news_score_col * 4..news_score_col * 4 + 4]);
            if score > 0.0 {
                news_rows += 1;
            }
        }
        assert!(news_rows > 0, "新闻证据应进入训练侧证据向量");
        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn export_without_evidence_keeps_version_2() {
        let (db, path, end) = export_fixture("plain");
        insert_trend_bars(&db, "BTCUSDT", 400, end, true);
        let out_dir =
            std::env::temp_dir().join(format!("nq-seq-export-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let summary = export_dataset(
            &db,
            None,
            "1h",
            30,
            0,
            Some((end - 300 * HOUR_MS, end)),
            8,
            1.2,
            &out_dir,
            &ExportOptions::default(),
        )
        .unwrap();
        let header: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary.header_path).unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        assert!(header.get("evidence").is_none());
        assert!(summary.evidence_path.is_none());
        assert!(!out_dir.join("evidence.bin").exists());
        assert!(!out_dir.join("plan.bin").exists());
        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn export_rejects_invalid_plugins_even_without_sidecars() {
        let (db, path, end) = export_fixture("plugins");
        insert_trend_bars(&db, "BTCUSDT", 400, end, true);
        let bad = std::env::temp_dir().join(format!("nq-seq-export-plugins-{}.json", std::process::id()));
        std::fs::write(&bad, r#"{"api_version": 1, "plugins": [{"name": "nope", "kind": "factor"}]}"#).unwrap();
        let out_dir =
            std::env::temp_dir().join(format!("nq-seq-export-bad-{}", std::process::id()));
        let error = export_dataset(
            &db,
            None,
            "1h",
            30,
            0,
            Some((end - 300 * HOUR_MS, end)),
            8,
            1.2,
            &out_dir,
            &ExportOptions {
                channel_version: 1,
                evidence: false,
                plugins: Some(bad.clone()),
            },
        )
        .unwrap_err();
        assert!(error.contains("custom."), "{error}");
        let _ = std::fs::remove_file(&bad);
        let _ = std::fs::remove_file(&path);
    }
}
