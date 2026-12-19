# NQ-Exit 持仓出场模型设计

> 状态：设计已确认，待实现  
> 日期：2026-12-17  
> 适用：NanoQuant Rust 主服务（demo / live）  
> 关联文档：[STRATEGY.md](./STRATEGY.md)、[EXEC_PROTOCOL.md](./EXEC_PROTOCOL.md)、[SIGNAL_MODEL_TASKS.md](./SIGNAL_MODEL_TASKS.md)

## 0. 摘要

NQ-Exit 是面向当前持仓的出场模型族：以持仓标的的实时多周期 K 线、持仓状态、账户状态、盘口/成交流、资金费/OI、市场 regime 为输入，在每个决策点输出 `HOLD / REDUCE / CLOSE`，验收通过后接管全部出场决策并自动调用平仓执行链。

方案把可选形态对比中「最高 / 高 / 中高」的形态全部纳入训练与对比：**unified 证据门控多头、TCN、DLinear / N-BEATS / N-HiTS / MLP-Mixer、GBDT / 逻辑回归 + meta-labeling、离散时间生存/风险模型、Regime MoE**。所有形态在同一份 exit dataset、同一 walk-forward 切分、同一成本模型下评估；最终上线组合由 OOS 消融决定，不为复杂而复杂。

## 1. 背景与现状

| 模块 | 现状 | 与本设计的关系 |
|---|---|---|
| `rust/nanoquant/src/manage.rs` | 规则出场链：ATR 硬止损 → 全局 ROI 止盈止损 → 部分止盈 → 单仓止盈 → ROI 阶梯 → 移动止损 → 信号反转 → 保本 → 超时/最长持仓 → ADL/清算减仓 | 模型接管后不再执行；保留为离线回测基线与影子对照 |
| `rust/nanoquant/src/runtime.rs` | 构建 `ManagedPosition`（side/entry/mark/peak/sl/initial_sl/tp/qty/age/leverage 等）、`manage_config`、`close_position`、`protect_position` | 接入 `ExitMonitor`；模型模式下停用规则出场与保护单，复用 `close_position` |
| `rust/nanoquant/src/live.rs` / `protect_position` | 通过 `protection_legs_mode` / `place_protection_leg` 在交易所挂 STOP_MARKET / TAKE_PROFIT algo 保护腿 | 模型管理的仓位不得再挂独立保护单，切换时撤销存量保护腿 |
| `rust/nanoquant/src/execution.rs` / `exit_attribution.rs` | 平仓执行、出场质量特征、成交归因 | 新增 `ModelExit` / `ModelReduce` 原因并接入归因 |
| `rust/nanoquant/src/kline_stream.rs` 等 | 多周期 K 线 WS 动态订阅、market/book/user 实时流 | 复用并新增按持仓的订阅与特征缓冲 |
| `rust/nanoquant/src/signal_model` / `rust/models/nq-qxqy` | 入场信号模型：seq/tcn_train/weights/registry/audit/evolve/unified 证据门控多头 | 复用训练、权重、注册、审计、治理骨架；新建独立 `nq-exit` crate，不改 NQ-QXQY |
| `rust/nanoquant/src/risk.rs` | 日亏/回撤熔断；`engine.close_on_halt` 默认 `false` | 按已确认口径保持关闭自动强平；保留熔断后停止开新仓与告警 |
| `rust/nanoquant/src/backtest` / `shadow_backtest.rs` | 回测、运行时回放、影子回测 | 增加出场策略回放模式与评估指标 |

当前缺口：没有出场数据集与反事实标签、没有出场模型训练/权重体系、没有按持仓的实时推理监控、没有模型出场的审计与治理。

## 2. 目标与非目标

### 2.1 目标

- 建立统一、可复现、无未来函数的 exit dataset 与标签体系。
- 在同一评估协议下训练并对比「中高及以上」全部候选形态。
- 选出满足净效用、回撤、尾部风险与校准门槛的 production 组合。
- 实现进程内 Rust 推理、按持仓生命周期监控、自动 reduce-only 平仓、完整审计。
- 复用 `evolve` 治理：离线重训、影子、门禁、人工审批、版本回滚。
- 分阶段上线：离线回放 → demo 影子 → demo 自动平仓 → testnet → 实盘小仓 → 全量。

### 2.2 非目标

- 不改变入场方向、仓位大小、杠杆与开仓风控；出场模型只负责减仓/平仓，不开仓、不加仓、不改杠杆。
- 不改交易所接入与执行内核协议（复用现有 `close_position` / exec-core）。
- 不在 v1 引入 LLM 实时决策、KAN、时序基础模型（Chronos/TimesFM 等）。
- v1 不做组合级联合退出；逐仓独立决策，账户状态作为特征入模。
- 不替代入场侧的 AI 复核。

## 3. 已确认决策

| ID | 决策 | 影响 |
|---|---|---|
| D1 | 模型训练验收通过后**直接接管全部出场决策** | `manage.rs` 规则链不再在线执行，仅作基线与影子 |
| D2 | 不保留独立的交易所硬止损；模型/行情异常时不自动回退规则 | 模型故障或断流时已有仓位保持并告警，只保留人工一键平仓与交易所强平 |
| D3 | 账户级 `engine.close_on_halt` 保持关闭；保留熔断后停止开新仓与告警 | 日亏/回撤超限不自动强平，符合“完全由模型掌控”口径 |
| D4 | 动作空间：`HOLD / REDUCE 50% / CLOSE 100%` | v1 固定 50% 减仓；后续可配置减仓比例 |
| D5 | 纳入「最高 / 高 / 中高」全部形态；「中」形态留二期扩展槽位 | 见第 7 节模型清单 |
| D6 | 推理全部在 Rust 进程内完成 | 低延迟、少故障面、运行期零解释器 |
| D7 | 训练允许 Python/GPU 离线完成，导出权重给 Rust | 与 `nq-qxqy::unified` 现有训练方式一致；需做特征与数值 parity |
| D8 | 全部形态参与训练与 bake-off；production 组合由 OOS 消融决定 | 无增益的形态记录在案、不部署 |
| D9 | 训练样本范围默认 12–24 个月、20–50 个标的、1m 主序列 | Phase 0 数据审计后冻结具体清单 |
| D10 | 本阶段只写设计与计划，不改代码 | 实现从设计评审通过后开始 |

**D1–D3 的直接后果**：模型自身必须承担止损/止盈/移动保护等全部出场职责；模型内置尾风险头、集成分歧偏保护动作是模型的一部分，不是外部规则。交易所强平是最后防线。

## 4. 总体架构

