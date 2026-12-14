# P6b：独立窗口复核（7 个候选模型）

- 日期：2026-12-13
- 状态：运行完成：P6b 未通过（观察）
- 范围：研究轨道；复用 `F:\nanoquant-training\stacking_train.py` 与现有 `--signal-snapshot`，不改线上引擎、不注册权重、不改 `model_active`
- 关联文档：
  - `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md`（P5/P5e）
  - `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5

## 1. 候选模型（固定，不再搜索）

| 类别 | 模型 |
| --- | --- |
| 核心线性 | `ridge`、`elastic_net`、`linear_regression` |
| 扩展线性/鲁棒 | `huber`、`pls`、`quantile`、`bayesian_ridge` |

不加入树模型、核方法、SVR、GP、KNN、MLP；XGBoost/CatBoost 当前环境无可用 wheel，不纳入。

## 2. 独立窗口

- 窗口：`2025-12-01 → 2026-05-31`（6 个月）
- 标的：`universe_gate.json` 前 100 个；1h
- 该窗口未参与 P3/P3b/P4b/P5/P5b/P5c/P5d/P6a 的训练或调参；
- 与 P1 的截面相对价值评估期有部分重叠，但 P1 不使用本模型特征、不训练 stacking；P6b 的模型参数、特征、阈值均沿用 P5 固定值，没有针对该窗口调参。

## 3. 训练与评估口径

- 快照：`--signal-snapshot`，每个 bar 记录 16 策略分数、side、regime 与市场上下文；
- 特征：与 P5 完全一致（16 策略分数 + regime/strategy one-hot + score/top_score + 上下文 + regime×score 交互）；
- 标签：按策略方向持有 8 根 1h 的净收益，扣除 2×6bps；
- 切分：按时间 70/30（前 70% 训练、后 30% 测试）；
- 另做 5 折扩展 window walk-forward；
- 候选模型均使用固定默认参数，不做网格搜索。

## 4. 判据（每个候选独立判定）

| 编号 | 判据 | 阈值 |
| --- | --- | --- |
| V1 | 测试集 RankIC | ≥ 0.10 |
| V2 | 测试集方向准确率 | ≥ 53% |
| V3 | top-3 组合扣 6bps 后净收益 | > 0 bps/决策 |
| V4 | 5 折 walk-forward 中 RankIC > 0 的折数 | ≥ 3 / 5 |
| V5 | 5 折 walk-forward 的 RankIC 中位数 | ≥ 0.05 |

判定规则：

- 任一候选同时满足 V1–V5 → 该候选进入「独立窗口候选」，但仍不自动上线；
- 全部候选不满足 → P6b 未通过，模型线正式冻结为「观察」；
- 不因测试结果调参、不换窗口、不重选候选。

## 5. 产物

- 快照：`data/backtest/stacking/snapshot_p6b.jsonl`
- 采集回测：`data/backtest/stacking/snapshot_p6b_run.json`
- 报告：`data/backtest/stacking/stacking_report_p6b.json`
- 候选清单更新：`data/backtest/stacking/candidates.json`

## 6. 复现命令

```text
python F:\nanoquant-training\stacking_train.py \
  --snapshot F:\nanoquant\data\backtest\stacking\snapshot_p6b.jsonl \
  --db F:\nanoquant-training\backtest_nq.db \
  --out F:\nanoquant\data\backtest\stacking\stacking_report_p6b.json \
  --horizon 8 --fee-bps 6 \
  --models ridge,elastic_net,linear_regression,huber,pls,quantile,bayesian_ridge
```

## 7. 运行结果（2026-12-13）

**数据**：窗口 `2025-12-01 → 2026-05-31`；100 标的、1h；快照 **421,174 行**、触发样本 **150,497**；训练/测试 **104,160 / 46,337**。

单次 70/30：

| 模型 | RankIC | 方向准确率 | MAE (bps) |
| --- | --- | --- | --- |
| Ridge | -0.0191 | 48.75% | 245.30 |
| ElasticNet | -0.0200 | 48.68% | 245.15 |
| LinearRegression | -0.0191 | 48.75% | 245.30 |
| Huber | -0.0125 | 50.70% | 242.65 |
| PLS | -0.0211 | 48.67% | 245.31 |
| Quantile | **-0.0038** | **53.49%** | 241.74 |
| BayesianRidge | -0.0199 | 48.72% | 245.15 |

**5 折扩展 walk-forward（节选）**：

| 模型 | Fold1 | Fold2 | Fold3 | Fold4 | Fold5 |
| --- | --- | --- | --- | --- | --- |
| Ridge | -0.0069 | -0.0227 | +0.0096 | +0.0055 | -0.0662 |
| Huber | -0.0070 | +0.0002 | -0.0082 | +0.0242 | -0.0430 |

**判定**：

- V1（RankIC ≥ 0.10）：**7 个候选全部 FAIL**（最好的 Quantile 也只有 -0.0038）；
- V2（方向 ≥ 53%）：仅 Quantile 53.49% 勉强过线，但其 RankIC/V3 不成立；
- V4/V5（5 折中 ≥3 折 RankIC > 0、中位数 ≥ 0.05）：Ridge/Huber 均只有 2/5 折为正、中位数为负，FAIL；
- **P6b 未通过（观察）**：模型线正式冻结，7 个候选保留为历史研究记录，不再进入配置或实盘。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/snapshot_p6b.jsonl` | P6b 独立窗口快照（421,174 行，约 470MB） |
| `data/backtest/stacking/snapshot_p6b_run.json` | 采集回测结果 |
| `data/backtest/stacking/stacking_report_p6b.json` | 7 候选完整报告（单次+5 折+alt metrics） |