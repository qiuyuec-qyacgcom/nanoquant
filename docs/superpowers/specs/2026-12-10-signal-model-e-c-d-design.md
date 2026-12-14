# 信号模型 E+C+D 融合设计与任务分解

- 日期：2026-12-10（2026-12-12 修订）
- 状态：第一期已实施；2026-12-12 按生产一致性复检结果修订验收与治理条款；2026-12-13 代码核查回填 T7 完成度
- 取代：`2026-12-10-signal-model-c-phase1-design.md`（C-only 方案，已废弃）
- 相关代码：`rust/models/nq-qxqy/1.0.0/`、`rust/nanoquant/src/signal_model/`、`rust/nanoquant/src/backtest/`、`rust/nanoquant/src/entry_strategies.rs`
- 修订记录：
  - 2026-12-12：新增生产一致性门禁、校准门禁、版本化规则、zero-python 研究例外、退役治理；补充 v1.1/v2/v3 迭代路线。触发原因：edge validation 发现门禁几何与线上执行几何不一致，模型在生产几何与真实成本下两窗口净期望均不达标，已研究退役。

## 0. 结论摘要

把原来的 C（单模型）和 D（策略族专家）合并成一套端到端序列模型架构：

1. **共享时序编码器**：因果 TCN，输入最近 128 根 bar 的价量序列，自己学习时序表征，不依赖 8 个手写因子公式。
2. **上下文分支**：资金费、OI、点差、截面排名、BTC 收益、regime 等“当前时刻单值”走一个小的上下文 MLP，与序列表征拼接后再进头。
3. **第一期（C + E）**：TCN + 上下文 MLP + 单个三分类头，输出 `P(up/down/flat)`，替代现在的线性因子组合器。
4. **第二期（D）**：复用同一个编码器，增加 6 个策略族头（动量、突破、均值回归、相对价值、carry、flow）+ 门控网络，最终概率是各族头的加权组合。
5. **16 条 runtime 策略逐步退役**：技术类策略按族迁入模型，新闻/清算等事件策略保留为 veto；风控、仓位、执行不变。
6. **训练和推理都在 Rust 内完成**：仓库有 zero-python 约束；模型二进制只允许 `serde`/`serde_json`，TCN 前向和训练反向都手写。
7. **权重单独存放**：`weights.json` 放在模型版本目录，manifest 只存 SHA256 和格式；回测门禁在构建前直接读取候选权重文件。
8. **验收与生产一致**：门禁除模型质量外，还要在与线上相同的 SL/TP/时间止损、生产 universe、真实成本、up/down 两个 regime 下通过；任一窗口不通过不得上线。
9. **第一性指标是方向准确率与方向收益率**：AUC/ECE/净期望是辅助与门禁指标；所有版本先报方向预测准确率（含覆盖率）与方向预测 gross 收益率，再报其他指标。

### 0.1 交付阶段

本文档是完整路线图，但实施分阶段，不一次交付：

| 阶段 | 内容 | 任务 |
|------|------|------|
| 第一期 | 单头端到端模型上线 | T0–T6，外加 T5b 备份/恢复、T6b 生产一致性复检 |
| 后续迭代 | 校准/订单流/标签版本 | T10–T12（v1.1/v2/v3） |
| 第二期 | 族头 + 门控 + 策略迁移 | T7–T9，依赖第一期 live 结果 |

第一期只预留 `heads`/`gate` 的权重格式和接口，不实际训练 6 个族头。

## 1. 意图

当前 NQ-QXQY 是手写规则：

- 8 个因子由手写公式计算；
- `meta.rs` 用 regime × 因子权重做线性组合；
- `learn.rs` 只是按最近平仓结果做 ±5% 的权重微调；
- 16 条入场策略在 runtime 侧独立竞争，不在模型内部。

上一版 C 方案用“人工特征 + MLP”替代组合器。现在改为端到端序列模型：不先人工定义几十维特征，而是把一段原始价量序列交给网络，让网络自己学习时序表征。这样做的代价是训练和推理都更重，但上限更高，也更符合“策略和因子变成真正的小模型”的目标。

C 和 D 不做成两套割裂的系统，而是同一套编码器的两个阶段：

- C 阶段只用一个头，先打通数据、训练、权重、门禁、上线；
- D 阶段复用同一个编码器，增加策略族头和门控，把 16 条策略逐族吸收进模型。

## 2. 目标、非目标、反目标

### 目标

1. 建立可复现的序列数据集：价量序列 + 上下文向量 + triple-barrier 标签。
2. 实现因果 TCN 的 Rust 前向与反向训练，训练过程可复现、可梯度校验。
3. 第一期训练单头三分类模型，在完全样本外的 90 天窗口通过门禁并上线（2026-12-12 生产一致性复检未通过，已按 §11.6 研究退役；后续版本见 §12.4）。
4. 第二期训练 6 个策略族头 + 门控，最终概率优于单头模型，并通过门禁。
5. 回测、线上、训练使用同一份序列/上下文计算和同一份前向代码。
6. 保留审计：输出每个头的概率、门控权重、原始 8 因子分。
7. 没有权重文件时，模型行为与改造前逐位一致。
8. 模型不可用、权重损坏或格式不匹配时 fail-closed，不静默退回旧规则。
9. 验收口径与生产一致：模型质量门禁之外，必须通过生产一致性复检（线上几何、真实成本、多 regime），避免“门禁通过、线上不成立”。

### 非目标

- 不做 Python/PyTorch/ONNX 训练或推理。
- 不做生产环境在线训练；只做离线训练、候选版本、门禁上线。
- 不把新闻、清算、宏观、盘口大墙纳入第一版输入。
- 不让模型决定仓位、杠杆、保证金、日亏熔断；这些仍由 runtime 风控决定。
- 不在第一期删除 16 条策略；第二期按族逐步退役。
- 第一版不把 taker delta、CVD、盘口不平衡、深度、资金费分位放进模型；等回测侧历史覆盖验证后再单独加版本（见 §12.4 v2）。

### 反目标

- 标签使用超过持有窗口的未来数据，或门禁窗口与训练窗口重叠。
- 训练和推理使用不同的序列/上下文计算，导致回测好看、线上失真。
- 为了让模型上线而绕过硬风控或人工复核。
- 把无法解释、无法回滚的黑箱直接接进执行链路。
- 用与线上不一致的止损/止盈/时间止损几何通过门禁。
- 生产阈值零触发仍判定为“样本不足”并通过。

## 3. 关键决策

| 决策 | 选择 | 理由 | 被放弃的方案 |
|------|------|------|--------------|
| 序列模型结构 | 因果 TCN | 并行、稳定、Rust 前向和反向都比 GRU/Transformer 简单；适合固定长度窗口 | GRU（BPTT 更重）、Transformer（数据/算力要求高） |
| 非 K 线数据如何进入模型 | 当前值走上下文 MLP，不广播成 128 步序列 | `SymbolFeatures` 只有当前值，历史逐 bar 序列要扩 SDK；慢变量也不需要 128 步分辨率 | 扩展 SDK 携带逐 bar funding/OI/flow；把当前值广播到 128 步 |
| C 与 D 的融合方式 | 共享编码器 + 多头 + 门控 | 参数少、样本共享、可先从单头平滑升级 | 6 个完全独立的小模型（参数和数据要求高） |
| 训练语言 | Rust | 仓库 zero-python 约束；训练/推理同一套通道代码 | Python/PyTorch 离线训练 |
| 权重载体 | 独立 `weights.json` + manifest SHA | TCN 权重约 0.2–0.5MB，放进 `BTreeMap<String,f64>` 会和现有参数机制冲突；文件也便于门禁读取 | 编译进 `weights.rs`、塞进 manifest.parameters |
| 上线顺序 | 先单头，再多头 | 先把数据/训练/门禁/回滚跑通，降低一次性风险 | 直接上多头 |
| 策略迁移 | 技术类逐族迁入，事件类保留 veto | 新闻/清算数据不在序列输入里；逐族迁移可回滚 | 一次性删除 16 条策略 |

## 4. 约束与已定规则

### 4.1 zero-python

`nanoquant ops zero-python` 会扫描仓库、镜像和运行进程。训练器必须用 Rust 实现，不能引入 Python 训练脚本。允许在独立的 Rust 训练器 crate 中使用轻量数学库，但第一版优先手写，避免大依赖进入主服务。

**研究例外（2026-12-12 补充）：** 允许在仓库外的独立研究目录（`f:\nanoquant-training`）使用 Python/GPU 脚本做离线加速分析，但必须满足：

- Python 只做加速器，不作为模型训练/推理的权威实现；
- 仓库内 `signal-path` 等 Rust 实现为权威口径，Python 结果必须与 Rust 逐笔对齐（`net_r` 最大差 < 1e-3，出场原因与持仓根数完全一致）；
- 研究脚本、数据版本、随机种子与输出哈希写入报告，保证可复核；
- 仓库内仍然禁止引入 Python 训练脚本，`ops zero-python` 扫描范围不变。

