# 方向信号边际验证方案（Edge Validation Plan）

> 状态：预注册（pre-registered）。本文件在任何新数据结果产生之前固定实验矩阵、成本口径与判定规则，运行后不得根据结果修改主判定。

**目标：** 回答一个问题——现有方向信号在**生产几何**与**真实成本**下，是否具备可上线的净期望。

**依据：** 已完成的 5 步验证（原始 score、Bayes error、特征对齐、5m 路径盈亏比、叠成本）。

---

## 0. 一页结论

5 步验证已经确认的事实：

| 结论 | 证据 | 状态 |
| --- | --- | --- |
| 方向信息存在但微弱 | AUC 0.549(up) / 0.577(down)，337k 样本 z≈50；时序 IC 中位 +0.0237，74% 标的为正 | 确证 |
| 不存在截面信息 | 截面 IC −0.0047，仅 38% 周为正 | 确证 |
| 标签与特征对齐不是主因 | 参数扰动翻转率 2.9%–3.6%；Python/Rust 复算 0 不一致；两处上下文 bug 修复后 AUC 未变 | 确证 |
| 模型最强能力在 flat | flat AUC 0.704，显著高于 up/down | 待基线对照 |
| 盈亏比在 2R 几何下有泄漏 | 设计 2.0，实测 1.5–1.8，时间止损与路径截断吃掉 10%–25% | 确证 |
| 成本量级 | 中位 ATR≈1.4%，1R≈1.7%，往返 0.12% ≈ 0.07R | 确证 |
| 净期望卡在 0 附近 | 多头毛超额 +0.174R / +0.282R，扣成本 +0.10R / +0.21R；样本仅 17–44 笔；空头无增量 | 弱证据 |

仍缺两格，且这两格决定完全不同的结论：

| | 下跌窗口 | 上涨窗口 |
| --- | --- | --- |
| 1R 几何 | 已有 | 缺 |
| 生产几何（2.5/2.0 ATR + 8h 时间止损 + 移动止损） | 缺 | 缺 |

本方案补齐这两格，并按预注册规则给出 **通过 / 弱通过 / 不通过 / 样本不足** 四选一结论。

---

## 1. 为什么必须补这两格

1. **下跌窗口的绝对期望天然为负。** 步骤 4 中无条件全做多的期望是 −0.120R，信号多头 −0.209R；信号的 +0.174R 是相对同时点同向基线的超额。若上涨窗口里该超额消失或转负，说明这是防御性/反转信号，只能做下行敞口过滤，不能作为多头开仓依据。
2. **1R 口径不是生产口径。** 生产是 SL 2.0×ATR、TP 2.5×ATR，即设计盈亏比 1.25R；步骤 4 的 1R:1R 与 2R:1R 都不是生产几何。步骤 4 已证明 2R 口径下实测盈亏比只有 1.5–1.8，必须直接测生产口径。
3. **成本是唯一还能改变的变量。** 若生产几何 + taker 成本净期望为零，maker 成本（往返 4bps 量级）是最后一根杠杆；必须在同一口径下并列测两档成本，才能决定是否值得改执行链路。

---

## 2. 目标与非目标

### 目标

- G1：补齐「信号阈值 × 几何 × regime 窗口 × 成本」四维矩阵，输出每个格子的 n、胜率、实测盈亏比、净期望、分块 bootstrap 置信区间。
- G2：用 ATR 分位基线对照 flat AUC，判断模型是否存在 ATR 之外的增量波动信息。
- G3：产出可复核的 `trades.csv` / `summary.json` / `inventory.json`，任何人可用同一命令复现。
- G4：按预注册规则给出上线/降级/停止的结论，避免事后解释。

### 非目标

- 不重训模型、不新增特征、不调整模型权重与阈值。
- 不新增策略，不改 16 策略竞争逻辑与分数区间规则。
- 不改线上引擎参数，不自动启用任何开关。
- 不恢复 regime 方向门禁——regime 在本方案中只作为**分析标签**，不参与开仓判定。
- 不做截面/排序方向（截面 IC≈0，已证伪）。
- 不把 maker 成交概率当作既成事实；maker 必须列出成交假设并做压力档。