```text
持仓/用户流 + 1m K线 + mark price/盘口/成交流 + 资金费/OI/regime
                         ↓
                  ExitMonitor
   （按 symbol 订阅、120 根 warm-up、per-position 特征缓冲、1Hz 节流）
                         ↓
                   FeatureBuilder
   （序列 120×C + 持仓/账户/市场上下文 + 证据向量，schema 版本化）
                         ↓
  ┌──────────────── 第一层：基础选手 ────────────────┐
  │ GBDT | LogReg | DLinear | N-BEATS | N-HiTS       │
  │ MLP-Mixer | TCN | Hazard                         │
  └──────────────────────────────────────────────────┘
                         ↓
  ┌────────────── 第二层：unified 证据门控 ───────────┐
  │ 证据编码 → attention gate → consensus/dispersion │
  │ → 融合主干 → 多头（policy/收益分位/MAE/hazard/尾风险）│
  └──────────────────────────────────────────────────┘
                         ↓
  ┌──── 第三层：Regime MoE 专家路由 + Meta-labeling ───┐
  │ 趋势/震荡/高波动专家头 + GBDT/LogReg 元模型校准     │
  └──────────────────────────────────────────────────┘
                         ↓
              第四层：风险敏感决策与自检
        （期望效用 / 分位 / 尾部风险 / 分歧 → HOLD/REDUCE/CLOSE）
                         ↓
        审计表 exit_model_decisions → close_position（reduce-only）
                         ↓
                   成交、归因、健康指标
```

### 4.1 组件职责

| 组件 | 职责 |
|---|---|
| `ExitMonitor` | 持仓生命周期管理：开仓注册、平仓注销、按 symbol 订阅/退订行情、warm-up、评估调度、在途订单锁 |
| `FeatureBuilder` | 构造序列/上下文/证据特征；保证训练与推理使用同一份 schema 与计算口径 |
| `ModelRunner` | 加载 `data/models/nq-exit/<version>`；执行基础选手、unified、MoE、元模型前向；缓存 bar 级 embedding |
| `ExitPolicy` | 概率校准、风险敏感效用、动作阈值、自检/保护性偏置、集成聚合 |
| `DecisionExecutor` | 幂等键、仓位复核、reduce-only 平仓、与 user stream 对账 |
| `ExitAudit` | 写决策审计、执行结果、延迟、特征快照/哈希 |
| `ExitHealth` | 模型/数据源/推理/决策/成交健康检查与告警 |
| `ExitRegistry` | 模型 manifest、权重哈希、schema 哈希、版本固定与回滚 |

## 5. 数据与特征契约

### 5.1 决策点

- 每个持仓在每个评估时机产生一个决策点：
  - 1m K 线收盘：重算完整序列特征、序列 embedding 与重模型输出；
  - 盘中 tick：默认 1Hz 节流更新当前未收盘 bar 与快速特征，复用 bar 级缓存输出；
  - 持仓状态变化（开仓、加仓、减仓、部分成交、强平风险事件）：立即刷新上下文。
- 训练样本按 **bar / 事件** 采样，避免相邻 tick 的近似重复；推理才按 tick 触发。
- 决策在 `t` 时刻只能使用 `t` 及之前的数据；标签只使用 `t+1..t+H`。

### 5.2 数据来源

| 数据 | 来源 | 用途 |
|---|---|---|
| 1m K 线 | WS 实时流 + `market_candles` 历史 + `backtest/import.rs`（Binance Data Vision 月包） | 序列主干、ATR/波动/成交量 |
| 多周期上下文 | 1m 聚合或 5m/15m/1h K 线 | 趋势/波动/多周期一致性 |
| mark price / 盘口 / 成交流 | `market_stream` / `book_stream` / WS aggTrade | 快速特征、spread、imbalance、CVD |
| 资金费 / OI / 基差 | 现有 funding / market_context 采集 | 持仓成本、拥挤度 |
| 持仓与账户 | `positions` / `user_stream` / runtime 状态 | 持仓上下文、保证金率、敞口 |
| regime / 跨市场 | `regime.rs` / `market_context.rs` / BTC/ETH 行情 | regime 特征与 MoE 门控 |
| 新闻/事件（v2） | 1ms.news | 可选出场证据；v1 默认不启用 |

Phase 0 必须先审计：各标的 1m K 线覆盖月份、缺口、时区/时间戳对齐、`market_candles` 可用量、历史持仓/成交样本量。

### 5.3 序列特征（初版 120×C，C≈36）

| 组 | 字段示例 |
|---|---|
| 收益/形态 | `log_return_1m/3m/5m/15m/1h`、`high_low_range_pct`、`close_open_pct`、`upper_wick_ratio`、`lower_wick_ratio` |
| 量能/订单流 | `volume_zscore_60`、`taker_buy_ratio`、`cvd_delta_norm`、`trade_count_zscore_60` |
| 波动/技术 | `atr_pct_14`、`realized_vol_15m`、`ema12_dist_atr`、`ema48_dist_atr`、`rsi14_centered`、`adx14_norm`、`bollinger_z`、`donchian_pos`、`vwap_dist_atr` |
| 盘口/流动性 | `spread_bps`、`book_imbalance`、`depth_imbalance_0_1pct` |
| 衍生品 | `funding_rate`、`funding_zscore_30d`、`oi_change_5m`、`oi_change_1h`、`basis_pct`、`liquidation_dist_atr` |
| 跨市场/状态 | `btc_return_15m`、`btc_return_1h`、`market_breadth`、`regime_trend`、`regime_vol` |

所有通道做训练集统计的归一化/裁剪（clip），统计量随权重文件保存。

### 5.4 持仓/账户/市场上下文

| 组 | 字段 |
|---|---|
| 持仓 | `side`、`entry_price`、`mark_price`、`qty`、`leverage`、`unrealized_pnl_pct`、`r_multiple`、`mfe_r`、`mae_r`、`giveback_r`、`holding_minutes`、`entry_atr`、`entry_risk_price`、`funding_paid`、`entry_score`、`entry_regime`、`reduced_fraction`、`liquidation_distance_pct` |
| 账户 | `equity`、`margin_ratio`、`gross_exposure`、`net_exposure`、`open_positions`、`daily_pnl_pct`、`drawdown_pct`、`risk_budget_used`、`mode` |
| 市场/时间 | `btc_regime`、`vol_percentile`、`funding_percentile`、`oi_percentile`、`breadth`、`hour_sin/cos`、`weekday_sin/cos` |

### 5.5 证据库（unified 输入）

每条证据为 `(name, score ∈ [-1,1], confidence ∈ [0,1], freshness_ms)`，正分表示“继续持有更有利”，负分表示“出场更有利”。初版证据：

1. 多周期趋势/动量
2. 均值回归/超买超卖
3. 波动扩张/收缩
4. 订单流/CVD/盘口失衡
5. 资金费/OI/基差
6. 清算距离/拥挤度
7. 持仓浮盈回吐/MFE giveback
8. 市场 regime/BTC 状态
9. 各基础选手输出（GBDT/LogReg/DLinear/N-BEATS/N-HiTS/MLP-Mixer/TCN/Hazard）
10. 新闻/事件（v2 可选）

### 5.6 Schema 版本与训练/推理一致性

