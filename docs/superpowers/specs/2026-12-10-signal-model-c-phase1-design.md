# 信号模型 C 阶段设计：可训练单模型

> 已被 `2026-12-10-signal-model-e-c-d-design.md` 取代。本文件仅保留为 C-only 方案的讨论记录，不再作为实施依据。

- 日期：2026-12-10
- 状态：已废弃
- 范围：C 阶段第一期；D 阶段（专家混合）只定演进方向，不在本期实现
- 相关代码：`rust/models/nq-qxqy/1.0.0/`、`rust/nanoquant/src/signal_model/`、`rust/nanoquant/src/backtest/`

## 1. 意图

当前 NQ-QXQY 不是训练出来的模型，而是一组手写打分规则：

- 8 个因子由手写公式计算，输出 -1~1 分；
- `meta.rs` 用 3 个 regime × 8 个权重做线性加权，再叠加覆盖率、冲突惩罚和固定阈值；
- `learn.rs` 的“在线学习”只是按最近平仓盈亏对权重做 ±5% 的指数微调，属于启发式；
- 16 条入场策略在 runtime 的 `entry_strategies.rs`，与模型并行竞争，不在模型内部。

本期的目标是把 NQ-QXQY 内部的方向判断换成一个真正从历史数据训练出来的小模型（单隐层 MLP），并保留现有模型进程、版本注册、回测门禁、自动激活与回滚链路。第二期再按策略族拆成多个小模型加门控，演进到 D。

## 2. 目标、非目标、反目标

### 目标

1. 用历史 K 线生成 triple-barrier 标签，训练一个单隐层 MLP，输出 `P(up)`、`P(down)`、`P(flat)`。
2. 模型推理与训练使用同一份特征代码，保证回测、线上、训练三处口径一致。
3. 训练结果以参数形式写入模型 manifest，走现有 candidate → 构建 → 契约测试 → 回测门禁 → 激活流程。
4. 候选模型在完全样本外的门禁窗口上通过现有门禁，才允许上线。
5. 默认参数（没有 MLP 权重）下，模型输出与改造前逐位一致。
6. 保留每笔信号的因子归因，新增 MLP 概率字段，便于审计。

### 非目标

- 本期不把 16 条 runtime 策略搬进模型；它们继续作为并行候选。
- 本期不把新闻、清算、宏观、盘口大墙等事件型输入纳入模型。
- 本期不引入 Python、ONNX、PyTorch 或任何模型运行时依赖。
- 本期不做生产环境在线梯度更新；只做离线训练、候选版本、门禁上线。

### 反目标

- 任何标签使用超过持有窗口的未来数据，或门禁窗口与训练窗口重叠。
- 模型绕过硬风控、仓位上限、日亏熔断；这些仍由 runtime 统一执行。
- 模型不可用时放行开仓；继续 fail-closed。
- 为了“模型化”而把不可解释的黑箱直接接进执行链路，导致无法审计。

## 3. 现状与约束

### 3.1 门禁在构建前运行

`forge.rs` 的 `generate_and_activate` 先用参数跑回测门禁，再构建新版本。回测的 `backtest/strategy.rs` 只支持 `nq-qxqy-1.0.0`，并且通过进程内的 `nq_qxqy::evaluate_frame_with_params` 评估。

**结论：候选权重必须能通过 `MetaParams`（即 `BTreeMap<String, f64>`）表达，不能只编译进 `weights.rs`。** 否则门禁必须先构建候选二进制，再想办法在回测里加载任意模型代码，代价远大于收益。因此本设计把“权重文件”放在 manifest 参数/版本目录的 `params.json` 里，`weights.rs` 只作为 D 阶段结构代码的载体，不承载第一期权重。

### 3.2 模型构建依赖白名单

`forge.rs` 只允许模型依赖 `nanoquant-model-sdk`、`serde`、`serde_json`。MLP 推理必须手写在模型 crate 内，不能引入 ndarray、ORT 或 Python 进程。

### 3.3 参数传输有环境变量上限

runtime 目前把 `manifest.parameters` 序列化成 JSON，通过 `NQ_MODEL_PARAMS` 环境变量传给模型子进程。Linux 单个环境变量也有长度上限（`MAX_ARG_STRLEN`，4 KiB 页下约 128 KiB），MLP 权重很容易接近或超过。第一期同时引入 `--params-file <path>`：runtime 把参数写到模型版本目录的 `params.json`，模型优先读文件，读不到再回退环境变量。

