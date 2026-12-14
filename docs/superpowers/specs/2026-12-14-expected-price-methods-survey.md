# 同类模型如何做“预期价格”：方法调研（2026-12-14，已核验）

> 学术与业界几乎不直接预测价格水平，而是预测**条件预期收益**、**分位数/预测分布**，或**直接预测仓位**；
> “预期价格”由入场价 ×(1+预期收益) 或预测分布的中位数得到，区间来自分位数或期权隐含波动。
> 文献条目已通过 Crossref / OpenAlex 公开 API 逐条核验（§6），4 处更正、2 条无法核验已标注；**仍待核验项见 §7**。

## 0. 核验方式与状态

- 浏览器工具在本会话不可用：偏好已开启（`mcpEnabled=true`），但 `mcp.json` 中没有 Playwright 条目、
  工具目录中也没有浏览器工具，因此改用只读 HTTP 查询公开 API。
- 使用来源：Crossref（`api.crossref.org`，书目与 DOI）、OpenAlex（`api.openalex.org`，摘要与 arXiv 映射）、
  DuckDuckGo HTML 检索（少量查询后被限流）、个别公开网页。
- 核验日期：2026-12-14。原始返回保存在会话临时目录（`crossref_check.json`、`verify2.json`、`verify3.json`）。

## 1. 四条主流路线

| 路线 | 预测对象 | 条件化方式 | 主要评估 | 代表工作（已核验） | 与本项目的关系 |
| --- | --- | --- | --- | --- | --- |
| 横截面条件收益 | 未来收益（多标的排序） | 特征/因子、regime | R²、IC、按预测排序的组合收益 | Gu-Kelly-Xiu 2020 RFS 33(5)；Kelly-Pruitt-Su 2019 JFE 134(3)；Duan-Wang-Zhang-Li 2022 AAAI (FactorVAE) | 本项目 16 策略 + 因子上下文属此类；本轮结果为零 |
| 时序动量 / 直接预测仓位 | 仓位或方向（不预测价格） | 波动率缩放、regime | Sharpe、回撤、样本外稳定性 | Moskowitz-Ooi-Pedersen 2012 JFE 104(2)；Lim-Zohren-Roberts 2019 JFDS 1(4)；Barroso-Santa-Clara 2015 JFE 116(1)；Daniel-Moskowitz 2016 JFE 122(2) | 目标函数直接对齐收益风险，而不是先预测价格再决策 |
| 事件研究 | 事件后异常收益路径 | 事件窗口、对照组 | 累积异常收益、t 统计量 | MacKinlay 1997 JEL；Kothari-Warner 2007；Ball-Brown 1968 JAR；Bernard-Thomas 1989 JAR；Bali-Cakici-Whitelaw 2011 JFE 99(2)；Nagel 2012 RFS 25(7) | “上涨/下跌后的预期价格”正是事件研究；本轮已按此框架做 |
| 概率预测 / 分布模型 | 分位数或完整分布 | 协变量、层级结构 | pinball、CRPS、PIT、覆盖率 | Koenker-Bassett 1978 Econometrica；Gneiting-Raftery 2007 JASA；Salinas et al. 2020 IJF；Lim et al. 2021 IJF (TFT)；Oreshkin et al. 2020 ICLR (N-BEATS)；Nie et al. 2023 ICLR (PatchTST) | 本项目的预测锥与 Kronos 分布评估属此类 |

## 2. 各路线怎么做

**横截面条件收益。** 输入是每个资产在 t 时刻的特征向量，输出是未来一段时间的预期收益，再用预期收益排序构建组合。
Gu-Kelly-Xiu 的摘要确认：树模型与神经网络表现最好，收益来自非线性特征交互，
“in some cases doubling the performance of leading regression-based strategies”，
主导信号包含动量、流动性与波动率的变体。本项目的 16 策略分数 + 12 维上下文就是这种特征，
本轮做法（分组均值 + 去市场 + 样本外复现）与这条路线一致，结论是零。

**时序动量与直接预测仓位。** 不预测价格，直接输出仓位。Lim-Zohren-Roberts 的摘要确认：
网络“directly trained by optimizing the Sharpe ratio of the signal”，
并把深度学习交易规则注入时序动量的波动率缩放框架；在 88 个连续期货合约上，
无成本时比传统方法提升两倍以上，交易成本 2–3 bps 以内仍领先，并加入换手率正则项。
这与本项目“低杠杆、拿得住”的策略哲学同源。