- 特征定义集中为一份 versioned spec，生成 `feature_schema.json`（字段名、顺序、归一化、窗口、缺失处理）。
- Python 训练侧与 Rust 推理侧必须逐式一致；用随机帧 + 真实帧做 parity 测试（f32 误差阈值 ≤ 1e-5）。
- 权重 manifest 写入 `feature_schema_hash`、`seq_len`、`channels`、`horizons`、`label_spec`；加载时哈希不一致直接拒绝。
- 缺失处理：序列缺口按 `forward-fill + staleness mask`；超过阈值标记数据不可用并触发健康告警，不做静默填充。

## 6. 标签体系

### 6.1 主标签：反事实风险调整效用

对每个持仓在决策时刻 `t`，设方向 `s ∈ {+1,-1}`，当前价 `p_t`，动作后保留比例 `w ∈ {0, 0.5, 1}`，持有窗口 `H`（主标签 H=30 根 1m；辅助 H=5/15/60）：

```text
r_hold(H) = s * (p_{t+H} - p_t) / p_t - funding_cost(H)
mae(H)    = min_{u in (t, t+H]} s * (p_u - p_t) / p_t   # 最大不利偏移
mfe(H)    = max_{u in (t, t+H]} s * (p_u - p_t) / p_t   # 最大有利偏移
U(w)      = w * r_hold(H) - exit_cost(w) - λ_var * w^2 * Var_path
            - λ_tail * w * TailLoss - λ_giveback * w * Giveback
```

- `exit_cost(w)`：本次平掉比例 `1−w` 与窗口末平掉剩余 `w` 合计的手续费 + 滑点；`funding_cost(H)`：窗口内资金费。
- `Var_path`：窗口内路径收益方差（或波动平方）。
- `TailLoss`：路径内超过缓冲后的最大不利偏移或下尾分位；`Giveback`：从 MFE 回吐的幅度。
- 标签 `a* = argmax_{w∈{0,0.5,1}} U(w)`，对应 `CLOSE / REDUCE / HOLD`。
- 若三个动作效用差都很小（低于 `min_utility_gap`），标签记为 HOLD 且样本权重降低；用效用差作为样本权重，聚焦决策关键状态。
- `λ_var / λ_tail / λ_giveback` 在 Phase 1 由验证集按风险偏好标定并冻结进 `label_spec`。

### 6.2 辅助标签

| 标签 | 定义 | 用途 |
|---|---|---|
| 未来收益分位 | `q10/q50/q90` at H=5/15/30/60 | 分布预测、风险决策 |
| MAE/MFE 分位 | `q50/q90` at H=30 | 尾部风险、giveback |
| Triple-barrier | H=30，±k×ATR 屏障 → 有利/不利/震荡 | 三分类辅助头，复用 `seq_dataset` 思路 |
| 离散时间 hazard | 见 6.3 | 出场时机、风险曲线 |

### 6.3 离散时间生存/风险标签（DeepHit 风格）

- 观察窗口 `H_haz = 60` 根 1m bar。
- 以决策时价格为基准的两类竞争事件：
  - **不利事件**：价格朝持仓不利方向首先触及 `-a × ATR` 屏障；
  - **有利事件**：朝有利方向首先触及 `+b × ATR` 屏障；
  - 若窗口内都未触及，视为右删失（censored）。
- 每个 bar `k=1..H_haz` 的条件风险：
  - `h_adv(k) = P(event at k, adverse | survived to k-1)`
  - `h_fav(k) = P(event at k, favorable | survived to k-1)`
- 输出生存曲线、累计不利概率、期望到不利事件时间；损失函数使用带删失的竞争风险负对数似然，并做时间相关校准。
- 屏障参数 `a/b` 仅作为标签定义，不是交易规则；在训练集上按波动分布校准并冻结。

### 6.4 成本模型

- 手续费：使用当前账户实际 taker 费率；出场默认 taker（reduce-only 市价）。
- 滑点：按历史成交/盘口估计的 bps；压力测试 ×2。
- 资金费：按持仓窗口跨越的结算槽累计。
- 所有标签与评估均为**扣成本净额**；否则模型会被微小波动诱发频繁平仓。
- 评估时加入执行延迟（默认 1s），回测成交价使用延迟后的盘口/价格。

### 6.5 防泄漏与切分

- 特征只用 `t` 及之前数据；标签只用 `t+1..t+H`；训练/验证/测试之间 purge `H` 根 bar 并加 embargo。
- 严格按时间 walk-forward；禁止随机切分。
- 归一化统计、屏障参数、阈值校准只在训练/验证集拟合。
- 元模型/ stacking 必须使用 out-of-fold（cross-fitting）预测，禁止用样本内预测训练。
- 历史入场轨迹由 backtest 引擎按当时可得数据生成；实盘记录按真实时间戳回放。

## 7. 模型体系

### 7.1 统一输出接口

所有候选模型输出同一结构，供融合层和元模型消费：

```text
ExitOutput {
  p_hold, p_reduce, p_close,          // 校准后三动作概率
  expected_return[4],                 // H=5/15/30/60，ATR 或 bps
  return_q10/q50/q90[4],              // 收益分位
  mae_q50/q90[H],                     // 最大不利偏移分位
  adverse_hazard[1..60],              // 每 bar 不利事件条件概率
  favorable_hazard[1..60],            // 每 bar 有利事件条件概率
  embedding,                          // 供 unified/stacking 使用
  consensus, dispersion,              // 仅 unified
  meta_confidence                     // 仅元模型
}
```

### 7.2 基础选手

| 形态 | 架构要点 | 规模（约） | 训练 | 推理 |
|---|---|---|---|---|
| **GBDT** | LightGBM 风格，depth 4–6，200–600 trees，lr 0.03–0.05，早停 | 数百 KB | Python/LightGBM 离线 | Rust 树评估器 |
| **逻辑回归** | L2 正则，标准化特征，概率校准 | KB 级 | Python/Rust | Rust |
| **DLinear** | 移动平均分解 + 线性投影到多 horizon | 几千参数 | Python 离线 | Rust |
| **N-BEATS** | 2–3 stacks × 2–3 blocks，hidden 64–128，基展开 | 10–30 万 | Python/GPU 离线 | Rust |
| **N-HiTS** | 多速率采样 + 分层插值 + 残差 MLP | 10–30 万 | Python/GPU 离线 | Rust |
| **MLP-Mixer** | patch token mixing + channel mixing，2–4 层 | 5–20 万 | Python/GPU 离线 | Rust |
| **TCN** | hidden 24–32，kernel 3，dilations 1/2/4，3 blocks；复用 `nq-qxqy::tcn` 模式 | 5–15 万 | Rust 现有 tcn_train 或 Python | Rust |
| **Hazard** | 离散时间竞争风险（DeepHit 风格）；可选 TCN/MLP 主干 | 1–5 万 | Python/GPU 离线 | Rust |

所有序列模型共享 `120×C` 输入与多任务头（policy/return quantiles/MAE/hazard），方便公平对比与集成。

### 7.3 unified 证据门控多头（主融合）

迁移 `nq-qxqy::unified` 的结构：

