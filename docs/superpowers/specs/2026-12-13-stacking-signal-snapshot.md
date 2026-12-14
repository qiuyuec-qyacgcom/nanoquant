# 全策略信号快照与二级 stacking（P5）

- 日期：2026-12-13
- 状态：研究验证（30 天候选；90 天扩窗未通过；22 模型对比已完成，观察）
- 范围：Rust 回测新增 `--signal-snapshot`；Python 训练脚本位于 `F:\nanoquant-training\stacking_train.py`（zero-python 研究例外，不进入仓库）
- 关联文档：
  - `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5
  - `docs/superpowers/specs/2026-12-13-family-attribution.md`（P4a 归因）

## 1. 目标

P3/P3b/P4b 的手工族权重均失败。本批改为真正的组合层 stacking：

1. 在每个调仓点记录**全部 16 个内置策略**的分数、方向与 regime；
2. 以策略为样本、未来净收益为标签，训练 GBDT 与线性二级模型；
3. 输出「什么 regime 下该信哪个策略」的候选权重。

## 2. 实现

### Rust：信号快照

| 文件 | 变更 |
| --- | --- |
| `rust/nanoquant/src/backtest/runtime_replay.rs` | `signals_at` 在 `evaluate` 后写入 JSONL：`ts`、`symbol`、`regime`、16 个 `scores`、16 个 `sides`、`top`、`top_score`；`begin_run` 重置旧文件 |
| `rust/nanoquant/src/backtest/mod.rs` | `RunConfig.signal_snapshot_path`（`Option<String>`，默认空） |
| `rust/nanoquant/src/backtest/api.rs` | `RunConfig` 构造补空默认值 |
| `rust/nanoquant/src/cli.rs` | `--signal-snapshot <path>` |

每行是一个 `symbol × 调仓点` 的宽表；未触发的策略记 `score=0`、`side=flat`。这样二级模型能同时看到「触发了什么」与「没触发什么」。

### Python：二级模型

`F:\nanoquant-training\stacking_train.py`：

- 读取快照 JSONL，匹配 `market_candles` 的 1h `open`；
- 每个触发的策略建一个样本：特征 = 16 策略分数 + regime one-hot + strategy one-hot + 当前策略分数/top 分数 + ATR/breadth/波动率等市场上下文 + regime×score 交互；
- 标签 = 按策略方向持有 `horizon` 根后的净收益（默认 8 根 1h，扣除 2×6bps）；
- 按时间 70/30 切分；另做多折扩展窗口 walk-forward；支持 22 个回归模型（GBDT/线性变体/核方法/KNN/MLP 等），默认按 RankIC 选出最佳模型；
- 输出单次切分与 walk-forward 的 RankIC、方向准确率、MAE、按 regime × strategy 的净收益/胜率/预测分数与推荐权重。

## 3. 数据与运行

- 数据：`F:\nanoquant-training\backtest_nq.db`；`universe_gate.json` 前 100 标的；1h；
- 快照窗口：2026-09-23 → 2026-10-23（30 天）；
- 快照规模：**71,900 行**（100 标的 × 719 个 bar）；
- 触发样本：**26,534**；训练/测试：**18,772 / 7,762**；
- 回测采集运行（仅用于产出快照）：11 笔，+90.66%，Sharpe 4.29，最大回撤 40.85%。

快照文件：`data/backtest/stacking/snapshot_2026q3.jsonl`（约 80MB，含 `atr_pct`、`atr_percentile`、`bb_width_percentile`、`breadth_pct`、`btc_return_24h`、`funding_rate`、`oi_change_pct` 等上下文）。

## 4. 二级模型结果（时间外样本）

| 模型（含市场上下文） | MAE (bps) | RankIC | 方向准确率 |
| --- | --- | --- | --- |
| HistGradientBoosting | 192.97 | **0.2706** | **60.44%** |
| Ridge | 185.58 | **0.3083** | 58.54% |

单次 70/30 切分最佳模型：**Ridge**（RankIC 0.3083，方向准确率 58.54%）。

Walk-forward（3 折扩展窗口）：

| Fold | Train | Test | GBDT RankIC | GBDT 方向 | Ridge RankIC | Ridge 方向 | 最佳 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 15,540 | 4,527 | -0.0482 | 48.51% | 0.1860 | 54.43% | Ridge |
| 2 | 20,067 | 3,695 | 0.3180 | 60.70% | 0.3474 | 59.08% | Ridge |
| 3 | 23,762 | 2,772 | 0.3160 | 67.53% | 0.4223 | 67.53% | Ridge |

推荐权重（单次 70/30 测试集，`mean_pred_bps > 0` 且样本 ≥ 5）：

| regime | 推荐策略权重 |
| --- | --- |
| `neutral` | `cross_section` 0.63、`trend_pullback` 0.37 |
| `risk_on` | 空（正样本不足 5 个） |
| `risk_off` | 空（所有策略平均预测为负） |

## 5. 结论与限制

1. **全策略信号快照链路可用**：`--signal-snapshot` 能在回测中稳定产出 16 策略 × regime 的宽表，并附带市场上下文；
2. **加入 ATR/breadth/波动率等上下文后，单次时间外 RankIC 从 0.2201 提升到 0.3083**，方向准确率 58.54%；
3. **walk-forward 3 折 Ridge RankIC 为 0.186 / 0.347 / 0.422**：第 1 折较弱、后两折较强，说明信号并非所有窗口稳定；GBDT 第 1 折为负，不能只看单次切分；
4. 推荐权重只在 `neutral` 给出 `cross_section` 0.63 / `trend_pullback` 0.37，`risk_on` / `risk_off` 为空；这只是**候选先验**，不是上线配置；
5. 本批只有 30 天单窗口；90 天扩窗复核（§7）未能复现 30 天的 RankIC，P5 线冻结为观察；下一步只能在更长的独立窗口重新预注册。

## 6. 产物

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/snapshot_2026q3.jsonl` | 全策略信号快照（71,900 行） |
| `data/backtest/stacking/snapshot_run.json` | 采集回测结果 |
| `data/backtest/stacking/stacking_report.json` | 二级模型完整报告（模型指标、regime×strategy、推荐权重） |
| `F:\nanoquant-training\stacking_train.py` | 可复现训练脚本（外部研究目录，zero-python 例外） |
## 7. P5b：90 天扩窗与 5 折 walk-forward（2026-12-13）

