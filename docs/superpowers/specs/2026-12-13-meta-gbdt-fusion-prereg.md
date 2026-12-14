# GBDT 元标签融合预注册（2026-12-13）

- 状态：**已运行并否证（2026-12-13 运行，2026-12-14 修正空头标签后重跑；M1/M4/M5 失败）；2026-12-14 起方向调整为优先 K 线预测**
- 背景：方向 TCN（v2/族头）、线性 stacking（P6b）、flat 入场否决、flat 仓位缩放均已否证；
  外部基准（Qlib Alpha158）显示表格因子上 GBDT 稳定优于 TCN，元标签是公开项目的主流过滤方式。
- 范围：研究；不注册权重、不改 `model_active`、不改线上配置

## 1. 研究问题与假设

**H1**：在现有 16 策略信号上训练 LightGBM 元标签模型（预测「该信号扣成本后是否盈利」），
按预注册阈值过滤入场，能在独立窗口提升精确率/净收益/回撤，且可复现。

**H0**：元标签过滤不优于直接使用 16 策略基线。

与 P6b 的区别：P6b 是**回归净收益的线性模型**；本课题是**二分类 GBDT + 三重障碍标签 + 加密原生特征 + purged walk-forward**。

## 2. 数据与特征

- 快照：`--signal-snapshot`，每个 bar 记录 16 策略分数/方向、regime、上下文；
- 特征（固定）：
  - 16 策略分数 + side one-hot + top_score + score 排序分位；
  - regime one-hot；
  - 上下文：`atr_pct`、`funding_rate`、`oi_change_pct`、`quote_volume`、`btc_return_24h`、`spread`；
  - 交互：regime × top_score；
  - 可选特征：`p_flat`（只作特征，不作方向）。
- 标签：三重障碍——按主信号方向，8 根 1h 内先触 TP/SL/timeout；
  净收益扣 2×6bps；**二元标签 = 净收益 > 0**。
  **冻结参数**：入场 = 信号后下一根 1h 开盘；TP = 1.5×ATR、SL = 1.0×ATR；
  horizon = 8 根；fee = 6bps/边；ATR 取 snapshot `context.atr_pct`。
- 执行清单：`docs/superpowers/plans/2026-12-13-meta-gbdt-fusion-tasks.md`。
- 切分：purged walk-forward，5 折，embargo ≥ 8 根；
  固定 OOS 窗口：`2026-09-15 → 2026-11-15`（不参与训练/调参）。

## 3. 模型与融合

- 模型：LightGBM 二分类，**固定超参，不做网格搜索**：
  `num_leaves=31`、`learning_rate=0.05`、`n_estimators=300`、`min_data_in_leaf=200`、
  `feature_fraction=0.8`、`bagging_fraction=0.8`、早停用验证折。
- 融合方式：**不替换 16 策略，只做入场过滤**：
  - 主信号仍由 ensemble 产生；
  - `p_meta ≥ 阈值` 才允许入场；
  - 预注册三个阈值：`0.55 / 0.60 / 0.65`，固定不调。
- 对照：同快照、同窗口、同参数，baseline 不过滤。

## 4. 指标与判据

主指标：扣成本净收益、最大回撤、Sharpe；
辅助：precision、覆盖率、交易保留率。

**判据（OOS 窗口）**：

- M1 精确率：过滤后盈利交易占比相对 baseline 提升 ≥ 5pp；
- M2 净收益：不低于 baseline − 3pp；
- M3 回撤：不高于 baseline + 2pp（或下降）；
- M4 覆盖率：交易保留率 ≥ 40%；
- M5 稳健性：5 折 walk-forward 中 ≥ 3 折净收益为正且不低于 baseline。

全部满足 → 进入「候选」，**仍不上线**；任一不满足 → 否证，关闭本课题。

## 5. 不做

- 不调方向阈值、不换标签、不按结果改阈值或超参、不换窗口重试；
- 不注册权重、不改 `model_active`、不改线上配置。

## 6. 实现方案

- 训练：`f:\nanoquant-training\meta_label_gbdt.py`（新增）
  - 读取 `--signal-snapshot` JSONL；
  - 三重障碍标签、purged walk-forward、LightGBM 二分类；
  - 输出 `meta_report.json` 与逐样本 `meta_probs.jsonl`（`symbol/ts/p_meta`）。
- 数据：
  - 折内训练/验证：`data/backtest/stacking/snapshot_p6b_all.jsonl`（457,185 行）；
  - OOS：需生成 `2026-09-15 → 2026-11-15` 的快照（`ops backtest --signal-snapshot`）。