---

## 3. 预注册判定规则

### 3.1 主终点（Primary endpoint）

- 方向：**多头**
- 几何：**G3 生产几何**
- 成本：**C1 taker**
- 决策周期：1h（模型原生）；路径周期：5m
- 阈值：0.48 / 0.52 / 0.56 / 0.60（0.60 为当前生产最低分）
- 窗口：W_down、W_up 各一个（按第 7 节规则冻结）
- 主终点格子数：4 阈值 × 2 窗口 = 8

### 3.2 判定

| 结论 | 条件（全部满足才成立） | 后续动作 |
| --- | --- | --- |
| **通过** | 两个窗口净期望均 > 0；每窗口 n ≥ 100；分块 bootstrap 95% CI 下界均 > 0；0.48→0.60 至少 3 个相邻阈值净期望单调不降；合格标的（n≥20）中 ≥60% 标的净期望为正；BH-FDR q=0.10 下主终点显著 | 进入 paper trading，用 maker 执行验证真实成本 |
| **弱通过** | 仅一个窗口通过，另一个窗口净期望 ≤ 0 或 CI 含 0 | 只作为防御/敞口过滤器，禁止作为独立多头信号 |
| **不通过** | 两个窗口 n ≥ 100 且净期望 ≤ 0，或 CI 上界 < 0 | 停止方向模型投入 |
| **样本不足** | 任一窗口 n < 100 | 扩样本后重跑；**禁止降低阈值或改判定规则** |

### 3.3 空头

空头为**探索性终点**：只有 G3 + C1 下两个窗口净期望均 > 0、每窗口 n ≥ 100 才保留；否则在信号层关闭空头，不进入组合层验证。

### 3.4 flat 基线

- 独立假设 H_flat：模型 flat AUC 相对 ATR 分位基线 AUC 的增量 ≤ 0.02。
- 增量 ≤ 0.02 或 bootstrap CI 含 0：flat 只是波动率聚集的重述，不据此新建门控。
- 增量 > 0.02 且 CI 下界 > 0：可作为仓位/波动率门控候选，另立验证，不在本方案内上线。

### 3.5 多重比较

- 主终点 8 格为一族，BH-FDR q=0.10。
- 敏感性/探索性格子单独成族，标注 `exploratory`，同样做 FDR；孤立显著不算通过。
- `summary.json` 必须写入实际检验格子总数，供 deflated 指标计算（`trials = 格子总数`）。

---

## 4. 实验矩阵

### 4.1 主实验（8 格）

| 维度 | 取值 |
| --- | --- |
| 方向 | long |
| 几何 | G3 生产几何 |
| 成本 | C1 taker |
| 阈值 | 0.48 / 0.52 / 0.56 / 0.60 |
| 窗口 | W_down / W_up |

### 4.2 敏感性（不参与主判定）

| 编号 | 变化 | 目的 |
| --- | --- | --- |
| S1 | G1 = TP 1R / SL 1R | 复现步骤 4 |
| S2 | G2 = TP 2R / SL 1R | 复现步骤 4 的 2R 口径 |
| S3 | C2 maker 乐观（2bps、无滑点、成交率 100%） | 成本上限 |
| S4 | C3 maker 压力（2bps + 2bps 逆向选择、成交率 70%） | 成本下限 |
| S5 | funding on | 资金费影响 |
| S6 | short side × G3 × C1 | 空头是否保留 |
| S7 | G4 生产几何 + 移动止损/保本（从当前线上配置快照读取） | 完整生产规则 |

### 4.3 探索性

- 按标的分布（median/IQR、正期望标的占比）。
- 按 exit_reason 分解（tp / sl / timeout / gap）。
- 阈值 0.50 / 0.54 / 0.58 的插值曲线（仅画图，不参与判定）。

### 4.4 几何定义

设决策 bar 收盘时 ATR14(1h) 为 `A`，入场价为下一根 1h 开盘。