**事件研究。** 标准做法：定义事件，取事件前后窗口，用对照组或市场模型计算**异常收益**，再按时间聚类做显著性检验。
三个要点本轮都已执行：（1）必须有对照（去市场）；（2）收益右偏时命中率要对照**基准率**而不是 50%；
（3）事件定义与阈值一旦扫描就会产生假阳性，需要多重检验控制。

**概率预测。** 输出分位数或完整分布，用严格评分规则评估（pinball、CRPS、PIT、覆盖率）。
深度模型在通用基准上普遍以“是否打赢统计基线”为门槛，而不是比谁点预测更准。
Kronos 评估就是按这个标准做的，结论是打不过随机游走。

## 3. 业界怎么给“预期价格区间”

面向客户的“预期波动 / expected move”来自**期权市场**，不是机器学习预测。核验到的口径（二手来源 optionstrading.org，
其引用 Cboe Insights 的 “Rule of 16”）：

- 标准公式：`expected move = 标的价 × 隐含波动率 × √(到期天数 ÷ 365)`，即一个标准差区间；
- 平值跨式组合（straddle）价格约为该幅度的 0.8 倍，不同平台口径不一（公式值、跨式价格、或跨式价格的约 85%）。

这提示：给用户看的“预期价格区间”本质上是**不确定性区间**，方向判断另说。

## 4. 共同经验与陷阱（数值已核验）

- **收益可预测性弱且会衰减**：McLean-Pontiff 研究 97 个预测变量，组合收益样本外低 26%、发表后低 58%，
  归因于“发表后知情交易”的部分为 32%（58%−26%）。
- **多重检验**：Harvey-Liu-Zhu 明确提出新因子需要 `t > 3.0`；本轮 70 个单元里 t>3 的期望假阳性约 0.2 个，实际出现 1 个，未复现。
- **回测过拟合**：需要 deflated Sharpe 等修正（Bailey-López de Prado 2014）。
- **比较预测模型要用配对检验**（Diebold-Mariano 1995）。
- **标签重叠与泄漏**：需要按时间分块或 purged 划分（López de Prado 2018）。
- **基准率与 beta**：本轮实测的两个陷阱——两个窗口都是下跌行情、去市场后 57% 为负——与文献一致。

## 5. 对本项目的结论

该做的：
1. 保持“条件预期收益 + 去市场 + 基准率 + 样本外复现”的事件研究框架，任何新信号都按这套门槛过一遍。
2. 面向用户的“预期价格”继续用**预测锥**（不确定性区间），方向判断单独给概率并校准。
3. 若要让信号模型“更准”，优先做概率校准（当前 ECE 0.25）与选择性预测，而不是继续加特征。

不该做的：
1. 不要直接预测价格水平再换算成收益（没有额外信息，只增加误差）。
2. 不要在未去市场、未对照基准率的情况下报告命中率。
3. 不要因为某个单元在单一窗口显著就上线。

## 6. 核验结果（逐条）

