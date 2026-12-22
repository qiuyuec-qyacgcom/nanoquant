# NQ-Godkiller 评分机制改进任务清单

> 交接文档：交给实现 AI 执行。按任务顺序 A → B → C → D 实施（A 的数据结论决定 B/C 的细节取舍）。
> 文档基于 2026-12-22 的代码状态（main 分支，HEAD 至少包含提交 `b2c9821`、`29ff1dd`、`b80548b`）编写，行号可能有少量偏移，以符号搜索为准。

---

## 0. 项目上下文（实现者必读）

### 0.1 系统结构

- `rust/nanoquant`：主服务（axum HTTP + 引擎循环）。每轮（`cycle_interval_sec=300`）对标的池（当前 13 个标的）拉 1h/4h/15m/30m K 线，调用信号模型，候选经 AI 复核（`review_mode=gate`，fail-closed）后开仓。
- `rust/models/nq-godkiller/1.0.0`：信号模型 crate（策略即数据）。8 条策略（BBRSI/XSR/LS/SOR/LQ/NM/OI24/PZ）以 JSON 描述，DSL 出票，加权共识投票。
- `rust/nanoquant-model-sdk`：模型↔宿主协议（`FeatureFrame`、`SignalBatch`、`TradeIntent`）。
- `frontend`：Vue 后台，不涉及本任务（除非任务 C 需要展示字段，可不动）。

### 0.2 评分链路（本任务的对象）

```
每轮: StrategyRegistry::load(strategies/)      ← runtime.rs model_signals()（~8000 行附近）
      ↓ 每标的并行评估 8 条策略 → StrategyAnalysis(voted/no_signal/filter_failed/direction_blocked/regime_blocked/news_veto)
      ↓ inference::infer(analyses, min_confidence, min_edge_pct, min_analysis_coverage, scale, …)
        confidence = |多票和 − 空票和| / Σ(全部策略权重×状态权重) × inference_scale
        coverage   = 已投票权重 / Σ(全部策略权重×状态权重)
        edge_pct   = confidence × 50        ← 纯线性缩放（伪边际，任务 B 对象）
      ↓ 闸门: confidence ≥ min_confidence 且 coverage ≥ min_analysis_coverage（edge 门槛恒不生效）
      ↓ 过线 → TradeIntent(consensus_confidence_x50 = confidence×50) → ReviewPacket → 主服务 AI 复核
      ↓ 平仓/AI 否决 → 反馈 JSONL → GodkillerModel.ingest_feedback → 动态权重/神经 scale 调整
```

### 0.3 关键文件与符号

| 位置 | 内容 |
|---|---|
| `rust/models/nq-godkiller/1.0.0/src/inference.rs` | 评分核心 `infer()`、`status_weight()`、全部单元测试 |
| `rust/models/nq-godkiller/1.0.0/src/engine.rs` | `EngineConfig`（含 `from_manifest_file`）、`evaluate_symbol`（~395-465 行：infer 调用与神经覆盖）、`intent`（~495 行起，550 行附近 `consensus_confidence_x50: decision.confidence * 50.0`） |
| `rust/models/nq-godkiller/1.0.0/manifest.json` | `parameters`: `min_confidence: 0.12` / `min_edge_pct: 5.0` / `min_analysis_coverage: 0.1`（每轮经 `EngineConfig::from_manifest_file` 读取，改文件即时生效） |
| `rust/models/nq-godkiller/1.0.0/src/feedback.rs` | `on_review_rejection`（~397 行，AI 否决惩罚入口）、`ReviewFeedback`（~124 行）、`on_close` 平仓反馈 |
| `rust/models/nq-godkiller/1.0.0/src/review.rs` | `ReviewPacket` 结构（strategy_score / strategy_confidence / votes / analyses / neural_* 等） |
| `rust/nanoquant/src/signal_model/mod.rs` | `engine_config()`（manifest 驱动闸门）、`model_dir()`、`unvalidated_strategies()` |
| `rust/nanoquant/src/runtime.rs` | `model_signals()`（模型调用与 GodkillerModel 组装，`EngineConfig` 来自 manifest）；`signal_reason` 生成（含 `edge_pct=` 字样） |
| `rust/nanoquant/src/engine.rs` | `/engine/model-status` 端点（`thresholds_json()` 暴露生效阈值）；`trades` 表 DDL（含 `signal_score REAL` 列） |
| `rust/nanoquant/src/ai_review.rs` | AI 复核调用、复核包到 prompt 的组装、`append_feedback_json`（AI 否决/平仓反馈落盘，16MB 轮转） |
| `rust/nanoquant/src/cli.rs` / `ops_tools.rs` | 运维 CLI 子命令模式（新增只读统计命令参照 `model-status`/`p99-bench` 的写法） |
| `rust/nanoquant-model-sdk/src/lib.rs` | `TradeIntent.consensus_confidence_x50`（协议字段，~482 行） |