**数据**：2026-08-25 → 2026-10-23（90 天）；100 标的；1h；快照 **215,900 行**、触发样本 **76,906**；训练/测试 53,373 / 23,533。

单次 70/30：

| 模型 | MAE (bps) | RankIC | 方向准确率 |
| --- | --- | --- | --- |
| HistGradientBoosting | 195.66 | **-0.0352** | 50.84% |
| Ridge | 189.37 | **0.1086** | 53.53% |

5 折扩展 window walk-forward：

| Fold | Train | Test | GBDT RankIC | GBDT 方向 | Ridge RankIC | Ridge 方向 | 最佳 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 38,309 | 6,886 | 0.0455 | 54.24% | -0.1221 | 48.18% | GBDT |
| 2 | 45,195 | 8,178 | 0.0976 | 54.01% | -0.0331 | 51.39% | GBDT |
| 3 | 53,373 | 8,126 | -0.0051 | 52.87% | 0.1027 | 53.86% | Ridge |
| 4 | 61,499 | 7,645 | -0.0196 | 52.91% | 0.0653 | 52.88% | Ridge |
| 5 | 69,144 | 7,762 | 0.1678 | 52.07% | 0.2220 | 54.97% | Ridge |

**结论**：30 天窗口的 Ridge RankIC 0.3083 在 90 天窗口不可复现；5 折 Ridge RankIC 从 -0.122 到 0.222，GBDT 从 -0.035 到 0.168，模型在 fold 间不稳定。推荐权重也从 30 天的 `cross_section/trend_pullback` 变为 `mean_reversion/cross_section/tsmom/trend`，说明权重不是稳定的 regime 结构。

**成本敏感性**：在 90 天快照上把单边成本从 6bps 提到 10bps，RankIC 不变（成本是常数平移），方向准确率 52%–54%，无改善。P5b **未通过（观察）**，不进入配置。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/snapshot_2026q3_90d.jsonl` | 90 天全策略上下文快照（215,900 行，约 240MB） |
| `data/backtest/stacking/snapshot_run_90d.json` | 90 天采集回测结果 |
| `data/backtest/stacking/stacking_report_90d.json` | 90 天单次+5 折报告 |
| `data/backtest/stacking/stacking_report_90d_fee10.json` | 10bps 成本敏感性报告 |

## 8. P5c：多模型对比（9 个模型，2026-12-13）

在 30 天与 90 天两个快照上，对同一特征集、同一时间切分（70/30）比较 9 个回归模型：

| 模型 | 30 天 RankIC | 90 天 RankIC | 90 天方向准确率 |
| --- | --- | --- | --- |
| `hist_gradient_boosting` | 0.2706 | -0.0352 | 50.84% |
| `lightgbm` | 0.2409 | 0.0108 | 51.15% |
| `gradient_boosting` | 0.2928 | -0.0177 | 51.25% |
| `random_forest` | 0.2207 | -0.0721 | 49.84% |
| `extra_trees` | 0.2558 | 0.0263 | 51.90% |
| `ridge` | 0.3083 | 0.1086 | 53.53% |
| **`elastic_net`** | **0.3097** | **0.1116** | 53.52% |
| `linear_regression` | 0.3083 | 0.1086 | 53.54% |
| `mlp` | 0.1495 | 0.0270 | 51.54% |

**结论**：

1. **线性模型（ElasticNet / Ridge / Linear）在两个窗口都最好**：30 天 RankIC 约 0.308–0.310，90 天约 0.109–0.112；
2. 树模型/GBM 在 30 天看似可以（0.22–0.29），但 90 天全部退化到 -0.07–0.03，典型的小样本过拟合；
3. `elastic_net` 是两窗口的一致最优（30 天 0.3097、90 天 0.1116），但仍不足以证明可交易 edge；
4. 多模型对比不改变 P5b 的结论：90 天窗口的二级 stacking 整体偏弱，继续增加复杂模型不会解决信息不足问题。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/stacking_report_30d_models.json` | 30 天 9 模型对比 |
| `data/backtest/stacking/stacking_report_90d_models.json` | 90 天 9 模型对比 |

