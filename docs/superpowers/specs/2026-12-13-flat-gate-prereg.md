# Flat / 波动率门控预注册（2026-12-13）

- 状态：**预注册，先冻结判据再运行**
- 依据：`data/models/nq-qxqy/RETIRED.json` 的 `allowed_uses` 允许「flat / 波动率门控课题（需另立验证，不得直接上线）」
- 范围：研究；不注册权重、不改 `model_active`、不改线上配置

## 1. 研究问题与假设

**H1**：模型输出的 `seq.p_flat`（三分类中的 flat 概率）能在入场前识别「真实 flat / 低波动」区间；
按 `p_flat` 否决入场，能在不显著牺牲净收益的前提下降低回撤。

**H0**：`p_flat` 不优于 ATR 波动率基线，或门控的经济效果不成立。

约束：只使用 `p_flat`，**不使用 up/down 方向概率**，不把模型当方向信号。

## 2. 模型与样本

- 权重：`f:\nanoquant-training\fam_gpu_w\weights_noret.json`
  （1.0.5 族模型；训练 cutoff `1783911599999` = 2026-07-13 15:59:59.999 +08；
  `return_head` 已移除，仅为回测兼容；`seq.p_flat` 来自同一 base head）。
- 该文件**不注册、不激活**；回测 `--weights` 只读。
- 标签：`signal_model::seq_dataset` 的 3 分类标签，`label == 2` 视为 flat。
- 基线：同批样本的 `context.atr_pct`（波动率基线）。
- 标的：`data/backtest/risk_budget/universe_a.txt` 的 100 标的；1h；固定时间戳。
- 三个互不重叠的样本外窗口（均晚于训练 cutoff）：
  - G1：2026-08-15 → 2026-09-15
  - G2：2026-09-15 → 2026-10-15
  - G3：2026-10-15 → 2026-11-15

## 3. 方法

两阶段。Stage 1 不通过则立即停止，不进入 Stage 2。

### Stage 1：flat 预测有效性

用 `ops model-health` 逐窗口输出：

- `flat_auc`：`p_flat` 对 `label == 2` 的 AUC；
- `flat_auc_atr`：同批样本 `atr_pct` 的 flat AUC（取负，分数越高越 flat，与 `p_flat` 同向）；
- `flat_increment = flat_auc - flat_auc_atr`；
- `flat_samples` / `flat_positive`。

**判据（S1）**：

- S1.1 三个窗口中至少 2 个 `flat_auc ≥ 0.55`；
- S1.2 三个窗口 `flat_increment` 的中位数 ≥ +0.03；
- S1.3 每个窗口 `flat_positive / flat_samples ≥ 5%`（避免标签退化）。

任一不满足 → H1 否证，停止；不跑 Stage 2。

### Stage 2（仅当 S1 全部通过）：经济门控

用 `--model-flat-veto` 在 G1–G3 跑 baseline 与固定阈值 `{0.45, 0.50, 0.55}`：

- 对照：同窗口、同标的、同参数，仅改 `--model-flat-veto`；
- 指标：净收益、最大回撤、Sharpe、交易数、胜率；
- **判据（S2）**：
  - S2.1 至少 2/3 窗口最大回撤下降 ≥ 3pp；
  - S2.2 同一阈值在 ≥2/3 窗口净收益不低于 baseline −3pp；
  - S2.3 每窗口交易数保留率 ≥ 60%；
  - S2.4 0.45/0.50/0.55 的交易数单调不增（实现自检）。

全部满足 → 进入「候选」，**仍不上线**，需另一独立窗口复核后才讨论集成。
不满足 → 关闭 flat 门控研究，记录否证。

## 4. 不做

- 不调方向阈值、不改标签、不换权重、不按结果增加阈值档；
- 不注册权重、不改 `model_active`、不改线上配置；
- 不用 `p_flat` 做方向判断或加仓。

## 5. 实现

- `RunConfig.model_flat_veto` + CLI `--model-flat-veto`；
- `runtime_replay` 在胜出信号后读取 `seq.p_flat`，≥ 阈值则跳过入场；只读 flat 概率；
- 成交记录的 `factor_scores` 写入 `veto.model_p_flat`，供离线复核；
- `ops model-health` 新增 `flat_auc` / `flat_auc_atr` / `flat_increment` / `flat_samples` / `flat_positive`；
- 单测：`flat_veto_reads_only_p_flat`、`binary_auc_handles_separation_ties_and_degenerate_samples`；
- Stage 1 GPU：`f:\nanoquant-training\flat_gate_gpu.py`（torch 2.14.1+cu130、RTX 4060）；
  同时导出逐样本 `flat_probs.jsonl`；
- 回测 `--flat-prob-file`：外部预计算 p_flat 优先于模型内 p_flat，避免在 Rust 事件循环里跑 TCN；
- 导出固定窗口：`ops model-export --start-ts/--end-ts`（新增）。