### 3.4 历史数据默认只保留 30 天

`market_store.rs` 的清理任务默认按 `data.keep_days = 30` 删除旧 K 线。训练需要至少数月到两年的数据。因此：

- 训练前必须把 `data.keep_days` 调到覆盖训练窗口 + 门禁窗口 + 预热；保留期只阻止以后删除，不能恢复已删数据。
- 第一期把门禁窗口从 365 天缩短到 90 天，降低对历史长度的要求，同时减少“用一年前模型交易今天”的滞后。
- 数据准备不属于训练器的自动职责：训练器先做覆盖审计，给出每个标的的实际起止时间和缺口；不足时明确失败并写 `engine_events`，运维用现有 `nanoquant ops import-klines` 补历史，或在配置里调大 `data.keep_days` 后等待积累。自动回填放到后续里程碑，不阻塞 C 的模型链路。
- `backtest::api::load_dataset` 每个标的最多加载 20,000 根 bar。4h 的 730 天约 4,380 根，1h 约 17,520 根，都在上限内；15m 约 70,080 根会被截断。**第一期只保证 1h/4h 的长窗口训练**，15m/30m 要么缩短窗口，要么先解除该上限。

### 3.5 线上与回测的特征可用性不同

线上 `adapter` 能拿到盘口不平衡、taker delta、CVD、深度、上市天数、资金费分位；回测 `model_signals_at` 目前只填 K 线、资金费、OI、成交额、点差、截面排名。第一期特征只使用两边都能稳定拿到的字段；flow 类字段在回测侧补齐后再启用，否则训练/推理分布不一致。

### 3.6 manifest 参数是 f64 映射

`ModelManifest.parameters` 是 `BTreeMap<String, f64>`。MLP 权重用带层下标的键编码，维度和特征版本也写进参数；没有 MLP 键时走旧线性组合。

## 4. 方案选择

### 4.1 模型类型

| 方案 | 优点 | 缺点 | 结论 |
|------|------|------|------|
| 多分类逻辑回归 | 最稳、可解释、参数少 | 表达力有限，接近现有线性组合 | 作为训练基线保留 |
| 单隐层 MLP | 非线性、推理手写简单、参数可映射 | 需要标准化、防过拟合 | **第一期采用** |
| GBDT | 表格数据通常更强 | 树结构难以用 f64 映射表达，需扩 SDK；手写推理和训练都更重 | 第二期评估 |
| 端到端序列模型 | 上限最高 | 数据、非平稳、回放一致性、依赖都最差 | 不做 |

第一期同时训练逻辑回归作为对照。只有 MLP 在样本外分类指标和模拟交易指标上都不差于逻辑回归时才提交候选。

### 4.2 权重载体

| 方案 | 优点 | 缺点 | 结论 |
|------|------|------|------|
| `weights.rs` 编译进二进制 | 模型自包含、加载快 | 门禁必须先构建；回测无法在进程内评估候选 | 不用于第一期 |
| manifest 参数 + `params.json` | 门禁可直接评估；版本可回滚；旧版本兼容 | 参数文件较大；需要文件传输 | **第一期采用** |
| SDK 增加二进制权重字段 | 表达力最强 | 改契约、改所有读取方 | D 阶段再评估 |

### 4.3 训练代码位置

训练器放在主 crate 的 `signal_model/train.rs`，通过 `nanoquant ops model-train` 触发。理由：

- 直接复用 `backtest::api::load_dataset`、`gate_symbols`、`signal_model::adapter` 和模型 crate 的特征代码；
- 不新增 Python 工具链，不引入训练/推理两套特征实现；
- 训练是低频离线任务，放在主进程 CLI 里足够。

## 5. 总体数据流