### 0.4 线上实测数据（2026-12-21/22，live，13 标的）

- 每轮 `signal_count=13`，`review_packet_count≈2`（阈值放宽到 0.12/0.05% 前的数据）。
- 最近 74 条信号 100% rejected：~75% AI 复核否决、~20% 资金费率否决（已放宽 `funding_veto_%=15`）、4% 波动率。
- 被复核候选的 confidence 分布 0.19–0.31，coverage 0.27–0.44（即 4 策略常态 1–2 条出票）。
- AI：deepseek-v4.1-flash，30 天失败率 3.3%、P95 34.7s、budget 45s；`review_concurrency=8`、`max_calls_per_hour=3000`。
- 权益 9 USDT，`max_positions=1`；trades 表有历史平仓记录（含 `signal_score`、`pnl`、`mode`、`side`）。
- 神经覆盖：仅 short 方向、跨专家信任门（混合阈值 0.56，当前模型 ≥0.58、旧模型 ≥0.50）才生效（有完整验证报告 `reports/neural_validation.json`）。

---

## 1. 已确认的问题（评分机制审查结论）

- **P1 confidence 语义未校准**：confidence = 共识净占比，不是概率；AI 提示词把它当"置信度"解读（拒绝理由大量出现"置信仅 0.31"），与神经层的校准置信（temperature 缩放）语义不一致。
- **P2 edge_pct 是伪边际**：`confidence × 50` 不含手续费/滑点/波动；其门槛 `min_edge_pct`（0.05% ⟺ conf≥0.10 < min_confidence 0.12）**恒不生效**，属冗余旋钮；复核包/日志把 `consensus_confidence_x50=15.4` 展示给 AI，像真实期望边际，有误导性。
- **P3 非投票者稀释**：no_signal 与投票者同权重进分母（设计如此，"宁缺毋滥"），8 策略后单票强标的 conf≈0.10 会难过线——是否调整需任务 A 的数据支撑，**不要未经验证就改分母权重**。
- **P4 反馈 scale 乘在 confidence 上**（`inference_scale`/by_family/by_regime，clamp 0.5–1.5）：亏损→降 scale→候选全面变少→反馈更稀疏，存在单调自我收缩倾向。当前 0.985 无碍，暂不处理，仅在任务 A 报告中记录观察。
- **P5 AI 否决反馈信号有偏**：低置信候选被 AI 否决也扣策略动态权重/神经 scale，等于惩罚"量化层本不该放行的弱信号"。

---

## 2. 任务列表

### 任务 A（先行）：conf 分桶胜率校准报告（只读分析）

**目标**：用真实平仓数据验证 confidence 是否与胜率单调，为 B/C/D 提供依据。

**改动**：
1. 在 `rust/nanoquant/src/cli.rs` + `ops_tools.rs` 新增只读子命令 `score-report`（参照现有 `model-status` 子命令的模式）：
   - SQL：`SELECT signal_score, pnl, side, mode FROM trades WHERE signal_score IS NOT NULL AND mode = ?1`
   - 分桶：`[0,0.05) [0.05,0.10) [0.10,0.15) [0.15,0.20) [0.20,0.25) [0.25,0.30) [0.30,0.35) [0.35,1.0]`
   - 每桶输出：样本数 n、胜率（pnl>0 占比）、平均 pnl、累计 pnl；n<20 的桶标注 `样本不足`。
   - 同时按 `side`（long/short）分别出一张表。
