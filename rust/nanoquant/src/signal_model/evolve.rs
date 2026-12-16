//! 受治理的进化控制器：触发 → 离线重训候选 → 门禁 → 影子/晋升。
//!
//! 本模块只做「触发判定 → 任务计划 → 门禁结论映射 → 记录」，
//! 不训练、不改权重、不改 active 版本。
//!
//! # 治理边界
//!
//! - **生产环境不做在线训练。** 候选只能由 [`EvolutionJob`] 描述的离线重训产出，
//!   产出后先进入影子（[`Decision::Shadow`]），不触碰 active。
//! - **`auto_activate` 缺省 `false`。** 门禁通过后仍需人工批准（[`Decision::AwaitApproval`]）。
//! - **本模块不执行激活。** [`Decision::Promote`] 只表示「允许激活」；
//!   真正的激活必须由调用方走 `forge::activate_trained_candidate`，
//!   并受 `RETIRED.json` 退役闸门（`forge::ensure_family_active`）约束。
//! - 门禁阈值只在 `signal_model::gate::gate` 一处，本模块直接复用，不复制也不放宽。
//!
//! # 触发条件
//!
//! [`evaluate_triggers`] 在冷却期内返回空；冷却期外满足任一条件即给出对应原因，
//! 多个原因按枚举顺序去重：
//!
//! | 原因 | 条件 | 缺省阈值 |
//! | --- | --- | --- |
//! | [`TriggerReason::ClosedTrades`] | 上次运行后的平仓数 ≥ `trades_threshold` | 30 笔 |
//! | [`TriggerReason::Drawdown`] | 账户回撤 ≥ `drawdown_pct` | 5.0% |
//! | [`TriggerReason::VersionAge`] | 距上次运行 ≥ `max_age_days` | 7 天 |
//! | [`TriggerReason::FeatureDrift`] | 漂移快照告警，且 `drift_alert` 打开 | — |
//! | [`TriggerReason::CalibrationDrift`] | `ece` > `ece_threshold`（严格大于） | 0.08 |
//!
//! 冷却期 = 距上次运行不足 `cooldown_hours`（缺省 24 小时）。
//! 从未运行过（`last_run_ms <= 0`）时没有「上次运行」基准，不按版本年龄触发。
//!
//! # 动作
//!
//! [`plan_job`] 把触发原因变成离线重训任务：训练窗口
//! `[now − train_days − gate_days, now − gate_days]`（缺省 730 天），
//! 门禁窗口 `[now − gate_days, now]`（缺省 90 天）；两个窗口首尾相接、不重叠。
//! 单次参数变化上限 `max_param_step`（缺省 5%）。
//!
//! # 门禁与晋升
//!
//! [`decide`] 把 `gate::gate(baseline, candidate)` 的结论映射成 [`Decision`]：
//! 门禁未运行 = [`Decision::Shadow`]；通过 = [`Decision::AwaitApproval`]
//! （`auto_activate=false`）或 [`Decision::Promote`]（`auto_activate=true`，仅表示允许激活）；
//! 拒绝 = [`Decision::Rejected`]；门禁返回「跳过」语义 = [`Decision::Skipped`]。
//! 门禁通过只进入候选，失败保留 active；激活与退役闸门都在 `forge` 侧，不在本模块。
//!
//! # 记录
//!
//! [`record_run`] 把任务与判定写进 `model_evolution_runs`，并在同一事务里把
//! `closed_trades_since_last` 清零、更新 `last_run_ms`；状态存 `model_evolution_state`（单行）。

// 已接入 CLI（`ops model-evolve`）与 `signal_model_api`；门禁结论映射等 API 由后续重训/注册流程使用。

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::gate::{self, GateMetrics};

/// 毫秒 / 小时。
const MS_PER_HOUR: i64 = 3_600_000;
/// 毫秒 / 天。
const MS_PER_DAY: i64 = 86_400_000;

/// 进化控制器配置。阈值改这里，不改门禁。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EvolutionConfig {
    /// 触发阈值：上次进化运行后的平仓笔数。
    pub trades_threshold: i64,
    /// 触发阈值：账户回撤（%）。
    pub drawdown_pct: f64,
    /// 触发阈值：距上次运行的天数。
    pub max_age_days: i64,
    /// 是否把特征漂移告警当作触发条件。
    pub drift_alert: bool,
    /// 触发阈值：校准误差 ECE，严格大于才触发。
    pub ece_threshold: f64,
    /// 离线重训窗口长度（天）。
    pub train_days: i64,
    /// 门禁窗口长度（天）。
    pub gate_days: i64,
    /// 单次参数变化上限（比例）。
    pub max_param_step: f64,
    /// 门禁通过后是否允许自动晋升；缺省 false，必须人工批准。
    pub auto_activate: bool,
    /// 两次进化运行之间的冷却时间（小时）。
    pub cooldown_hours: i64,
}

impl Default for EvolutionConfig {
    fn default() -> Self {
        Self {
            trades_threshold: 30,
            drawdown_pct: 5.0,
            max_age_days: 7,
            drift_alert: true,
            ece_threshold: 0.08,
            train_days: 730,
            gate_days: 90,
            max_param_step: 0.05,
            auto_activate: false,
            cooldown_hours: 24,
        }
    }
}