```
离线训练
  SQLite: market_candles / market_metrics / universe_snapshots
    -> load_dataset(timeframe, symbols, train_window)
    -> 逐 bar 构造 SymbolFeatures
    -> nq_qxqy::mlp::feature_vector(...)   // 与推理同一函数
    -> triple-barrier 标签
    -> walk-forward 训练/验证
    -> MLP 权重 + 标准化参数 + 校准温度 + 训练报告
    -> ParamProposal(BTreeMap<String, f64>)

版本上线
  ParamProposal
    -> forge 生成 candidate manifest
    -> contract_check（默认参数/空帧）
    -> 回测门禁（最近 90 天，样本外）
    -> activate
    -> 写 <version_dir>/params.json

线上推理
  adapter::build_frame
    -> FeatureFrame
    -> ModelClient::spawn(binary, --params-file)
    -> nq_qxqy::evaluate_frame_with_params
    -> 8 因子 + MLP 概率
    -> Signal(action, score, edge, stop, horizon)
    -> 现有 ensemble / 风控 / 执行

回测
  model_params（同一份 map）
    -> nq_qxqy::evaluate_frame_with_params
    -> 同一 MLP 前向
```

## 6. 特征规格

特征向量固定顺序、固定长度，由 `nq_qxqy::mlp::feature_vector` 统一生成。`FEATURE_VERSION` 写进参数；推理时版本不匹配直接报错，不做静默降级。

### 6.1 特征分组

| 组 | 内容 | 约数量 |
|----|------|--------|
| 因子分 | 现有 8 个因子分数 | 8 |
| 收益/动量 | 1/3/6/12/24/72 bar 对数收益，EMA20/60 斜率，价格相对 EMA20/60 距离 | 10 |
| 波动 | ATR14%，24/72 bar 已实现波动，布林 %B，短长 ATR 比 | 6 |
| 趋势/强弱 | ADX14、RSI14、Hurst、Donchian 位置、24h 区间位置 | 5 |
| 资金费/OI | 资金费率、资金费分位、OI 1h/4h 变化 | 4 |
| 订单流 | taker delta、CVD（回测侧补齐后启用）、成交量比 | 3 |
| 截面/市场 | 24h 收益截面排名（百分位）、池子大小、BTC 24h 收益、点差中位数 | 4 |
| 流动性 | 点差 bps、24h 成交额对数 | 2 |
| regime | trend_up / trend_down / range / chaos / unknown one-hot | 5 |

总数约 45–50。最终列表以 `FEATURE_VERSION = 1` 冻结，后续只增不改。

截面特征只保留百分位排名，不用 zscore：训练/门禁固定取 30 个标的，线上池子可能更大，zscore 对池子方差更敏感。池子大小作为单独特征输入，模型可以学到规模差异；上线后监控该特征的分布漂移。

### 6.2 缺失值与标准化

- 每个特征在训练集上计算中位数、均值、标准差；推理时用同一组参数。
- 标准化后截断到 ±5，避免极端值主导 MLP。
- 对订单流、资金费分位等可能缺失的字段，增加一个 0/1 缺失指示位；核心 K 线特征缺失的行直接丢弃，不训练也不推理。
- 不使用深度、上市天数、盘口不平衡、footprint、新闻、清算、宏观、大墙，避免线上/回测不一致。

## 7. 标签规格

对每个标的、每个 bar `t`：

1. 用 `t` 收盘时的 ATR14 和参数 `stop_atr_multiple` 计算障碍：
   - 上轨：`entry * (1 + k * atr_pct / 100)`
   - 下轨：`entry * (1 - k * atr_pct / 100)`
   - `entry` 取 `t+1` 根 bar 的开盘价，与回测“信号在下一根开盘成交”一致。
2. 持有窗口 `H = timeframe::scale_horizon_bars(horizon_bars, interval)`。
3. 从 `t+1` 到 `t+H` 逐根检查：
   - 先触上轨：`up`；
   - 先触下轨：`down`；
   - 同一根 bar 同时触上下轨：`flat`（保守处理，不假设盘中路径）；
   - 都没触：`flat`（超时）。
4. 标签三分类：`up / down / flat`。

补充规则：

- 训练行之间重叠严重时按 `H` 做步长抽样或降低样本权重，避免同一段行情重复计数。
- 标签不使用成本；成本在推理阈值和门禁里体现。
- 训练/验证/门禁之间留 `H + 1` 根 bar 的 embargo，防止标签跨窗口泄漏。

## 8. 训练与评估协议

### 8.1 样本范围

- 标的：与门禁一致，取 `universe_snapshots` 最近 admitted 的前 30 个；不足时回退到有 K 线的成交标的。
- 周期：当前 `strategy.timeframe`。模型版本与周期绑定，`description` 记录周期，`mlp.interval_ms` 存数值并在推理时校验。
- 窗口：训练 `[now - 730d, now - 90d]`，门禁 `[now - 90d, now]`。历史不足 730 天时按实际覆盖缩短，但训练段至少 180 天，否则跳过。
- 预热：每个标的至少 120 根主周期 bar 才生成样本。