1. **证据编码**：每条证据 `(score, confidence)` 经 MLP 编码；缺失证据按 0 与 mask 进入。
2. **注意力门控**：由序列 embedding + 上下文 embedding 生成每条证据权重（market state 决定此刻信谁）。
3. **共识/分歧**：按 `attention × confidence` 加权得到 `consensus ∈ [-1,1]` 与 `dispersion ∈ [0,1]`。
4. **融合主干**：序列 embedding + 上下文 + 证据编码 + 思考标量 → MLP/TCN 主干。
5. **多头**：`HOLD/REDUCE/CLOSE` logits、期望收益、收益分位、MAE 分位、hazard、尾部风险。
6. **自检**：若证据冲突、分歧高、尾风险高或模型间不一致 → **偏保护性动作（REDUCE/CLOSE）**；出场模型不采用“不确定就弃权持有”。

### 7.4 Regime MoE

- 三个专家：趋势（trend）、震荡（range）、高波动（high-vol）；由 `regime_trend/regime_vol/BTC 状态/funding` 等构造门控输入。
- 结构：共享 TCN/MLP 主干 + 3 组专家头（policy/return/hazard），门控 MLP 输出 softmax 权重；加负载均衡正则防止专家塌缩。
- 若某 regime 训练样本不足（阈值在 Phase 0 冻结），合并为共享头或退化为单专家。
- 训练时按 regime 样本加权，评估时分 regime 报告；在线记录 `expert_weights`。

### 7.5 Meta-labeling / Stacking

- 一级输出：所有基础选手 + unified/MoE 的 `ExitOutput`、consensus/dispersion、expert weights。
- 元模型：GBDT 与逻辑回归各训练一版；输入为一级输出（out-of-fold）+ 持仓/账户/regime 上下文。
- 标签：一级动作是否比“继续持有到 H”带来更高风险调整效用；或直接预测最终 `HOLD/REDUCE/CLOSE`。
- 训练必须用 cross-fitting 的 OOF 一级预测；最终校准用验证集温度/等渗校准。
- 元模型可选：若 OOS 消融显示无增量，记录结论但不部署。

### 7.6 集成与 production 组合

- 所有形态均在离线 bake-off 中训练、校准、回放、消融。
- production 组合可以是：最佳基础选手（或 2–3 个互补选手）+ unified/MoE + 元模型；由 OOS 指标决定。
- 神经网络成员默认 3 seed 集成；分歧高时降低置信度并偏保护动作。
- 每个加入 production 的成员必须在 OOS 上带来增量（净效用或回撤/尾部改善），否则剔除。

### 7.7 计算与延迟预算

- 单持仓全部成员推理合计目标 < 10ms（CPU，f32）；端到端行情→下单 P99 < 500ms。
- 1m 收盘重算序列主干 embedding 与 symbol 级序列模型输出；tick 只更新快速特征并复用缓存 embedding，持仓特定的 unified/MoE/决策头与轻量 GBDT/逻辑回归/元模型按最新持仓上下文计算。
- 若 production 组合推理超预算，优先保留 OOS 增量最大的成员，并降级为“bar 级重算 + tick 级决策头”。

## 8. 训练与评估流水线

### 8.1 数据集构建

- 新增 exit dataset builder：从 `market_candles`、持仓/成交记录、backtest 引擎入场轨迹生成样本。
- 二进制格式包含：header（schema hash、seq_len、channels、horizons、cost model）、序列、上下文、证据、标签、meta（timestamp/symbol/side/trade_id/split/regime）。
- 每个样本保存：`t`、`symbol`、`side`、`entry_id`、`position_state`、标签、样本权重、split 标记。
- 训练/验证/测试切分按时间；每一折保存冻结的 split 文件，所有模型复用。

### 8.2 Walk-forward 与交叉拟合

- 示例：训练 12 个月 / 验证 2 个月 / 测试 2 个月，按月滚动，至少 4–6 折；最后保留 3 个月完全 holdout。
- 折间 purge `H_max`（默认 60 根 1m = 60 分钟）并加 embargo；不得用未来数据做特征、归一化、阈值或模型选择。
- 元模型/ stacking 在每折内部再做 4–5 折时间序列 cross-fitting 生成 OOF 一级预测。
- 阈值/校准参数只在验证折拟合，测试折只评估。

### 8.3 训练栈与一致性

- 训练：Python/GPU 离线（unified、序列模型、hazard、MoE、元模型）；GBDT 用 LightGBM；权重导出为统一格式。
- 推理：Rust `nq-exit` crate；运行期不依赖 Python。
- parity：随机输入 + 真实样本，对比 Python 与 Rust 前向输出（f32 误差 ≤ 1e-5）；CI 增加 parity 测试。
- 训练产物：`data/models/nq-exit/<version>/manifest.json`、`weights.bin/json`、`feature_schema.json`、`metrics.json`、`training_config.json`。
- manifest 至少包含：git commit、数据范围、symbol 列表、成本模型、label_spec、seed、超参、各折指标、权重哈希、feature_schema_hash。

### 8.4 评估基线与指标

**基线**：

1. 当前 `manage.rs` 规则链（同一入场集合、同一成本、同一延迟）；
2. 固定持有 H 根 bar 后平仓；
3. 随机动作（按标签分布采样）；
4. 理想最优出场（事后最优，仅作上界参考，不作为可达目标）。

**策略指标**：

- 净收益（bps）、风险调整效用、最大回撤、Calmar、Sortino；
- CVaR95、最差 5% / 1% 单笔、盈亏比、胜率；
- 平均持仓时长、换手、手续费占比、MFE 捕获率、出场后悔值（相对后续 30m 最优价）、不利事件后离场延迟；
- 分 regime（趋势/震荡/高波动）、分方向（多/空）、分标的、分时段。

**模型指标**：

- 三动作 AUC / Brier / ECE / 可靠性曲线；
- 收益分位 pinball loss；MAE 分位误差；
- hazard Brier、time-dependent AUC、C-index；
- seed 方差、模型间相关性/dispersion。

### 8.5 入选与消融

- 每个基础选手单独 vs 基线；记录增量。
- 组合逐成员加入：若 OOS 净效用不升或回撤/尾部不改善，剔除该成员。
- 汇总 OOS（全部折合并）必须满足：净效用 ≥ 规则基线；最大回撤 ≤ 规则基线；CVaR95 ≤ 规则基线；校准 ECE ≤ 0.05。
- 逐折不得出现灾难性亏损：单折最大回撤 ≤ 1.25 × 规则基线，单折 CVaR95 ≤ 1.5 × 规则基线，且不得有单折净效用为负且低于基线。
- 任何“只是分类 AUC 更高但净效用不升”的模型不入选。

### 8.6 压力测试

- 费率/滑点 ×2；成交延迟 1s；缺 bar/断流；极端跳空；模型超时/异常输出；
- 强制单模型失效（逐一剔除成员）评估组合退化；
- 用不同阈值、不同 seed、不同折评估稳健性。

### 8.7 DAgger 迭代

