# NQ-Godkiller 回放、去重与合约化

- 数据：Binance USDT-M 永续 1h/4h，6 个标的（BTC/ETH/SOL/BNB/XRP/DOGE），181 帧，约 7.5 天。
- 规则：每帧逐策略评估；未来 4 根 1h K 线计算方向收益；双边成本 0.06%；无成交策略不参与去重。
- 合约化：移除资金费相关策略与股票/组合因子策略，只保留合约价格、波动率、订单流、OI、清算、基差与截面策略。
- 注意：这是短窗口冒烟回放，不是上线绩效承诺。
- 复现：`python scripts/replay_binance.py --out /tmp/frames.jsonl`，再执行 `nq-godkiller replay --frames /tmp/frames.jsonl --out metrics.json`。

## 排名（有成交，前 12）

| 排名 | Code | 策略 | 成交 | 胜率 | 均值 % | PF | 分数 |
|---:|---|---|---:|---:|---:|---:|---:|
| 1 | `RBV` | range_breakout_vol | 45 | 77.8% | 2.38 | 6.64 | 2.10 |
| 2 | `ARN` | aroon_proxy | 96 | 54.2% | 0.69 | 1.90 | 0.50 |
| 3 | `VB` | volatility_breakout | 107 | 58.9% | 0.62 | 1.71 | 0.48 |
| 4 | `ORB` | opening_range_breakout | 76 | 50.0% | 0.67 | 1.80 | 0.47 |
| 5 | `SM` | session_momentum | 277 | 49.5% | 0.60 | 1.71 | 0.42 |
| 6 | `TT55` | turtle_breakout | 47 | 48.9% | 0.59 | 1.58 | 0.41 |
| 7 | `ADXT` | adx_trend | 450 | 53.3% | 0.51 | 1.68 | 0.37 |
| 8 | `ATT` | atr_trailing_trend | 660 | 53.5% | 0.46 | 1.73 | 0.34 |
| 9 | `KC20` | keltner_breakout | 142 | 45.8% | 0.47 | 1.46 | 0.32 |
| 10 | `MRD` | momentum_reversal_double_sort | 75 | 49.3% | 0.45 | 1.90 | 0.31 |
| 11 | `VWT` | vwap_trend | 903 | 52.9% | 0.39 | 1.65 | 0.28 |
| 12 | `ER` | ema_ribbon | 501 | 43.7% | 0.28 | 1.33 | 0.19 |

完整 39 条指标见 [replay_metrics.json](../reports/replay_metrics.json)。

## 归档策略

保留效果更好的相似策略；以下策略移到 `strategies/archive/`，可回滚：

- `all_weather_trend`
- `crowding_fade`
- `donchian_breakout`
- `funding_carry`
- `funding_fade`
- `low_beta`
- `macd_trend`
- `mean_reversion_band`
- `risk_parity_rotation`
- `short_reversal_3h`
- `stochastic_reversion`
- `supertrend_proxy`
- `trix_proxy`
- `volatility_carry`
- `vortex_proxy`

当前启用：39 条；归档：15 条。

资金费策略已移除；`term_structure_proxy` 改为纯基差表达式。新闻、订单流、OI、清算、基差类策略因当前回放数据缺少对应字段，未参与去重；接入实时扩展数据后再评估。