### 8.2 防泄漏

- 训练窗口在门禁窗口开始前结束，中间留 embargo。
- 超参数选择用训练窗口内部的 walk-forward：按时间切成 3 折，每折用之前的数据训练、之后 30 天验证，取平均验证损失。
- 最终候选只用训练窗口数据拟合；门禁窗口完全不参与训练、标准化、温度校准。
- 标准化参数和温度只在训练/验证集上拟合。

### 8.3 训练细节

- 结构：输入 `D` 维，隐层 `H`（默认 16，候选 8/16/24），tanh，输出 3 类 softmax。
- 损失：交叉熵 + L2；类别权重按训练集频率的倒数归一化。
- 优化：Adam，学习率 1e-3，batch 256，最多 60 epoch，验证损失连续 5 轮不降则早停。
- 校准：在验证集上拟合温度 `T`，最小化 NLL；`T` 写入参数。
- 随机种子固定，训练可复现。
- 训练报告写入 `engine_events`：样本数、类别分布、特征缺失率、验证 logloss/AUC/ECE、模拟交易指标、超参数选择结果。

### 8.4 候选准入（门禁前）

候选必须同时满足，否则不生成版本：

- 样本外（训练内部最后一折）多分类 AUC ≥ 0.55；
- 校准误差 ECE ≤ 0.05；
- 在阈值网格上模拟交易 ≥ 30 笔，成本后期望收益 > 0；
- 所有参数有限，维度和 `FEATURE_VERSION` 匹配。

### 8.5 回测门禁

- 基线：当前 active 版本的参数；没有 active 时用默认参数。
- 候选：新 MLP 参数。
- 窗口：`now - 90d` 到 `now`，与训练窗口不重叠。
- 判定：沿用 `gate.rs` 现有门槛（交易数、收益、回撤、Sharpe）。
- 门禁通过后才构建、契约测试、激活；失败登记 failed，保留原 active。

### 8.6 训练触发

- 第一期只由 `nanoquant ops model-train` 手动触发，或由外部月度调度触发；不挂在现有“30 笔/回撤/7 天”自动进化链路上。
- 现有自动链路继续走 heuristic；`signal_model.trainer` 设为 `mlp` 后才允许自动链路调用训练器，且最小间隔 30 天，避免反复读两年数据。
- active 版本已经带 MLP 参数时，heuristic 训练器拒绝生成新版本，避免只改到未参与推理的旧权重。
- 训练是阻塞型离线任务，CLI 默认在独立进程执行；runtime 内的自动训练必须放在 `spawn_blocking` 并限制并发 1。

## 9. 推理与信号语义

- 前向：标准化 → 隐层 tanh → 输出 logits → 除以温度 → softmax。
- `p_up / p_down / p_flat` 为校准后概率。
- MLP 分支**整体替代**旧组合器：不再计算覆盖率、冲突惩罚和 `entry_threshold`；8 个因子分只作为输入特征和审计字段，不参与第二次加权。唯一开仓阈值是 `mlp.threshold`，默认 0.55。
- 方向：
  - `p_up >= mlp.threshold` 且 `p_up > p_down`：做多；
  - `p_down >= mlp.threshold` 且 `p_down > p_up`：做空；
  - 否则平/不开仓。
- `mlp.interval_ms` 必须与当前 K 线推断出的周期一致；不一致返回 `ModelError`，由 runtime fail-closed 并提示重训。用户切换 `strategy.timeframe` 后，旧 MLP 版本不会静默跨周期使用。
- `score` 取方向概率；`expected_edge_bps` 用方向概率相对 0.5 的优势乘以 ATR 障碍距离折算，最低 1bp；下游成本过滤、AI 复核、败率门禁继续生效。
- 止损距离、失效价、持有周期沿用现有 `MetaParams` 字段，不交给 MLP 输出。
- `factor_scores` 保留 8 个因子，并追加 `mlp.p_up`、`mlp.p_down`、`mlp.p_flat`、`mlp.feature_version` 供审计；综合因子只消费原有 8 个名字，新增字段不影响它。
- 没有 MLP 参数时，`combine_with` 走原线性组合，行为与改造前完全一致。
- 有 MLP 参数但维度/版本非法时返回 `ModelError`，runtime fail-closed，不静默退回旧逻辑。