2. 生成报告写入 `docs/reports/scoring_calibration.md`：数据表 + 结论（conf 是否单调、哪些分桶样本足够、对 B/C/D 的建议），并注明数据截止时间与样本总量。

**验收**：
- `cargo test --locked`（nanoquant）通过；`ops score-report --mode live` 本地可跑通（对 `data/nanoquant.db` 或现有测试库）。
- 报告存在且结论明确；样本不足的分桶如实标注，不允许编造结论。

**注意**：纯只读，不改任何运行时行为；样本量小（约 174 笔）时要如实写"统计效力不足"。

### 任务 B：edge_pct 伪边际语义清理

**目标**：消除"伪期望边际"语义；门槛只保留 confidence 一道。

**改动**：
1. `inference.rs`：删除 `min_edge_pct` 参数与 edge 门槛逻辑（`edge_pct = confidence×50` 字段可保留在 `InferenceResult` 仅作诊断输出，字段注释必须写明"共识线性缩放，非期望边际"）；同步更新 `infer()` 的调用方（`engine.rs` evaluate_symbol）与单元测试（测试里 min_edge_pct 实参删除）。
2. `EngineConfig`：删除 `min_edge_pct` 字段；`from_manifest_file` 相应不再读取（manifest 里多余键会被自然忽略）；`rust/nanoquant/src/engine.rs` 的 `thresholds_json()` 移除 `min_edge_pct`。
3. `manifest.json`：删除 `min_edge_pct` 键。
4. 展示清理（逐一定位并处理）：
   - `engine.rs` `intent()` 的 `consensus_confidence_x50: decision.confidence * 50.0`；
   - `runtime.rs` `signal_reason` 中的 `edge_pct=` 字样；
   - SDK `TradeIntent.consensus_confidence_x50` 字段**保留**（协议兼容），字段文档改为"共识线性缩放值，非期望边际"，并确认主服务无任何决策逻辑消费它（若有，一并摘除）。
5. 复核包/AI 提示词：确认没有把该数值以"期望边际"名义喂给 AI；若有，删除。

**验收**：
- `cargo test --locked`（nq-godkiller + nanoquant）全过；两个 crate `cargo fmt`/`clippy -D warnings` 干净。
- 全仓 grep `consensus_confidence_x50` 仅剩 SDK 协议字段定义与模型 intent 赋值（带明确注释），无任何门槛/决策/AI 语义消费。
- `/engine/model-status` 的 `thresholds` 只含 `min_confidence`、`min_analysis_coverage`。

### 任务 C：复核包注入历史校准胜率

**目标**：给 AI 一个有语义锚的数字——"历史同 confidence 分桶的实际胜率与样本数"，替代对裸 confidence 的错误解读。

**改动**：
1. 主服务 `ai_review.rs` 组装复核包时（或 ReviewPacket 的宿主侧上下文）增加 `calibration` 块：
   - SQL 聚合：`SELECT COUNT(*), SUM(CASE WHEN pnl>0 THEN 1 ELSE 0 END), AVG(pnl) FROM trades WHERE mode=?1 AND side=?2 AND signal_score BETWEEN ?3 AND ?4`（分桶宽 0.05，以当前候选 confidence 为中心；side 与候选方向对应 long/short）。
   - 输出 `{bucket_low, bucket_high, n, win_rate, avg_pnl, sufficient}`，`sufficient = n >= 20`。
   - 每次复核现算即可（SQL 很轻）；如担心热点，可加 60s 进程内缓存。