### 4.2 模型二进制依赖白名单

`forge.rs` 只允许模型依赖 `nanoquant-model-sdk`、`serde`、`serde_json`。TCN 前向、softmax、权重加载都必须手写在 `nq_qxqy` crate 内。

### 4.3 门禁在构建前运行

`forge.rs` 先用参数跑回测门禁，再构建候选版本。回测通过进程内的 `nq_qxqy` 代码评估。因此：

- 候选权重必须能被回测直接加载；
- 权重不能只存在于待构建的二进制里；
- 回测的 `RunConfig` 需要增加 `model_weights_path`，由门禁指向候选 `weights.json`。

### 4.4 历史数据

`data.keep_days` 默认 30 天；训练需要约两年。训练器先做覆盖审计，不足时明确失败；运维用 `ops import-klines` 补历史或调大保留期。`load_dataset` 每标的最多 20,000 根：4h/1h 的两年窗口在上限内，15m/30m 会被截断，第一版只保证 1h/4h。

### 4.5 线上/回测输入一致性

第一版只使用两边都能稳定拿到的输入：

- 序列通道只来自 K 线/成交量；
- 上下文向量只来自 `SymbolFeatures` 已有的当前值和 `MarketContext`；
- 不使用盘口不平衡、深度、上市天数、footprint、资金费分位、taker delta、CVD。

这样不需要扩 SDK，也不需要先补回测侧的历史 flow 数据。

### 4.6 权重文件安全

`weights.json` 只允许放在模型版本目录内；manifest 记录文件名、SHA256 和格式。runtime 启动模型前校验 SHA；模型进程只读自己的权重文件，不接触数据库、密钥或交易所凭证。备份/恢复必须包含权重文件，否则恢复后模型会 fail-closed。

### 4.7 自动进化链路

现有 `maybe_generate_model → forge::generate_and_activate` 是启发式链路，只会复制 active manifest 并微调 8 个元权重，不会生成新的 `weights.json`。

**规则：active 版本一旦带 `weights`，heuristic 自动链路必须跳过。** 加权模型只能由 `ops model-train` 或外部月度调度生成；`forge::generate_and_activate` 遇到带权重的 active 时直接拒绝，避免生成悬空权重引用、导致 runtime 启动失败。

### 4.8 阈值与校准的权威

序列模型的 `threshold`、`temperature` 只存在 `weights.json`，是唯一权威：

- manifest `parameters` 继续承载止损、持有期、最大持有分钟等退出参数；
- `MetaParams.entry_threshold` 在有权重时被忽略，只在旧线性路径生效；
- `learn.rs` 不对有权重的版本运行；
- 候选准入和门禁模拟交易都使用候选 `weights.json` 的阈值。

### 4.9 标签常量

triple-barrier 的障碍倍数和持有窗口使用训练器里的冻结常量（第一版 `LABEL_STOP_ATR = 1.2`、`LABEL_HORIZON_BARS = 8`），并记录在 `weights.json` 的 `label` 字段。

- 标签不读取 active manifest 的参数，避免线上调止损/持有期导致同一段数据每次重训标签不同；
- 训练报告记录标签常量，保证可复现；
- 如果线上风险定义发生实质性变化，显式提升 `CHANNEL_VERSION`/标签版本并重训，而不是让标签跟着配置漂移。

### 4.10 版本化规则

输入、标签、执行几何任何一项变更都必须显式提升版本号，旧权重不兼容，禁止静默修改：

| 变更 | 版本字段 | 影响 |
|------|----------|------|
| 序列通道增删/改定义 | `CHANNEL_VERSION` | 旧权重拒绝加载 |
| 上下文特征增删/改定义 | `CONTEXT_VERSION` | 旧权重拒绝加载 |
| 标签障碍/持有窗口变更 | `LABEL_VERSION`（新增） | 旧权重拒绝加载 |
| 门禁/线上执行几何变更 | `GEOMETRY_VERSION`（新增，记录在报告） | 旧门禁结论作废，需重跑 |

- 版本号写入 `weights.json` 与候选报告；
- 同一版本内只允许调阈值、温度、训练超参，不允许改输入与标签定义；
- 需要改定义时新建版本目录，不覆盖旧权重。

## 5. 总体架构

```
第一期：单头序列模型（C + E）

K 线序列 [128 × 7]  -> 因果 TCN 编码器（4 个残差块） -> 池化 64 维
                                                          |
当前上下文 [~12]     -> 上下文 MLP（12 -> 16） -----------+--> 拼接 80 维
                                                          |
                                                      三分类头
                                                          |
                                             P(up) / P(down) / P(flat)
                                                          |
                                  Signal(action, score, edge, stop, horizon)

第二期：共享编码器 + 策略族头 + 门控（D）

K 线序列 -> 共享 TCN 编码器 -> 64 维
当前上下文 -> 上下文 MLP -> 16 维
拼接 80 维
  -> 6 个策略族头：
       动量 / 突破 / 均值回归 / 相对价值 / carry / flow
  -> 每个头输出 P_f(up/down/flat)
  -> 门控网络（上下文 + 各头置信度）输出族权重 w_f
  -> 最终 P = Σ w_f · P_f
  -> Signal

运行时：
  模型进程 = 序列模型（第一期单头，第二期多头）
  事件策略 = 新闻 / 清算，保留 veto
  16 条技术策略 = 按族逐步停用，避免和模型重复开仓
```

## 6. 输入规格

### 6.1 窗口

- 长度 `T = 128`（候选 96/192，第一版固定 128）。
- 只使用 `t` 及之前的 bar，严格因果。
- 主周期由 `strategy.timeframe` 决定；模型版本绑定 `interval_ms`。
- 每个标的独立成序列；截面信息放在上下文向量。

### 6.2 序列通道

第一版 7 个通道，全部可由 K 线逐 bar 计算：

| 通道 | 说明 |
|------|------|
| `ret_1` | 1 bar 对数收益 |
| `range` | (high - low) / close |
| `body` | (close - open) / close |
| `upper_wick` | (high - max(open, close)) / close |
| `lower_wick` | (min(open, close) - low) / close |
| `volume_z` | 成交量相对过去 72 bar 的 zscore |
| `log_quote_volume` | 单 bar `log1p(close × volume)` |

最终清单以 `CHANNEL_VERSION = 1` 冻结。缺失价格通道的样本直接丢弃；窗口不足 128 根不生成样本。

### 6.3 上下文向量

第一版约 12 维，全部是 `t` 时刻的当前值：

| 特征 | 来源 |
|------|------|
| `funding_rate` | `SymbolFeatures.funding_rate` |
| `oi_change_pct` | `SymbolFeatures.oi_change_pct` |
| `spread_bps` | `SymbolFeatures.spread_bps` |
| `quote_volume_24h_log` | `SymbolFeatures.quote_volume_24h` |
| `cross_section_rank` | `SymbolFeatures.cross_section_rank` |
| `btc_return_24h` | `MarketContext.btc_return_24h` |
| `universe_size` | `MarketContext.universe_size` |
| `median_spread_bps` | `MarketContext.median_spread_bps` |
| `atr_pct` | 由输入 K 线计算 |
| `regime_trend_up` | `classify_regime` one-hot |
| `regime_range` | `classify_regime` one-hot |
| `regime_chaos` | `classify_regime` one-hot |

缺失值用训练集中位数填充，并追加一个 0/1 缺失指示位；上下文维度以 `CONTEXT_VERSION = 1` 冻结。

### 6.4 标准化

- 序列通道和上下文特征分别在训练集上计算均值、标准差；推理用同一组参数。
- 标准化后截断到 ±5。
- 标准化参数写入 `weights.json` 的 `norm.seq` 和 `norm.context`，不依赖运行时重新估计。

## 7. 标签与样本

### 7.1 triple-barrier

对每个标的、每个 bar `t`：

1. 用 `t` 收盘的 ATR14 和冻结常量 `LABEL_STOP_ATR` 计算上下轨；
2. 入场价取 `t+1` 根 bar 的开盘价；
3. 持有窗口 `H = timeframe::scale_horizon_bars(LABEL_HORIZON_BARS, interval)`；
4. 先触上轨为 `up`，先触下轨为 `down`，同根双触或超时为 `flat`。

### 7.2 标签常量

- `LABEL_STOP_ATR = 1.2`；
- `LABEL_HORIZON_BARS = 8`（按周期换算）；
- 写入 `weights.json` 的 `label.stop_atr`、`label.horizon_bars`、`label.interval_ms`；
- 训练报告和候选准入都读取同一份常量。

### 7.3 样本权重

- 类别权重：按训练集频率的倒数归一化。
- 时间衰减：半衰期 180 天，近期样本权重更高。
- 重叠抑制：标签窗口重叠时按 `H` 步长抽样或降低权重。
- 第二期族权重：用现有因子分/策略信号强度作为该族样本的相关性权重，最低 0.05，避免死头。