## 10. 参数编码与传输

### 10.1 键格式

```
mlp.version            结构版本，当前 1
mlp.feature_version    特征版本，当前 1
mlp.features           特征维度 D
mlp.hidden             隐层宽度 H
mlp.temperature        校准温度
mlp.threshold          开仓阈值
mlp.interval_ms        训练周期（毫秒），推理时校验
mlp.mean.{i}           第 i 维均值
mlp.std.{i}            第 i 维标准差
mlp.w1.{i}.{j}         输入 i 到隐层 j 的权重
mlp.b1.{j}             隐层偏置
mlp.w2.{j}.{k}         隐层 j 到输出 k 的权重
mlp.b2.{k}             输出偏置
```

键总数约 `D*H + H*3 + 2D + 常数`。D=48、H=16 时约 900 个键。

### 10.2 传输

- runtime 在启动/重启模型进程前，把 `manifest.parameters` 写到 `<version_dir>/params.json`（临时文件 + rename）。
- `ModelClient::spawn` 传 `--params-file <绝对路径>`。
- 模型进程优先读文件，其次读 `NQ_MODEL_PARAMS`，都没有则用默认参数。
- runtime 用参数内容哈希判断是否需要重启，替代原来的字符串直接比较。
- `contract_check` 也必须把候选参数写成临时 `params.json` 并传入，验证新版二进制能加载 MLP 参数，不能只测空帧。
- manifest 是唯一事实源；`params.json` 是缓存，激活或启动时重写。

## 11. 代码改动清单

| 文件 | 改动 |
|------|------|
| `rust/models/nq-qxqy/1.0.0/src/mlp.rs` | 新增：特征向量、标准化、前向、参数编解码、单测 |
| `rust/models/nq-qxqy/1.0.0/src/meta.rs` | `MetaParams` 增加可选 MLP 参数；`from_map/to_map` 支持 `mlp.*`；`combine_with` 分支 |
| `rust/models/nq-qxqy/1.0.0/src/lib.rs` | 导出 mlp 模块；保持 `evaluate_frame_with_params` 签名 |
| `rust/models/nq-qxqy/1.0.0/src/main.rs` | 支持 `--params-file` |
| `rust/nanoquant/src/signal_model/train.rs` | 新增：数据集、标签、训练、指标、参数导出 |
| `rust/nanoquant/src/signal_model/mod.rs` | 注册 `train` 模块 |
| `rust/nanoquant/src/signal_model/forge.rs` | 训练器选择（heuristic/mlp）；门禁窗口 90 天；写 params.json |
| `rust/nanoquant/src/signal_model/client.rs` | `--params-file` 启动参数与哈希比较 |
| `rust/nanoquant/src/runtime.rs` | 写 params.json，传文件路径 |
| `rust/nanoquant/src/backtest/strategy.rs` | 回测侧补齐 flow/资金费分位，保持训练/推理一致 |
| `rust/nanoquant/src/cli.rs` | 新增 `ops model-train` |
| `rust/nanoquant/src/default_settings.json` / `param_registry.rs` | `signal_model.trainer`、训练窗口等参数 |
| `docs/STRATEGY.md` | 更新第十二节 |

## 12. 失败处理与回滚

- 历史数据不足：训练器返回明确原因，写 `engine_events`，不生成版本。
- 训练发散/NaN/维度不符：不生成候选。
- 门禁失败：登记 failed，保留 active。
- 模型进程启动失败、参数文件损坏、前向报错：runtime fail-closed，不新开仓；连续 3 次失败自动回滚上一版本（沿用现有逻辑）。
- 参数存在但非法：模型返回 `ModelError`，不退回旧逻辑，避免“以为在用新模型，实际在用旧规则”。
- 漂移监控：训练报告记录特征缺失率、PSI、校准误差；每月重训时对比线上/回测胜率。漂移超阈值只告警，不自动停模型。

## 13. 里程碑与验收

