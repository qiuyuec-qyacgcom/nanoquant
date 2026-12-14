# 截面相对价值融合预注册（P1：评测与残差打分）

- 日期：2026-12-13
- 状态：预注册，运行前冻结
- 范围：研究轨道；扩展 `backtest/xsection.rs` 与 `xs-backtest` CLI，不改线上引擎、不注册权重、不改 `model_active`
- 借鉴来源：
  - Qlib 横截面基准：Alpha158 + LightGBM 在 CSI300 上 IC 0.0448 / RankIC 0.0469，线性模型 IC 0.0397，说明「横截面排序 + 简单模型」是可行范式；
  - WorldQuant 101 Alphas：单因子很弱，收益来自弱因子组合与成本控制；
  - 项目 `docs/EDGE_VALIDATION_FINAL.md` §5：相对价值是方向线冻结后的候选收益源之一。
- 关联文档：`docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5（研究治理）

## 1. 背景与假设

方向模型（nq-qxqy 1h TCN）已按 `docs/EDGE_VALIDATION_FINAL.md` 退役：生产几何 + 真实 taker 成本下两窗口无正期望，up/down 的天花板由**信息**而非模型决定（样本外 AUC 0.53–0.56 / 0.57–0.58）。

本线不再预测单标的绝对方向，改为预测**同一时刻全池的相对强弱**：

- 假设 H1：在 130 个 USDT 永续、1h 频率、24h 调仓的截面里，「残差动量」（剔除市场 beta 后的相对收益）比绝对方向更容易预测；
- 假设 H2：即使单期 RankIC 只有 0.02–0.05，只要方向稳定，多空分组组合在扣除成本后仍可能有正期望；
- 本批只验证 H1/H2 的**信号存在性**，不做上线、不做参数搜索。

## 2. 数据与口径

- 数据源：`market_candles` 的 1h K 线；标的池沿用现有 130 标的清单；
- 评估窗口：运行前冻结为最近 12 个自然月（start_ts / end_ts 写入运行记录，不随 `now` 滚动）；
- 信号时点：每根 1h 收盘后；执行：下一根开盘建仓，调仓点开盘平仓（与 `xsection.rs` 现有口径一致）；
- 预热：`warmup = max(lookback_bars, vol_window)`；
- 收益口径：open-to-open；成本和滑点默认单边 5 + 1 bps；
- 不使用未来数据；所有评分只读 `close_time <= signal_ts` 的 bar。

## 3. 打分定义

| 模式 | 定义 | 用途 |
| --- | --- | --- |
| `return` | `lookback 收益` | 现有截面动量基线 |
| `vol_adjusted` | `lookback 收益 / 已实现波动` | 现有风险调整基线 |
| `residual`（新增） | 对基准（默认 BTCUSDT）逐 bar 对数收益做 OLS，估计 beta；`残差 = 标的 lookback 收益 − beta × 基准 lookback 收益`；再除以已实现波动 | 相对价值/残差动量 |

- `momentum = true`：做多分数头部、做空尾部；
- `momentum = false`（`--reversal`）：反向；
- 基准标的缺失时回退 `beta = 1`，市场收益用当期候选池均值。

## 4. 评估指标（Qlib 式）

每期（每个调仓点）计算：

1. **Spearman RankIC**：当期信号分数与前瞻收益（entry open → exit open）的秩相关；
2. **分 10 组平均前瞻收益**（按分数从低到高），`decile_spread_pct = 第 10 组 − 第 1 组`。

全窗口汇总：

- `rank_ic_mean`、`rank_ic_std`；
- `rank_icir = mean / std`（Qlib 口径，不年化）；
- `rank_ic_t = mean / std × sqrt(期数)`；
- `positive_ic_ratio`（RankIC > 0 的期数占比）；
- `decile_avg_returns_pct`（10 组各自的跨期平均）；
- `decile_spread_mean_pct`、`decile_spread_win_rate`。

## 5. 预注册判据（P1，只看信号，不看交易）

在 12 个月、130 标的、1h、24h 调仓、`score_mode=residual`、`decile=0.1` 的口径下，四条全部满足才算通过：

| 编号 | 判据 | 阈值 |
| --- | --- | --- |
| V1 | `rank_ic_mean` | ≥ 0.03 |
| V2 | `rank_icir` | ≥ 0.30 |
| V3 | 正 RankIC 月份 | ≥ 8 / 12 |
| V4 | `decile_spread_mean_pct`（top 组 − bottom 组） | > 往返成本 12 bps（0.12%） |

判定规则：

- 四条全过 → 进入 P2（多因子组合）；
- 任一不过 → 本批记为「截面相对价值-观察」，不进入 P2，不调参重试；
- 判据在运行前冻结，不得看结果后改阈值、改窗口、改分组数。

## 6. 参数清单（逐项）

| 参数 | 本批取值 | 范围 | 说明 |
| --- | --- | --- | --- |
| `score_mode` | `residual` | `return` / `vol_adjusted` / `residual` | 打分方式 |
| `benchmark_symbol` | `BTCUSDT` | 任一在库标的 | 残差回归基准 |
| `lookback_bars` | `24` | `>= 1` | 打分回看 bar 数 |
| `vol_window` | `24` | `>= 3` | 已实现波动窗口 |
| `rebalance_bars` | `24` | `>= 1` | 调仓间隔（24 根 1h = 24h） |
| `decile` | `0.1` | `(0, 0.5)` | 多空各取的头部比例 |
| `min_symbols` | `40` | `>= 3` | 参与排名的最少标的数 |
| `fee_bps` | `5` | `>= 0` | 单边手续费 |
| `slippage_bps` | `1` | `>= 0` | 单边滑点 |
| `gross` | `2.0` | `(0, 4]` | 多空总名义额 / 权益 |
| `momentum` | `true` | `true` / `false` | true=做多强势；false=做多弱势 |
| `target_vol_annual` | `0` | `>= 0` | 0 = 不做波动率目标 |
| `market_symbol` | 空 | 任一标的 | 仅用于择时清仓，与 `benchmark_symbol` 解耦 |
| `market_ma_bars` | `0` | `>= 0` | 0 = 不做择时 |
| `start_ts` / `end_ts` | 运行前冻结 | 毫秒时间戳 | 12 个月窗口 |

## 7. 实现清单

| 文件 | 变更 |
| --- | --- |
| `rust/nanoquant/src/backtest/xsection.rs` | 新增 `XsScore::Residual`、`beta_vs_market`、`residual_score_at`、`spearman_ic`、`decile_group_means`；`XsReport` 增加 `ic` 序列；`metrics` 增加 RankIC/ICIR/分组收益字段 |
| `rust/nanoquant/src/cli.rs` | `--score-mode` 增加 `residual`；新增 `--benchmark-symbol`（默认 BTCUSDT） |
| `rust/nanoquant/src/backtest/xsection.rs`（测试） | 新增残差去 beta、RankIC 完美排序、报告字段存在性测试 |

非破坏性约束：

- `return` / `vol_adjusted` 的打分、目标构建、成本与输出字段保持原行为；
- 新增字段只追加，不重命名、不删除旧字段；
- 不改 `signal_model`、不改 runtime、不改 `model_active`。

## 8. 产物

- 运行报告：`data/backtest/xs_relative_value/<window>/report.json`（含 `ic` 序列与 `metrics`）；
- 本批不训练、不注册、不激活任何模型权重。

## 9. 后续阶段（本批不执行）

| 阶段 | 内容 | 前置条件 |
| --- | --- | --- |
| P2 | 多因子组合：动量、短期反转、低波动、资金费率的截面 z-score 等权/IC 加权 | P1 四条判据全过 |
| P3 | regime-aware 六族权重：按波动率/趋势强度动态调权，替代 T8 的二值停用 | P2 稳定 |
| P4 | 微观结构（L2/逐笔）：DeepLOB 路线 | 外部 L2 数据到位；当前体量 PB 级，冻结 |

## 10. 复现命令

```text
nanoquant xs-backtest --symbols <130 标的逗号分隔> --interval 1h \
  --score-mode residual --benchmark-symbol BTCUSDT \
  --lookback-bars 24 --vol-window 24 --rebalance-bars 24 \
  --decile 0.1 --min-symbols 40 --fee-bps 5 --slippage-bps 1 \
  --start-ts <冻结起点> --end-ts <冻结终点> --format json