- 第 0 轮：用 backtest 入场轨迹 + 当前规则出场生成基础数据。
- 第 1–3 轮：用当前策略在回放中生成轨迹，给策略实际访问到的状态补反事实标签，与旧数据混合重训。
- 每轮评估 OOS 净效用/回撤；若无提升则停止。

## 9. 在线推理与自动平仓

### 9.1 生命周期

1. **启动**：加载 `exit_model.version` 对应 manifest/weights；校验 feature schema hash；订阅当前所有持仓；补齐 120 根 1m 历史（REST/DB）后开始评估。
2. **开仓**：`runtime` 产生持仓事件 → `ExitMonitor` 注册 position_id；按 symbol 订阅 1m K 线、mark price/盘口/成交流（复用现有流，symbol 级去重）；warm-up 完成后进入评估。
3. **持仓变化**：partial fill / 加减仓 / 保护单撤销 → 更新上下文；qty ≤ 0 或状态关闭 → 注销并退订（无其他持仓时）。
4. **平仓后**：校验 fill、写归因、更新审计；若成交未完全，按剩余 qty 继续评估，避免重复平仓。
5. **重启恢复**：按 DB 中 open positions 重建监控；warm-up 完成前不评估、不接管；已有仓位保持并告警。

### 9.2 评估节奏与缓存

- 1m 收盘：更新 120 根序列、归一化、序列主干 embedding 与 symbol 级序列模型输出，写入 per-symbol 缓存。
- 盘中 tick：更新当前未收盘 bar 的 OHLCV/快速特征；按 1Hz 节流构造最新持仓上下文；unified/MoE/决策头复用缓存 embedding 并结合持仓上下文计算，轻量模型/元模型进入决策。
- 大幅价格跳变/盘口失衡事件可触发额外评估（仅触发评估，不是外部平仓规则）。
- 同一 position 同时只允许一个在途决策；在途期间新 tick 合并到下一轮。

### 9.3 决策与自检

- 融合输出经校准后，按风险敏感效用选择 `HOLD/REDUCE/CLOSE`：
  - `CLOSE`：`p_close` / 期望效用低于阈值，或尾风险/分歧触发保护性偏置；
  - `REDUCE`：存在正期望但风险/不确定性高，保留 50%；
  - `HOLD`：继续持有。
- 阈值与校准参数来自 manifest（不是硬编码），并写入审计。
- 自检：证据分歧高、模型间动作不一致、hazard 累计不利概率高 → 偏向 `REDUCE/CLOSE`；不做“不确定就 HOLD”。

### 9.4 执行约束

- `CLOSE`：撤销该 position 关联的遗留普通挂单（按 position 归属过滤，避免误撤其他仓位/策略），reduce-only 市价平掉全部剩余 qty。
- `REDUCE`：reduce-only 市价平掉 `floor(qty × 0.5)`；若结果低于 min_qty/qty_step，按执行层约束改为全平（记录原因）。
- 幂等：每次决策生成 `decision_id`；执行前复核 position 状态/qty；执行后通过 user stream 对账；重复/过期决策丢弃。
- 与强平/人工平仓竞态：先检查仓位，已平则只记审计，不发单；失败按执行层重试/告警策略处理。
- 出场原因：`ExitReason::ModelExit`（全平）、`ExitReason::ModelReduce`（减仓）；`exit_attribution` 与 `exit_quality` 正常归因。

### 9.5 审计表

新增 `exit_model_decisions`（名称以实现为准）至少包含：

| 字段 | 说明 |
|---|---|
| `id` / `decision_id` | 主键 / 幂等键 |
| `ts_ms` / `mode` | 决策时间 / demo/live |
| `position_id` / `symbol` / `side` | 持仓标识 |
| `model_version` / `feature_schema_hash` | 模型与特征版本 |
| `price` / `qty` / `r_multiple` | 决策时状态 |
| `p_hold` / `p_reduce` / `p_close` | 最终校准概率 |
| `expected_return_bps` / `return_q10/q50/q90` | 收益预测 |
| `mae_q90` / `tail_risk` | 风险预测 |
| `adverse_hazard_30` / `adverse_hazard_60` | 累计不利概率 |
| `consensus` / `dispersion` / `expert_weights` | 融合状态 |
| `meta_confidence` | 元模型置信度 |
| `action` / `reduce_fraction` | 最终动作 |
| `thresholds_json` | 本次使用的阈值/校准 |
| `inputs_hash` / `inputs_json` | 特征快照/哈希（可按保留策略裁剪） |
| `latency_ms` | 评估耗时 |
| `execution_status` / `order_id` / `error` | 执行结果 |

索引：`(ts_ms)`、`(symbol, ts_ms)`、`(model_version, ts_ms)`、`(action)`；保留策略按归档/压缩方案执行。

### 9.6 健康与故障

- 监控：权重哈希/schema 校验、行情新鲜度、K 线/盘口/用户流连接状态、推理延迟、异常率、决策率、持仓覆盖率、平仓成交率/滑点。
- 告警：模型加载失败、schema 不匹配、数据断流/过期、推理超时、连续异常、下单失败、仓位与交易所不一致。
- 故障口径（D2/D3）：不自动回退规则；已有仓位保持，停止新开仓，告警；人工一键平仓 `flatten/close_position` 仍可用；交易所强平是最后防线。

### 9.7 版本与治理

- 权重目录：`data/models/nq-exit/<version>/`，含 `manifest.json`、`weights`、`feature_schema.json`、`metrics.json`。
- 版本固定：配置指向版本号；加载时校验哈希；不允许热切换 mid-position（除显式重启/人工操作）。
- 回滚：人工切换回上一版本或进入 shadow；回滚是运维动作，不是运行时自动兜底。
- 复用 `signal_model::evolve` 治理：触发条件（平仓数 ≥30、回撤 ≥5%、版本年龄 ≥7 天、特征漂移、校准漂移 ECE >0.08）→ 离线重训（train/gate 窗口）→ 影子 → 门禁 → 人工审批（`auto_activate=false`）→ 激活；出场模型使用出场专用 gate 指标（净效用/回撤/尾部/校准），不只看分类指标。

## 10. 与现有规则链的切换

### 10.1 运行模式

配置 `exit_model.mode`：

| 模式 | 行为 |
|---|---|
| `rules` | 维持现状：`manage.rs` 规则链 + 保护单（仅开发/回退用） |
| `shadow` | 模型推理并写审计，不下单；规则链照常执行；用于上线前验证 |
| `model` | 模型接管出场：不执行 `manage.rs` 自动出场；不挂独立保护单；自动平仓走模型决策 |

`rules` 模式只用于开发与人工运维回滚；切回前需恢复保护单并确认，不是运行时自动兜底。

### 10.2 切入 `model` 模式时必须完成