## 6. 复现命令

```text
nanoquant ops model-health --db F:\nanoquant-training\backtest_nq.db ^
  --symbols <universe_a 的 100 标的> --interval 1h ^
  --weights F:\nanoquant-training\fam_gpu_w\weights_noret.json ^
  --start-ts <start> --end-ts <end> --out data\backtest\flat_gate\g1.json
```

Stage 2：

```text
nanoquant ops backtest --db F:\nanoquant-training\backtest_nq.db ^
  --symbols <100 标的> --interval 1h --entry-mode ensemble ^
  --weights F:\nanoquant-training\fam_gpu_w\weights_noret.json ^
  --start-ts <start> --end-ts <end> --model-flat-veto 0.50 --format json
```

## 7. 结果（2026-12-13）

### 7.1 Stage 1：flat 预测有效性（GPU）

| 窗口 | samples | flat 占比 | p_flat AUC | ATR(-) AUC | 原始 ATR AUC | 增量（预注册方向） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| G1 | 72,864 | 18.7% | 0.6938 | 0.4166 | 0.5834 | +0.2773 |
| G2 | 70,488 | 17.9% | 0.7091 | 0.4069 | 0.5931 | +0.3022 |
| G3 | 72,864 | 17.9% | 0.6947 | 0.3900 | 0.6100 | +0.3046 |

- S1.1：3/3 窗口 AUC ≥ 0.55 → 通过；
- S1.2：增量中位数 +0.302 ≥ 0.03 → 通过；按原始 ATR 方向的保守增量 +0.110/+0.116/+0.085，中位 +0.110，仍通过；
- S1.3：flat 占比 17.9%–18.7% ≥ 5% → 通过。

GPU 与 Rust CPU 的 G1 结果差 2.4e-5（AUC 0.693823 vs 0.693799），实现一致。

### 7.2 Stage 2：经济门控

回测使用外部 p_flat（GPU 导出）+ 16 策略 ensemble；baseline 与门控只差 `--model-flat-veto`。

| 窗口 | 配置 | 交易数 | 总收益 | 最大回撤 |
| --- | --- | ---: | ---: | ---: |
| G1 | baseline | 19 | +70.70% | 58.49% |
| G1 | 0.45 | 20 | +44.29% | 58.67% |
| G1 | 0.50 | 19 | +70.70% | 58.49% |
| G1 | 0.55 | 19 | +70.70% | 58.49% |
| G2 | baseline | 26 | -73.32% | 76.28% |
| G2 | 0.45 | 25 | -51.88% | 70.55% |
| G2 | 0.50 | 25 | -51.88% | 70.55% |
| G2 | 0.55 | 26 | -73.32% | 76.28% |
| G3 | baseline | 13 | +25.87% | 49.39% |
| G3 | 0.45 / 0.50 / 0.55 | 13 | +25.87% | 49.39% |

**判定**：

- S2.1（≥2/3 窗口回撤降 ≥3pp）：只有 G2（-5.7pp），G1 +0.2pp、G3 0 → **FAIL**；
- S2.2（≥2/3 窗口收益不低于 baseline −3pp）：G2/G3 通过，G1 −26.4pp → 2/3 边界通过；
- S2.3（交易保留 ≥60%）：105% / 96% / 100% → 通过；
- S2.4（阈值收紧交易数单调不增）：G2 为 25 → 25 → 26，路径依赖打破单调 → **FAIL**。

**结论：Stage 2 未通过，H1 否证（经济效果不成立）。**

原因：`p_flat` 确实有预测力，但 16 策略 ensemble 的入场本身已经集中在低 p_flat 区间
（G1 全部成交的 p_flat 最大只有 0.49），0.45–0.55 的否决阈值只能影响 0–1 笔/30 天，
结果被交易序列的路径依赖主导。**不进入候选，不注册、不上线。**

如需继续，只能另立「p_flat 用于仓位/波动率目标」的新预注册；不能在本课题上追加阈值或调参。

→ 已另立：[`2026-12-13-flat-sizing-prereg.md`](2026-12-13-flat-sizing-prereg.md)（2026-12-13，已运行：仓位缩放亦未通过，见其 §9）。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `f:\nanoquant-training\flat_gate\g{1,2,3}\dataset.bin/json` | 固定窗口导出数据集 |
| `f:\nanoquant-training\flat_gate\g{1,2,3}\flat_probs.jsonl` | GPU 逐样本 p_flat |
| `f:\nanoquant-training\flat_gate\g{1,2,3}\flat_metrics.json` | Stage 1 AUC 报告 |
| `data/backtest/flat_gate/stage2/*.json` | 12 份门控回测报告与 summary |

→ 后续课题：[`2026-12-13-meta-gbdt-fusion-prereg.md`](2026-12-13-meta-gbdt-fusion-prereg.md)（GBDT 元标签融合，2026-12-13 已运行；其 §8 判定为否证）。