```
## 11. 运行结果（2026-12-13，P1）

**数据**：`F:\nanoquant-training\backtest_nq.db`；52 标的池（`edge_universe.json`）；窗口 2025-12-01 → 2026-12-12；1h；363 个调仓点。

**命令**：`ops xs-backtest --score-mode residual --benchmark-symbol BTCUSDT --lookback-bars 24 --vol-window 24 --rebalance-bars 24 --decile 0.1 --min-symbols 40 --fee-bps 5 --slippage-bps 1`

| 指标 | 实测 | 判据 | 判定 |
| --- | --- | --- | --- |
| `rank_ic_mean` | **-0.0144** | ≥ 0.03 | FAIL |
| `rank_icir` | **-0.0666** | ≥ 0.30 | FAIL |
| 正 RankIC 月份 | **3 / 12** | ≥ 8 / 12 | FAIL |
| `decile_spread_mean_pct` | **-0.03%** | > 0.12% | FAIL |

其他读数：`rank_ic_std=0.2166`、`rank_ic_t=-1.27`、`positive_ic_ratio=47.11%`、`decile_spread_win_rate=50.69%`；组合总收益 **-69.93%**、年化 -70.13%、Sharpe -1.61、最大回撤 -75.88%、期胜率 39.12%、平均换手 2.81、平均成本 0.17%/期。

**数据覆盖备注**：52 个标的里只有约 35 个在窗口内满足评分条件；`min_symbols=40` 使 363 期中有大量期数没有建仓（`members` 平均 7.31、最大 10、最小 0）。这是本批结果的一个额外约束：信号评估本身基于 35 个有效标的，交易评估则只在少数满足 40 标的的期数发生。

**判定**：V1–V4 全部不通过。按 §5 预注册规则，本线记为「截面相对价值-观察」，**不进入 P2，不调参重试，不因本批结果改阈值/窗口/分组数**。若未来重开，必须先补足 130 标的数据覆盖，再按 `2026-12-10-signal-model-e-c-d-design.md` §12.5 治理规则新开批次预注册。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/xs_relative_value/p1_report.json` | 完整报告（含 363 条 `ic` 序列与 `periods`） |
| `data/backtest/xs_relative_value/p1_metrics.json` | metrics 摘要 |