/// 进化控制器的持久化状态；`last_run_ms <= 0` 表示从未运行过。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EvolutionState {
    /// 上次进化运行时间（毫秒）；`<= 0` 表示从未运行。
    pub last_run_ms: i64,
    /// 上次运行后的平仓笔数。
    pub closed_trades_since_last: i64,
    /// 当前 active 版本。
    pub active_version: String,
    /// 最近一次观测到的账户回撤（%）。
    pub last_drawdown_pct: f64,
    /// 最近一次漂移快照是否告警。
    pub last_drift_alert: bool,
    /// 最近一次观测到的 ECE；没有观测时为 `None`。
    pub last_ece: Option<f64>,
}

/// 触发原因；枚举顺序就是 [`evaluate_triggers`] 的输出顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerReason {
    /// 激活后平仓笔数达到阈值。
    ClosedTrades,
    /// 账户回撤达到阈值。
    Drawdown,
    /// 距上次运行达到版本年龄阈值。
    VersionAge,
    /// 特征漂移告警（PSI + 矩门禁）。
    FeatureDrift,
    /// 校准漂移：ECE 超阈值。
    CalibrationDrift,
}

impl TriggerReason {
    /// 全部原因，顺序即判定与去重的输出顺序。
    pub const ALL: [TriggerReason; 5] = [
        TriggerReason::ClosedTrades,
        TriggerReason::Drawdown,
        TriggerReason::VersionAge,
        TriggerReason::FeatureDrift,
        TriggerReason::CalibrationDrift,
    ];

    /// 落库与展示用的稳定文本。
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerReason::ClosedTrades => "closed_trades",
            TriggerReason::Drawdown => "drawdown",
            TriggerReason::VersionAge => "version_age",
            TriggerReason::FeatureDrift => "feature_drift",
            TriggerReason::CalibrationDrift => "calibration_drift",
        }
    }

    /// 按枚举顺序去重。
    fn normalize(reasons: &[TriggerReason]) -> Vec<TriggerReason> {
        Self::ALL
            .iter()
            .copied()
            .filter(|reason| reasons.contains(reason))
            .collect()
    }
}

/// 调用方提供的漂移快照：由 `model-health` 报告汇总，本模块不自己计算。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriftSnapshot {
    /// 特征漂移是否告警。
    pub alert: bool,
    /// 校准误差；没有观测时为 `None`。
    pub ece: Option<f64>,
}

/// 一次离线重训 + 门禁任务。训练窗口在门禁窗口前结束，两者不重叠。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvolutionJob {
    /// `evo-<yyyymmddThhmmssZ>-<active_version>`；active 版本为空时用 `none`。
    pub id: String,
    /// 任务生成时间（毫秒）。
    pub created_ms: i64,
    /// 任务针对的 active 版本。
    pub active_version: String,
    /// 触发原因，已按枚举顺序去重。
    pub reasons: Vec<TriggerReason>,
    /// 训练窗口起点（毫秒）。
    pub train_start_ms: i64,
    /// 训练窗口终点（毫秒），等于 `gate_start_ms`。
    pub train_end_ms: i64,
    /// 门禁窗口起点（毫秒）。
    pub gate_start_ms: i64,
    /// 门禁窗口终点（毫秒），等于 `created_ms`。
    pub gate_end_ms: i64,
    /// 单次参数变化上限（比例）。
    pub max_param_step: f64,
    /// 门禁通过后是否允许自动晋升。
    pub auto_activate: bool,
}

/// 进化判定。`Promote` 只表示「允许激活」，本模块从不执行激活。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// 没有触发原因，不生成候选。
    NoTrigger,
    /// 已生成候选，尚未过门禁（影子）。
    Shadow,
    /// 门禁通过，但 `auto_activate=false`，等待人工批准。
    AwaitApproval,
    /// 门禁通过且 `auto_activate=true`；仅表示允许激活。
    Promote,
    /// 门禁拒绝。
    Rejected,
    /// 数据不足，门禁跳过。
    Skipped,
}

impl Decision {
    /// 落库与展示用的稳定文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::NoTrigger => "no_trigger",
            Decision::Shadow => "shadow",
            Decision::AwaitApproval => "await_approval",
            Decision::Promote => "promote",
            Decision::Rejected => "rejected",
            Decision::Skipped => "skipped",
        }
    }
}

/// 门禁结论：`gate::gate(baseline, candidate)` 的直接返回值。
/// `None` 表示候选已生成、门禁尚未运行。
/// 门禁映射目前由回归测试覆盖，待重训/注册流程接入后提升为生产 API。
#[cfg(test)]
pub type GateVerdict = Option<Result<(), String>>;

/// 用既有门禁比较基线与候选，返回可直接交给 [`decide`] 的结论。
/// 阈值全部在 `gate::gate` 内，本模块不复制。
#[cfg(test)]
pub fn gate_verdict(baseline: &GateMetrics, candidate: &GateMetrics) -> GateVerdict {
    Some(gate::gate(baseline, candidate))
}

/// 判定触发原因：冷却期内返回空；否则按枚举顺序给出全部满足的原因。
pub fn evaluate_triggers(
    state: &EvolutionState,
    now_ms: i64,
    drift: &DriftSnapshot,
    cfg: &EvolutionConfig,
) -> Vec<TriggerReason> {
    let elapsed_ms = now_ms.saturating_sub(state.last_run_ms);
    let has_last_run = state.last_run_ms > 0;
    if has_last_run
        && elapsed_ms < cfg.cooldown_hours.max(0).saturating_mul(MS_PER_HOUR)
    {
        return Vec::new();
    }

    let mut reasons = Vec::new();
    if state.closed_trades_since_last >= cfg.trades_threshold {
        reasons.push(TriggerReason::ClosedTrades);
    }
    if state.last_drawdown_pct >= cfg.drawdown_pct {
        reasons.push(TriggerReason::Drawdown);
    }
    // 从未运行过时没有「上次运行」基准，不按版本年龄触发。
    if has_last_run && elapsed_ms >= cfg.max_age_days.max(0).saturating_mul(MS_PER_DAY) {
        reasons.push(TriggerReason::VersionAge);
    }
    if drift.alert && cfg.drift_alert {
        reasons.push(TriggerReason::FeatureDrift);
    }
    if drift.ece.is_some_and(|ece| ece > cfg.ece_threshold) {
        reasons.push(TriggerReason::CalibrationDrift);
    }
    reasons
}