## 9. P5d：另类指标测试（ALT_METRICS_CATALOG，2026-12-13）

按 `docs/ALT_METRICS_CATALOG.md` 的高优先级项，对三个线性候选模型做补充评估：

- **MI（互信息）**：预测值与实际净收益的非线性依赖；
- **dCor（距离相关，抽样 1500）**：比 Pearson 更严格的独立性度量；
- **分位数收益**：按预测分数分 5 组，看 top-bottom 实际净收益差；
- **PnL 归因 IC**：按 `(ts, strategy)` 聚合的预测均值与净收益均值的 RankIC；以及按 `strategy` 聚合的 RankIC。

| 窗口 | 模型 | MI | dCor | 分位 top-bottom bps | PnL ts×strategy IC | PnL by-strategy IC |
| --- | --- | --- | --- | --- | --- | --- |
| 30 天 | Ridge | 0.1194 | 0.3101 | 204.60 | 0.3543 | 0.9333 |
| 30 天 | ElasticNet | **0.1387** | **0.3118** | **205.63** | 0.3535 | 0.7333 |
| 30 天 | LinearRegression | 0.1195 | 0.3101 | 204.60 | 0.3543 | 0.9333 |
| 90 天 | Ridge | 0.0680 | 0.2143 | 86.02 | 0.0803 | 0.0909 |
| 90 天 | ElasticNet | **0.0728** | **0.2167** | **88.68** | 0.0803 | **0.2485** |
| 90 天 | LinearRegression | 0.0677 | 0.2143 | 86.00 | 0.0803 | 0.0909 |

**结论**：

1. **MI / dCor 明显大于 0**（30 天 dCor 0.31、90 天 0.21），说明「线性 IC 弱」不等于「完全没有信息」；但这份依赖并没有被线性模型转化成可交易收益；
2. 90 天分位 spread 仍有 86–89bps，但 PnL 归因 IC 只有 0.08（`ts×strategy`），预测排序与实际 PnL 对应很弱；`by-strategy` 聚合 IC 0.09–0.25，说明只是策略层面的粗糙排序；
3. 三个线性模型仍是候选：`ridge`、`elastic_net`、`linear_regression`；**候选不等于上线**，90 天结果不足以进入配置；
4. `ALT_METRICS_CATALOG.md` 中其余高优先级项：转移熵（跨标的）未做，换手率未做；成本敏感性已做（P5b 6→10bps）。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/stacking_report_30d_alt.json` | 30 天候选模型 + MI/dCor/分位/PnL 归因 |
| `data/backtest/stacking/stacking_report_90d_alt.json` | 90 天候选模型 + MI/dCor/分位/PnL 归因 |
| `data/backtest/stacking/candidates.json` | 候选模型清单（研究候选，不上线） |

## 10. P6a：转移熵 + 换手率（2026-12-13）

### 10.1 跨标的转移熵

数据：130 标的、1h、90 天（2026-08-25 → 2026-10-23）；源为 BTC/ETH，目标为其余标的；离散 TE（lag=1，3 分位箱），循环移位 surrogate 100 次，BH-FDR。

| 指标 | 结果 |
| --- | --- |
| 检验对数 | 254 |
| FDR q<0.05 显著对数 | **0** |
| 最大 TE | 0.012088 nats（BTC→XAG） |
| 中位 TE | 0.004337 nats |
| 最优 p/q | p=0.0099 / q=0.0699 |

结论：**在 1h 尺度、现有 130 标的上，没有通过 FDR 的跨标的领先滞后证据**。BTC/ETH 对各标的的 TE 都很小，不构成可交易的新方向维度。

### 10.2 换手率与成本后收益

用候选模型的测试集预测分数，按每个决策点选 top-3 策略等权，计算单边换手、双边成本（6bps/边）和净收益：

| 窗口 | 模型 | 决策数 | 单边换手/决策 | 成本 bps/决策 | 毛收益 bps/决策 | 净收益 bps/决策 | 正收益率 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 30 天 | Ridge | 216 | 0.3349 | 4.02 | 51.68 | 47.66 | 58.8% |
| 30 天 | ElasticNet | 216 | 0.3349 | 4.02 | 48.51 | 44.49 | 58.3% |
| 30 天 | LinearRegression | 216 | 0.3349 | 4.02 | 51.68 | 47.66 | 58.8% |
| 90 天 | Ridge | 648 | 0.4383 | 5.26 | 13.36 | 8.10 | 50.6% |
| 90 天 | ElasticNet | 648 | 0.4383 | 5.26 | 13.62 | 8.36 | 50.3% |
| 90 天 | LinearRegression | 648 | 0.4383 | 5.26 | 13.36 | 8.10 | 50.6% |

**结论**：换手不算高（90 天约 0.44 单边/决策），但 90 天扣成本后只剩 8bps/决策左右、正收益率约 50%，无法覆盖实盘不确定性；30 天的 44–48bps 主要来自短窗过拟合。

**P6a 判定：未通过（观察）**——转移熵无显著项，换手测试也未提供可交易 edge。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/alt_metrics/transfer_entropy_report.json` | 130 标的转移熵完整报告 |
| `data/backtest/stacking/stacking_report_30d_alt.json` | 30 天候选模型（含 turnover） |
| `data/backtest/stacking/stacking_report_90d_alt.json` | 90 天候选模型（含 turnover） |