- 融合回测：复用 `--flat-prob-file` 的思路，新增 `--meta-prob-file` +
  `--meta-min-prob`，在 entry 前按 `p_meta` 过滤；不改变方向与仓位逻辑。

## 7. 升级路径（通过后才走）

1. 研究候选（本预注册通过）；
2. shadow 模式：只记录过滤决策，不影响下单；
3. 第二个独立窗口复核；
4. 才讨论注册与 `model_active`，并保留回滚。

## 8. 结果（2026-12-13 运行）

> 判据（§4）与冻结参数未改动；以下为按任务清单执行后的实测结果。
>
> **2026-12-14 修正**：空头 timeout 收益符号未按方向翻转（`(close − entry)/entry` 应为
> `direction × (close − entry)/entry`）；修复后重跑训练与回测，本表为修正后结果。
> 该 bug 由 `2026-12-14-entry-edge-placebo-prereg.md` §8.4 的审计发现并记录。

### 8.1 样本与标签

| 项 | 训练快照 | OOS 快照 |
| --- | ---: | ---: |
| 快照行数 | 457,185 | 965,580 |
| 可用样本（`top != none` 且 `sides[top] ∈ {long, short}`） | 94,766 | 194,137 |
| 三重障碍可计算（可标注） | 94,677 | 194,086 |
| 正样本占比 | 42.11% | 43.06% |

- 训练窗口 2025-12-01 → 2026-05-31（`snapshot_p6b_all.jsonl`，与 P6b 同源）；OOS 2026-09-15 → 2026-11-15（固定 `--start-ts/--end-ts`）。
- 标签：信号后下一根 1h 开盘入场，8 根 1h，TP/SL = 1.5/1.0 × ATR，6 bps/边，扣费净收益 > 0；同根同时触及按 SL 先（保守）。
- 140 个样本因前向路径不完整（数据末段或缺口）剔除。
- 正样本率 43.06% 略高于无漂移随机基准 40%，但 1.5/1.0 几何在 12 bps 成本下的盈亏平衡胜率约 42.7%，**仅处于盈亏平衡附近**，与 OOS AUC 0.553 的弱信号一致。

### 8.2 5 折 purged walk-forward（训练窗口内）

折间 embargo ≥ 8 根 1h（按 ts 差值）；训练集为扩展窗口。净收益为**折内等名义额逐笔标签净收益之和**（1.0 = 100% 名义额）。

| 折 | 训练/验证 | AUC | best_iter | 验证基线净收益和 | 0.55 保留/净收益 | 0.60 保留/净收益 | 0.65 保留/净收益 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 15,561/15,505 | 0.4898 | 11 | -8.07 | 11 / -0.01 | 0 / 0.00 | 0 / 0.00 |
| 2 | 30,989/16,091 | 0.6068 | 29 | -44.02 | 1,736 / 5.26 | 891 / 4.00 | 155 / -0.58 |
| 3 | 47,182/15,807 | 0.5260 | 1 | -15.97 | 0 / 0.00 | 0 / 0.00 | 0 / 0.00 |
| 4 | 62,897/15,792 | 0.4914 | 1 | -20.00 | 0 / 0.00 | 0 / 0.00 | 0 / 0.00 |
| 5 | 78,759/15,790 | 0.5067 | 6 | -5.36 | 0 / 0.00 | 0 / 0.00 | 0 / 0.00 |

- 只有第 2 折 AUC 明显高于 0.5（0.6068）；第 3 折 0.5260；其余 3 折 0.489–0.507，接近随机。
- 早停 best_iteration 为 11/29/1/1/6，中位数 **6**：验证折在 50 轮内不再改善，模型几乎不学习。

### 8.3 OOS 预测

| 项 | 值 |
| --- | ---: |
| 样本 | 194,086 |
| AUC | 0.5529 |
| p_meta 最大值 | 0.5224 |
| p_meta ≥ 0.55 / ≥ 0.60 / ≥ 0.65 的样本 | 0 / 0 / 0 |
| 最终模型轮数（5 折 best_iteration 中位数） | 6 |

**关键事实**：最终模型输出的 p_meta 全部低于 0.55，三个预注册阈值在 OOS 上的覆盖率均为 0。

### 8.4 融合回测（同窗口、同标的池、同参数）

| 配置 | 交易数 | 总收益 | 最大回撤 | Sharpe | 胜率 |
| --- | ---: | ---: | ---: | ---: | ---: |
| baseline | 32 | -51.50% | 76.88% | -0.283 | 6.25% |
| p_meta ≥ 0.55 | 0 | 0.00% | 0.00% | 0.000 | — |
| p_meta ≥ 0.60 | 0 | 0.00% | 0.00% | 0.000 | — |
| p_meta ≥ 0.65 | 0 | 0.00% | 0.00% | 0.000 | — |