/// 生成离线重训任务：训练窗口 `[now − train_days − gate_days, now − gate_days]`，
/// 门禁窗口 `[now − gate_days, now]`；原因按枚举顺序去重。
pub fn plan_job(
    state: &EvolutionState,
    now_ms: i64,
    reasons: &[TriggerReason],
    cfg: &EvolutionConfig,
) -> EvolutionJob {
    let gate_start_ms = now_ms.saturating_sub(cfg.gate_days.max(0).saturating_mul(MS_PER_DAY));
    let train_start_ms =
        gate_start_ms.saturating_sub(cfg.train_days.max(0).saturating_mul(MS_PER_DAY));
    let version = state.active_version.trim();
    let label = if version.is_empty() { "none" } else { version };
    EvolutionJob {
        id: format!("evo-{}-{label}", utc_stamp(now_ms)),
        created_ms: now_ms,
        active_version: state.active_version.clone(),
        reasons: TriggerReason::normalize(reasons),
        train_start_ms,
        train_end_ms: gate_start_ms,
        gate_start_ms,
        gate_end_ms: now_ms,
        max_param_step: cfg.max_param_step,
        auto_activate: cfg.auto_activate,
    }
}

/// 把门禁结论映射成判定，并给出可落库的说明文本。
/// 门禁拒绝与跳过时保留 `gate::gate` 的原始错误信息。
#[cfg(test)]
pub fn decide_with_detail(job: &EvolutionJob, gate_verdict: GateVerdict) -> (Decision, String) {
    if job.reasons.is_empty() {
        return (Decision::NoTrigger, "无触发原因，不生成候选".to_string());
    }
    match gate_verdict {
        None => (Decision::Shadow, "候选已生成，门禁尚未运行".to_string()),
        Some(Ok(())) => {
            if job.auto_activate {
                (
                    Decision::Promote,
                    "门禁通过，允许激活；激活由 forge::activate_trained_candidate 执行，本模块不激活"
                        .to_string(),
                )
            } else {
                (
                    Decision::AwaitApproval,
                    "门禁通过，auto_activate=false，等待人工批准".to_string(),
                )
            }
        }
        Some(Err(reason)) => {
            if is_skip_reason(&reason) {
                (Decision::Skipped, reason)
            } else {
                (Decision::Rejected, reason)
            }
        }
    }
}

/// 把门禁结论映射成判定；说明文本见 [`decide_with_detail`]。
#[cfg(test)]
pub fn decide(job: &EvolutionJob, gate_verdict: GateVerdict) -> Decision {
    decide_with_detail(job, gate_verdict).0
}

/// `gate::gate` 只在基线交易数不足时返回跳过语义，错误文本含「跳过」。
/// 门禁没有类型化的跳过分支，只能按文本识别；文案变化时
/// `skipped_verdict_follows_gate_skip_semantics` 会先失败。
#[cfg(test)]
fn is_skip_reason(error: &str) -> bool {
    error.contains("跳过")
}

/// 毫秒时间戳 → `yyyymmddThhmmssZ`（UTC）。
fn utc_stamp(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let time_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// 距 1970-01-01 的天数 → 公历 `(年, 月, 日)`（Howard Hinnant 的 civil_from_days）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// 幂等建表：运行记录 `model_evolution_runs` 与单行状态 `model_evolution_state`。
pub fn ensure_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS model_evolution_runs(\
            id TEXT PRIMARY KEY,\
            created_ms INTEGER NOT NULL,\
            active_version TEXT NOT NULL,\
            reasons_json TEXT NOT NULL,\
            job_json TEXT NOT NULL,\
            decision TEXT NOT NULL,\
            detail TEXT NOT NULL DEFAULT '',\
            candidate_version TEXT\
         );\
         CREATE TABLE IF NOT EXISTS model_evolution_state(\
            id INTEGER PRIMARY KEY CHECK(id=1),\
            last_run_ms INTEGER NOT NULL DEFAULT 0,\
            closed_trades_since_last INTEGER NOT NULL DEFAULT 0,\
            active_version TEXT NOT NULL DEFAULT '',\
            last_drawdown_pct REAL NOT NULL DEFAULT 0.0,\
            last_drift_alert INTEGER NOT NULL DEFAULT 0,\
            last_ece REAL\
         );",
    )
    .map_err(|error| format!("创建进化表失败: {error}"))
}