| 条目 | 结论 | 证据 |
| --- | --- | --- |
| Gu, Kelly & Xiu (2020) | **已核验** | RFS 33(5), 2223–2273, DOI 10.1093/rfs/hhaa009；摘要确认树模型/神经网络最优、主导信号含动量/流动性/波动率 |
| Harvey, Liu & Zhu (2016) | **已核验** | RFS 29(1), 5–68, DOI 10.1093/rfs/hhv059；摘要原文 “t-statistic greater than 3.0” |
| McLean & Pontiff (2016) | **已核验** | JF 71(1), 5–32, DOI 10.1111/jofi.12365；摘要：97 个变量，样本外 −26%、发表后 −58% |
| Lim, Zohren & Roberts | **更正** | 正式发表于 Journal of Financial Data Science 2019, 1(4), 19–38，标题为 *Enhancing Time-Series Momentum Strategies Using Deep Neural Networks*；arXiv 1904.04912 标题为 *Deep Momentum Networks*。原稿写的“后刊于 JFE”有误 |
| Duan, Tang & Li (2022) FactorVAE | **更正** | 作者为 Duan, Wang, Zhang & Li；AAAI 2022, 36(4), 4468–4476 |
| Kothari & Warner (2007) | **更正** | 收录于 *Handbook of Empirical Corporate Finance*（pp. 3–36），非 “Handbook of Corporate Finance” |
| Garza & Mergenthaler-Canseco (2023) TimeGPT-1 | **更正** | arXiv 编号为 2310.03589（原稿 2304.08426 有误） |
| Rasul et al. (2023) Lag-Llama | **更正** | arXiv 2310.08278，标题 *Towards Foundation Models for Probabilistic Time Series Forecasting*（原稿编号与标题有误） |
| Nakagawa, Ito & Yoshida (2018) | **无法核验** | Crossref 与 OpenAlex 均未检索到该文，已从参考列表移除 |
| Yoo et al. (2021) *Attention and Frequency Fusion* | **无法核验** | Crossref 与 OpenAlex 均未检索到，已从参考列表移除 |
| Kronos | **已核验（并补充）** | Shi, Fu, Chen, Zhao, Xu 等；AAAI 2026, 40(30), 25366–25373, DOI 10.1609/aaai.v40i30.39730。摘要：12 亿条以上 K 线、45 家交易所；零样本 RankIC 较最强 TSFM 高 93%、较最强非预训练基线高 87%；波动率预测 MAE 低 9%。摘要同时指出 TSFMs 在 K 线数据上“often underperforming non-pre-trained architectures” |
| 业界 expected move | **已核验（二手来源）** | optionstrading.org（引用 Cboe Insights）：`price × IV × √(天数/365)`；ATM straddle ≈ 0.8 倍 |
| 其余条目（Kelly-Pruitt-Su、Moskowitz 等、Barroso、DANIEL-Moskowitz、Jegadeesh、MacKinlay、Ball-Brown、Bernard-Thomas、Bali、Nagel、Koenker、Gneiting、Salinas、Lim(TFT)、Oreshkin、Challu、Nie、Diebold-Mariano、Bailey、Zhang(DeepLOB)、Feng、Sawhney、Chronos、TimesFM） | **已核验** | 卷期与 DOI 见参考列表 |

## 7. 仍待核验

1. Gu-Kelly-Xiu 的特征数量（常见说法为 94 个股票层面特征）与具体 R²：摘要未给出，需读正文。
2. Kronos 预训练语料是否包含本项目的标的与时段：摘要只给出规模（12 亿条、45 家交易所），未列明细。
3. Kronos 论文在其基准上的零样本增益（RankIC +93%）与本项目 1h 实测“无信号”的差异来源：数据集、标的池与评估口径不同，需读正文。
4. 业界 expected move 的一手来源（Cboe 原文）未直接打开，结论来自二手页面。

## 参考（已核验）