### 7.4 数据划分

- 训练 `[now - 730d, now - 90d]`；
- 门禁 `[now - 90d, now]`；
- 中间留 `H + 1` 根 bar 的 embargo；
- 训练内部 walk-forward 3 折选超参数；
- 标准化、温度、门控只在训练/验证集上拟合。

## 8. 模型结构

### 8.1 因果 TCN 编码器

- 输入 `[T, 7]`。
- 1×1 卷积投影到 32 通道。
- 4 个残差块：因果 Conv1d（kernel 3，dilation 1/2/4/8，左侧 padding），ReLU，残差连接。
- 池化：时间维 mean 与 last timestep 拼接，得到 64 维表征。
- 参数约 1.3 万。

### 8.2 上下文 MLP

- 输入 12 维上下文（含缺失指示位后可能略多）。
- `Linear(→ 16) → ReLU → Linear(→ 16)`。
- 输出 16 维上下文表征。

### 8.3 第一期单头

- 拼接 `64 + 16 = 80` 维。
- `Linear(80 → 3)`，输出 logits。
- 温度缩放后 softmax。
- 方向阈值 `threshold`（默认 0.55，存在 `weights.json`）。

### 8.4 第二期策略族头

6 个头，每个 `Linear(80 → 3)`：

| 头 | 对应现有策略族 |
|----|----------------|
| momentum | Trend / Tsmom / TrendPullback |
| breakout | Breakout / VolatilityBreakout |
| mean_reversion | MeanReversion / RegimeSwitch |
| relative_value | CrossSection |
| carry | CarryFunding |
| flow | OrderFlow / FlowAbsorption / QuarterHour |

每个头输出自己的三分类概率，便于审计和单独评估。

### 8.5 门控

- 输入：上下文向量 + 6 个头各自的最大方向概率（6 维）。
- 结构：`Linear(→ 12) → ReLU → Linear(→ 6) → softmax`。
- 输出 6 个族权重；最终概率 `P = Σ w_f · P_f`。
- 门控训练在验证折上单独进行，避免和头一起过拟合；稳定后再评估是否联合微调编码器。

### 8.6 输出语义

- `score` 取最终方向概率。
- `expected_edge_bps` 用方向概率相对 0.5 的优势乘以 ATR 障碍距离折算，最低 1bp。
- 止损、失效价、持有周期沿用 `MetaParams` 的 `stop_atr_multiple`、`horizon_bars`、`max_hold_minutes`。
- `factor_scores` 保留 8 个因子，并追加：
  - `seq.p_up` / `seq.p_down` / `seq.p_flat`；
  - `family.<name>.p_up/down/flat`（第二期）；
  - `gate.<name>`（第二期）；
  - `seq.channel_version`。
- 综合因子只消费原有 8 个名字，新增字段不影响它。

## 9. 训练器

### 9.1 位置

- 主 crate 内新增 `signal_model/seq_train.rs`，通过 `nanoquant ops model-train` 触发。
- 训练器复用 `backtest::api::load_dataset`、`gate_symbols`、`nq_qxqy` 的序列/标签代码。
- 不新增 Python；不把训练依赖带进模型二进制。

### 9.2 前向与反向

手写以下算子：

- 因果 Conv1d；
- ReLU；
- 残差相加；
- mean + last 池化；
- Linear / 上下文 MLP；
- softmax + 交叉熵；
- Adam。

要求：

- 对 Conv1d、Linear、池化做数值梯度校验，相对误差 < 1e-4；
- 训练和推理共用同一份前向代码，训练器只额外实现反向；
- 固定随机种子，同一数据同一参数可复现；
- 训练报告写入 `engine_events` 和 `report.json`。

### 9.3 内存与性能

- 按标的分块保存序列通道矩阵 `[N, 7]` 和上下文矩阵 `[N, 12]`，训练时按索引切 128 根窗口，不把全部序列展开进内存。
- 30 个标的、两年 4h 约 13 万样本；1h 约 52 万样本。
- batch 128，最多 40 epoch，验证损失早停。
- 预计权重 < 1MB；100 个标的单帧推理 < 100ms。

### 9.4 训练阶段

**第一期（C + E）**

1. 训练单头三分类模型。
2. 同时训练逻辑回归/线性序列基线作为对照。
3. 只有 TCN 在样本外 AUC、ECE、模拟交易期望上都不差于基线，才提交候选。

**第二期（D）**

1. 从第一期编码器 warm start。
2. 先冻结编码器，用族权重训练 6 个头。
3. 再在验证折上训练门控。
4. 可选：用低学习率联合微调编码器 + 头 + 门控。
5. 候选必须优于第一期单头模型，才允许替换。

## 10. 权重文件与版本

### 10.1 文件格式

```json
{
  "format": "nq-seq-tcn-v1",
  "channel_version": 1,
  "context_version": 1,
  "interval_ms": 14400000,
  "seq_len": 128,
  "seq_channels": ["ret_1", "range", "body", "upper_wick", "lower_wick", "volume_z", "log_quote_volume"],
  "context_features": ["funding_rate", "oi_change_pct", "spread_bps", "quote_volume_24h_log", "cross_section_rank", "btc_return_24h", "universe_size", "median_spread_bps", "atr_pct", "regime_trend_up", "regime_range", "regime_chaos"],
  "label": { "stop_atr": 1.2, "horizon_bars": 8, "interval_ms": 14400000 },
  "norm": { "seq_mean": [], "seq_std": [], "context_mean": [], "context_std": [], "clip": 5.0 },
  "encoder": { "conv_in": {}, "blocks": [] },
  "context_mlp": {},
  "head": {},
  "heads": {},
  "gate": {},
  "temperature": 1.0,
  "threshold": 0.55
}
```

- 数组用 `f32`，JSON 体积约 0.2–0.5MB。
- 第一期只有 `head`；第二期有 `heads` 和 `gate`。
- 加载时校验维度、通道版本、上下文版本、`interval_ms`、标签常量、所有数值有限。

### 10.2 manifest

扩展 SDK：

```rust
pub struct ModelWeightsRef {
    pub file: String,      // 只允许文件名，例如 weights.json
    pub sha256: String,
    pub format: String,
}

pub struct ModelManifest {
    // 现有字段...
    #[serde(default)]
    pub weights: Option<ModelWeightsRef>,
}
```

- 旧 manifest 反序列化为 `None`，行为不变。
- `validate()` 拒绝带路径分隔符的文件名、非法 SHA、未知格式。
- manifest 不再承载大权重；`parameters` 只保留标量退出参数（止损、持有期、最大持有分钟等）。

### 10.3 版本目录

```
data/models/nq-qxqy/<version>/
  nq-signal-model[.exe]
  weights.json
  manifest.json
  source.tar.gz
  target/
```

- runtime 从二进制路径推导版本目录，校验 `weights.json` 的 SHA。
- 候选门禁阶段，训练器把权重写到临时目录，`RunConfig.model_weights_path` 指向它；门禁通过后再复制到版本目录并登记 manifest。
- 备份/恢复必须包含整个版本目录，至少包含 `weights.json` 和 `manifest.json`。

## 11. 回测门禁与运行时集成

### 11.1 回测

- `RunConfig` 增加：

```rust
#[serde(default)]
pub model_weights_path: Option<String>,
```

- `backtest/strategy.rs::evaluate_model`：
  - 如果 `model_weights_path` 存在，加载并缓存 `Weights`；
  - 调用 `nq_qxqy::evaluate_frame_with_weights(frame, &params, Some(&weights))`；
  - 没有路径时走旧 `evaluate_frame_with_params`。
- `signal_cache` 的 key 加入权重文件哈希/修改时间，避免不同候选共用缓存。
- 模型质量门禁使用 `EntryMode::Model` 对比基线和候选，隔离模型质量，不被 16 条策略稀释。
- 训练窗口在门禁窗口前结束，禁止重叠。

**生产一致性复检（2026-12-12 新增）：** 模型质量门禁之外，必须增加一层与线上执行几何一致的复检：

- 决策周期 1h，路径周期 5m；入场为下一根 1h 开盘；
- 止损 2.0×ATR14、止盈 2.5×ATR14、时间止损 8 根 1h，与线上参数快照一致；
- 成本使用 taker 5bps + 滑点 1bps + 点差 2bps；maker 档作为敏感性；
- universe 使用生产标的池，不得只用回测表现最好的子集；
- 至少覆盖一个 up 窗口和一个 down 窗口（按 BTC 45 天收益标注），每窗口 n ≥ 100；
- 复检使用 `signal-path` 单信号路径，不用组合层回测替代；
- 通过条件见 §15。

### 11.2 门禁流程