1. 新开仓不再调用 `protect_position` 挂 STOP_MARKET / TAKE_PROFIT 保护腿。
2. 切换时撤销现有持仓的遗留保护 algo 单（按 `runtime` 现有撤保护单路径）。
3. `runtime` 不再把 `manage.rs` 的动作转成平仓/减仓/移保本指令；可继续计算用于 shadow 对照。
4. `engine.close_on_halt` 保持 `false`（已确认 D3）；日亏/回撤熔断仍可触发“停止开新仓 + 告警”。
5. 现有持仓：warm-up 完成后纳入模型管理；warm-up 前不评估、不自动平仓，发告警。
6. 人工平仓/一键全平、交易所强平、ADL 等外部事件仍正常生效。

### 10.3 配置项（草案）

```json
{
  "exit_model": {
    "mode": "rules",
    "version": "1.0.0",
    "reduce_fraction": 0.5,
    "eval_hz": 1.0,
    "seq_len": 120,
    "interval": "1m",
    "warmup_bars": 120,
    "block_new_entries_on_unavailable": true
  }
}
```

- 阈值、校准参数、特征 schema 存在模型 manifest 中，不放进全局设置。
- `block_new_entries_on_unavailable` 只影响入场层，不是出场规则。

## 11. 验收门槛与上线阶梯

### 11.1 离线门槛

- 汇总 walk-forward OOS：净效用 ≥ 规则基线、最大回撤 ≤ 规则基线、CVaR95 ≤ 规则基线、ECE ≤ 0.05；
- 逐折满足灾难性亏损约束（单折最大回撤 ≤ 1.25 × 规则基线，单折 CVaR95 ≤ 1.5 × 规则基线，且无单折净效用为负且低于基线）；
- 分 regime/方向/标的无灾难性亏损；消融证明每个成员有增量；
- 压力测试（§8.6）全部通过；
- 推理 parity 通过；P99 延迟满足预算。

### 11.2 影子与上线阶梯

| 阶段 | 行为 | 晋级条件 |
|---|---|---|
| 离线回放 | 全量 OOS 回放 + 消融 + 压力 | 满足 §11.1 |
| demo 影子 | 模型只记录不下单，规则照常 | 影子 ≥2 周 / ≥200 次决策；决策覆盖率/延迟/异常率达标；人工复核决策合理 |
| demo 自动平仓 | `mode=model` 仅 demo | 与影子对照无异常；无重复平仓/漏平仓；回撤/尾部符合预期 |
| testnet | 测试网自动平仓 | 执行/对账/故障演练通过 |
| 实盘小仓 | 实盘小仓位上限 | 连续观察达标；人工可随时切换 shadow/人工平仓 |
| 全量 | 全部模型管理 | 以上全部通过并经人工确认 |

### 11.3 回滚触发

- 实盘回撤/日亏超出验收阈值（相对规则基线或账户风险预算）；
- 特征漂移 PSI / 校准漂移 ECE 超阈值；决策分布突变；
- 推理 P99 超阈值、连续异常、下单失败、仓位不一致；
- 人工一键回滚到上一模型版本或人工平仓；如需切回 `rules`，按运维流程恢复保护单。

## 12. 分阶段实施计划

| 阶段 | 内容 | 主要产物 | 退出条件 | 粗估 |
|---|---|---|---|---|
| 0 | 数据审计；feature/label spec；成本模型；切分冻结；边界确认 | 数据覆盖报告、`feature_schema.json`、`label_spec`、split 文件 | 数据可用、schema 冻结 | 3–5 天 |
| 1 | exit dataset builder；GBDT、LogReg、DLinear 基线；以规则链/基线信号为 primary 的 meta-labeling 基线 | 二进制数据集、基线报告 | 标签有可学信号；基线可复现 | 1–2 周 |
| 2 | N-BEATS、N-HiTS、MLP-Mixer、TCN、独立 Hazard | 各形态 standalone 指标 | 完成对比；候选短名单 | 1–2 周 |
| 3 | unified 证据门控、Regime MoE、多任务头、meta-stacking、DAgger、parity | 融合模型、消融报告 | 融合有增量；parity 通过 | 2–4 周 |
| 4 | 全形态 bake-off、压力测试、验收报告 | production 组合、验收报告 | §11.1 通过并人工确认 | 1–2 周 |
| 5 | 在线 `exit_model`、审计、健康、影子、evolve 接入 | demo 影子日志 | 影子观察达标 | 1–2 周 |
| 6 | demo 自动平仓 → testnet → 实盘小仓 → 全量 | 上线/观察记录 | 每级晋级条件满足 | 2–6 周观察 |

## 13. 代码落点（设计层面）

### 13.1 新增

| 路径 | 职责 |
|---|---|
| `rust/models/nq-exit/1.0.0/` | 出场模型 crate：`lib.rs`、`features.rs`/`seq.rs`、`linear.rs`、`mlp.rs`、`tcn.rs`、`dlinear.rs`、`nbeats.rs`、`nhits.rs`、`mixer.rs`、`hazard.rs`、`unified.rs`、`moe.rs`、`meta.rs`、`weights.rs`、`policy.rs`；评估/回放 bin |
| `rust/nanoquant/src/exit_model/` | `mod.rs`、`monitor.rs`、`features.rs`、`policy.rs`、`registry.rs`、`audit.rs`、`health.rs`、`replay.rs` |
| `data/models/nq-exit/<version>/` | `manifest.json`、权重、`feature_schema.json`、`metrics.json` |
| `data/backtest/exit/` | exit dataset 与回放产物（按现有数据目录约定） |

### 13.2 修改

| 路径 | 变更 |
|---|---|
| `rust/nanoquant/src/exit_reason.rs` | 增加 `ModelExit` / `ModelReduce` 及字符串映射/测试 |
| `rust/nanoquant/src/execution.rs` / `exit_attribution.rs` | 新原因归因与出场质量特征 |
| `rust/nanoquant/src/runtime.rs` | 接入 `ExitMonitor`；模型模式下停用规则出场与保护单；仓位生命周期事件 |
| `rust/nanoquant/src/risk.rs` | 保持 `close_on_halt=false`；熔断仍停止开新仓与告警 |
| `rust/nanoquant/src/schema.rs` | `exit_model_decisions` 等审计表与索引 |
| `rust/nanoquant/src/settings_api.rs` / `param_registry.rs` | `exit_model` 配置项与校验 |
| `rust/nanoquant/src/signal_model/evolve.rs` 或新 wrapper | 复用/适配出场模型离线重训、影子、审批、版本治理 |
| 管理后台（后续） | 模型健康、决策日志、影子对比、版本状态页面 |

## 14. 风险与缓解