| 里程碑 | 内容 | 验收 |
|--------|------|------|
| M0 | 历史数据覆盖审计 | 输出每个标的的起止时间、bar 数、缺口；1h/4h 不足 180 天时明确失败 |
| M1 | 数据集与标签构建 | 在临时库/真实库上输出样本数、类别分布、缺失率；抽查无未来数据 |
| M2 | MLP 训练器与报告 | 逻辑回归基线 + MLP；walk-forward 指标、校准、模拟交易报告 |
| M3 | 推理接入与兼容 | 默认参数输出与改造前逐位一致；MLP 参数下前后向可复现；回测/线上特征一致 |
| M4 | 端到端上线演练 | `ops model-train` → candidate → 构建 → 契约 → 90 天门禁 → 激活；失败路径可回滚 |
| M5 | 小流量上线 | 真实库训练一版，paper 模式观察，确认延迟、回撤、交易数达标后切 live |

## 14. 测试计划

- 标签：手工构造“先上后下”“先下后上”“同根双触”“超时”四类 K 线，断言标签。
- 特征：同一 `SymbolFeatures` 在训练器和模型前向中得到相同向量；缺失字段的指示位正确。
- 前向：固定权重 + 固定输入得到固定概率；softmax 和为 1；极端输入不产生 NaN。
- 参数：`to_map/from_map` 往返一致；维度错误、版本错误、NaN 被拒绝。
- 兼容：无 `mlp.*` 时旧行为回归测试；golden 输出不变。
- 门禁：构造基线/候选指标，验证 90 天窗口和现有门槛；训练/门禁窗口不重叠。
- 回测：同一数据集、同一参数，`model` 与 `ensemble` 模式都能跑通；MLP 参数下回测可复现。
- 端到端：临时库生成合成 K 线，跑 `ops model-train --dry-run`，生成候选并可被门禁读取。
- 性能：100 个标的单帧推理 p99 < 100ms；模型进程启动 < 2s。

## 15. D 阶段演进

C 稳定后：

1. 按策略族拆专家：动量、突破、均值回归、相对价值、carry、flow，各训练一个小模型，输入是族内相关特征。
2. 门控模型：输入 regime、波动、相关性、宏观上下文和各族置信度，输出族权重；门控也用本期的特征/标签管线。
3. 策略迁移顺序：先迁技术类（trend/tsmom/breakout/mean_reversion/cross_section/carry/flow），事件类（news/liquidation）保留规则或 veto。
4. 需要扩展 SDK 时再评估 `FeatureFrame.strategy_scores` 或独立策略模型角色；不要在第一期提前抽象。

## 16. 已定决策与留给建造者决定

### 16.1 审阅后定下的决策

- 历史数据：训练器只做覆盖审计，不自动回填；第一期保证 1h/4h 长窗口，15m/30m 受 20k 根上限约束。
- 训练触发：第一期手动 CLI 或外部月度调度；现有自动进化链路继续 heuristic，`signal_model.trainer=mlp` 后才切换，最小间隔 30 天。
- MLP 分支：替代旧覆盖率/冲突/`entry_threshold`，只保留 `mlp.threshold`；因子分只做特征和审计。
- 截面特征：只用百分位排名，不用 zscore；训练/门禁 30 标的与线上池子的差异作为已知限制监控。
- 周期绑定：用 `mlp.interval_ms` 数值校验，不匹配 fail-closed。

### 16.2 留给建造者决定

- 隐层宽度在 8/16/24 中按验证损失选择；学习率、epoch、L2 同理。
- 订单流特征是否启用，取决于回测侧 flow 历史覆盖率；覆盖率不足时先关闭。
- 训练窗口在 365~730 天之间的具体取值，按实际数据覆盖和样本量决定。
- 门禁窗口 90 天是默认值；若交易数不足 10 笔，可临时放宽到 120 天，但训练结束时间必须随之前移。
- 校准用温度缩放还是 Platt，按验证集 ECE 选择。

## 17. 主要风险

| 风险 | 缓解 |
|------|------|
| 过拟合/非平稳 | walk-forward、embargo、样本外门禁、每月重训、逻辑回归对照 |
| 训练/推理特征不一致 | 特征代码只写一份；回测侧补 flow；一致性单测 |
| 门禁数据泄漏 | 训练窗口与 90 天门禁窗口硬隔离 |
| 参数文件过大 | `--params-file` 传输；manifest 只存参数 |
| 历史数据不足 | 训练前检查 `data.keep_days`；不足则明确失败，不生成空版本 |
| 模型不可解释 | 保留 8 因子归因 + MLP 概率；训练报告含特征重要度/消融 |
| 线上行为漂移 | 失败回滚、月度重训、校准/PSI 监控 |