| 几何 | 止损 | 止盈 | 时间止损 | 备注 |
| --- | --- | --- | --- | --- |
| G1 | 1R = 1.2A | 1R | 8 根 1h | 复现步骤 4 |
| G2 | 1R = 1.2A | 2R | 8 根 1h | 复现步骤 4 |
| G3 | 2.0A | 2.5A（1.25R） | 8 根 1h | 生产口径 |
| G4 | 2.0A | 2.5A | 8 根 1h + 生产移动止损 | 读取线上配置快照 |

`R` 统一按**实际止损距离**计价：`risk_price = |entry − stop|`，所有盈亏折算为 R 倍数；同时输出价格百分比，避免与杠杆混淆。

### 4.5 成本定义

| 档案 | taker | maker | 滑点 | 点差 | 成交假设 | 往返量级 |
| --- | --- | --- | --- | --- | --- | --- |
| C1 taker | 5bps | — | 1bps | 2bps | 100% | ≈14bps |
| C2 maker 乐观 | — | 2bps | 0 | 0 | 100% | ≈4bps |
| C3 maker 压力 | — | 2bps | 2bps 逆向选择 | 0 | 70% | ≈8bps + 30% 不成交 |

未成交信号记为 `no_fill`，不计入胜率，但计入信号总数与成交率统计。

---

## 5. 实现方案

### 5.1 新增模块

**文件：** `rust/nanoquant/src/backtest/signal_path.rs`

**职责：** 单信号路径模拟器。一个信号 → 一笔独立交易，不受组合仓位上限、同向限制、保证金占用影响，避免把信号质量与组合约束混在一起。

核心类型：

```rust
pub struct SignalPathConfig {
    pub symbols: Vec<String>,
    pub decision_timeframe: String, // "1h"
    pub path_timeframe: String,     // "5m"
    pub start_ts: i64,
    pub end_ts: i64,
    pub thresholds: Vec<f64>,
    pub geometries: Vec<GeometrySpec>,
    pub cost_presets: Vec<CostPreset>,
    pub atr_period: usize,
    pub time_stop_bars: usize,
    pub funding: bool,
    pub window_label: String,       // down/up/flat，仅标签
    pub bootstrap_iters: usize,
    pub seed: u64,
}

pub struct GeometrySpec {
    pub name: String,        // g1/g2/g3/g4
    pub sl_atr_mult: f64,
    pub tp_r_mult: f64,
    pub trailing: bool,
}

pub struct CostPreset {
    pub name: String,        // taker/maker/maker_stress
    pub fee_bps: f64,
    pub slippage_bps: f64,
    pub spread_bps: f64,
    pub fill_rate: f64,      // 1.0 = 全部成交
}
```

流程：

1. 加载两份数据：决策数据集 = 1h K 线；路径数据集 = 5m K 线。**模型只吃 1h 数据**，5m 只用于路径模拟，避免把 5m 序列喂进按 1h 校准的模型。
2. 对每个 1h 收盘时刻 `ts`，调用 `crate::backtest::strategy::signals_at(&decision, &config, ts)` 获取全部标的信号；缓存同一 `ts` 的结果。
3. 对每个信号：按阈值筛选（`|score| ≥ threshold` 且方向一致），入场 = 下一根 1h 开盘（`ExecutionMode::NextOpen`），记录 ATR14、stop/tp 价格。
4. 从入场时刻起遍历 5m bar：
   - 开盘跳空穿越止损/止盈：按开盘价成交；
   - 同一 5m bar 同时触及止损与止盈：按止损成交（与引擎保守口径一致）；
   - 时间止损：持有满 `time_stop_bars` 根 1h（即 `time_stop_bars × 12` 根 5m）后按收盘价退出；
   - G4 的移动止损/保本从线上配置快照读取，并在输出元数据记录快照值。
5. 计算 gross R、成本 R、net R、MFE/MAE、exit_reason。
6. 汇总每个格子：n、成交率、胜率、实测盈亏比、净期望、标准差、分块 bootstrap CI、t 值、exit_reason 分布、按标的分布。
7. 输出 `trades.csv`、`summary.json`、`inventory.json`。

### 5.2 复用点（不重复实现）