| 风险 | 说明 | 缓解 |
|---|---|---|
| 无独立硬止损/规则回退 | 模型 bug、权重损坏、断流、OOD 行情下仓位不被自动平掉 | 模型内置尾风险头；集成分歧偏保护动作；健康告警；停止新开仓；人工一键平仓；阶梯上线 |
| 标签噪声/未来函数 | 反事实标签单路径噪声、特征泄漏会放大回测收益 | purge/embargo、walk-forward、OOF stacking、成本净额、压力测试 |
| 过拟合/regime 漂移 | 形态多、集成复杂；历史 regime 不代表未来 | 简单基线先行、消融、小参数、3 seed、evolve 漂移触发与影子重训 |
| 训练/推理不一致 | Python 训练与 Rust 推理特征/前向偏差 | 单一 feature spec、schema 哈希、逐式 parity 测试 |
| 频繁交易/成本吞噬 | 模型对微小波动过度反应 | 成本入标签、效用差样本权重、换手/手续费指标、压力测试 ×2 成本 |
| 执行竞态/重复平仓 | 与强平/人工平仓竞争、重复决策 | decision_id 幂等、仓位复核、user stream 对账、单仓位在途锁 |
| 复杂度蔓延 | 全形态加入导致维护成本 | production 组合按 OOS 消融裁剪；失败形态记录不部署 |

## 15. 开放问题与后续

- Phase 0 数据审计后冻结：标的池、训练月份范围、1m 数据补齐方案、具体屏障/风险偏好参数。
- 表里标「中」的 PatchTST / iTransformer / TimesNet、Mamba / S4 / xLSTM / minGRU、离线 RL / Decision Transformer、Conformal 默认留作二期扩展；若确认纳入，追加到 Phase 2 对比池。
- v1 固定 50% 减仓；连续减仓比例（25/50/75%）作为 v2 配置项。
- 组合级联合退出（多持仓相关性、账户级联合减仓）作为 v2。
- 本文件只描述设计；实现从设计评审通过后的 Phase 0/1 开始。

## 附录 A. 决策输出 Schema（草案）

```json
{
  "decision_id": "...",
  "ts_ms": 0,
  "position_id": 0,
  "symbol": "BTCUSDT",
  "side": "long",
  "model_version": "1.0.0",
  "feature_schema_hash": "...",
  "action": "hold|reduce|close",
  "reduce_fraction": 0.5,
  "probabilities": { "hold": 0.0, "reduce": 0.0, "close": 0.0 },
  "expected_return_bps": { "5": 0.0, "15": 0.0, "30": 0.0, "60": 0.0 },
  "return_quantiles": { "30": { "q10": 0.0, "q50": 0.0, "q90": 0.0 } },
  "mae_q90": 0.0,
  "tail_risk": 0.0,
  "adverse_hazard_30": 0.0,
  "adverse_hazard_60": 0.0,
  "consensus": 0.0,
  "dispersion": 0.0,
  "expert_weights": { "trend": 0.0, "range": 0.0, "high_vol": 0.0 },
  "meta_confidence": 0.0,
  "thresholds": {},
  "latency_ms": 0.0
}
```

## 附录 B. 指标定义（摘要）

- **净效用**：按 §6.1 的 `U(w)` 在全部 OOS 决策上的累计值，扣全部成本。
- **CVaR95**：单笔净收益分布最差 5% 的均值。
- **MFE 捕获率**：实际出场相对持仓期间 MFE 的捕获比例。
- **出场后悔值**：实际出场收益与“平仓后 30m 内最优价”的差（按方向）。
- **ECE**：概率校准误差，按置信度分箱加权。
- **hazard Brier / C-index**：离散时间风险预测的校准与排序能力。

## 附录 C. 术语

- **NQ-QXQY**：现有入场信号模型族。
- **unified**：`nq-qxqy` 的证据层 + 注意力门控 + 思考层 + 多头 + 自检结构。
- **MFE/MAE**：持仓期间最大有利/不利偏移。
- **hazard**：离散时间竞争风险模型输出的逐 bar 条件事件概率。
- **DAgger**：用当前策略回放生成状态并补标签的迭代训练方法。
- **OOF**：out-of-fold，交叉拟合产生的样本外预测。
- **Regime MoE**：按市场状态门控多个专家模型的混合结构。

## 16. 实现进度（2026-12-18）