2. AI 提示词增加一句固定说明（不动 prompt 主体）：例如"quant.calibration 为历史同分数段的实盘胜率与样本数，n<20 时统计效力不足仅供参考；quant.confidence 是策略共识净占比、非概率"。注意复核包是 JSON 注入，字段命名与现有 `quant.*` 风格一致。
3. 复核缓存键不需要包含 calibration（分桶粒度粗，命中即可）。

**验收**：
- 单元测试：分桶 SQL 聚合函数（构造内存库插入样本，断言 n/win_rate/avg_pnl/sufficient）。
- 集成路径：复核包 JSON 能看到 `calibration`；AI 日志（`ai/logs`）中的请求体包含该字段。
- 现有 AI 复核测试全部通过；prompt 变更不破坏 `prompt_profile`（full/瘦身共用 prompt 文本的约定）。

**注意**：若任务 A 结论显示 confidence 与胜率**不单调**，本任务的措辞要改为"分桶参考数据"，且在报告与代码注释中如实说明；不允许为了让数字好看而调整分桶边界。

### 任务 D：AI 否决反馈条件化（高置信否决才扣分）

**目标**：消除 P5 反馈偏置——只有量化层有把握的候选被 AI 否决时才惩罚策略权重/神经 scale。

**改动**：
1. `manifest.json` 新增参数 `ai_veto_penalty_min_confidence`（建议 `0.18`），`EngineConfig::from_manifest_file` 读取（clamp 0.0–1.0），新增字段带 serde default（默认 0.0 = 保持现状，向后兼容）。
2. `feedback.rs` `on_review_rejection`：当被否决候选的 `strategy_confidence < ai_veto_penalty_min_confidence` 时，记录 `ReviewFeedback`（留痕）但**不调整** dynamic_weights 与 neural_scale（提前 return，注释说明原因：低置信否决属于量化粗筛预期内的拒绝，惩罚信号有偏）。
3. 调用链确认：`on_review_rejection` 的调用方（`model.rs` ingest 路径）能把该阈值传进来（从 EngineConfig 取）。

**验收**：
- 单元测试两个分支：高置信否决 → 权重/scale 变化；低置信否决 → 反馈留痕但权重/scale 不变。
- `cargo test --locked`（nq-godkiller + nanoquant）全过；fmt/clippy 干净。
- `docs/STRATEGY.md` 的反馈段落更新一句（低置信 AI 否决不参与惩罚）。

### 任务 E（可选，A 结论良好时才做）：confidence 校准层

- 用 trades 历史拟合 conf→校准胜率的分桶映射（分桶查表即可，不必上 isotonic/Platt），存入模型 state，复核包同时给 `consensus_confidence` 与 `calibrated_win_rate`。
- 仅当任务 A 显示分桶胜率单调且样本充分时实施；实施前在任务文档追加一节设计说明再动代码。

---

## 3. 全局约束（每项任务都必须遵守）

1. **测试门槛**：`cargo test --locked`（nq-godkiller 当前 42+、nanoquant 当前 763+ 全绿）；`cargo fmt -p nanoquant -- --check`、模型 crate `cargo fmt --all --check`；`cargo clippy --all-targets -- -D warnings` 无警告。前端除非任务 C 明确需要，否则不动。
2. **禁止改动**：
   - 神经层验证结论：`neural_min_confidence=0.56`、`primary_min_short=0.58`、`secondary_min_short=0.50`、`neural_allowed_directions=["short"]`、`nq_godkiller_sor.json` 权重；
   - AI 复核 gate 模式的 fail-closed 语义；
   - manifest 驱动机制本身（`from_manifest_file`）；
   - 线上服务器（只改仓库；部署由人工执行 `scripts/deploy_artifact.sh`）；
   - `feedback` 游标/16MB 轮转等既有反馈基础设施。