| 能力 | 复用 |
| --- | --- |
| 信号生成（model/ensemble） | `backtest::strategy::signals_at` |
| 数据加载 | `backtest::api::load_dataset` |
| 成本与成交价 | `backtest::costs::{fill_price, fee, funding_cash}` |
| 5m 数据导入 | 现有 `import-klines` 命令 |
| 指标口径 | `backtest::metrics` 中已有胜率/PF/期望字段，补齐实测盈亏比与 R 口径 |

### 5.3 CLI

新增子命令 `signal-path`：

```text
nanoquant signal-path \
  --symbols BTCUSDT,ETHUSDT,... \
  --decision-interval 1h \
  --path-interval 5m \
  --start-ts <ms> --end-ts <ms> \
  --entry-mode ensemble \
  --weights <path> \
  --thresholds 0.48,0.52,0.56,0.60 \
  --geometry g3 \
  --cost taker \
  --atr-period 14 \
  --sl-atr 2.0 --tp-atr 2.5 \
  --time-stop-bars 8 \
  --funding off \
  --window-label down \
  --bootstrap 2000 \
  --out data/backtest/edge_validation/<run_id>
```

补充参数：

- `--inventory-only`：只输出 5m 覆盖率、缺口、每分钟成交量为零的连续段，不跑模拟。
- `--trades-csv`：额外输出逐笔明细。
- `--flat-baseline`：在同一决策时刻记录 `p_flat` 与 `ATR_pct`，输出两者对 flat 标签的 AUC。

### 5.4 输出结构

```text
data/backtest/edge_validation/<run_id>/
  inventory.json    # 数据覆盖、窗口边界、配置快照、seed
  trades.csv        # 逐笔：window,symbol,side,threshold,geometry,cost,entry_ts,exit_ts,...,net_r
  summary.json      # 每格统计 + FDR + trials + 判定
  report.md         # 人读摘要（可选）
```

`inventory.json` 必须包含：数据哈希、权重文件 SHA、线上配置快照、窗口起止、阈值列表、几何定义、成本档案、格子总数。

### 5.5 单元测试

| 测试 | 期望 |
| --- | --- |
| 同一 bar 先触止损后触止盈 | 按止损结算 |
| 跳空穿越止损 | 按开盘价结算，不按止损价 |
| 时间止损边界 | 第 `time_stop_bars` 根 1h 收盘退出 |
| 成本折算 | 往返成本 = 2×fee + 2×滑点 + 点差 + funding，单位 R 正确 |
| 无前视 | 截断入场后的数据，已结算交易不变 |
| 确定性 | 同输入同 seed 两次运行，summary 完全一致 |
| maker 不成交 | `fill_rate=0.7` 时约 30% 信号标记 `no_fill`，且不计入胜率 |
| ATR 因果性 | ATR 只使用 `close_time <= 决策时刻` 的 bar |

验证命令：

```powershell
C:\Users\Administrator\.cargo\bin\cargo.exe test --bin nanoquant signal_path
C:\Users\Administrator\.cargo\bin\cargo.exe test --bin nanoquant
```

---

## 6. 指标口径

设 `risk_price = |entry − stop|`，`qty` 按名义额 1 单位计：

```text
gross_r = side.sign × (exit − entry) / risk_price
cost_r  = (entry_fee + exit_fee) / (risk_price × qty) + funding_r
net_r   = gross_r − cost_r

胜率        = count(net_r > 0) / n
实测盈亏比  = mean(net_r | net_r > 0) / |mean(net_r | net_r ≤ 0)|
净期望      = mean(net_r)
```

- **分块 bootstrap：** 按入场日分块，`B=2000`，百分位法 95% CI；重叠信号不得用 iid t 检验。
- **t 值：** `mean / bootstrap_sd`，同时报告。
- **按标的：** 每标的 n ≥ 20 才计入「正期望标的占比」；要求 ≥60%。
- **timeout 口径：** 时间止损单独统计；若 timeout 占比 > 40%，该格子标注「路径截断主导」，判定降级为 exploratory。

---

## 7. 数据准备与窗口冻结

### 7.1 覆盖要求

