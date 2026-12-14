# 信号模型 E+C+D 第一期实现计划

> **面向 AI 代理的工作者：** 必需子技能：使用 executing-plans 逐任务实现此计划。步骤使用复选框（`- [ ]`）语法跟踪进度。

**目标：** 用因果 TCN + 上下文 MLP + 单头三分类模型替换 NQ-QXQY 的手写线性组合器，打通“序列数据 → 标签 → Rust 训练 → weights.json → 门禁 → 上线”链路。

**架构：** K 线序列 `[128 × 7]` 进因果 TCN，当前资金费/OI/点差/截面/regime 进上下文 MLP，拼接后单头输出三分类概率。权重存 `weights.json`，manifest 只存 SHA/格式；回测门禁在构建前读取候选权重。

**技术栈：** Rust 2021、serde/serde_json、rusqlite、现有 backtest/forge/runtime 链路。

**规格：** `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md`

## 执行状态（2026-12-13 代码核查）

下面 13 个任务的复选框没有回填，以本表为准：

| 任务 | 状态 | 证据 |
| --- | --- | --- |
| 1 SDK 权重引用 | 完成 | `nanoquant-model-sdk` 的 `ModelWeightsRef` |
| 2 序列/上下文构建 | 完成 | `seq.rs`（374 行） |
| 3 权重与 TCN 前向 | 完成 | `weights.rs`（798 行）、`tcn.rs`（336 行） |
| 4 模型评估入口 | 完成 | `lib.rs` 的 `evaluate_frame_with_weights` |
| 5 进程加载权重 | 完成 | `main.rs` 的 `--weights-file` |
| 6 数据集与标签 | 完成 | `seq_dataset.rs`（639 行） |
| 7 TCN 训练器 | 完成 | `tcn_train.rs`（1192 行） |
| 8 `ops model-train` | 完成 | `cli.rs`；另有 `model-export`/`model-families`/`model-register` |
| 9 回测加载权重 | 完成 | `RunConfig.model_weights_path` |
| 10 门禁与候选版本 | 完成 | `forge.rs`、`ensure_family_active` |
| 11 运行时加载与校验 | 完成 | `client.rs`、`runtime.rs` |
| 12 备份/恢复 | 完成 | `backup.rs` |
| 13 端到端与文档 | 部分 | 端到端与 T6b 复检结论已写入 `docs/EDGE_VALIDATION_FINAL.md`；`cargo fmt --check` / `clippy -D warnings` 未在本次核查中复验 |

第一期已于 2026-12-12 生产一致性复检后研究退役（spec §11.6、§12.5），
因此本计划的"上线"目标不再成立，代码保留但生产不启用。

## 全局约束

- 仓库 zero-python：训练器和推理都在 Rust 内完成。
- 模型 crate 只允许依赖 `nanoquant-model-sdk`、`serde`、`serde_json`。
- 第一版不含 flow、资金费分位、深度、盘口不平衡、新闻、清算、宏观。
- 序列通道固定 7 个，上下文固定 12 个；`CHANNEL_VERSION = 1`、`CONTEXT_VERSION = 1`。
- 标签常量 `LABEL_STOP_ATR = 1.2`、`LABEL_HORIZON_BARS = 8`，写入权重文件。
- 训练窗口 `[now - 730d, now - 90d]`，门禁窗口 `[now - 90d, now]`，中间留 `H + 1` 根 embargo。
- active 版本带 `weights` 时，heuristic 自动进化必须跳过。
- 没有权重文件时，模型行为与改造前逐位一致。
- 权重缺失/损坏/版本不匹配时 fail-closed。

## 审查重点

1. 输入只有 127 根 bar：应返回无信号，不 panic、不越界。
2. 权重 JSON 维度/版本不匹配：应返回 `ModelError`，不能静默用默认权重。
3. 训练/推理上下文缺失值：应使用训练中位数，不能把 `None` 当 0 直接标准化。
4. 门禁缓存 key 不含权重哈希：不同候选可能复用旧信号，必须避免。
5. 备份恢复后权重丢失：模型应 fail-closed，且备份/恢复测试覆盖。