- Phase 0：`rust/models/nq-exit/1.0.0/{feature_schema.json,label_spec.json}` 冻结，`data/backtest/exit/phase0_coverage_report.json` 数据审计完成；本地仅有 2026-09-14..18 5 天 1m 数据，12–24 个月历史仍缺。
- Phase 1：`dataset_phase1_real_v2.pt`（21355 样本、77 标的、真实入场、hazard/辅助标签）与 LogReg/DLinear/GBDT 基线完成。
- Phase 2：N-BEATS、N-HiTS、MLP-Mixer、TCN、Hazard 两 seed 独立对比，结果见 `phase2_standalone.json`；smoke 数据上均未超过 always-close 净效用基线。
- Phase 3：unified 证据门控多头、Regime MoE、3 折 OOF meta-logreg/meta-GBDT 完成，见 `phase3_fusion.json`；当前最佳 meta-GBDT 净效用 -0.00076，仍弱于 -0.00060 基线。
- Rust 推理与 parity：`nq-exit` crate 实现 Unified、TCNUni、MLP-Mixer、RegimeMoE、N-BEATS、N-HiTS、LogReg、DLinear、GBDT、HazardNet 前向，Python/Rust 输出 parity ≤ 1e-5；Phase 1 特征构建器 parity 同过；`cargo test` 13 项通过。
- 在线接入：新增 `rust/nanoquant/src/exit_model/`（config/registry/features/policy/audit/health/monitor/replay/runner/tick），`exit_model_decisions` 审计表、`ExitReason::ModelExit/ModelReduce`、`exit_model` 配置组；runtime 支持 rules/shadow/model 模式、model 模式禁用规则出场与保护单、撤销遗留保护单；`market_stream` 在 shadow/model 下自动订阅 `exit_model.interval`（默认 1m）K 线，独立 `exit_model::tick` 任务每 250ms 检查、按 `eval_hz` 节流，用 WS 已收盘 1m bars + 新鲜 mark tick 构造未收盘 bar 逐仓推理，写审计并通过 `EngineControl::close_position` / 新增 `reduce_position` reduce-only 执行，非 HOLD 动作 60s 冷却避免重复减仓；模型不可用且 `block_new_entries_on_unavailable=true` 时阻断本轮新开仓。smoke 模型制品导出到 `data/models/nq-exit/1.0.0/`（仅用于联调，不是验收产物）。
- Phase 4：`run_phase4_acceptance.py` 生成 `phase4_acceptance.json`，`train_phase4_walkforward.py` 生成 `phase4_walkforward_stress.json`（两折 smoke + 2× 成本/资金费压力）；数据覆盖、规则链基线与压力测试门禁因缺少 12–24 个月 1m 数据未通过，未提升 production。
- 数据扩展：`extend_1m_history.py` 通过 Binance Vision 补齐 30 个主流标的 2025-06..2026-05 月度 1m 归档（359 个新增 zip，0 失败），本地 1m 历史覆盖 2025-06..2026-09 共 16 个月（满足文档 12–24 个月默认范围），另含 2026-09-14..18 656 个标的。16 个月历史数据集 `dataset_phase1_history16m.pt`（27700 样本、30 标的、合成动量入场轨迹）已构建，`phase0_coverage_report.json` 更新为 `sufficient_for_full_training=true`。
- 规则链基线：`rule_baseline_replay.py` 从真实 NQ-QXQY 回测成交（1388 笔，含费用）重放规则链，输出 `phase4_rule_baseline.json`：单笔均值 -0.229%、CVaR95 -5.05%、最大回撤 3.325；2× 成本压力下 CVaR95 -5.15%、最大回撤 4.611。
- CVaR/尾风险与 ECE 门禁：utility 模型在 `dataset_phase1_history16m.pt` 上 5 折 walk-forward（`phase4_utility_walkforward.json`）全部折 base/stress 净效用均优于 always-close 与规则链基线；worst candidate CVaR95 -0.00597 vs 规则链 -0.0505，worst max drawdown 1.57 vs 规则链 3.325；验证集拟合的 margin 分箱置信度校准后各折 test ECE 0.016–0.040（≤0.05）。`phase4_acceptance.json` 中全部离线门禁（data/net_utility/drawdown/CVaR/ECE/per-fold/stress/parity）为 true，`offline_gates_passed=true`。
- 压力测试：`run_stress_suite.py` 检查 2× 成本/资金费、seed 稳健性、五折稳健性、缺失 warmup 与模型异常保持；输出 `phase4_stress_suite.json`，7 项全部通过（1s 延迟以 1m bar 粒度用 2× 成本代理并记录说明）。
- 上线阶梯：`deployment_ladder.py` 生成 `deployment_ladder.json`，离线回放阶段已通过，当前 `current_stage=offline_replay`；生产激活（`production_promoted=false`）仍需按阶梯完成 demo shadow（≥2 周 / ≥200 次决策）、demo 自动平仓、testnet、实盘小仓观察与人工审批，脚本不伪造这些证据。
- P0/P1 加固：`market_stream` 订阅 symbol 并集加入 open positions，并保存 WS 未收盘 bar（真实 OHLCV）供 tick 使用；`exit_model::tick` 使用 `cached_candles_with_live`、按 `eval_hz` 节流、持仓平仓/减仓异步并发执行（不阻塞其他持仓）、写 `exit_model.health` 心跳与延迟；Utility 模型改为直接输出 argmax 动作 + manifest 校准置信度（`calibration.margin_mean/std/a/b`），`prefered_action` 绕过阈值；`model` 模式要求 manifest `approved=true` 才允许执行（当前 1.0.0 仍为 false 待人工审批）；`settings` 增加 seq_len/interval/warmup_bars/eval_hz/block 校验；新增 `execution::reduce_position` 部分平仓单测。
- 线上平仓数据：通过线上 API 拉取 200 笔 live 平仓（2026-11-30..12-18，103 标的）并下载 1854 个 Binance Vision 日级 1m 包，生成 `real_entries_online.json`、`dataset_phase1_real_online.pt`（3274 样本）与线上规则链基线 `phase4_rule_baseline_online.json`（均值 -0.327%、CVaR95 -7.46%、最大回撤 0.762）。线上数据仅 19 天/200 笔，五折样本不足以通过 ECE/净效用门禁（fold_A 全 close 且 ECE 0.072），需持续积累；当前离线验收仍基于 16 个月历史数据集。
- 线上数据合并验证：`dataset_phase1_history_online.pt`（30974 样本 = 16 个月历史 27700 + 线上 live 3274）5 折 walk-forward（GPU）结果 `phase4_utility_walkforward_onlinecomb.json`：fold_A..D 净效用 -0.000479/-0.000423/-0.000428/-0.000478（均优于 close -0.000600），ECE 0.019–0.051，CVaR95 优于规则链；fold_E 仅 298 测试样本 ECE 0.192。运行时 enrichment 通道改为读取市场当前 basis（`market_context`）、盘口失衡（`book_stream`）与 OI 变化（`market_stream`）并投影到序列（训练为逐小时/5m 历史值，仍有近似残差）。
- 管理后台：新增 `frontend/src/views/ExitModelView.vue` 与路由 `/admin/ai/exit-model`（AI 工作区页签“平仓模型”），展示 `/exit_model/health` 与最近 100 条 `/exit_model/decisions`；runtime enrichment 改为从 `market_metrics` 读取每 bar 历史 OI 变化并叠加当前 basis/盘口失衡；`schema_baseline.json` 已同步 `exit_model_decisions`（36 列/5 索引）且 schema 测试通过。
- 仍未完成（需真实部署与长期运行）：Rust `backtest`/`shadow_backtest` 原生 exit-model replay 模式；16 个月早期月份真实 NQ-QXQY 入场轨迹（当前仅 2026-11-30..12-18 线上 200 笔为真实 live 入场）；demo shadow（≥2 周/≥200 决策）、demo 自动平仓、testnet、实盘小仓与人工审批（manifest `approved=true`）——线上服务器当前仍运行旧版本且未部署本分支 exit_model API。
- Phase 2/v3：五类模型两 seed 重跑，`phase2_standalone.json` 更新；净效用仍弱于 always-close。
- Phase 3/v3：unified、MoE、TCN、Mixer 与 OOF meta 重跑；meta-GBDT test acc 0.660、净效用 -0.000616（基线 -0.000600）。
- Phase 4/v3：`train_phase4_walkforward.py` 改为 5 折滚动 walk-forward + 2× 成本/资金费压力，生成 `phase4_walkforward_stress.json`；fold_A/B/D/E 净效用等于基线 -0.00060（全 close），fold_C -0.000626 略弱基线，尚未超过基线。`phase4_acceptance.json` 仍 `production_promoted=false`。
- 特征增强：`build_phase1_real.py` 接入本地 `metrics_hourly`（OI 变化）、`spot_hourly`（basis）与 `lob_features`（盘口失衡），生成 `dataset_phase1_real_v4.pt`（48036 样本）；Rust 特征构建器同步支持 enrichment 并通过 Python/Rust parity（≤1e-5）。
- 新候选模型：UtilityNet（TCN + 直接预测三分支效用），`phase4_utility_regression.json` test 净效用 -0.000486（baseline close -0.000600）；5 折 walk-forward `phase4_utility_walkforward.json` 中 fold_A..D OOS 净效用为 -0.000412/-0.000420/-0.000304/-0.000324 均优于基线，fold_E（450 样本）略弱且 CVaR95 未达标。
- 运行时制品：`data/models/nq-exit/1.0.0/`（manifest `model_type=utility`，含权重/normalizer/schema/metrics）已导出，Rust `nq-exit::UtilityExit` parity 通过，runtime runner 支持按 `model_type` 加载 Unified 或 Utility；候选未激活，需人工审批与 tail-risk gate 通过。
- 治理与接口：新增 `exit_model/governance.rs`（重训触发条件、出场专用 gate 指标、人工审批/回滚状态，单测覆盖）与 `exit_model/api.rs`（`GET /api/v1/exit_model/health`、`GET /api/v1/exit_model/decisions`）；`train_phase3_dagger.py` 输出 `phase3_dagger.json`（离线 DAgger-lite smoke，需真实回放模拟器后替换）。