- 主池：当前 22 标的池；扩展池：按 24h 成交额取前 40，去重后作为候选。
- 单标的要求：窗口内 5m bar 覆盖率 ≥ 95%，相邻缺口 < 3 个周期，连续零成交量不超过 30 根。
- 不满足的标的剔除并写入 `inventory.json`，不得用更粗周期替代路径模拟。
- 若 5m 历史不足，允许 1m 重采样为 5m，但必须记录 `path_source=resampled_1m`，且单独标注。

### 7.2 窗口定义

- 以 BTCUSDT 日线收盘到收盘收益标注市场状态：
  - 窗口收益 ≤ −10%：`down`
  - ≥ +10%：`up`
  - 其余：`flat`
- 窗口长度固定 45 天，边界对齐到月初，互不重叠。
- 取数据范围内**最近一个合格的 down / up / flat 窗口**（同时满足覆盖要求），在 `inventory.json` 中冻结起止时间。
- 若不存在合格 up 窗口：主判定记为「样本不足」，不得用 down 窗口结果替代。

### 7.3 导入命令

```powershell
nanoquant import-klines --symbols <list> --interval 5m --start-ts <ms> --end-ts <ms>
```

导入后先跑 `--inventory-only`，确认覆盖，再跑主实验。

---

## 8. 任务清单

- [ ] **T1 数据盘点与窗口冻结**：扩展 5m 覆盖到 40 标的；输出 `inventory.json`；冻结 down/up 窗口。
- [ ] **T2 路径模拟器**：新增 `backtest/signal_path.rs`，实现 ATR、G1–G3、成本三档、时间止损、跳空与同 bar 保守结算。
- [ ] **T3 CLI 接线**：在 `cli.rs` 注册 `signal-path`，支持 `--inventory-only` / `--flat-baseline` / `--trades-csv`。
- [ ] **T4 flat 基线**：同一决策时刻记录 `p_flat` 与 `ATR_pct`，输出 AUC 对比与 bootstrap CI。
- [ ] **T5 单元测试与确定性**：覆盖 5.5 全部用例；两次运行结果逐值一致。
- [ ] **T6 主实验**：T2/T3 完成后跑 8 个主终点格子，输出 `summary.json` 与判定。
- [ ] **T7 敏感性**：S1–S7，标注 exploratory，做 FDR。
- [ ] **T8 组合层确认（条件性）**：仅当主判定为「通过」，用现有 `backtest` 引擎在同一窗口跑组合级回测，确认仓位/保证金约束下结论不变；否则跳过。
- [ ] **T9 报告与归档**：输出 `report.md`，记录判定与后续动作；不修改线上配置。

**变更文件清单：**

| 文件 | 变更 |
| --- | --- |
| `rust/nanoquant/src/backtest/signal_path.rs` | 新增 |
| `rust/nanoquant/src/backtest/mod.rs` | 注册模块与导出类型 |
| `rust/nanoquant/src/cli.rs` | 新增子命令与参数解析 |
| `rust/nanoquant/src/backtest/metrics.rs` | 复用；必要时补充 R 口径辅助函数 |
| `docs/EDGE_VALIDATION_PLAN.md` | 本文件 |

**验收：** `cargo test --bin nanoquant` 全绿；`signal-path --inventory-only` 能产出覆盖报告；主实验结果可由同一命令与 seed 复现。

---

## 9. 判定后的分支

| 判定 | 动作 |
| --- | --- |
| **通过（两窗口）** | 进入 paper trading；执行链路先切 maker 并记录真实成交率与滑点；连续 4 周净期望与回测一致后，再评估小资金实盘。 |
| **弱通过（仅下跌窗口）** | 降级为防御过滤器：只用于削减多头敞口/提高门槛，不产生独立多单；空头按 3.3 单独判定。 |
| **不通过** | 停止方向模型投入：不再加特征、不再调阈值、不再做新标签。保留模型为 flat/波动率门控候选，收益源转向 carry 与相对价值。 |
| **样本不足** | 扩 5m 覆盖与历史长度后重跑；不降低阈值、不改主终点、不加新格子。 |

无论哪种结论，`flat` 基线结果单独归档：若增量显著，作为独立的波动率/仓位门控课题，不与方向信号混在一起。

---

## 10. 约束与风险