- Gu, Kelly & Xiu (2020), *Empirical Asset Pricing via Machine Learning*, Review of Financial Studies 33(5), 2223–2273. DOI 10.1093/rfs/hhaa009
- Kelly, Pruitt & Su (2019), *Characteristics Are Covariances: A Unified Model of Risk and Return*, Journal of Financial Economics 134(3), 501–524. DOI 10.1016/j.jfineco.2019.05.001
- Duan, Wang, Zhang & Li (2022), *FactorVAE: A Probabilistic Dynamic Factor Model Based on Variational Autoencoder*, AAAI 36(4), 4468–4476. DOI 10.1609/aaai.v36i4.20369
- Harvey, Liu & Zhu (2016), *…and the Cross-Section of Expected Returns*, Review of Financial Studies 29(1), 5–68. DOI 10.1093/rfs/hhv059
- McLean & Pontiff (2016), *Does Academic Research Destroy Stock Return Predictability?*, Journal of Finance 71(1), 5–32. DOI 10.1111/jofi.12365
- Moskowitz, Ooi & Pedersen (2012), *Time Series Momentum*, Journal of Financial Economics 104(2), 228–250. DOI 10.1016/j.jfineco.2011.11.003
- Lim, Zohren & Roberts (2019), *Enhancing Time-Series Momentum Strategies Using Deep Neural Networks*, Journal of Financial Data Science 1(4), 19–38. DOI 10.3905/jfds.2019.1.015（arXiv:1904.04912，标题 *Deep Momentum Networks*）
- Barroso & Santa-Clara (2015), *Momentum Has Its Moments*, Journal of Financial Economics 116(1), 111–120. DOI 10.1016/j.jfineco.2014.11.010
- Daniel & Moskowitz (2016), *Momentum Crashes*, Journal of Financial Economics 122(2), 221–247. DOI 10.1016/j.jfineco.2015.12.002
- Jegadeesh (1990), *Evidence of Predictable Behavior of Security Returns*, Journal of Finance 45(3), 881–898. DOI 10.1111/j.1540-6261.1990.tb05110.x
- MacKinlay (1997), *Event Studies in Economics and Finance*, Journal of Economic Literature.
- Kothari & Warner (2007), *Econometrics of Event Studies*, Handbook of Empirical Corporate Finance, 3–36.
- Ball & Brown (1968), *An Empirical Evaluation of Accounting Income Numbers*, Journal of Accounting Research 6(2), 159–178. DOI 10.2307/2490232
- Bernard & Thomas (1989), *Post-Earnings-Announcement Drift: Delayed Price Response or Risk Premium?*, Journal of Accounting Research 27, 1–36. DOI 10.2307/2491062
- Bali, Cakici & Whitelaw (2011), *Maxing Out: Stocks as Lotteries and the Cross-Section of Expected Returns*, Journal of Financial Economics 99(2), 427–446. DOI 10.1016/j.jfineco.2010.08.014
- Nagel (2012), *Evaporating Liquidity*, Review of Financial Studies 25(7), 2005–2039. DOI 10.1093/rfs/hhs066
- Koenker & Bassett (1978), *Regression Quantiles*, Econometrica 46(1), 33–50. DOI 10.2307/1913643
- Gneiting & Raftery (2007), *Strictly Proper Scoring Rules, Prediction, and Estimation*, JASA 102(477), 359–378. DOI 10.1198/016214506000001437
- Salinas, Flunkert, Gasthaus & Januschowski (2020), *DeepAR*, International Journal of Forecasting 36(3), 1181–1191. DOI 10.1016/j.ijforecast.2019.07.001
- Lim, Arık, Loeff & Pfister (2021), *Temporal Fusion Transformers*, International Journal of Forecasting 37(4), 1748–1764. DOI 10.1016/j.ijforecast.2021.03.012
- Oreshkin et al. (2020), *N-BEATS*, ICLR 2020（arXiv:1905.10437）.
- Challu et al. (2023), *N-HiTS*, AAAI 37(6), 6989–6997. DOI 10.1609/aaai.v37i6.25854
- Nie et al. (2023), *A Time Series is Worth 64 Words*（PatchTST）, ICLR 2023（arXiv:2211.14730）.
- Diebold & Mariano (1995), *Comparing Predictive Accuracy*, Journal of Business & Economic Statistics 13(3), 253–263. DOI 10.1080/07350015.1995.10524599
- Bailey & López de Prado (2014), *The Deflated Sharpe Ratio*, Journal of Portfolio Management 40(5), 94–107. DOI 10.3905/jpm.2014.40.5.094
- López de Prado (2018), *Advances in Financial Machine Learning*（triple-barrier 标签、purged 划分）.
- Zhang, Zohren & Roberts (2019), *DeepLOB*, IEEE Transactions on Signal Processing 67(11), 3001–3012. DOI 10.1109/TSP.2019.2907260
- Feng et al. (2019), *Temporal Relational Ranking for Stock Prediction*, ACM Transactions on Information Systems 37(2), 1–30. DOI 10.1145/3309547
- Sawhney et al. (2021), *Stock Selection via Spatiotemporal Hypergraph Attention Network*, AAAI 35(1), 497–504. DOI 10.1609/aaai.v35i1.16127
- Ansari et al. (2024), *Chronos: Learning the Language of Time Series*, TMLR（arXiv:2403.07815）.
- Das et al. (2024), *A Decoder-Only Foundation Model for Time-Series Forecasting*（TimesFM）, ICML 2024（arXiv:2310.10688）.
- Garza & Mergenthaler-Canseco (2023), *TimeGPT-1*, arXiv:2310.03589.
- Rasul et al. (2023), *Lag-Llama: Towards Foundation Models for Probabilistic Time Series Forecasting*, arXiv:2310.08278.
- Shi et al. (2026), *Kronos: A Foundation Model for the Language of Financial Markets*, AAAI 40(30), 25366–25373. DOI 10.1609/aaai.v40i30.39730