---

## 任务 1：SDK 增加权重引用

**文件：**
- 修改：`rust/nanoquant-model-sdk/src/lib.rs`
- 测试：`rust/nanoquant-model-sdk/src/lib.rs` 的 `#[cfg(test)]`

- [ ] 新增 `ModelWeightsRef { file, sha256, format }`，`ModelManifest` 增加 `#[serde(default)] pub weights: Option<ModelWeightsRef>`。
- [ ] `ModelManifest::validate()` 校验：文件名无路径分隔符、SHA 为 64 位十六进制、format 非空。
- [ ] 更新所有 `ModelManifest { ... }` 字面量，补 `weights: None`。
- [ ] 测试：旧 manifest JSON（无 `weights`）反序列化为 `None`；非法文件名/SHA 被拒绝。
- [ ] 验证：`cargo test -p nanoquant-model-sdk`。

## 任务 2：序列与上下文构建

**文件：**
- 创建：`rust/models/nq-qxqy/1.0.0/src/seq.rs`
- 修改：`rust/models/nq-qxqy/1.0.0/src/lib.rs`（`pub mod seq;`）
- 测试：`seq.rs` 内联测试

- [ ] 常量：`SEQ_LEN = 128`、`SEQ_CHANNELS = 7`、`CONTEXT_FEATURES = 12`、`CHANNEL_VERSION = 1`、`CONTEXT_VERSION = 1`、`CHANNEL_NAMES`、`CONTEXT_NAMES`。
- [ ] `pub fn sequence_from_bars(bars: &[Bar], interval_ms: i64) -> Option<Vec<[f32; 7]>>`：不足 128 根返回 `None`；只取最后 128 根。
- [ ] `pub fn channel_at(bars: &[Bar], index: usize) -> Option<[f32; 7]>`：实现 7 个通道；volume_z 用过去 72 根。
- [ ] `pub fn context_from_features(symbol: &SymbolFeatures, market: &MarketContext, bars: &[Bar]) -> [f32; 12]`：缺失值填 `f32::NAN`，标准化阶段再用中位数替换。
- [ ] `pub fn regime_one_hot(symbol: &SymbolFeatures, fallback: &str) -> [f32; 3]`：trend_up/range/chaos。
- [ ] 测试：合成 128 根上升 K 线通道有限；127 根返回 `None`；缺失上下文为 NaN；regime one-hot 正确。
- [ ] 验证：`cargo test -p nq-qxqy-1-0-0 seq`。

## 任务 3：权重结构与 TCN 前向

**文件：**
- 创建：`rust/models/nq-qxqy/1.0.0/src/weights.rs`
- 创建：`rust/models/nq-qxqy/1.0.0/src/tcn.rs`
- 修改：`rust/models/nq-qxqy/1.0.0/src/lib.rs`
- 测试：两个模块内联测试

- [ ] `Weights` 结构包含 `format/channel_version/context_version/interval_ms/seq_len/seq_channels/context_features/label/norm/encoder/context_mlp/head/heads/gate/temperature/threshold`。
- [ ] `Weights::from_json(&str)`、`Weights::load(&Path)`；`validate()` 检查维度、版本、有限值、threshold/temperature 范围。
- [ ] `tcn::normalize_seq`、`normalize_context`：缺失用 `norm.context_median` 替换，标准化后截断 ±5。
- [ ] `tcn::encoder_forward(seq, encoder) -> Vec<f32>`：因果 Conv1d + ReLU + 残差 + mean/last 池化，输出 64 维。
- [ ] `tcn::mlp_forward`、`tcn::head_forward`、`tcn::softmax_with_temperature`。
- [ ] 测试：固定权重 + 固定输入概率可复现；softmax 和为 1；维度错误/NaN 被拒绝；128 步因果性（改未来 bar 不影响过去输出）。
- [ ] 验证：`cargo test -p nq-qxqy-1-0-0 tcn`。