3. **构建环境（Windows 本机）**：MSVC 在 `C:\BuildTools`，Windows SDK 头/库在 `D:\nq-temp\sdkcpp`、`D:\nq-temp\sdkcpp_x64`。编译 nanoquant 前需设置：

   ```bash
   export PATH="/c/BuildTools/VC/Tools/MSVC/14.44.35207/bin/Hostx64/x64:/c/Users/Administrator/.cargo/bin:/c/Program Files/nodejs:$PATH"
   export INCLUDE='C:\BuildTools\VC\Tools\MSVC\14.44.35207\include;D:\nq-temp\sdkcpp\c\Include\10.0.26100.0\ucrt;D:\nq-temp\sdkcpp\c\Include\10.0.26100.0\shared;D:\nq-temp\sdkcpp\c\Include\10.0.26100.0\um;D:\nq-temp\sdkcpp\c\Include\10.0.26100.0\winrt;D:\nq-temp\sdkcpp\c\Include\10.0.26100.0\cppwinrt'
   export LIB='D:\nq-temp\sdkcpp_x64\c\um\x64;D:\nq-temp\sdkcpp_x64\c\ucrt\x64;C:\BuildTools\VC\Tools\MSVC\14.44.35207\lib\x64'
   export CARGO_TARGET_DIR=D:/nq-target
   ```

4. **提交规范**：每个任务一次独立提交，`[feat]`/`[fix]` 前缀 + 中文说明；`git add -A && git commit && git push origin main`；提交后 `git status --short` 必须为空；禁止 amend/force push；禁止删除 `.codebuddy` 目录。
5. **行为边界**：任务 B/C/D 都不改变"谁开仓"的判定方向——它们只清理语义、增加信息、修正反馈偏置。如果实现中发现某改动会实质改变开仓频率（例如 B 删除门槛后测试基线变化），在提交说明与本文档追加的"实施记录"一节中如实写明。

## 4. 整体验收清单

- [x] `docs/reports/scoring_calibration.md` 存在，结论明确、样本不足处如实标注
- [x] 全仓无 `consensus_confidence_x50` 被用于门槛/决策/AI 语义（仅协议字段保留）
- [x] `/engine/model-status` 的 `thresholds` 只含 `min_confidence`、`min_analysis_coverage`
- [x] 复核包含 `calibration` 块，AI 提示词含语义说明
- [x] `ai_veto_penalty_min_confidence` 生效且低置信否决不再惩罚
- [x] 两个 Rust crate 测试/fmt/clippy 全绿；`git status` 干净；已推送 main
- [x] 本文档末尾追加"实施记录"（每个任务：实际改动点、测试结果、与计划的偏差）

## 5. 实施记录

### 任务 A（提交 `2fc917b`）

- 实际改动：新增 `rust/nanoquant/src/score_calibration.rs`（固定 0.05 分桶、`pnl > 0` 胜率、`n >= 20` 统计效力门槛、越界样本单独计数）；`cli.rs`/`ops_tools.rs` 新增只读子命令 `score-report`（总表 + long/short 分表 + JSON 输出）；报告写入 `docs/reports/scoring_calibration.md`。
- 测试结果：`cargo test --locked`（nanoquant）通过；报告明确标注本地库 `data/nanoquant.db` 的 `trades` 中符合条件样本为 **0**，无法判断 confidence 与胜率的单调性，未编造结论。
- 与计划的偏差：交接文档 §0.4 的约 174 笔历史平仓在线上服务器，本机库无这些样本；因此任务 E 的前置条件（分桶胜率单调且样本充分）不成立，**任务 E 未实施**。

### 任务 B（提交 `f8c3f92`）

- 实际改动：`inference.rs` 删除 `min_edge_pct` 参数与 edge 门槛，诊断字段改为 `consensus_confidence_x50` 并注明"共识线性缩放，非期望边际"；`EngineConfig` 删除 `min_edge_pct`，`manifest.json` 删除该键，`thresholds_json()` 只保留 `min_confidence`/`min_analysis_coverage`；SDK `TradeIntent.consensus_confidence_x50` 保留为协议兼容字段并改写文档，主服务不再据此伪造期望收益；`signal_reason` 改输出 `consensus_x50=`。
- 额外清理：败率特征键 `consensus_confidence_x50` 迁移为 `consensus_confidence_x50`（旧键进黑名单并按别名读取），移除建立在伪边际前提上的 S2 种子。
- 行为边界：旧 edge 门槛在 `min_confidence=0.12` 下恒不生效（0.05% ⟺ conf≥0.10），删除后开仓判定方向不变。
- 测试结果：nq-godkiller 43、nanoquant 773、SDK 22 测试全过；fmt/clippy `-D warnings` 干净。

