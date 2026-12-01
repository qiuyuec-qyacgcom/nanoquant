# 回测系统重构规格（NQ-BT）

> 2026-12-01 重构。旧 `backtest.rs` / `backtest_engine.rs` 已完全删除，本文件定义新的回测架构。
> 目标：与 NQ-QXQY 线上信号同源、点时无未来数据、成本与强平可信、结果可复现可审计。

## 1. 调研结论（可访问来源）

| 来源 | 可借鉴 | 不照搬 |
|---|---|---|
| Freqtrade（backtesting / lookahead-analysis / advanced-backtesting） | 历史数据下载与校验、手续费双边计、动态仓位、按 enter/exit tag 分账、lookahead 分析、结果导出与缓存、可复现性说明 | Python 数据帧全量预计算、策略类回测循环 |
| Backtrader（Cerebro / Data Feeds / Broker / Slippage / Filler / Analyzers） | 事件驱动、多数据源/多周期/resample/replay、市价/限价/止损/OCO/bracket、佣金/滑点/成交量填充、Cheat-On-Open 显式语义 | Python 对象模型、逐 bar 解释器开销 |
| VectorBT | 向量化参数/标的/时间段批量、列分组统计、Rust 加速路径 | 纯向量化无法表达订单生命周期与强平路径依赖 |
| NautilusTrader（README） | Rust 核心、事件驱动、回测与实盘同一引擎、订单/成交/延迟模型 | 引入外部框架与 Python 依赖 |

网络受限未能访问 QuantConnect LEAN 文档、QuantStart、Wikipedia 回测词条；LEAN 的思想（点时数据、券商模型、结果统计）通过公开常识与上述框架交叉覆盖，不声称引用原文。

**融合结论**：采用“事件驱动撮合 + 向量化指标预计算”的混合架构；
数据与执行语义参考 Backtrader/Freqtrade，组合与强平参考 Nautilus/LEAN，
批量参数扫描用向量化，但每次撮合必须逐事件推进，禁止用未来 bar 做成交判断。

## 2. 分层架构

```
rust/nanoquant/src/backtest/
  mod.rs        公共类型、运行入口、RunConfig
  data.rs       Dataset、Bar/Funding/OI/Book 历史、点时切片、质量检查
  costs.rs      手续费/滑点/点差/资金费/强平价格
  portfolio.rs  多标的组合、逐仓保证金、权益、风控闸门
  engine.rs     事件循环、订单生命周期、成交、止损止盈、ROI、超时
  strategy.rs   NQ-QXQY 适配：FeatureFrame、全市场截面、多周期聚合、信号缓存
  metrics.rs    收益/风险/交易/分账/Deflated Sharpe
  walkforward.rs 滚动训练/验证、embargo、OOS 聚合
  store.rs      SQLite 运行记录 + 文件 artifact
  api.rs        HTTP 路由
```

数据流：

```
Dataset(按 symbol/timeframe)
  -> as_of 切片（只用 close_time <= as_of）
  -> NQ-QXQY FeatureFrame（1h/4h/1d + 全市场截面）
  -> 模型信号（只在 close 后生成）
  -> 下一 bar 开盘/限价撮合（延迟、滑点、点差）
  -> Portfolio（保证金/强平/风控）
  -> Trades/Equity -> Metrics -> Store -> API/UI
```

## 3. 数据契约

```rust
struct Dataset {
    meta: DatasetMeta,              // exchange, timeframe, start/end, data_hash, sources
    bars: BTreeMap<String, Vec<Bar>>,      // 主周期，按 close_time 升序
    bars_4h/bars_1d: BTreeMap<String, Vec<Bar>>,
    funding: BTreeMap<String, Vec<FundingPoint>>,
    open_interest: BTreeMap<String, Vec<OiPoint>>,
    book: BTreeMap<String, Vec<BookSnapshot>>, // 仅有则用，缺失标记
    universe: BTreeMap<i64, Vec<String>>,      // as_of -> 可交易标的（历史快照优先）
}
```

- 所有时间 UTC 毫秒；`open_time/close_time` 必须与实际周期一致。
- 缺失数据保留为 `None`/空数组，并在 `quality` 中记录，不填 0。
- 质量闸门（运行前拒绝或标记）：
  - 重复时间戳、倒序、缺口超过阈值；
  - 未收盘 bar（close_time > run_end）；
  - 上市天数不足（universe 历史缺省时用 onboardDate 计算）；
  - 资金费事件时间戳单调；
  - 数据哈希固定，同配置必须复现同一结果。

## 4. 信号与执行时点（防未来）

