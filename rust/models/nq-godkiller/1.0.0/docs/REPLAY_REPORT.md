# NQ-Godkiller 回放、去重与合约化

- 数据：Binance USDT-M 永续 1h/4h，6 个标的（BTC/ETH/SOL/BNB/XRP/DOGE），181 帧，约 7.5 天。
- 规则：每帧逐策略评估；未来 4 根 1h K 线计算方向收益；双边成本 6bps；无成交策略不参与去重。
- 合约化：移除资金费相关策略与股票/组合因子策略，只保留合约价格、波动率、订单流、OI、清算、基差与截面策略。
- 注意：这是短窗口冒烟回放，不是上线绩效承诺。
- 复现：`python scripts/replay_binance.py --out /tmp/frames.jsonl`，再执行 `nq-godkiller replay --frames /tmp/frames.jsonl --out metrics.json`。

## 排名（有成交，前 12）

| 排名 | Code | 策略 | 成交 | 胜率 | 均值 bps | PF | 分数 |
|---:|---|---|---:|---:|---:|---:|---:|
| 1 | `RBV` | range_breakout_vol | 45 | 77.8% | 237.8 | 6.64 | 209.7 |
| 2 | `ARN` | aroon_proxy | 96 | 54.2% | 68.5 | 1.90 | 50.4 |
| 3 | `VB` | volatility_breakout | 107 | 58.9% | 62.4 | 1.71 | 47.9 |
| 4 | `ORB` | opening_range_breakout | 76 | 50.0% | 67.0 | 1.80 | 47.4 |
| 5 | `SM` | session_momentum | 277 | 49.5% | 60.0 | 1.71 | 42.2 |
| 6 | `TT55` | turtle_breakout | 47 | 48.9% | 59.2 | 1.58 | 41.4 |
| 7 | `ADXT` | adx_trend | 450 | 53.3% | 50.6 | 1.68 | 37.0 |
| 8 | `ATT` | atr_trailing_trend | 660 | 53.5% | 46.1 | 1.73 | 33.7 |
| 9 | `KC20` | keltner_breakout | 142 | 45.8% | 47.2 | 1.46 | 32.0 |
| 10 | `MRD` | momentum_reversal_double_sort | 75 | 49.3% | 44.7 | 1.90 | 31.4 |
| 11 | `VWT` | vwap_trend | 903 | 52.9% | 38.7 | 1.65 | 28.2 |
| 12 | `ER` | ema_ribbon | 501 | 43.7% | 28.3 | 1.33 | 18.7 |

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