### 任务 C（本次提交）

- 实际改动：`ReviewPacket` 新增 `calibration: Option<Value>`（`#[serde(default)]`，未注入时为 null）；主服务 `ai_review.rs` 组装复核包后按当前 mode、候选方向、`strategy_confidence` 查询 `score_calibration::calibration_for` 并注入 `quant.calibration`（`bucket_low`/`bucket_high`/`n`/`wins`/`win_rate`/`avg_pnl`/`sufficient`，confidence 越界时返回带 `note` 的空桶）；`ReviewPacket::prompt()` 增加固定语义说明（confidence 是共识净占比非概率、calibration 是分桶参考数据、n<20 统计效力不足），full/slim 共用同一 prompt 文本；复核缓存键未改。
- 测试结果：模型侧 `review_packet` 测试断言未注入为 null、注入后可读且 prompt 含语义说明；主服务新增分桶 SQL 聚合单测与复核请求集成测试（捕获真实出站请求体，断言 `calibration` 块与语义说明出现在 user 消息中，且 `godkiller_review` 调用正常写入 `ai_call_logs`）。
- 与计划的偏差：因任务 A 本地样本为 0、无法证明单调，措辞统一为"分桶参考数据"而非"校准胜率"；未加 60s 缓存（单次 SQL 很轻）。另发现 `/ai/logs` 数据源 `ai_call_logs` 只存响应 `raw_text`、不存请求体，故请求体校验在传输层单测完成，同时复核反馈 JSONL 会持久化含 `calibration` 的 packet。

### 任务 D（本次提交）

- 实际改动：`manifest.json` 新增 `ai_veto_penalty_min_confidence: 0.18`；`EngineConfig` 新增同名字段（`#[serde(default)]`，默认 0.0 保持旧行为，`from_manifest_file` 读取并 clamp 到 0–1）；`feedback.rs` 的 `on_review_rejection` 从 `packet.strategy_confidence` 读取候选置信度，低于阈值时只把 `ReviewFeedback` 写入 `state.review_feedback` 留痕并返回带说明的 `Reflection`，不调整 `dynamic_weights`、`inference_scale`、`neural_scale` 与策略统计；调用链（`ingest_feedback` / `accept_ai_review`）通过 `engine.config` 取得阈值，无需改签名；`docs/STRATEGY.md` 反馈段落补充说明（同时修正其中残留的 `min_edge_pct`/`consensus_confidence_x50` 旧描述）。
- 测试结果：`engine_config_reads_manifest_parameters` 覆盖新参数读取、缺失默认 0.0、越界 clamp；新增高置信否决（权重与 inference scale 下降）与低置信否决（留痕但权重/scale/统计不变）两分支测试；原有神经反馈测试在默认阈值 0.0 下保持通过。
- 与计划的偏差：无。生产 manifest 阈值 0.18 生效后，低置信（<0.18）AI 否决不再惩罚，高置信否决行为不变。

### 后续审查修正

- 修正 `score_calibration::calibration_for` 最后一个分桶的右端闭合：`signal_score == 1.0` 现在与 `bucket_index`/`aggregate` 一样归入 `[0.35, 1.0]`，并补充对应单测。
- 清理 `manifest.json` 中没有任何代码读取的 `review_same_direction_only` / `review_summary_chars` 遗留键。
- 同步 `docs/RUNBOOK.md`、`rust/models/nq-godkiller/1.0.0/README.md`、`docs/NQ_GODKILLER_TASK_LIST.md` 中残留的 `consensus_confidence_x50`、旧策略数量与旧测试计数描述。