1. 信号只看 `close_time <= as_of` 的 bar；
2. 默认在下一根 bar 的 `open` 成交（`execution=next_open`）；
3. 可选 `cheat_on_open` 仅用于显式研究，结果标注不可信；
4. 延迟模型：0/1/n bar；限价单只在后续 bar 的最高/最低价穿越时成交；
5. 止损/止盈：先用当日 bar 的 high/low 判断触发，再按 `open` 跳空优先；
6. 同一 bar 不允许“先成交再生成信号”；信号 shift 必须显式记录。

## 5. 成本与保证金

- 手续费：maker/taker（bps），开平双边计；可选 BNB 折扣；
- 滑点：按 bps 或半价差；成交价 = 触发价 ± 滑点；
- 点差：market 单用 ask/bid 语义；缺失点差用配置常数；
- 资金费：按历史 funding 事件结算，持仓跨结算点扣/加；
- 强平：逐仓，维持保证金率可配；权益 <= 维持保证金即强平，按可成交价；
- 借贷/借币利率：预留字段，默认 0（合约回测不启用）。

## 6. 组合与风控

- 逐仓（isolated）为默认；全仓（cross）作为显式选项；
- 单仓保证金占比、杠杆上限、最大仓位数、同向/相关性/方向敞口限制；
- 同一标的同一时刻只允许一仓（可配置 `position_stacking=false`）；
- 风控拒绝原因写入 `rejections`，统计按原因分组；
- 组合权益 = 钱包 + 已实现 + 未实现 - 费用 - 资金费；
- 每日/每笔回撤与熔断（可选）。

## 7. 指标

收益：绝对/百分比、CAGR、日/周/月收益。
风险：最大回撤、回撤时长、Sharpe、Sortino、Calmar、Ulcer、尾部 5% 损失。
交易：胜率、盈亏比、Profit Factor、Expectancy、SQN、平均持仓、最长连亏/连赢。
统计显著性：均值 t 检验 p 值；**Deflated Sharpe Ratio**（试验次数、偏度/峰度、样本长度）。
分账：按标的、退出原因、regime、模型版本、专家投票、方向。
基准：BTC buy&hold、等权全市场（可选）。

## 8. 防偏差与验证

- 点时数据：Dataset 切片函数只允许 close_time <= as_of；
- 幸存者偏差：universe 历史快照；无快照时按 onboardDate 与当时成交额过滤，禁止直接用当前池；
- Lookahead：信号 shift 体检；同一策略在“全量数据”和“逐段数据”输出必须一致（可复现性测试）;
- 多重检验：记录 `trials`（参数组合/模型版本/策略变体），输出 DSR；
- Walk-forward：训练/验证滚动窗口 + embargo（默认 1 bar），OOS 指标单独汇总；
- 成本敏感性：滑点/手续费 ± 压力测试；
- 结果标注：`data_hash`、`model_version`、`code_commit`、`config_hash`、`trials`。

## 9. 与 NQ-QXQY 集成

- 回测内置 `nq-qxqy` 1.0.0 与 1.1.0 两套 lib，按请求里的 `model_version` 选择；默认 1.1.0，未知版本直接失败；
- FeatureFrame：主周期 bars 映射到 1h；4h/1d 由 Dataset 提供或聚合；全市场截面按 as_of 统一快照；
- 缺失 4h/1d/盘口/资金费时写入 None，不填 0；
- 每个 `as_of + model_version + symbols_hash` 只评估一次（信号缓存）；
- 模型版本写入每笔交易与运行记录；模型契约失败时回测失败，不回退旧策略。

## 10. API 与 UI

- `POST /backtest/run`：RunConfig（dataset、symbols、range、timeframe、execution、costs、risk、model_version、seed）
- `GET /backtest/runs` / `GET /backtest/runs/{id}` / `POST /backtest/runs/{id}/cancel`
- `GET /backtest/runs/{id}/export`：trades/equity JSON/CSV
- `POST /backtest/walkforward`
- `GET /backtest/datasets`：本地数据集与质量摘要
- UI：数据集与模型版本选择、成本/执行/风控参数、运行进度、权益曲线、交易明细、分账、DSR/偏差提示、导出。

## 11. 实施任务

- M0 数据契约与质量闸门
- M1 执行/成本/强平
- M2 组合/风控
- M3 NQ-QXQY 适配与缓存
- M4 指标/DSR/walk-forward
- M5 API/存储/CLI/UI
- M6 测试（无未来数据、成本、强平、确定性、API）与验收

## 12. 明确不做

- tick/逐笔撮合（无历史逐笔数据）；
- 伪造盘口历史（缺失即标记，不用当前盘口回填历史）；
- 旧 NQ-Fusion/MR 策略回测（已删除，不再保留）；
- 用当前标的池代替历史 universe（除非显式关闭幸存者检查并标注）。