/// 读取状态；没有状态行时返回缺省状态。
pub fn load_state(conn: &Connection) -> Result<EvolutionState, String> {
    conn.query_row(
        "SELECT last_run_ms, closed_trades_since_last, active_version, \
                last_drawdown_pct, last_drift_alert, last_ece \
         FROM model_evolution_state WHERE id=1",
        [],
        |row| {
            Ok(EvolutionState {
                last_run_ms: row.get(0)?,
                closed_trades_since_last: row.get(1)?,
                active_version: row.get(2)?,
                last_drawdown_pct: row.get(3)?,
                last_drift_alert: row.get(4)?,
                last_ece: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(|error| format!("读取进化状态失败: {error}"))
    .map(|row| row.unwrap_or_default())
}

/// 写入状态（单行 upsert）。
pub fn save_state(conn: &Connection, state: &EvolutionState) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO model_evolution_state(\
            id, last_run_ms, closed_trades_since_last, active_version, \
            last_drawdown_pct, last_drift_alert, last_ece) \
         VALUES(1, ?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            state.last_run_ms,
            state.closed_trades_since_last,
            state.active_version,
            state.last_drawdown_pct,
            state.last_drift_alert,
            state.last_ece
        ],
    )
    .map(|_| ())
    .map_err(|error| format!("写入进化状态失败: {error}"))
}

/// 记录一次进化运行，并在同一事务里把 `closed_trades_since_last` 清零、
/// 把 `last_run_ms` 更新为 `job.created_ms`。
///
/// 其余状态字段不动；状态行不存在时用任务针对的版本补上 `active_version`。
/// 重复 id 会报错回滚，不覆盖已有审计记录。不得在外层事务里调用。
/// 更新已登记任务的最终判定（登记时为 shadow）；不改动状态与冷却。
pub fn record_outcome(
    conn: &Connection,
    job_id: &str,
    decision: Decision,
    detail: &str,
    candidate_version: Option<&str>,
) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE model_evolution_runs SET decision=?1, detail=?2, candidate_version=?3 WHERE id=?4",
            params![decision.as_str(), detail, candidate_version, job_id],
        )
        .map_err(|error| format!("更新进化记录失败: {error}"))?;
    if changed == 0 {
        return Err(format!("进化任务 {job_id} 不存在"));
    }
    Ok(())
}