- 三个阈值下所有入场均被 p_meta 过滤，交易数 0；交易数随阈值单调不增（32 → 0 → 0 → 0）。
- OOS 窗口 baseline 本身为深度亏损（-51.50%，回撤 76.88%），16 策略 ensemble 在该窗口无正收益。

### 8.5 判据（M1–M5）

| 判据 | 0.55 | 0.60 | 0.65 | 说明 |
| --- | :---: | :---: | :---: | --- |
| M1 精确率 ≥ baseline + 5pp | FAIL | FAIL | FAIL | 零成交，胜率不可定义（按 0 计为 -6.25pp） |
| M2 净收益 ≥ baseline − 3pp | PASS* | PASS* | PASS* | 0% vs -51.50%，属**零暴露**的形式通过 |
| M3 回撤 ≤ baseline + 2pp | PASS* | PASS* | PASS* | 0% vs 76.88%，同为零暴露 |
| M4 交易保留率 ≥ 40% | FAIL | FAIL | FAIL | 0% |
| M5 5 折中 ≥3 折净收益为正且不低于 baseline | FAIL | FAIL | FAIL | 1/5（0.55、0.60）；0/5（0.65） |

\* M2/M3 的通过仅因没有任何持仓与交易，不构成经济效果证据。

> M5 在折内按标签净收益评估（见 §8.2）；OOS 三个阈值均为零成交，引擎口径同样是 0 交易、不可能满足「净收益为正」，结论不受口径影响。

**判定：否证，关闭本课题。** M1、M4、M5 均不满足；预注册要求「全部满足」才进入候选。

### 8.6 原因分析（不作为重跑依据）

- 标签实现与理论一致：正样本率 42–43%，略高于 1.5/1.0 ATR 障碍的随机基准 40%，但仅处于扣费后的盈亏平衡附近（约 42.7%）。
- 模型层面：GBDT 在 16 策略分数、regime 与上下文上只学到很弱的区分度（OOS AUC 0.5529；5 折中 4 折在 0.49–0.53）。
- 校准层面：早停给出的极低轮数（中位数 6）使输出概率压缩在先验附近（最大 0.5224）；0.55 的预注册阈值在该校准下**不可达**。这是预注册阈值与冻结训练流程不匹配导致的设计层面否证，**不得事后调阈值、改轮数或换特征重跑**。
- 口径层面：元标签按「下一根开盘 + 8 根 + 1.5/1.0 ATR」定义，而 ensemble 回测按自身止损（约 2×ATR）与 4 根超时离场；两者并非同一交易模板，即使模型有区分度也未必直接转化为回测胜率。该差异为预注册冻结内容，仅记录，不改动。

### 8.7 产物

| 路径 | 内容 |
| --- | --- |
| `data/backtest/meta_gbdt/snapshot_oos.jsonl` | OOS 信号快照（965,580 行，660 标的，ts 全部在窗口内） |
| `data/backtest/meta_gbdt/meta_report.json` | 5 折 + OOS 指标、特征重要性、M5 折内统计、样本计数 |
| `data/backtest/meta_gbdt/meta_probs.jsonl` | OOS p_meta（194,086 行，UTF-8 无 BOM） |
| `data/backtest/meta_gbdt/oos/{base,v055,v060,v065}.json` | baseline + 3 阈值回测报告 |
| `data/backtest/meta_gbdt/oos/summary.json` | trade/return/drawdown/sharpe/win_rate 汇总 |
| `data/backtest/meta_gbdt/oos/verdict.json` | M1–M5 机器可读判定 |
| `data/backtest/meta_gbdt/repro/` | 第二次训练产物（样本数一致、probs SHA256 一致） |
| `f:\nanoquant-training\meta_label_gbdt.py` | 训练脚本（研究工具，不进仓库） |

### 8.8 复现与验证

- `cargo test backtest::`：50 passed；新增 `meta_gate_filters_below_threshold` 通过。
- 全量 `cargo test`：1,140 passed；仅已知环境失败 `interpreter_refs::archive::committed_archive_passes`（files=0）。
- 训练脚本连续运行两次：`meta_probs.jsonl` 均为 194,086 行，SHA256 完全相同（`ACDB0F20…`）。
- 4 份融合回测均 exit=0；p_meta 文件缺失/查不到时按设计不过滤（不 fail-closed）。