## 11. P5e：22 模型全量对比（2026-12-13）

在 30 天与 90 天两个快照上，对同一特征集、同一 70/30 时间切分比较 22 个模型（XGBoost/CatBoost 因 Python 3.14 无可用 wheel，未纳入）：

| 模型 | 30 天 RankIC | 90 天 RankIC | 90 天方向准确率 |
| --- | --- | --- | --- |
| **HuberRegressor** | 0.3499 | **0.1256** | 54.59% |
| **PLSRegression** | 0.3086 | **0.1139** | 53.63% |
| **QuantileRegressor** | **0.3526** | **0.1137** | 54.91% |
| **BayesianRidge** | 0.3100 | **0.1121** | 53.60% |
| ElasticNet | 0.3097 | 0.1116 | 53.52% |
| RidgeCV | 0.3086 | 0.1092 | 53.58% |
| LinearRegression | 0.3083 | 0.1086 | 53.54% |
| Ridge | 0.3083 | 0.1086 | 53.53% |
| ElasticNetCV | 0.2563 | 0.1047 | 53.86% |
| LassoCV | 0.2257 | 0.1040 | 53.86% |
| KNeighbors | 0.1698 | 0.0378 | 52.25% |
| MLP | 0.1495 | 0.0270 | 51.54% |
| ExtraTrees | 0.2558 | 0.0263 | 51.90% |
| AdaBoost | 0.1004 | 0.0197 | 52.13% |
| DecisionTree | 0.1825 | 0.0128 | 51.76% |
| LightGBM | 0.2409 | 0.0108 | 51.15% |
| GaussianProcess | 0.0588 | 0.0036 | 55.56% |
| KernelRidge | 0.0904 | -0.0099 | 50.52% |
| SVR(RBF) | 0.1177 | -0.0143 | 50.43% |
| GradientBoosting | 0.2928 | -0.0177 | 51.25% |
| HistGradientBoosting | 0.2706 | -0.0352 | 50.84% |
| RandomForest | 0.2207 | -0.0721 | 49.84% |

**结论**：

1. **HuberRegressor 是 90 天最强模型**（0.1256，方向 54.59%），30 天也达 0.3499；厚尾鲁棒损失比普通 OLS/Ridge 更适合当前收益分布；
2. PLS、Quantile、BayesianRidge、ElasticNet、Ridge 等线性/近线性模型集中在 0.10–0.11，构成稳定的线性族；
3. 树模型、核方法、SVR、GP、KNN 在 90 天全部退化到 **-0.07–0.04**，再次确认非线性复杂度不是答案；
4. **候选池扩展**：核心候选仍为 `ridge`、`elastic_net`、`linear_regression`；新增扩展观察候选 `huber`、`pls`、`quantile`、`bayesian_ridge`，仍需独立窗口复核；
5. XGBoost/CatBoost 因当前 Python 3.14 环境无可用安装包，未测试。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/stacking_report_30d_allmodels.json` | 30 天 22 模型对比 |
| `data/backtest/stacking/stacking_report_90d_allmodels.json` | 90 天 22 模型对比 |