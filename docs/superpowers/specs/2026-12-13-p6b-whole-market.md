# P6b-R：全市场标的复跑（独立窗口）

- 日期：2026-12-13
- 状态：运行完成：P6b-R 未通过（观察）
- 范围：研究轨道；只扩标的池，不改变 P6b 的窗口、特征、标签与候选模型
- 关联：
  - `docs/superpowers/specs/2026-12-13-p6b-independent-window.md`（P6b 原批：前 100 标的，全部未通过）
  - `docs/superpowers/specs/2026-12-13-stacking-signal-snapshot.md`（P5/P5e）

## 1. 复跑原因

P6b 原批只使用 `universe_gate.json` 前 100 个标的；用户要求用**整个市场标的**检查是否是标的池选择导致结论偏差。本批不改变窗口，不因原批结果调整阈值或特征。

## 2. 数据

- 窗口：`2025-12-01 → 2026-05-31`（与 P6b 原批相同）
- 标的：该窗口内 1h K 线 ≥1000 根的**全市场标的**（原始 667 个，剔除 3 个非 ASCII 名称后为 664 个）
- 频率：1h；采集决策间隔：**6h**（为控制全市场快照体积；标签仍为 8 根 1h）
- 快照：`data/backtest/stacking/snapshot_p6b_all.jsonl`
- 采集回测：`data/backtest/stacking/snapshot_p6b_all_run.json`

## 3. 候选模型（与 P6b 相同，固定）

`ridge`、`elastic_net`、`linear_regression`、`huber`、`pls`、`quantile`、`bayesian_ridge`

不加入树模型、核方法、SVR、GP、KNN、MLP。

## 4. 判据（与 P6b 相同）

| 编号 | 判据 | 阈值 |
| --- | --- | --- |
| V1 | 测试集 RankIC | ≥ 0.10 |
| V2 | 测试集方向准确率 | ≥ 53% |
| V3 | top-3 组合扣 6bps 后净收益 | > 0 bps/决策 |
| V4 | 5 折 walk-forward 中 RankIC > 0 的折数 | ≥ 3 / 5 |
| V5 | 5 折 walk-forward 的 RankIC 中位数 | ≥ 0.05 |

判定：

- 任一候选满足 V1–V5 → 进入「全市场独立窗口候选」，仍不上线；
- 全部不满足 → P6b-R 未通过，模型线维持冻结。

## 5. 产物

- `data/backtest/stacking/snapshot_p6b_all.jsonl`
- `data/backtest/stacking/snapshot_p6b_all_run.json`
- `data/backtest/stacking/stacking_report_p6b_all.json`

## 6. 复现命令

```text
# 将 symbols_p6b_all.json 用逗号拼接后传给 --symbols（CLI 当前按逗号解析标的列表）
nanoquant ops backtest --db F:\nanoquant-training\backtest_nq.db \
  --symbols <symbols_p6b_all.json 的逗号拼接> \
  --interval 1h --entry-mode ensemble \
  --start-ts 1764547200000 --end-ts 1780272000000 \
  --decision-interval 6h --signal-snapshot data/backtest/stacking/snapshot_p6b_all.jsonl \
  --format json

python F:\nanoquant-training\stacking_train.py \
  --snapshot data/backtest/stacking/snapshot_p6b_all.jsonl \
  --db F:\nanoquant-training\backtest_nq.db \
  --out data/backtest/stacking/stacking_report_p6b_all.json \
  --horizon 8 --fee-bps 6 \
  --models ridge,elastic_net,linear_regression,huber,pls,quantile,bayesian_ridge
```

## 7. 运行结果（2026-12-13）

**数据**：664 个全市场标的；窗口 2025-12-01 → 2026-05-31；6h 决策间隔；快照 **457,185 行**、触发样本 **135,763**；训练/测试 **94,778 / 40,985**。

| 模型 | RankIC | 方向准确率 | MAE (bps) |
| --- | --- | --- | --- |
| Ridge | 0.0209 | 50.35% | 273.30 |
| ElasticNet | 0.0200 | 50.25% | 273.23 |
| LinearRegression | 0.0209 | 50.35% | 273.30 |
| **Huber** | **0.0550** | **51.27%** | 272.09 |
| PLS | 0.0198 | 50.32% | 273.32 |
| Quantile | 0.0492 | 51.14% | 272.23 |
| BayesianRidge | 0.0187 | 50.15% | 273.21 |

5 折 walk-forward（节选）：

| 模型 | Fold1 | Fold2 | Fold3 | Fold4 | Fold5 | 中位数 |
| --- | --- | --- | --- | --- | --- | --- |
| Ridge | 0.0239 | 0.0332 | 0.0187 | 0.0199 | 0.0001 | 0.0199 |
| Huber | 0.0470 | 0.0407 | 0.0050 | 0.0713 | 0.0876 | 0.0470 |
| Quantile | 0.0433 | 0.0436 | 0.0082 | 0.0626 | 0.0857 | 0.0436 |

**判定**：

- V1（RankIC ≥ 0.10）：7 个候选全部 FAIL（最好 Huber 0.0550）；
- V2（方向 ≥ 53%）：全部 FAIL（最好 Huber 51.27%）；
- V3（top-3 扣 6bps 净收益 > 0）：全部 FAIL（候选净收益约 -8.7 ~ -15.3 bps/决策）；
- V4（5 折 ≥3 折 RankIC > 0）：Huber 5/5、Quantile 5/5 正，满足；但 V5（中位数 ≥0.05）Huber 0.0470、Quantile 0.0436，仍不满足；
- **P6b-R 未通过（观察）**：扩展到 664 个全市场标的没有改善结论，模型线维持冻结。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/stacking/snapshot_p6b_all.jsonl` | 全市场快照（457,185 行，约 509MB） |
| `data/backtest/stacking/snapshot_p6b_all_run.json` | 采集回测结果 |
| `data/backtest/stacking/stacking_report_p6b_all.json` | 7 候选完整报告 |