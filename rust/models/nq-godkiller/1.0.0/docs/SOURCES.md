# NQ-Godkiller 策略来源

当前启用 39 条合约策略。每条 JSON 的 `source` 字段保留原始公开来源；归档策略在 `strategies/archive/`。

| Code | ID | 策略 | 族 | 来源 | URL |
|---|---|---|---|---|---|
| `ADXT` | `adx_trend` | ADX-Style Trend Filter | trend | https://www.investopedia.com/terms/m/momentum.asp | https://www.investopedia.com/terms/m/momentum.asp |
| `ARN` | `aroon_proxy` | Aroon Proxy | trend | https://www.investopedia.com/terms/m/momentum.asp | https://www.investopedia.com/terms/m/momentum.asp |
| `ATT` | `atr_trailing_trend` | ATR Trailing Trend | trend | Volatility-adjusted trend following | https://www.aqr.com/Insights/Research/Journal-Article/Time-Series-Momentum |
| `BC` | `basis_carry` | Basis Carry | carry | CME basis trading primer | https://www.cmegroup.com/education/courses/introduction-to-futures/basis-and-basis-trading.html |
| `BM` | `basis_momentum` | Basis Momentum | carry | Basis and price momentum interaction | https://www.cmegroup.com/education/courses/introduction-to-futures/basis-and-basis-trading.html |
| `BR20` | `bollinger_reversion` | Bollinger Band Reversion | mean_reversion | https://www.bollingerbands.com/bollinger-band-rules | https://www.bollingerbands.com/bollinger-band-rules |
| `BI` | `book_imbalance` | Book Imbalance | flow | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html |
| `CCI` | `cci_proxy` | CCI Proxy | mean_reversion | https://www.investopedia.com/terms/r/rsi.asp | https://www.investopedia.com/terms/r/rsi.asp |
| `XSR` | `cross_section_reversal` | Cross-Sectional Reversal | cross_section | https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2701346 | https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2701346 |
| `CVD` | `cvd_divergence` | CVD Divergence | flow | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html |
| `DMR` | `donchian_mid_reversion` | Donchian Mid Reversion | mean_reversion | https://www.investopedia.com/terms/m/momentum.asp | https://www.investopedia.com/terms/m/momentum.asp |
| `ER` | `ema_ribbon` | EMA Ribbon Trend | trend | EMA ribbon trend continuation | https://www.investopedia.com/terms/m/momentum.asp |
| `GF` | `gap_fade` | Gap Fade Proxy | mean_reversion | https://www.investopedia.com/terms/r/rsi.asp | https://www.investopedia.com/terms/r/rsi.asp |
| `ICH` | `ichimoku_proxy` | Ichimoku Proxy | trend | https://www.investopedia.com/terms/m/momentum.asp | https://www.investopedia.com/terms/m/momentum.asp |
| `KC20` | `keltner_breakout` | Keltner Channel Breakout | breakout | https://www.investopedia.com/terms/k/keltnerchannel.asp | https://www.investopedia.com/terms/k/keltnerchannel.asp |
| `LQ` | `liquidation_fade` | Liquidation Cascade Fade | flow | Perpetual liquidation cascade behavior | https://www.binance.com/en/support/faq/detail/360033525031 |
| `LS` | `liquidity_sweep` | Liquidity Sweep Reversal | flow | Stop-run / liquidity sweep reversal | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html |
| `MRV` | `mean_reversion_vol` | Low-Vol Mean Reversion | mean_reversion | https://www.investopedia.com/terms/r/rsi.asp | https://www.investopedia.com/terms/r/rsi.asp |
| `MFI` | `mfi_proxy` | MFI Proxy | flow | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html |
| `MRD` | `momentum_reversal_double_sort` | Momentum + Reversal Double Sort | factor | Combining momentum with reversal (Bianchi et al. 2015) | https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2602675 |
| `NC` | `news_contrarian` | News Sentiment Contrarian | news | News overreaction / contrarian sentiment | https://aclanthology.org/2020.finnlp-1.14/ |
| `NF` | `news_flow` | News + Order Flow | news | https://aclanthology.org/2020.finnlp-1.14/ | https://aclanthology.org/2020.finnlp-1.14/ |
| `NM` | `news_momentum` | News Sentiment Momentum | news | https://aclanthology.org/2020.finnlp-1.14/ | https://aclanthology.org/2020.finnlp-1.14/ |
| `OBV` | `obv_proxy` | OBV / CVD Proxy | flow | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html | https://www.cmegroup.com/education/courses/introduction-to-futures/order-flow.html |
| `OI24` | `oi_surge` | Open Interest Surge | flow | Open interest and order flow | https://www.investopedia.com/terms/o/openinterest.asp |
| `ORB` | `opening_range_breakout` | Opening Range Breakout | breakout | https://www.investopedia.com/terms/o/opening-range-breakout.asp | https://www.investopedia.com/terms/o/opening-range-breakout.asp |
| `PZ` | `pairs_zscore` | Statistical Pairs Z-Score | stat_arb | https://www.investopedia.com/terms/s/statisticalarbitrage.asp / https://www.investopedia.com/terms/p/pairstrading.asp | https://www.investopedia.com/terms/s/statisticalarbitrage.asp |
| `RBV` | `range_breakout_vol` | Range Breakout + Volatility | breakout | https://www.investopedia.com/terms/v/volatilitybreakout.asp | https://www.investopedia.com/terms/v/volatilitybreakout.asp |
| `RS` | `relative_strength` | Relative Strength vs Market | cross_section | Relative strength / cross-sectional momentum | https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2701346 |
| `RSI2` | `rsi2_reversion` | RSI(2) Reversion | mean_reversion | https://www.quantifiedstrategies.com/rsi-2-strategy/ | https://www.quantifiedstrategies.com/rsi-2-strategy/ |
| `SM` | `session_momentum` | Session Momentum | momentum | Intraday session momentum | https://www.investopedia.com/terms/m/momentum.asp |
| `TS` | `term_structure_proxy` | Term Structure Proxy | carry | https://www.cmegroup.com/education/courses/introduction-to-futures/basis-and-basis-trading.html | https://www.cmegroup.com/education/courses/introduction-to-futures/basis-and-basis-trading.html |
| `TS24` | `ts_momentum_24h` | Time-Series Momentum 24h | momentum | https://www.aqr.com/Insights/Research/Journal-Article/Time-Series-Momentum | Moskowitz-Ooi-Pedersen 2012 | https://www.aqr.com/Insights/Research/Journal-Article/Time-Series-Momentum |
| `TT55` | `turtle_breakout` | Turtle 55 Breakout | breakout | https://www.originalturtles.org/rules.htm | https://www.originalturtles.org/rules.htm |
| `VB` | `volatility_breakout` | Volatility Breakout | breakout | https://www.investopedia.com/terms/v/volatilitybreakout.asp | https://www.investopedia.com/terms/v/volatilitybreakout.asp |
| `VWAP` | `vwap_reversion` | VWAP Reversion | mean_reversion | https://www.investopedia.com/terms/v/vwap.asp | https://www.investopedia.com/terms/v/vwap.asp |
| `VWT` | `vwap_trend` | VWAP Trend | trend | https://www.investopedia.com/terms/v/vwap.asp | https://www.investopedia.com/terms/v/vwap.asp |
| `WR` | `williams_r_proxy` | Williams %R Proxy | mean_reversion | https://www.investopedia.com/terms/r/rsi.asp | https://www.investopedia.com/terms/r/rsi.asp |
| `XM7` | `xs_momentum_7d` | Cross-Sectional Momentum 7d | cross_section | WorldQuant 101 Formulaic Alphas / cross-sectional momentum | https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2701346 |

说明：策略规则为本项目按公开论文/公开文档重写的 DSL 表达，不复制任何私有实现。绩效未在此宣称；上线前必须用项目数据做走样本外验证。