pub fn record_run(
    conn: &Connection,
    job: &EvolutionJob,
    decision: Decision,
    detail: &str,
    candidate_version: Option<&str>,
) -> Result<(), String> {
    let reasons_json =
        serde_json::to_string(&job.reasons).map_err(|error| format!("序列化触发原因失败: {error}"))?;
    let job_json =
        serde_json::to_string(job).map_err(|error| format!("序列化进化任务失败: {error}"))?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启进化记录事务失败: {error}"))?;
    tx.execute(
        "INSERT INTO model_evolution_runs(\
            id, created_ms, active_version, reasons_json, job_json, decision, detail, candidate_version) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            job.id,
            job.created_ms,
            job.active_version,
            reasons_json,
            job_json,
            decision.as_str(),
            detail,
            candidate_version
        ],
    )
    .map_err(|error| format!("记录进化运行失败: {error}"))?;
    let mut state = load_state(&tx)?;
    state.closed_trades_since_last = 0;
    state.last_run_ms = job.created_ms;
    if state.active_version.trim().is_empty() {
        state.active_version = job.active_version.clone();
    }
    save_state(&tx, &state)?;
    tx.commit()
        .map_err(|error| format!("提交进化记录失败: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-14T10:10:10Z。
    const NOW: i64 = 1_797_243_010_000;

    fn state(last_run_ms: i64) -> EvolutionState {
        EvolutionState {
            last_run_ms,
            closed_trades_since_last: 0,
            active_version: "1.0.0".to_string(),
            last_drawdown_pct: 0.0,
            last_drift_alert: false,
            last_ece: None,
        }
    }

    fn metrics(
        trades: usize,
        total_return_pct: f64,
        max_drawdown_pct: f64,
        sharpe: f64,
    ) -> GateMetrics {
        GateMetrics {
            trades,
            total_return_pct,
            max_drawdown_pct,
            sharpe,
        }
    }

    fn job(auto_activate: bool, reasons: &[TriggerReason]) -> EvolutionJob {
        let cfg = EvolutionConfig {
            auto_activate,
            ..EvolutionConfig::default()
        };
        plan_job(&state(NOW), NOW, reasons, &cfg)
    }

    /// 项目里测试常用的开库方式：内存库。
    fn memory_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        conn
    }

    #[test]
    fn default_config_matches_governance_defaults() {
        let cfg = EvolutionConfig::default();
        assert_eq!(cfg.trades_threshold, 30);
        assert_eq!(cfg.drawdown_pct, 5.0);
        assert_eq!(cfg.max_age_days, 7);
        assert!(cfg.drift_alert);
        assert_eq!(cfg.ece_threshold, 0.08);
        assert_eq!(cfg.train_days, 730);
        assert_eq!(cfg.gate_days, 90);
        assert_eq!(cfg.max_param_step, 0.05);
        assert!(!cfg.auto_activate, "auto_activate 必须缺省 false");
        assert_eq!(cfg.cooldown_hours, 24);
    }

    #[test]
    fn config_serde_fills_missing_fields_with_defaults() {
        let cfg: EvolutionConfig = serde_json::from_str(r#"{"trades_threshold": 12}"#).unwrap();
        assert_eq!(cfg.trades_threshold, 12);
        assert_eq!(cfg.gate_days, 90);
        assert!(!cfg.auto_activate);
        let encoded = serde_json::to_string(&EvolutionConfig::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<EvolutionConfig>(&encoded).unwrap(),
            EvolutionConfig::default()
        );
    }

    #[test]
    fn closed_trades_trigger() {
        let cfg = EvolutionConfig::default();
        let mut s = state(NOW - 2 * MS_PER_DAY);
        s.closed_trades_since_last = cfg.trades_threshold - 1;
        assert!(evaluate_triggers(&s, NOW, &DriftSnapshot::default(), &cfg).is_empty());
        s.closed_trades_since_last = cfg.trades_threshold;
        assert_eq!(
            evaluate_triggers(&s, NOW, &DriftSnapshot::default(), &cfg),
            vec![TriggerReason::ClosedTrades]
        );
    }

    #[test]
    fn drawdown_trigger() {
        let cfg = EvolutionConfig::default();
        let mut s = state(NOW - 2 * MS_PER_DAY);
        s.last_drawdown_pct = cfg.drawdown_pct - 0.01;
        assert!(evaluate_triggers(&s, NOW, &DriftSnapshot::default(), &cfg).is_empty());
        s.last_drawdown_pct = cfg.drawdown_pct;
        assert_eq!(
            evaluate_triggers(&s, NOW, &DriftSnapshot::default(), &cfg),
            vec![TriggerReason::Drawdown]
        );
    }

    #[test]
    fn version_age_trigger() {
        let cfg = EvolutionConfig::default();
        let just_under = state(NOW - cfg.max_age_days * MS_PER_DAY + 1);
        assert!(evaluate_triggers(&just_under, NOW, &DriftSnapshot::default(), &cfg).is_empty());
        let exactly = state(NOW - cfg.max_age_days * MS_PER_DAY);
        assert_eq!(
            evaluate_triggers(&exactly, NOW, &DriftSnapshot::default(), &cfg),
            vec![TriggerReason::VersionAge]
        );
        // 从未运行过：没有「上次运行」基准，不按年龄触发。
        let never = state(0);
        assert!(evaluate_triggers(&never, NOW, &DriftSnapshot::default(), &cfg).is_empty());
    }

    #[test]
    fn feature_drift_trigger_needs_alert_and_switch() {
        let cfg = EvolutionConfig::default();
        let s = state(NOW - 2 * MS_PER_DAY);
        let alert = DriftSnapshot {
            alert: true,
            ece: None,
        };
        assert_eq!(
            evaluate_triggers(&s, NOW, &alert, &cfg),
            vec![TriggerReason::FeatureDrift]
        );
        let off = EvolutionConfig {
            drift_alert: false,
            ..EvolutionConfig::default()
        };
        assert!(evaluate_triggers(&s, NOW, &alert, &off).is_empty());
        let clear = DriftSnapshot {
            alert: false,
            ece: Some(0.01),
        };
        assert!(evaluate_triggers(&s, NOW, &clear, &cfg).is_empty());
    }

    #[test]
    fn calibration_drift_trigger_is_strictly_above_threshold() {
        let cfg = EvolutionConfig::default();
        let s = state(NOW - 2 * MS_PER_DAY);
        let at = DriftSnapshot {
            alert: false,
            ece: Some(cfg.ece_threshold),
        };
        assert!(evaluate_triggers(&s, NOW, &at, &cfg).is_empty());
        let above = DriftSnapshot {
            alert: false,
            ece: Some(cfg.ece_threshold + 0.0001),
        };
        assert_eq!(
            evaluate_triggers(&s, NOW, &above, &cfg),
            vec![TriggerReason::CalibrationDrift]
        );
        let missing = DriftSnapshot {
            alert: false,
            ece: None,
        };
        assert!(evaluate_triggers(&s, NOW, &missing, &cfg).is_empty());
    }

    #[test]
    fn cooldown_suppresses_every_trigger() {
        let cfg = EvolutionConfig::default();
        let drift = DriftSnapshot {
            alert: true,
            ece: Some(0.9),
        };
        let mut inside = state(NOW - (cfg.cooldown_hours - 1) * MS_PER_HOUR);
        inside.closed_trades_since_last = 500;
        inside.last_drawdown_pct = 50.0;
        assert!(evaluate_triggers(&inside, NOW, &drift, &cfg).is_empty());

        // 时钟回拨：距上次运行为负，按冷却处理。
        let ahead = state(NOW + MS_PER_HOUR);
        assert!(evaluate_triggers(&ahead, NOW, &drift, &cfg).is_empty());

        // 刚好满冷却时间即放行。
        let mut edge = state(NOW - cfg.cooldown_hours * MS_PER_HOUR);
        edge.closed_trades_since_last = 500;
        edge.last_drawdown_pct = 50.0;
        assert_eq!(
            evaluate_triggers(&edge, NOW, &drift, &cfg),
            vec![
                TriggerReason::ClosedTrades,
                TriggerReason::Drawdown,
                TriggerReason::FeatureDrift,
                TriggerReason::CalibrationDrift
            ]
        );

        // cooldown_hours = 0：没有冷却。
        let none = EvolutionConfig {
            cooldown_hours: 0,
            ..EvolutionConfig::default()
        };
        let mut just_ran = state(NOW);
        just_ran.closed_trades_since_last = 500;
        assert_eq!(
            evaluate_triggers(&just_ran, NOW, &DriftSnapshot::default(), &none),
            vec![TriggerReason::ClosedTrades]
        );
    }

    #[test]
    fn quiet_state_yields_no_reasons() {
        let cfg = EvolutionConfig::default();
        for s in [state(0), state(NOW - 2 * MS_PER_DAY)] {
            assert!(evaluate_triggers(&s, NOW, &DriftSnapshot::default(), &cfg).is_empty());
        }
        let empty = plan_job(&state(0), NOW, &[], &cfg);
        assert!(empty.reasons.is_empty());
        assert_eq!(decide(&empty, None), Decision::NoTrigger);
        assert_eq!(decide(&empty, Some(Ok(()))), Decision::NoTrigger);
        assert_eq!(decide(&empty, Some(Err("拒绝".to_string()))), Decision::NoTrigger);
    }

    #[test]
    fn thresholds_come_from_config() {
        let cfg = EvolutionConfig {
            trades_threshold: 5,
            drawdown_pct: 1.0,
            max_age_days: 1,
            ece_threshold: 0.01,
            cooldown_hours: 1,
            ..EvolutionConfig::default()
        };
        let mut s = state(NOW - 2 * MS_PER_HOUR);
        s.closed_trades_since_last = 5;
        s.last_drawdown_pct = 1.0;
        let drift = DriftSnapshot {
            alert: false,
            ece: Some(0.02),
        };
        assert_eq!(
            evaluate_triggers(&s, NOW, &drift, &cfg),
            vec![
                TriggerReason::ClosedTrades,
                TriggerReason::Drawdown,
                TriggerReason::CalibrationDrift
            ]
        );
        s.last_drawdown_pct = 0.99;
        let at = DriftSnapshot {
            alert: false,
            ece: Some(0.01),
        };
        assert_eq!(
            evaluate_triggers(&s, NOW, &at, &cfg),
            vec![TriggerReason::ClosedTrades]
        );
    }

    #[test]
    fn reasons_are_deduplicated_in_enum_order() {
        let cfg = EvolutionConfig::default();
        let mut s = state(NOW - 10 * MS_PER_DAY);
        s.closed_trades_since_last = 30;
        s.last_drawdown_pct = 5.0;
        let drift = DriftSnapshot {
            alert: true,
            ece: Some(0.5),
        };
        assert_eq!(
            evaluate_triggers(&s, NOW, &drift, &cfg),
            TriggerReason::ALL,
            "全部条件满足时按枚举顺序给出"
        );
        let scrambled = [
            TriggerReason::CalibrationDrift,
            TriggerReason::Drawdown,
            TriggerReason::ClosedTrades,
            TriggerReason::Drawdown,
            TriggerReason::FeatureDrift,
            TriggerReason::VersionAge,
            TriggerReason::ClosedTrades,
        ];
        assert_eq!(plan_job(&s, NOW, &scrambled, &cfg).reasons, TriggerReason::ALL);
        assert_eq!(
            TriggerReason::ALL.map(TriggerReason::as_str),
            [
                "closed_trades",
                "drawdown",
                "version_age",
                "feature_drift",
                "calibration_drift"
            ]
        );
        assert_eq!(
            serde_json::to_string(&TriggerReason::VersionAge).unwrap(),
            "\"version_age\""
        );
    }

    #[test]
    fn train_and_gate_windows_touch_without_overlap() {
        let cfg = EvolutionConfig::default();
        let job = plan_job(&state(NOW), NOW, &[TriggerReason::ClosedTrades], &cfg);
        assert_eq!(job.created_ms, NOW);
        assert_eq!(job.active_version, "1.0.0");
        assert_eq!(job.reasons, vec![TriggerReason::ClosedTrades]);
        assert_eq!(job.train_start_ms, NOW - 820 * MS_PER_DAY);
        assert_eq!(job.train_end_ms, NOW - 90 * MS_PER_DAY);
        assert_eq!(job.gate_start_ms, NOW - 90 * MS_PER_DAY);
        assert_eq!(job.gate_end_ms, NOW);
        assert_eq!(job.train_end_ms, job.gate_start_ms);
        assert!(
            job.train_end_ms <= job.gate_start_ms,
            "训练窗口必须在门禁窗口前结束"
        );
        assert_eq!(job.train_end_ms - job.train_start_ms, 730 * MS_PER_DAY);
        assert_eq!(job.gate_end_ms - job.gate_start_ms, 90 * MS_PER_DAY);
        assert_eq!(job.max_param_step, 0.05);
        assert!(!job.auto_activate);
        assert_eq!(job.id, "evo-20261214T101010Z-1.0.0");
    }

    #[test]
    fn windows_follow_config_and_stay_ordered_when_degenerate() {
        let cfg = EvolutionConfig {
            train_days: 10,
            gate_days: 3,
            max_param_step: 0.02,
            auto_activate: true,
            ..EvolutionConfig::default()
        };
        let job = plan_job(&state(NOW), NOW, &[TriggerReason::Drawdown], &cfg);
        assert_eq!(job.train_start_ms, NOW - 13 * MS_PER_DAY);
        assert_eq!(job.train_end_ms, NOW - 3 * MS_PER_DAY);
        assert_eq!(job.gate_start_ms, NOW - 3 * MS_PER_DAY);
        assert_eq!(job.gate_end_ms, NOW);
        assert_eq!(job.max_param_step, 0.02);
        assert!(job.auto_activate);

        let zero = EvolutionConfig {
            train_days: 0,
            gate_days: 0,
            ..EvolutionConfig::default()
        };
        let empty = plan_job(&state(NOW), NOW, &[TriggerReason::Drawdown], &zero);
        assert_eq!(empty.train_start_ms, NOW);
        assert_eq!(empty.train_end_ms, NOW);
        assert_eq!(empty.gate_start_ms, NOW);
        assert_eq!(empty.gate_end_ms, NOW);

        // 负数天数按 0 处理，不产生倒挂窗口。
        let negative = EvolutionConfig {
            train_days: -5,
            gate_days: -1,
            ..EvolutionConfig::default()
        };
        let clamped = plan_job(&state(NOW), NOW, &[TriggerReason::Drawdown], &negative);
        assert!(clamped.train_start_ms <= clamped.train_end_ms);
        assert!(clamped.train_end_ms <= clamped.gate_start_ms);
        assert!(clamped.gate_start_ms <= clamped.gate_end_ms);
    }

    #[test]
    fn job_id_carries_utc_timestamp_and_active_version() {
        let cfg = EvolutionConfig::default();
        let cases = [
            (0_i64, "evo-19700101T000000Z-1.0.0"),
            (1_797_243_010_000, "evo-20261214T101010Z-1.0.0"),
            (1_709_251_199_000, "evo-20240229T235959Z-1.0.0"),
            (951_782_400_000, "evo-20000229T000000Z-1.0.0"),
            (946_684_799_000, "evo-19991231T235959Z-1.0.0"),
            (-1_000, "evo-19691231T235959Z-1.0.0"),
        ];
        for (now_ms, expected) in cases {
            assert_eq!(plan_job(&state(0), now_ms, &[], &cfg).id, expected);
        }
        let mut blank = state(0);
        blank.active_version = "  ".to_string();
        assert_eq!(plan_job(&blank, NOW, &[], &cfg).id, "evo-20261214T101010Z-none");
    }

    #[test]
    fn decision_matrix_covers_auto_activate_and_verdicts() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let passing = metrics(35, 10.5, 5.5, 1.25);
        let failing = metrics(35, 8.0, 5.5, 1.2);
        let thin_baseline = metrics(9, 10.0, 5.0, 1.2);
        for auto_activate in [false, true] {
            let job = job(auto_activate, &[TriggerReason::ClosedTrades]);
            assert_eq!(job.auto_activate, auto_activate);
            let expected = if auto_activate {
                Decision::Promote
            } else {
                Decision::AwaitApproval
            };
            assert_eq!(decide(&job, gate_verdict(&baseline, &passing)), expected);
            assert_eq!(
                decide(&job, gate_verdict(&baseline, &failing)),
                Decision::Rejected
            );
            assert_eq!(
                decide(&job, gate_verdict(&thin_baseline, &passing)),
                Decision::Skipped
            );
            assert_eq!(decide(&job, None), Decision::Shadow);
        }
    }

    #[test]
    fn skipped_verdict_follows_gate_skip_semantics() {
        let job = job(false, &[TriggerReason::ClosedTrades]);
        let candidate = metrics(35, 10.0, 5.0, 1.2);
        // 基线不足 10 笔：门禁返回跳过语义。
        assert_eq!(
            decide(&job, gate_verdict(&metrics(9, 10.0, 5.0, 1.2), &candidate)),
            Decision::Skipped
        );
        // 基线刚好 10 笔：门禁正常评估。
        assert_eq!(
            decide(
                &job,
                gate_verdict(&metrics(10, 10.0, 5.0, 1.2), &metrics(10, 10.0, 5.0, 1.2))
            ),
            Decision::AwaitApproval
        );
        // 候选不足、交易数腰斩、收益/回撤/Sharpe 恶化：都是拒绝，不是跳过。
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        for worse in [
            metrics(9, 10.0, 5.0, 1.2),
            metrics(19, 10.0, 5.0, 1.2),
            metrics(40, 8.9, 5.0, 1.2),
            metrics(40, 10.0, 6.6, 1.2),
            metrics(40, 10.0, 5.0, 1.1),
        ] {
            assert_eq!(
                decide(&job, gate_verdict(&baseline, &worse)),
                Decision::Rejected
            );
        }
        // 各阈值刚好不触发拒绝。
        assert_eq!(
            decide(&job, gate_verdict(&baseline, &metrics(20, 9.0, 6.5, 1.15))),
            Decision::AwaitApproval
        );
    }

    #[test]
    fn rejected_detail_keeps_gate_error() {
        let baseline = metrics(40, 10.0, 5.0, 1.2);
        let failing = metrics(35, 8.0, 5.5, 1.2);
        let thin_baseline = metrics(9, 10.0, 5.0, 1.2);
        let job = job(false, &[TriggerReason::ClosedTrades]);

        let (decision, detail) = decide_with_detail(&job, gate_verdict(&baseline, &failing));
        assert_eq!(decision, Decision::Rejected);
        assert!(detail.contains("候选收益"), "拒绝原因应保留门禁错误: {detail}");

        let (decision, detail) = decide_with_detail(&job, gate_verdict(&thin_baseline, &failing));
        assert_eq!(decision, Decision::Skipped);
        assert!(detail.contains("跳过"), "跳过原因应保留门禁错误: {detail}");

        assert_eq!(decide(&job, gate_verdict(&baseline, &failing)), Decision::Rejected);
        assert_eq!(decide_with_detail(&job, None).0, Decision::Shadow);
    }

    #[test]
    fn decision_text_is_stable() {
        let pairs = [
            (Decision::NoTrigger, "no_trigger"),
            (Decision::Shadow, "shadow"),
            (Decision::AwaitApproval, "await_approval"),
            (Decision::Promote, "promote"),
            (Decision::Rejected, "rejected"),
            (Decision::Skipped, "skipped"),
        ];
        for (decision, text) in pairs {
            assert_eq!(decision.as_str(), text);
            assert_eq!(
                serde_json::to_string(&decision).unwrap(),
                format!("\"{text}\"")
            );
        }
    }

    #[test]
    fn ensure_tables_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        ensure_tables(&conn).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' \
                 AND name IN ('model_evolution_runs','model_evolution_state')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);
    }

    #[test]
    fn state_round_trips_through_sqlite() {
        let conn = memory_db();
        assert_eq!(load_state(&conn).unwrap(), EvolutionState::default());

        let s = EvolutionState {
            last_run_ms: NOW,
            closed_trades_since_last: 31,
            active_version: "1.0.3".to_string(),
            last_drawdown_pct: 6.25,
            last_drift_alert: true,
            last_ece: Some(0.09),
        };
        save_state(&conn, &s).unwrap();
        assert_eq!(load_state(&conn).unwrap(), s);
        assert_eq!(
            serde_json::from_str::<EvolutionState>(&serde_json::to_string(&s).unwrap()).unwrap(),
            s
        );

        let next = EvolutionState {
            closed_trades_since_last: 0,
            last_ece: None,
            ..s.clone()
        };
        save_state(&conn, &next).unwrap();
        assert_eq!(load_state(&conn).unwrap(), next);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM model_evolution_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1, "状态表只能有一行");
    }

    #[test]
    fn record_run_persists_job_and_resets_counters() {
        let conn = memory_db();
        let mut saved = state(NOW - 3 * MS_PER_DAY);
        saved.active_version = "1.0.2".to_string();
        saved.closed_trades_since_last = 42;
        saved.last_drawdown_pct = 7.5;
        saved.last_drift_alert = true;
        saved.last_ece = Some(0.12);
        save_state(&conn, &saved).unwrap();

        let planned_from = EvolutionState {
            active_version: "1.0.1".to_string(),
            ..saved.clone()
        };
        let job = plan_job(
            &planned_from,
            NOW,
            &[
                TriggerReason::Drawdown,
                TriggerReason::ClosedTrades,
                TriggerReason::Drawdown,
            ],
            &EvolutionConfig::default(),
        );
        record_run(&conn, &job, Decision::AwaitApproval, "门禁通过", Some("1.0.3")).unwrap();

        let row: (
            String,
            i64,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT id, created_ms, active_version, reasons_json, job_json, \
                        decision, detail, candidate_version \
                 FROM model_evolution_runs",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row.0, job.id);
        assert_eq!(row.1, NOW);
        assert_eq!(row.2, "1.0.1");
        assert_eq!(row.3, r#"["closed_trades","drawdown"]"#);
        assert_eq!(serde_json::from_str::<EvolutionJob>(&row.4).unwrap(), job);
        assert_eq!(row.5, "await_approval");
        assert_eq!(row.6, "门禁通过");
        assert_eq!(row.7.as_deref(), Some("1.0.3"));

        let after = load_state(&conn).unwrap();
        assert_eq!(after.closed_trades_since_last, 0);
        assert_eq!(after.last_run_ms, NOW);
        assert_eq!(after.active_version, "1.0.2", "已有 active 版本不被任务覆盖");
        assert_eq!(after.last_drawdown_pct, 7.5);
        assert!(after.last_drift_alert);
        assert_eq!(after.last_ece, Some(0.12));
    }

    #[test]
    fn record_run_seeds_state_row_on_first_run() {
        let conn = memory_db();
        let job = plan_job(
            &state(0),
            NOW,
            &[TriggerReason::ClosedTrades],
            &EvolutionConfig::default(),
        );
        record_run(&conn, &job, Decision::Shadow, "", None).unwrap();
        let after = load_state(&conn).unwrap();
        assert_eq!(after.last_run_ms, NOW);
        assert_eq!(after.closed_trades_since_last, 0);
        assert_eq!(after.active_version, "1.0.0");
        assert_eq!(after.last_ece, None);
        let candidate: Option<String> = conn
            .query_row(
                "SELECT candidate_version FROM model_evolution_runs WHERE id=?1",
                params![job.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(candidate, None);
    }

    #[test]
    fn record_run_refuses_duplicate_id_without_touching_state() {
        let conn = memory_db();
        let cfg = EvolutionConfig::default();
        let first = plan_job(&state(0), NOW, &[TriggerReason::ClosedTrades], &cfg);
        let second = plan_job(&state(0), NOW + 500, &[TriggerReason::ClosedTrades], &cfg);
        assert_eq!(first.id, second.id, "同一秒内的任务 id 相同");
        record_run(&conn, &first, Decision::Shadow, "", None).unwrap();
        let error = record_run(&conn, &second, Decision::Shadow, "", None).unwrap_err();
        assert!(error.contains("记录进化运行失败"), "{error}");
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM model_evolution_runs", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1, "重复 id 不得覆盖已有审计记录");
        assert_eq!(
            load_state(&conn).unwrap().last_run_ms,
            NOW,
            "失败的事务不得改动状态"
        );
    }

    #[test]
    fn persistence_works_through_db_lock() {
        let conn = Connection::open_in_memory().unwrap();
        let db = crate::db::Db {
            path: String::new(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        };
        {
            let guard = db.lock();
            ensure_tables(&guard).unwrap();
            save_state(&guard, &state(NOW)).unwrap();
            let job = plan_job(
                &state(NOW),
                NOW,
                &[TriggerReason::Drawdown],
                &EvolutionConfig::default(),
            );
            record_run(&guard, &job, Decision::Shadow, "候选已生成", None).unwrap();
        }
        let loaded = load_state(&db.lock()).unwrap();
        assert_eq!(loaded.active_version, "1.0.0");
        assert_eq!(loaded.last_run_ms, NOW);
        assert_eq!(loaded.closed_trades_since_last, 0);
    }
}