## 任务 4：模型评估入口

**文件：**
- 修改：`rust/models/nq-qxqy/1.0.0/src/lib.rs`
- 测试：`lib.rs` 内联测试

- [ ] 新增 `pub fn evaluate_frame_with_weights(frame, params, weights: Option<&Weights>) -> Result<SignalBatch, ModelError>`。
- [ ] `None` 直接走 `evaluate_frame_with_params`，保证旧行为逐位一致。
- [ ] `Some` 时：校验 `weights.interval_ms` 与 K 线推断周期一致；每个标的构建序列/上下文、前向、三分类、阈值、止损/edge/horizon。
- [ ] `factor_scores` 保留 8 因子，追加 `seq.p_up/p_down/p_flat`、`seq.channel_version`。
- [ ] 不足 128 根、上下文核心缺失、概率非有限 → 跳过或返回错误，按规格 fail-closed。
- [ ] 测试：合成上升序列在固定权重下产出 long；无权重时与旧入口输出相同；interval 不匹配返回错误。
- [ ] 验证：`cargo test -p nq-qxqy-1-0-0`。

## 任务 5：模型进程加载权重文件

**文件：**
- 修改：`rust/models/nq-qxqy/1.0.0/src/main.rs`
- 测试：手工/契约测试

- [ ] 解析 `--weights-file <path>`；存在但加载失败时输出结构化 `ModelError` 并退出。
- [ ] 调用 `evaluate_frame_with_weights`；无参数时用 `None`。
- [ ] 验证：`cargo build -p nq-qxqy-1-0-0 --release`；用临时权重文件启动 `--serve`，发送空帧不崩溃。

## 任务 6：训练数据集与标签

**文件：**
- 创建：`rust/nanoquant/src/signal_model/seq_dataset.rs`
- 修改：`rust/nanoquant/src/signal_model/mod.rs`
- 测试：`seq_dataset.rs` 内联测试

- [ ] `pub struct SampleIndex { symbol: usize, end: usize }`、`pub struct SeqDataset { symbols, seq: Vec<Vec<[f32;7]>>, context: Vec<Vec<[f32;12]>>, labels: Vec<u8>, indices: Vec<SampleIndex> }`。
- [ ] `pub fn build(dataset: &Dataset, config: &RunConfig, start_ts, end_ts) -> Result<SeqDataset, String>`：按标的分块算通道/上下文，不展开全部窗口。
- [ ] `pub fn label_at(bars: &[Bar], index, stop_atr, horizon) -> Option<u8>`：下一根开盘入场、同根双触为 flat、超时 flat。
- [ ] `pub fn class_balance`、`missing_rate` 报告。
- [ ] 测试：四类标签（先上后下/先下后上/同根双触/超时）；不足 128 根不生成样本；上下文缺失率统计正确。
- [ ] 验证：`cargo test seq_dataset`。

## 任务 7：TCN 训练器

**文件：**
- 创建：`rust/nanoquant/src/signal_model/tcn_train.rs`
- 测试：`tcn_train.rs` 内联测试

- [ ] `TrainTcn` 结构：conv_in、残差块、context MLP、head 的可训练参数。
- [ ] `forward` 复用/对齐 `nq_qxqy::tcn` 的推理前向。
- [ ] `backward` 实现 Conv1d/ReLU/残差/池化/Linear/softmax CE 梯度。
- [ ] `Adam` 优化器；固定种子；早停。
- [ ] 数值梯度校验：随机小网络，解析梯度 vs 有限差分，相对误差 < 1e-4。
- [ ] 测试：训练 200 步后损失下降；导出的 `Weights` 可被模型加载并前向。
- [ ] 验证：`cargo test tcn_train`。

## 任务 8：`ops model-train`

**文件：**
- 修改：`rust/nanoquant/src/cli.rs`
- 创建：`rust/nanoquant/src/signal_model/seq_train.rs`
- 修改：`rust/nanoquant/src/signal_model/mod.rs`