1. 训练器输出 `candidate/weights.json` + `report.json`。
2. 候选准入检查：AUC、ECE、校准曲线、模拟交易数、期望收益、维度/版本。
3. 基线 = active 版本的权重；候选 = 新权重。
4. 在最近 90 天、同一数据集/成本/标的上跑 `EntryMode::Model` 回测。
5. 生产一致性复检：用 `signal-path` 在 up/down 两个窗口、生产 universe、真实成本、线上几何下跑单信号路径；任一窗口不通过则拒绝候选。
6. 通过现有 `gate.rs` 门槛后，登记 candidate、构建、契约测试、激活。
7. 失败登记 failed，保留 active；连续失败或生产一致性复检结论为结构性不达标时，进入 §11.6 退役流程。

### 11.3 运行时

- `ModelClient::spawn` 增加 `--weights-file <绝对路径>`。
- 模型进程启动时加载权重；文件缺失/损坏/版本不匹配返回 `ModelError`。
- runtime 在启动/重启前校验 SHA；SHA 不匹配 fail-closed。
- 参数仍通过 `--params-file` 或 `NQ_MODEL_PARAMS` 传递，权重单独走文件。
- 模型不可用、超时、契约错误继续 fail-closed；连续 3 次失败自动回滚上一版本。

### 11.4 自动进化

- `maybe_generate_model` 在 active manifest 带 `weights` 时直接跳过，写一条 `engine_events` 说明“加权模型由离线训练器生成”。
- `forge::generate_and_activate` 增加防御：active 带权重且调用方没有提供新权重文件时拒绝生成。
- 加权模型的候选只能来自 `ops model-train` 或外部月度调度。
- `learn.rs` 只服务旧线性版本；有权重时不再运行。

### 11.5 备份/恢复

- `backup.rs` 需要把 `data/models/nq-qxqy/**/weights.json` 和 `manifest.json` 纳入备份清单；恢复时写回版本目录。
- 如果完整版本目录过大，至少备份 `weights.json` + `manifest.json`，二进制可由源码重建。
- 恢复后校验 SHA，校验失败则模型 fail-closed，并记录 `engine_events`。

### 11.6 退役治理（2026-12-12 新增）

`data/models/<family>/RETIRED.json` 用于记录整个模型族退出独立开仓依据的判定，`forge.rs::ensure_family_active` 在生成/激活候选前读取。

**触发条件（满足任一）：**

- 生产一致性复检在两个 regime 窗口都没有正净期望，且每窗口 n ≥ 100；
- 生产阈值在整个验证期内零触发，且降低到可触发阈值后仍为负期望；
- 连续多轮候选在相同门槛下失败，且无新增信息集。

**作用范围：**

- 阻止 `generate_and_activate`、`activate_trained_candidate` 生成或激活新候选；
- 不修改 active 版本、不改引擎参数、不写线上库、不自动停用线上候选；
- 线上候选是否移除，仍需人工在策略配置中显式操作，并在运维记录中留痕。

**恢复流程：**

- 新版本必须带新的 `CHANNEL_VERSION`/`CONTEXT_VERSION`/`LABEL_VERSION`，并重新通过 §11.2 全部门禁；
- 人工复核退役原因是否已解决，更新 `RETIRED.json` 的 `review` 字段；
- 回滚到已批准旧版本必须走 allowlist，不能被退役闸门阻断；allowlist 记录在 `RETIRED.json` 的 `rollback_allow` 字段。

**状态语义：**

- 「研究退役」不等于「线上停用」；报告中必须分别写明两者状态。

## 12. 16 条策略的迁移

### 12.1 第一期

- 模型作为 `EntryMode::Model` 的候选，和现有 16 策略并行。
- 不删除任何策略；门禁只评估模型本身。
- 上线后对比模型信号与各策略信号的重叠率、胜率、盈亏比，为第二期迁移提供数据。

### 12.2 第二期

按族迁移，顺序由回测决定（建议先 flow/breakout，再 momentum/mean_reversion，最后 relative_value/carry）：

1. 模型族头在样本外优于对应手写策略；
2. 在 runtime replay 中停用该族策略，跑整仓回测；
3. 交易数、收益、回撤、Sharpe 不劣于迁移前；
4. 灰度上线，保留一键恢复开关。

事件类策略（新闻、清算）不迁入模型，继续作为 veto；它们的输入不在序列/上下文里，强行迁入会引入不可回放的数据依赖。

### 12.3 最终形态

```
runtime 候选 = 序列模型（族头 + 门控）
             + 事件 veto（新闻 / 清算）
             + 硬风控
```

技术类 16 策略完成退役；模型内部保留族头，审计仍能按族解释。

### 12.4 后续迭代路线（2026-12-12 新增）

第一期研究退役后，方向模型的后续迭代按版本推进，不回到 1.0.x 上调参：

**v1.1 校准与弃权（不改输入/标签）**

- 温度缩放或等渗回归重校准概率头；ECE ≤ 0.05；
- 输出 precision-coverage 曲线，选择工作点；
- 弃权机制：低置信度不输出方向；
- 验收：在同一覆盖率（默认 top 20%）下，方向预测准确率（balanced hit）相对 v1.0 提升 ≥ 1pp，方向预测收益率（gross bps）相对提升 ≥ 20%，两者分块 bootstrap 95% CI 下界 > 0，ECE ≤ 0.05。

**v2 订单流输入**

- 新增 taker 买卖不平衡、CVD 斜率、大单占比、成交量 z-score；
- `CONTEXT_VERSION` 提升，先做历史覆盖审计；
- 一次只加一族，FDR q=0.10，试验预算 ≤ 36 格；
- 验收：在 §11.2 全部门禁下，方向预测准确率与方向预测收益率相对 v1.1 均显著提升，且过 BH-FDR q=0.10；任一指标不达标则不加下一族。

**v3 标签/持有期变体**

- 测试 4/8/24 根 horizon 与不同障碍倍数；
- `LABEL_VERSION` 提升，purged CV + embargo；
- 验收：同一覆盖率下，两个指标至少一个显著提升且另一个不劣化；否则保留 v2。

**共同约束：**

- 每个版本都先写预注册文档，冻结指标、窗口、试验次数；
- 生产保持退役，直到新版本通过全部门禁并由人工批准；
- 不因为“想上线”而降低门槛。

### 12.5 研究治理与偏离登记（2026-12-12 回填）

2026-12-12 在 v1.1/v2 未完成的情况下开出了若干支线。为让文档与事实一致，
这里登记全部支线、它们与本文档的关系，以及今后开新线的规则。

**事实清单**