1. **不碰线上。** 本方案只新增离线分析代码与 `data/backtest/edge_validation/` 输出，不修改引擎参数、不重启服务、不写线上数据库。
2. **不重训模型。** 所有结论基于现有权重；权重 SHA 写入 `inventory.json`。
3. **5m 数据是硬约束。** 缺覆盖的标的直接剔除，不用 15m/1h 替代路径；1m 重采样必须标注。
4. **maker 成交不确定。** C2 是上限、C3 是下限；最终以 paper trading 的真实成交率为准，不能只报 C2。
5. **多重比较。** 主终点 8 格 + 敏感性 7 组；所有显著性必须过 FDR，孤立显著按 exploratory 处理。
6. **窗口选择偏差。** 窗口按 7.2 规则自动选取并冻结；不得看到结果后换窗口。
7. **regime 只是标签。** 不重新引入任何 regime 方向门禁；该结论只影响分析分组。
8. **funding 口径。** 主实验关闭 funding 以对齐步骤 4；S5 打开作为敏感性，二者都报告。
9. **幸存者偏差。** 优先使用历史 universe；缺失时在 `inventory.json` 标注并保留警告。
10. **格式约束。** 不运行 `cargo fmt --all`；手工保持最小改动，提交信息用 `[feat]`/`[fix]` + 中文摘要。

---

## 11. 复现命令

```powershell
# 1. 导入 5m 数据
nanoquant import-klines --symbols <list> --interval 5m --start-ts <ms> --end-ts <ms>

# 2. 数据盘点
nanoquant signal-path --symbols <list> --start-ts <ms> --end-ts <ms> --inventory-only --out data/backtest/edge_validation/inventory

# 3. 主实验（按窗口各跑一次）
nanoquant signal-path --symbols <list> --decision-interval 1h --path-interval 5m --start-ts <ms> --end-ts <ms> --entry-mode ensemble --weights <path> --thresholds 0.48,0.52,0.56,0.60 --geometry g3 --cost taker --time-stop-bars 8 --window-label down --bootstrap 2000 --flat-baseline --out data/backtest/edge_validation/down_g3_taker
nanoquant signal-path --symbols <list> --decision-interval 1h --path-interval 5m --start-ts <ms> --end-ts <ms> --entry-mode ensemble --weights <path> --thresholds 0.48,0.52,0.56,0.60 --geometry g3 --cost taker --time-stop-bars 8 --window-label up --bootstrap 2000 --flat-baseline --out data/backtest/edge_validation/up_g3_taker

# 4. 敏感性
nanoquant signal-path ... --geometry g1 --cost taker ...
nanoquant signal-path ... --geometry g2 --cost taker ...
nanoquant signal-path ... --geometry g3 --cost maker --trades-csv ...
nanoquant signal-path ... --geometry g3 --cost maker_stress ...
nanoquant signal-path ... --geometry g3 --cost taker --funding on ...
```

---

## 附录 A：与既有实验的区别

| 既有实验 | 局限 | 本方案如何修正 |
| --- | --- | --- |
| 全市场回测（10–13x） | 组合约束、杠杆与清算混入信号评价 | 单信号路径，先隔离信号质量 |
| 步骤 4 的 1R/2R 口径 | 不是生产几何 | G3 直接测 2.5/2.0 ATR + 8h 时间止损 |
| 步骤 4 仅 10 标的、单一下跌窗口 | 样本小、regime 单一 | 扩到 40 标的，强制 down/up 双窗口 |
| 步骤 5 的成本估算 | 只有 taker 一档 | 三档成本 + 成交率假设 |
| 7 模型 × 7 标签 × 27 个月走查 | 多重比较失控 | 预注册 8 个主终点 + FDR + trials 记账 |

## 附录 B：术语

- **G3 生产几何**：SL 2.0×ATR14(1h)，TP 2.5×ATR14(1h)，时间止损 8 根 1h。
- **净期望（net_r）**：扣除手续费、滑点、点差、资金费后的每笔平均 R 倍数。
- **实测盈亏比**：盈利笔平均 net_r 与亏损笔平均 |net_r| 之比。
- **分块 bootstrap**：按入场日重采样，处理重叠信号导致的样本相关性。