- [ ] `ops model-train --audit`：输出数据覆盖/样本数/类别分布/缺失率，不训练。
- [ ] `ops model-train --stage 1 --timeframe 4h --days 730 --dry-run`：训练单头，写 `weights.json` + `report.json`，不注册版本。
- [ ] `ops model-train --stage 1 --register`：训练 → 候选准入 → 门禁 → 构建 → 契约 → 激活。
- [ ] 训练报告写入 `engine_events`。
- [ ] 验证：临时库上 `--audit` 和 `--dry-run` 可运行；`--register` 在测试库完成端到端。

## 任务 9：回测加载权重

**文件：**
- 修改：`rust/nanoquant/src/backtest/mod.rs`
- 修改：`rust/nanoquant/src/backtest/strategy.rs`
- 测试：`strategy.rs` 内联测试

- [ ] `RunConfig` 增加 `#[serde(default)] pub model_weights_path: Option<String>`。
- [ ] `strategy.rs` 增加权重缓存（path + 修改时间/长度），调用 `evaluate_frame_with_weights`。
- [ ] `signal_cache` key 加入权重文件哈希。
- [ ] 测试：无权重时旧输出不变；有候选权重时输出变化且缓存不串味。
- [ ] 验证：`cargo test backtest::strategy`。

## 任务 10：门禁与候选版本

**文件：**
- 修改：`rust/nanoquant/src/signal_model/forge.rs`
- 修改：`rust/nanoquant/src/signal_model/learn.rs` / `policy.rs`
- 测试：`forge.rs` 内联测试

- [ ] `run_candidate_gate` 支持 baseline/candidate 权重路径；门禁窗口 90 天；`EntryMode::Model`。
- [ ] `contract_check` 增加可选权重路径。
- [ ] 候选版本构建后把 `weights.json` 复制到版本目录；manifest 写 `ModelWeightsRef`。
- [ ] active 带权重时 `generate_and_activate` 拒绝 heuristic；`maybe_generate_model` 跳过。
- [ ] 测试：候选/基线同窗口；训练/门禁不重叠；悬空权重被拒绝。
- [ ] 验证：`cargo test signal_model::forge`。

## 任务 11：运行时加载与校验

**文件：**
- 修改：`rust/nanoquant/src/signal_model/client.rs`
- 修改：`rust/nanoquant/src/runtime.rs`
- 测试：client/runtime 内联测试

- [ ] `ModelClient::spawn` 增加 `weights_path: Option<PathBuf>`，传 `--weights-file`。
- [ ] runtime 从 `version.binary_path` 推导版本目录，校验 `weights.json` SHA；不匹配 fail-closed。
- [ ] 99 次失败回滚逻辑保持不变。
- [ ] 测试：无权重旧版本可启动；权重 SHA 错误返回错误。
- [ ] 验证：`cargo test signal_model::client`。

## 任务 12：备份/恢复权重

**文件：**
- 修改：`rust/nanoquant/src/backup.rs`
- 测试：`backup.rs` 内联测试

- [ ] 备份清单包含 `data/models/nq-qxqy/**/weights.json` 和 `manifest.json`。
- [ ] 恢复时写回版本目录并校验 SHA。
- [ ] 测试：备份 → 恢复到临时目录 → 文件存在且 SHA 一致。
- [ ] 验证：`cargo test backup`。

## 任务 13：端到端与文档

- [ ] 临时库生成合成 K 线，跑 `ops model-train --stage 1 --dry-run`。
- [ ] 用候选权重跑 `EntryMode::Model` 回测，验证无未来数据、无 panic。
- [ ] 更新 `docs/STRATEGY.md` 第十二节。
- [ ] 运行 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`。
- [ ] 汇总训练报告、门禁结果、已知限制。

## 执行顺序

1 → 2 → 3 → 4 → 5 → 6 → 7 → 8 → 9 → 10 → 11 → 12 → 13。

任务 1–5 可在不接数据库的情况下完成；任务 6–8 依赖历史数据；任务 9–12 依赖任务 3/4 的权重格式。