| 支线 | 与本文档关系 | 预注册/台账 | 结论 | 状态 |
| --- | --- | --- | --- | --- |
| v1.2/v1.3 输出契约（`return_head` + 双变量校准 + 三条件弃权） | 属于 v1.1「校准与弃权」目标，但改了输出契约与 `LABEL_VERSION`，验收改用 §15 覆盖率阶梯，未执行 v1.1 原文的 top20% 公式 | `docs/superpowers/specs/2026-12-12-signal-model-v12-output-contract.md`；`data/backtest/edge_v12`、`edge_v13` | 两窗口生产档零触发，判失败 | 冻结 |
| 1h 订单流单因子普查 | 把 v2「加进模型」降级为「离线普查」 | `data/backtest/flow_census/SUMMARY.md` | 5 因子 5/5 不通过，符号随窗口翻转 | 冻结 |
| 研究智能体（方向 + 中性 105 格） | 文档外新开 | `docs/superpowers/specs/2026-12-12-research-agent.md`；`data/research/ledger.json` | 0 通过；方向 IC 一致但被 beta 淹没，中性价差低于成本 | 冻结 |
| Carry 普查（24 格） | 文档外新开（§5 曾列为候选收益源） | `docs/superpowers/specs/2026-12-12-carry-census.md`；`data/research/ledger_carry.json` | 0 通过；carry 1–12bps，被价格波动淹没 | 冻结 |
| 5m 中性（33 格）+ GPU 引擎 | 文档外新开 | 并入研究智能体台账；`research_agent_gpu.py` | 0 通过；5m 价差更小；GPU 引擎未完成与 CPU 的对拍，不得用于结论 | 冻结 |
| Kronos-mini 零样本与 LoRA | 文档外，有独立预注册 | `docs/KRONOS_LORA_PREREG.md` | 方向 AUC 0.517/0.493，净期望显著为负 | 永久排除 |
| bookDepth 订单簿深度 | 文档外新开（由 185 项指标普查引出） | `docs/EDGE_VALIDATION_FINAL.md` §16；`data/backtest/depth_probe/` | 90 天 +0.089 → 12 个月 pooled +0.0048，窗口选择偏差 | 冻结 |
| 期现基差 | 文档外新开 | `docs/EDGE_VALIDATION_FINAL.md` §17；`data/backtest/basis_probe/` | −0.021，稳定弱负但只有门槛的 40% | 冻结 |
| 清算流 | 文档外新开 | `docs/EDGE_VALIDATION_FINAL.md` §19–§20 | 归档可用且未失真（\|收益\| rho 0.58）；方向 +0.05~0.13 但 n=454/265，样本不足 | 冻结（未定论） |
| 截面相对价值融合（P1：评测 + 残差打分） | 文档外新开（由 `EDGE_VALIDATION_FINAL.md` §5 候选收益源引出；借鉴 Qlib 横截面 RankIC/分组范式） | `docs/superpowers/specs/2026-12-13-xs-relative-value-fusion.md`；`data/backtest/xs_relative_value/` | 2026-12-13 运行：RankIC -0.0144、ICIR -0.0666、正 IC 3/12、spread -0.03%，V1–V4 全 FAIL | P1 未通过（观察） |
| 六族 regime 权重（P3：替代 T8 二值停用） | 文档外新开（T8 验收未通过后的条件化方案） | `docs/superpowers/specs/2026-12-13-family-regime-weights.md`；`data/backtest/family_regime/` | 2026-12-13 运行：窗口 A 收益 -18.31pp（V1 FAIL）、窗口 B 收益 -67.49pp（V3 FAIL），V2/V4 回撤通过；单族诊断：breakout/mean_reversion 为主要拖累，relative_value/carry/flow 无可观测影响 | P3 未通过（观察） |
| Breakout 极端 regime 条件化（P3b） | P3 单族诊断后的条件化方案 | `docs/superpowers/specs/2026-12-13-breakout-extreme-regime.md`；`data/backtest/family_regime/` | 2026-12-13 运行：窗口 A 0.00pp（V1 FAIL）、窗口 B -45.44pp（V3 FAIL），V2/V4 回撤通过；p3b_b 与 sens_breakout_b 一致，深度条件未区分误伤 | P3b 未通过（观察） |
| 策略族贡献归因（P4a：stacking 前置） | 组合层借鉴（Qlib/WorldQuant 弱信号组合） | `docs/superpowers/specs/2026-12-13-family-attribution.md`；`data/backtest/family_regime/family_attribution.json` | 2026-12-13 归因：momentum 唯一跨窗口符号翻转（A -10.22 / B +33.84），breakout/mean_reversion 两窗口均正；P3/P3b 降 breakout 方向与归因相反 | 研究记录 |
| Momentum regime 权重（P4b） | P4a 归因后的条件化方案 | `docs/superpowers/specs/2026-12-13-momentum-regime-weights.md`；`data/backtest/family_regime/` | 2026-12-13 运行：窗口 C 收益 -3.04pp（V1 FAIL）、回撤 -6.28pp（V2 PASS）、Sharpe -1.03（V3 FAIL）；窗口 C baseline 本身 -69.54%/回撤 80.56% | P4b 未通过（观察） |
| 全策略信号快照 + 二级 stacking（P5） | 组合层 stacking（业界弱信号组合路线） | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md`；`data/backtest/stacking/`；训练脚本 `F:\nanoquant-training\stacking_train.py` | 2026-12-13：30 天快照 71,900 行、触发样本 26,534；上下文特征 Ridge 单次 OOS RankIC 0.3083 / 方向 58.54%；walk-forward 三折 Ridge 0.186/0.347/0.422；推荐 neutral: cross_section 0.63 / trend_pullback 0.37 | 研究验证（30 天候选） |
| 二级 stacking 90 天扩窗（P5b） | P5 的独立扩窗复核 | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md` §7；`data/backtest/stacking/stacking_report_90d.json` | 2026-12-13：90 天快照 215,900 行、触发 76,906；单次 Ridge RankIC 0.1086 / 方向 53.53%，GBDT -0.0352；5 折 Ridge RankIC -0.122~0.222、GBDT -0.035~0.168；10bps RankIC 不变 | P5b 未通过（观察） |
| 二级 stacking 多模型对比（P5c） | P5b 的模型族对比 | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md` §8；`data/backtest/stacking/stacking_report_30d_models.json`、`stacking_report_90d_models.json` | 2026-12-13：30 天 ElasticNet 0.3097 最优；90 天 ElasticNet 0.1116、Ridge 0.1086，树模型/GBM 全部 -0.07~0.03；线性模型跨窗口最稳，但 90 天仍弱 | 研究记录（不通过） |
| 另类指标测试（P5d） | `ALT_METRICS_CATALOG.md` 高优先级 1/2/16/23 | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md` §9；`data/backtest/stacking/stacking_report_30d_alt.json`、`stacking_report_90d_alt.json`、`candidates.json` | 2026-12-13：30 天 ElasticNet MI 0.1387/dCor 0.3118/分位 spread 205.63bps；90 天 MI 0.0728/dCor 0.2167/spread 88.68bps；PnL ts×strategy IC 0.08；候选 Ridge/ElasticNet/Linear | 研究记录（候选保留，不上线） |
| 转移熵 + 换手率（P6a） | `ALT_METRICS_CATALOG.md` 剩余高优先级项 | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md` §10；`data/backtest/alt_metrics/transfer_entropy_report.json` | 2026-12-13：130 标的、254 对，FDR q<0.05 显著 0 对，max TE 0.0121；90 天候选净收益 8.1–8.4bps/决策、正收益率 50.3–50.6%、换手 0.438/决策 | P6a 未通过（观察） |
| 22 模型全量对比（P5e） | 线性族扩展 + 完全不同的模型族 | `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md` §11；`data/backtest/stacking/stacking_report_30d_allmodels.json`、`stacking_report_90d_allmodels.json` | 2026-12-13：30 天 Quantile 0.3526 / Huber 0.3499；90 天 Huber 0.1256 / PLS 0.1139 / Quantile 0.1137；树/核/SVR/GP/KNN 退化；XGBoost/CatBoost 无 wheel | 研究记录（扩展候选） |
| 独立窗口复核（P6b） | 7 个候选模型的独立窗口验证 | `docs/superpowers/specs/2026-12-13-p6b-independent-window.md`；`data/backtest/stacking/stacking_report_p6b.json` | 2026-12-13 运行：窗口 2025-12-01→2026-05-31；快照 421,174 行、触发 150,497；7 候选单次 RankIC 全部为负（best Quantile -0.0038）、方向仅 Quantile 53.49%；5 折 Ridge/Huber 2/5 为正，V1–V5 不通过 | P6b 未通过（观察） |
| 全市场标的复跑（P6b-R） | 扩标的池复核 P6b 结论 | `docs/superpowers/specs/2026-12-13-p6b-whole-market.md`；`data/backtest/stacking/stacking_report_p6b_all.json` | 2026-12-13 运行：664 标的、6h 决策、快照 457,185 行、触发 135,763；单次 RankIC 最好 Huber 0.0550、方向 51.27%；Huber/Quantile 5/5 折为正但中位数 0.047/0.044；V1/V2/V3/V5 不通过 | P6b-R 未通过（观察） |

| 统一信号模型（U 线：策略/因子内聚 + 思考层 + 价格/时间计划 + 受治理进化） | 文档外新开；用户 2026-12-14 指示；按 §12 治理登记，不替代 §11.2 门禁 | `docs/superpowers/specs/2026-12-14-unified-signal-model-prereg.md` | 预注册已冻结；实现第一阶段完成（共享信号 crate、插件接口、统一前向、计划输出）；训练与评估未运行 | 预注册（运行前冻结） |

| 上下文历史（回测帧扩展输入） | U 线的数据前置；新数据源：把实盘已有来源（1ms.news、币安、alternative.me、DefiLlama、CoinMetrics、FRED）按时间落库 | `docs/superpowers/specs/2026-12-14-context-history-prereg.md` | 实现完成；数据自启用之日起积累；训练库无此数据 | 预注册（运行前冻结） |

| U 线评估（试验矩阵 6 次，2026-12-14） | U 线的运行结果；协议 v1.1 见 U 线预注册 §13 | `docs/superpowers/specs/2026-12-14-unified-signal-model-eval.md` | U5 与门禁 D 12 个「窗口×运行」全部不通过；U4 仅窗口 B 部分档位通过；推理耗时 886ms/100 标的，超 100ms 预算；按 §8.6 不得上线 | 关闭（按预注册规则） |

| 1h 反转规则（R1 线，独立窗口） | 由 U 线评估中的基线观察引出；新批次，不复用 U 线结果 | `docs/superpowers/specs/2026-12-14-reversal-rule-prereg.md`；`docs/superpowers/specs/2026-12-14-reversal-rule-eval.md` | 主窗口两段净期望 −15.6 / −12.8 bps，CI 上界 < 0，正收益标的 3/30 与 5/31，q = 1.000 | 关闭（按预注册） |
| 统一模型以 1.0.0 部署（2026-12-14） | 用户决定：统一模型直接以 1.0.0 部署，引擎启动时自动注册激活；未通过门禁的旧版本 1.0.1–1.0.5 删除，不并入 | 部署目录 `data/models/nq-qxqy/1.0.0`（manifest、weights = builtin_s42、源码包）；删除清单 `data/models/nq-qxqy/cleanup-2026-12-14.json` | 覆盖 U 线 §8.6「不得上线」与 `RETIRED.json` override 的范围限制；权重门禁未通过，线上是否按模型信号开仓由用户决定；验证时启动过引擎，主库已自动登记并激活 1.0.0，同一次启动的自动换池改了交易标的池（3 → 12 个标的） | 用户决定（已激活） |
| 联网市场状态与权重进化闭环（2026-12-14） | U 线的扩展；用户决定：模型联网取标的市场状态，进化时改权重（重训 + 门禁通过才换） | U 线预注册 §15；`F:/nanoquant-training/evolve_weights.py` | 模型进程联网（公开行情、后台缓存、失败退化）已验证测试网；`ops model-gate` / `ops model-weights-install` 已实现并验证；真实重训替换未执行 | 已实现（未跑真实进化） |

**治理规则（今后生效）**

1. 任何新线（新数据源、新口径、新评估框架）必须先写预注册文档，并在本节登记一行，写清与主线的关系；
2. 台账按线分离、只增不改；ID 必须包含口径与区间，避免哈希冲突；
3. 支线只能**否决假设**，不能替代 §11.2 门禁，也不能作为上线依据；
4. 冻结的支线要重启，必须新开批次、新预注册，不得复用旧批次结果；
5. 主线 v2/v3 只使用本文档 §12.4 的定义，不得用支线结论替代主线验收。

**未落地条款（2026-12-12 补登记）**

以下条款在文档里存在，但代码从未实现；此前所有"方向模型"结论都不覆盖它们：

| 条款 | 现状 | 影响 |
| --- | --- | --- |
| §8.4 第二期 6 个策略族头 | **前向与训练均已实现**（T7b 训练 + T7c 前向，2026-12-13） | 8 因子经族权重进入训练；族头权重需 `ops model-train --stage 2` 产出 |
| §8.5 门控 | **已实现**（训练在验证折拟合，前向在 `family_forward` 内 `P = Σ w_f · P_f`） | 门控输入为 `[标准化上下文, 6 族最大概率]`，输出 6 族权重 |
| §7.3 族样本权重 | **已实现**（`family_weight_for` 以族权重作样本权重，下限 0.05） | 每族头用自己的样本权重，共享编码器 |
| §12 T8 16 策略迁移 | 16 个策略仍在 `entry_strategies.rs`，模型完全不感知 | "E+C+D" 实际只落地 D；C 是后补的校准层，E 未做 |
| §8.3 单头 | 已实现 | v1.1/v1.2/v1.3/v2 的结论都只代表单头 TCN |

结论：v1.1 退役、v1.2/v1.3 零触发、v2 无提升，均只否证了"7 通道 + 上下文 + 单头 TCN"，
不能外推到"8 因子 + 6 族头 + 门控 + 16 策略"的融合方案。

**补齐顺序（2026-12-12 起，2026-12-13 核查状态）**

| 步骤 | 状态 | 证据 |
| --- | --- | --- |
| T7a 数据集：8 因子分映射成 6 族权重随样本导出 | 已完成 | `ops model-families --out` → `export_family_weights`（`cli.rs:2036`、`seq_train.rs:322`） |
| T7b 训练：每族一个三分类头，样本权重 = 族权重，门控在验证折拟合 | 已完成（2026-12-13） | `tcn_train.rs` 的 `train_families` / `fit_gate`；`ops model-train --stage 2 --families`；单测 `family_training_exports_heads_and_gate` |
| T7c 前向：6 头 + 门控合成 `P = Σ w_f · P_f`，保留单头对照 | 已完成 | `lib.rs:83-109` `family_forward`，`evaluate_frame_seq` 内调用 |
| T8：按族停用旧策略，runtime replay 对比 | 机制完成，**验收未通过**（2026-12-13） | `ensemble.disabled_families` + `--disable-families`；100 标的 × 90 天固定窗口逐族：`relative_value`/`carry`/`flow` 零贡献，`breakout` 在下跌窗口停用后 +12pp/Sharpe 转正、但在前 90 天上涨窗口停用后 −47pp —— **效果符号随市场状态翻转，不支持一刀切迁移** |

T7b 已完成，T7c 已有可加载的族头权重。GPU 真实规模验证（99.2 万样本训练、12 月样本外评估，
见 `EDGE_VALIDATION_FINAL.md` §21.2b）显示：族头准确率 0.4828 vs 单头 0.4083（+7.5pp），
但 up/down AUC 反降（0.5292/0.5543 vs 0.5448/0.5618）——门控学到的是「更愿输出 flat」而非「方向更准」，
与 T8 的符号翻转结论一致。T9 监控已实现并复验（`ops model-health`、`signal_model/health.rs` 的
PSI 漂移检测 + 矩门禁，见 §T9 实现状态），
但方向模型已于 2026-12-12 研究退役（`data/models/nq-qxqy/RETIRED.json`），线上监控与族头替代暂无实际对象。

**v2 验收的对照基线**

v1.1 原文公式（top 20% 覆盖率下 balanced hit 提升 ≥ 1pp、gross 提升 ≥ 20%）未在 v1.1 阶段执行。
为让 v2 有可比基线，冻结 v1.3 强制覆盖率 20% 档的读数：

| 窗口 | 命中率（整体） | balanced hit | gross bps |
| --- | --- | --- | --- |
| down 2026-10-01→11-15 | 0.585 | 0.584 | +45.10 |
| up 2026-08-01→09-15 | 0.554 | 0.549 | +21.10 |

v2 报告须以本表为对照，并注明它们来自强制覆盖率档而非生产阈值档。
另需注意：v1.3 的 `p_dir` 校准斜率只有 0.001，20% 档的排序近似任意，
因此该表的可比性限于“同一套退化排序下的相对读数”，不能当作真实信号强度。

### 12.6 v2 执行结果（2026-12-12）

**改动**：`CONTEXT_VERSION` 由 1 升到 2，上下文从 12 维扩到 14 维，
新增 `taker_delta`（1h 主动买卖不平衡，来自 `market_flow`）与 `funding_percentile`（30 天资金费分位）；
数据集、训练脚本与验收脚本同步支持可变上下文维度。v1 权重仍可加载（版本号为 1）。

**训练**：131 标的、843,532 样本，4 成员 × 48 隐层 × 10 epoch，λ=0.5，阈值 0.60。

| 指标 | v1.3 基线 | v2 | 变化 |
| --- | --- | --- | --- |
| 验证集三分类 AUC | 0.6167 | 0.6208 | +0.4pp（不显著） |
| 校准 `margin_slope` | 0.001 | 0.001 | 仍退化 |
| 20% 覆盖率命中率（整体，down/up） | 0.585 / 0.554 | 0.509 / 0.522 | −7.6pp / −3.2pp |
| 20% balanced hit（down/up） | 0.584 / 0.549 | 0.523 / 0.535 | −6.1pp / −1.4pp |
| 20% gross（`expected_bps` 排序，down/up） | +52.62 / +16.71 | +30.88 / +14.72 | 下降 |
| 生产阈值档 n（down/up） | 5 / 2 | 0 / 0 | 零触发 |

**判定**：v2 不通过 §11.2——生产档两窗口零触发，且相对 v1.3 在所有方向指标上都没有提升。
按 §12.4「任一指标不达标则不加下一族」，**停止订单流方向，不再新增流特征**。

**边界**：v2 候选未注册、未上线；`RETIRED.json` 退役状态不变；
`CONTEXT_VERSION=2` 仅影响此后新导出的数据集与训练，旧权重按版本 1 正常加载。

### 12.7 T7（族头 + 门控）执行结果（2026-12-12）

**改动**：`ops model-families` 导出 8 因子→6 族权重（850,720 行，下限 0.05）；
Python 训练 6 个族头（样本权重=族权重）并在验证折拟合门控；Rust 前向合成 `P = Σ w_f·P_f`，
`factor_scores` 追加 `family.*` 与 `gate.*`；验收脚本支持顶层单模型 + 门控。

**结果**（hidden 48，10 epoch，stride 2，λ_f=0.5）：

| 指标 | v1.3 基线 | T7 族头模型 | 变化 |
| --- | --- | --- | --- |
| 验证集 AUC | 0.6167 | 0.6193 | +0.3pp（不显著） |
| 20% balanced hit（down/up） | 0.584 / 0.549 | 0.569 / 0.544 | −1.5pp / −0.5pp |
| 20% gross（down/up） | +45.10 / +21.10 | +30.41 / +2.41 | 下降 |
| 生产阈值档覆盖率 | 0.00004 / 0.00001 | 0.0001 / 0.0001 | 仍零触发 |
| 门控均值 | — | breakout **0.763**，其余 ≤0.127 | 单族垄断 |

**判定**：T7 不通过——生产档零触发、相对 v1.3 无提升，且门控塌到 breakout 单族，
违反 §8.4「不出现单族垄断」。按文档，族头路线停止；16 策略迁移（T8）失去前置条件，一并停止。

**边界**：族头候选未注册、未上线；16 策略仍走原 `entry_strategies.rs` 链路。



## 13. 代码改动清单

| 文件 | 改动 |
|------|------|
| `rust/models/nq-qxqy/1.0.0/src/seq.rs` | 新增：序列通道、上下文特征、标准化、窗口切分 |
| `rust/models/nq-qxqy/1.0.0/src/tcn.rs` | 新增：TCN 前向、池化、上下文 MLP、头、门控、softmax |
| `rust/models/nq-qxqy/1.0.0/src/weights.rs` | 新增：`Weights` 结构、JSON 加载、维度/版本校验 |
| `rust/models/nq-qxqy/1.0.0/src/lib.rs` | 新增 `evaluate_frame_with_weights`；旧入口保持不变 |
| `rust/models/nq-qxqy/1.0.0/src/main.rs` | 支持 `--weights-file` |
| `rust/nanoquant-model-sdk/src/lib.rs` | `ModelManifest.weights`、`ModelWeightsRef`、校验 |
| `rust/nanoquant/src/signal_model/seq_train.rs` | 新增：数据集、标签、TCN 训练、报告 |
| `rust/nanoquant/src/signal_model/mod.rs` | 注册 `seq_train` |
| `rust/nanoquant/src/backtest/mod.rs` | `RunConfig.model_weights_path` |
| `rust/nanoquant/src/backtest/strategy.rs` | 权重加载缓存、`evaluate_frame_with_weights`、缓存 key |
| `rust/nanoquant/src/signal_model/forge.rs` | 候选/基线权重路径、90 天门禁、权重复制与 SHA、拒绝悬空权重、`ensure_family_active` 退役闸门 |
| `rust/nanoquant/src/signal_model/client.rs` | `--weights-file`、SHA 校验 |
| `rust/nanoquant/src/runtime.rs` | 版本目录权重路径、启动参数、自动进化跳过 |
| `rust/nanoquant/src/signal_model/learn.rs` / `policy.rs` | 有权重版本时跳过 heuristic |
| `rust/nanoquant/src/backup.rs` | 备份/恢复模型版本目录中的权重和 manifest |
| `rust/nanoquant/src/cli.rs` | `ops model-train`、`signal-path`、`model-input`、`xs-backtest` |
| `rust/nanoquant/src/default_settings.json` / `param_registry.rs` | 训练窗口、`signal_model.trainer`、阶段开关 |
| `docs/STRATEGY.md` | 更新第十二节 |
| `rust/nanoquant/src/backtest/signal_path.rs` | 新增：单信号路径模拟器（G1–G3、三档成本、跳空/同 bar 保守结算、时间止损、分块 bootstrap） |
| `data/models/nq-qxqy/RETIRED.json` | 新增：退役判定、证据、允许/禁止用途、恢复流程 |
| `docs/EDGE_VALIDATION_PLAN.md` / `docs/EDGE_VALIDATION_FINAL.md` | 新增：预注册方案与最终诊断报告 |

## 14. 任务分解

### T0 数据与输入审计（第一期）

- 输出每个标的在 1h/4h 下的起止时间、bar 数、缺口。
- 确认 7 个序列通道和 12 个上下文特征都可从现有 `SymbolFeatures`/`MarketContext` 得到。
- 明确第一版不含 flow、资金费分位、深度、盘口不平衡。
- 验收：`ops model-train --audit` 可读输出；不足 180 天训练数据时明确失败。

### T1 序列/上下文构建与标签（第一期）

- 实现 `seq.rs`：序列通道、上下文特征、标准化、128 根窗口。
- 实现 triple-barrier 标签：下一根开盘入场、同根双触保守为 flat、embargo。
- 验收：手工构造四类 K 线标签正确；训练/推理输入一致性单测通过。

### T2 权重格式与 TCN 前向（第一期）

- 实现 `weights.rs`、`tcn.rs`；单头模型可加载权重并输出三分类概率。
- 旧 `evaluate_frame_with_params` 在无权重时逐位不变。
- 验收：固定权重 + 固定输入概率可复现；权重维度/版本错误被拒绝；golden 回归通过。

### T3 Rust 训练器（第一期）

- 实现 Conv1d/ReLU/残差/池化/Linear/softmax 的反向和 Adam。
- 数值梯度校验；单头训练、验证、早停、报告。
- 同时训练逻辑回归/线性基线作为对照。
- 验收：梯度校验通过；样本外 AUC/ECE/模拟交易报告完整；训练可复现。

### T4 门禁集成（第一期）

- `RunConfig.model_weights_path`；回测加载候选权重；缓存 key 加哈希。
- `ops model-train --stage 1 --register`：训练 → 候选准入 → 90 天门禁 → 构建 → 契约 → 激活。
- 验收：临时库端到端跑通；门禁失败保留 active；候选权重 SHA 正确。

### T5 运行时集成（第一期）

- `ModelClient` 传 `--weights-file`；runtime 校验 SHA；模型进程加载权重。
- 自动进化链路在权重版本上跳过。
- 失败路径：文件缺失、SHA 不匹配、格式错误 → fail-closed。
- 验收：paper 模式模型可启动；权重损坏时不开仓；连续失败可回滚。

### T5b 备份/恢复（第一期）

- `backup.rs` 备份/恢复 `weights.json` + `manifest.json`。
- 恢复后校验 SHA。
- 验收：备份 → 恢复到临时目录 → 模型可加载；缺失权重时明确告警。

### T6 第一期上线（第一期）

- 真实库覆盖审计、补齐历史、训练一版单头模型。
- paper 观察交易数、回撤、延迟、信号分布；达标后切 live。
- 验收：模型延迟 < 100ms/100 标的；交易数/回撤/Sharpe 满足门槛；回滚演练通过。

### T6b 生产一致性复检（2026-12-12 执行）

- 用 `signal-path` 在 up/down 两窗口、生产 universe、真实成本、线上几何下复检。
- 验收：两窗口净期望 > 0、n ≥ 100、分块 bootstrap CI 下界 > 0、FDR 通过。
- 结果：不通过，模型已按 §11.6 研究退役；证据见 `docs/EDGE_VALIDATION_FINAL.md`。

### T7 第二期族头与门控（第二期）

- 从第一期编码器 warm start；训练 6 个族头；训练门控。
- 输出每族概率、门控权重、族级指标。
- 验收：多头模型在样本外优于单头；每族都有足够样本和可解释权重；门禁通过。

### T8 策略迁移（第二期）

- 选定迁移顺序；在 runtime replay 中逐族停用旧策略。
- 对比迁移前后整仓交易数、收益、回撤、Sharpe。
- 验收：每族迁移不劣于迁移前；可一键恢复；事件 veto 保留。

### T9 监控与重训（第二期）

- 月度重训或手动触发；记录 AUC、ECE、PSI、族权重分布、线上/回测胜率差。
- 漂移超阈值告警；连续恶化触发回滚或重训。
- 验收：报告可查；重训产出的候选仍走同一门禁。

**实现状态（2026-12-13）**

- `ops model-health --weights <path> --days 30 [--out]` 已可用；报告含 AUC/ECE、逐特征漂移
  （`psi`、`z_mean`、`std_ratio`、`significant`）与族/门控权重。
- PSI 参考只有训练期 `norm` 的 mean/std，正态近似对离散/有界/零膨胀特征会放大形状差异：
  新增矩门禁——PSI 超阈值且（|Δmean| ≥ 0.5σ 或 std ratio 超出 [0.67, 1.5]）才告警；
  `regime_*` one-hot 仍用 3σ 距离。原始 PSI 保留在报告里，`significant=false` 表示未达告警。
- 端到端复验（2026-11-13 → 12-13，100 标的，35,244 样本，weights 1.0.5）：
  AUC 0.583、accuracy 0.315、ECE 0.250，**0 告警**；raw PSI 最高的 `universe_size` 为 6.22，
  但其 `z_mean≈0`、`std_ratio≈1.000`，属离散特征形状差异，不是漂移。
- 单元测试：`psi_*` 3 个 + `moment_gate_requires_mean_or_variance_shift`；全量 1134 passed /
  1 已知环境依赖失败（`committed_archive_passes`）。
- 报告产物：`data/backtest/model_health/2026-12-13.json`。

### T10 校准与弃权（v1.1）

- 温度缩放/等渗回归重校准概率头；输出 precision-coverage 曲线与可靠性图。
- 低置信度弃权；同一覆盖率下方向预测准确率提升 ≥ 1pp、方向预测收益率提升 ≥ 20%，ECE ≤ 0.05。
- 验收：不改输入与标签，只改校准与输出策略；生产保持退役直到全部门禁通过。

### T11 订单流输入（v2）

- 新增 taker 买卖不平衡、CVD 斜率、大单占比、成交量 z-score；`CONTEXT_VERSION` 提升。
- 先做历史覆盖审计；一次只加一族；试验预算 ≤ 36 格，FDR q=0.10。
- 验收：在 §11.2 全部门禁下，方向预测准确率与方向预测收益率相对 v1.1 均显著提升，且过 FDR。

### T12 标签与持有期变体（v3）

- 测试 4/8/24 根 horizon 与不同障碍倍数；`LABEL_VERSION` 提升。
- 使用 purged CV + embargo，禁止重叠标签泄漏。
- 验收：同一覆盖率下，两个指标至少一个显著提升且另一个不劣化。

## 15. 验收指标

### 方向预测指标（通用，2026-12-12 新增）

方向模型的第一性指标是方向预测准确率与方向预测收益率，AUC/ECE/净期望是辅助与门禁指标。所有版本（v1.1/v2/v3）先报这两个量，再报其他指标。

**定义**

设决策时刻 `t`、预测方向 `d ∈ {+1,-1}`、持有 `h` 根 bar 的前向收益 `r_{t,h} = close_{t+h}/close_t − 1`，ATR14 为 `A_t`。

- 死区：`|r_{t,h}| < k × A_t` 的样本不计入准确率分母，默认 `k = 0.25`；报告死区剔除率。
- 方向预测准确率（hit rate）：`1[sign(r_{t,h}) == d]` 的均值。
- 分方向准确率：多头命中率、空头命中率分别报告；balanced hit =（多头命中率 + 空头命中率）/ 2。
- 覆盖率：触发信号数 / 全部决策点；所有准确率必须与覆盖率一起报。
- 方向预测收益率：`mean(d × r_{t,h})`，单位 bps，gross；同时报中位数、IR = mean/std × sqrt(N)、按 score 分桶的单调性。
- 净方向收益率：`gross − 单笔成本 bps`，单独一行，不与 gross 混报。
- 交易胜率（TP 先于 SL 触发）是另一个指标，单独报告，不得与方向预测准确率混用。

**报告口径**

- 覆盖率档位：5% / 10% / 20% / 50%，外加生产阈值档；
- 按标的、按 regime（up/down/flat）、按周期分组；
- 基线：随机、始终做多、24h 动量、1h 反转；模型必须在同一覆盖率下同时优于全部基线，否则该指标不算通过；
- 统计：按入场日分块 bootstrap，95% CI；版本/阈值族做 BH-FDR q=0.10；报告 n、覆盖率、死区剔除率；
- 预注册时冻结 `h`、`k`、覆盖率工作点与目标阈值，运行后不得改。

### 第一期

**模型质量**

- 按 §15 通用指标报告方向预测准确率与方向预测收益率；AUC 只作为辅助指标；
- 样本外多分类 AUC ≥ 0.55；二分类 up/down AUC 分别报告，不得只报多分类；
- ECE ≤ 0.05，并输出 reliability diagram 与 precision-coverage 曲线；
- 生产阈值下每个验证窗口 n > 0；阈值零触发直接判失败，不得记为“样本不足”；
- 模拟交易 ≥ 30 笔，成本后期望收益 > 0。

**生产一致性（2026-12-12 新增）**

- 在 up/down 两个窗口、生产 universe、真实 taker 成本、线上几何（SL 2.0×ATR / TP 2.5×ATR / 8h 时间止损）下，净期望均 > 0；
- 每窗口 n ≥ 100；分块 bootstrap 95% CI 下界 > 0；
- 合格标的（n ≥ 20）中 ≥ 60% 净期望为正；
- 通过 BH-FDR q=0.10；报告实际检验格子总数与 deflated 指标；
- 任一窗口不通过：不得上线；仅一个窗口通过：只能作为防御/敞口过滤器，不能作为独立开仓依据。

**工程与兼容**

- 通过 90 天门禁；
- 100 标的单帧推理 < 100ms；
- 权重文件 < 2MB，加载 < 1s；
- 无权重时旧行为逐位一致；
- 备份恢复后权重 SHA 一致。

### 第二期

- 多头模型样本外 AUC/期望收益优于单头；
- 门控权重分布合理，不出现单族垄断；
- 整仓回测在迁移后不劣于迁移前；
- 每族至少 200 个有效训练样本，否则该族暂不迁移。

## 16. 测试计划

- 梯度校验：Conv1d、Linear、池化、softmax 交叉熵。
- 前向一致性：训练器前向与模型前向在同一权重/输入下逐位一致。
- 输入一致性：DB 直算通道与 `SymbolFeatures` 构造通道一致；上下文特征两边一致。
- 标签：先上后下、先下后上、同根双触、超时四类。
- 权重：JSON 往返、SHA 校验、维度错误、通道/上下文版本错误、NaN 拒绝。
- 兼容：无权重时 golden 输出不变。
- 门禁：基线/候选同窗口、训练/门禁不重叠、缓存 key 含权重哈希。
- 运行时：`--weights-file` 启动、SHA 不匹配 fail-closed、回滚。
- 自动进化：active 带权重时 `maybe_generate_model` 跳过，不生成悬空版本。
- 备份：备份/恢复权重文件，SHA 一致。
- 性能：100 标的单帧、权重加载、模型启动。
- 端到端：临时库 `ops model-train --stage 1 --dry-run` → 候选 → 门禁。

## 17. 风险与回滚

| 风险 | 缓解 |
|------|------|
| 手写反向有 bug | 数值梯度校验；训练器前向复用模型前向；小步训练对比基线 |
| 过拟合/非平稳 | 小 TCN、dropout/L2、早停、walk-forward、90 天样本外门禁、月度重训 |
| 数据不足 | 覆盖审计；1h/4h 优先；不足 180 天明确失败 |
| 训练/推理输入不一致 | 序列/上下文代码只写一份；DB 与 SymbolFeatures 一致性测试 |
| 权重文件损坏/丢失 | manifest SHA、启动校验、备份包含版本目录、失败回滚 |
| 门禁泄漏 | 训练窗口与门禁窗口硬隔离；标准化/温度只在训练集拟合 |
| 自动进化生成悬空权重 | active 带权重时禁用 heuristic；forge 防御性拒绝 |
| 多头过拟合/单族垄断 | 族样本下限、门控单独验证折、权重分布监控 |
| 策略迁移双重开仓 | 逐族停用；整仓 replay 对比；灰度开关 |
| 计算资源 | 离线训练；batch/窗口分块；并发 1 |
| 门禁几何与线上不一致 | 生产一致性复检；`GEOMETRY_VERSION` 记录；门禁与线上参数快照绑定 |
| 生产阈值零触发 | 门禁强制检查每个窗口 n>0；零触发判失败，不记样本不足 |
| 退役被误读为线上停用 | 报告分别写明研究退役与线上候选状态；线上停用需人工操作并留痕 |
| 退役闸门阻断回滚 | `RETIRED.json` 维护 rollback allowlist；已批准旧版本可回滚 |

回滚：

- 门禁失败：登记 failed，保留 active。
- 运行时连续 3 次失败：自动回滚上一版本。
- 权重缺失/损坏：fail-closed，不开新仓。
- 第二期多头表现不佳：回退第一期单头版本，保留族头代码但不激活。
- 研究退役：只挡新候选；线上候选移除走人工策略配置，可回滚；回滚目标版本记录在 `RETIRED.json` 的 allowlist。

## 18. 留给建造者决定

- `T` 取 96/128/192；序列通道 32；残差块 3/4；dilation 组合。
- dropout 比例、L2 系数、学习率、epoch 上限。
- 上下文 MLP 宽度（16/24）。
- 第二期族相关权重的最小值和归一化方式。
- 门控输入是否加入平均相关性、宏观上下文。
- 族头是否使用不同持有窗口/障碍；第一版建议统一，稳定后再分族。
- 第二期是否联合微调编码器；默认先冻结。
- 迁移顺序按回测结果决定，不预先写死。
- 校准方法：温度缩放 vs 等渗回归；弃权阈值的选择；
- v2 订单流特征族的优先级与历史覆盖审计标准；
- 退役恢复 allowlist 的维护责任人与审计频率；
- 方向指标的死区 k（默认 0.25 ATR）、持有 h、覆盖率工作点（默认 top 20%）的最终取值。

## 19. 与旧 C 方案的关系

旧 C 方案（人工特征 + MLP）已被本文件取代：

- 人工特征层改为 TCN 自动学习；
- 非 K 线当前值改为上下文分支，不再强行扩成 128 步序列；
- 权重从 manifest 参数改为独立 `weights.json`；
- 单模型升级为“共享编码器 + 单头 → 多头 + 门控”；
- 训练器从 MLP 反向改为 TCN 反向，仍然 Rust-only。

如果 TCN 训练在第一期遇到不可控风险，可以临时回退到旧 C 的 MLP 方案作为过渡，但目标架构仍是本文件的 E+C+D。
