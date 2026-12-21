# NQ-Godkiller 1.0.0

NQ-Godkiller 是 NanoQuant 的新信号模型。它采用 **策略即数据（strategy-as-data）**：

1. 每个策略独立存放在 `strategies/<id>.json`。
2. 策略用短代码 + DSL 表达式描述，加载时严格校验。
3. 每轮行情对所有标的并行评估所有启用策略。
4. 策略投票按基础权重 × 动态权重聚合，输出方向、置信度和贡献者。
5. 信号先写入实时决策流（JSONL / 内存 sink）。
6. 可开仓标的生成 `ReviewPacket`，交给 NanoQuant 现有 AI Provider 复核。
7. AI 只复核策略已给出的方向，用不超过 60 个中文字符总结并决定是否开仓；可返回反向否决，反向结果回流给信号模型反思。
8. 每笔平仓写入反馈，Evolver 按盈亏调整策略动态权重并记录反思。
9. 支持 AI / 运维新增策略、修改表达式、调权、打标签；所有写入先校验再原子落盘。

## 目录

```text
rust/models/nq-godkiller/1.0.0/
  Cargo.toml
  manifest.json
  src/
    lib.rs          对外 API
    strategy.rs     JSON schema、注册表、增删改、原子写
    expr.rs         紧凑表达式解析与指标计算
    engine.rs       逐标的、逐策略、加权共识
    review.rs       AI 复核包、60 字总结、同向门禁
    stream.rs       实时决策流 sink
    feedback.rs     平仓反馈、动态权重、进化建议
    replay.rs       历史回放与策略排名
    similarity.rs   相似策略聚类与去重
    compact.rs      NQG1 zlib+base64 压缩 token
    http.rs         信号模型联网：1ms.news、抓取、搜索
  strategies/      8 条策略 JSON（全部启用；LQ/NM/OI24/PZ 真实历史数据验证仍待补）
  strategies/packed 8 个紧凑 token
  strategies/archive 15 个归档策略（可回滚）
  model/           神经权重与训练报告
  reports/replay_metrics.json 首轮回放指标
  docs/REPLAY_REPORT.md 回放排名与去重记录
  tests/
```

## 快速命令

```bash
cd rust/models/nq-godkiller/1.0.0
cargo test --offline
cargo run --offline -- list
cargo run --offline -- sources
cargo run --offline -- add --file my_strategy.json
cargo run --offline -- weight --id bb_rsi_reversion --value 1.3
cargo run --offline -- patch --id bb_rsi_reversion --file patch.json
cargo run --offline -- archive --ids old_a,old_b
cargo run --offline -- replay --frames frames.jsonl --out metrics.json
cargo run --offline -- dedup --metrics metrics.json --threshold 0.8
cargo run --offline -- pack
cargo run --offline -- eval --frame frame.json --extras extras.json --news news.json
cargo run --offline --features http -- research --queries "crypto breakout|crypto order flow" --limit 5
cargo run --offline --features http -- search --query "crypto perpetual strategy"
cargo run --offline --features http -- fetch --url https://api.github.com/repos/EazyNick/AstraQuant
cargo run --offline --features http -- serve --news-live --stream ../../../../data/decisions/nq-godkiller.jsonl
```

## 策略 JSON

最小字段：

```json
{
  "schema": "nq-godkiller.strategy/v1",
  "id": "my_strategy",
  "name": "My Strategy",
  "code": "MS",
  "family": "momentum",
  "version": 1,
  "enabled": true,
  "weight": 1.0,
  "regimes": ["all"],
  "timeframes": ["1h", "4h"],
  "direction": "both",
  "long_when": "close > ema(24) and ret(24) > 0.01",
  "short_when": "close < ema(24) and ret(24) < -0.01",
  "score": "clamp(abs(ret(24))*10,0,1)",
  "filters": ["spread_bps < 15", "quote_volume > 3000000"],
  "risk": {"stop_atr": 2.0, "take_profit_atr": 3.0, "max_hold_hours": 24, "min_rr": 1.2},
  "news": {"sensitive": true, "veto_abs": 0.7, "boost": 0.2},
  "source": {"title": "public research", "url": "https://example.com", "kind": "public_research"},
  "notes": "",
  "compact": "MS:c>e24",
  "tags": ["example"]
}
```

完整字段见 [docs/STRATEGY_SCHEMA.md](docs/STRATEGY_SCHEMA.md)。

## DSL

- 字段：`close/open/high/low/volume/quote_volume/open_interest/oi_change_pct/book_imbalance/taker_delta/cvd_usd/spread_bps/depth_usd/cross_section_rank/cross_section_zscore/news_sentiment/regime/symbol`
- 指标：`sma(n) ema(n) rsi(n) atr_pct(n) ret(n) vol(n) highest(n) lowest(n) highest_prev(n) lowest_prev(n) vwap(n) sma4(n) ema4(n) rsi4(n) ret4(n)`
- 截面：`xrank("field") xz("field")`
- 数学：`abs sqrt log min max clamp sign`
- 运算：`+ - * / > >= < <= == != and or not`（也接受 `&& || ! & |`）

## 策略压缩

- `compact`：短符号代码，例如 `TS24`，用于日志、投票和审计。
- `strategies/packed/<id>.nqg`：`NQG1.` 前缀 + zlib 压缩 JSON + base64url。
- JSON 是唯一可编辑源；修改 JSON 后重新 `pack`。

## 权重与进化

- 基础权重：JSON 中的 `weight`，范围 `0.05..=3.0`。
- 动态权重：`ModelState.dynamic_weights`，由平仓反馈更新，范围 `0.1..=3.0`。
- 有效权重：基础权重 × 动态权重。
- 平仓：`Evolver::on_close` 按 `pnl_bps` 调整每个贡献策略；盈利升权，亏损降权。
- `think()` 生成统计反思；每轮结束自动调用 `auto_evolve()`，只应用低风险的权重/标签 patch。
- AI 反向 ≥2 次或不值得 ≥3 次时，自动降权并打标签；同一策略只自动 patch 一次，避免连续降权。
- 所有状态写入 `state.json`，可回放审计。

## AI 复核门禁

`ReviewPacket` 包含：
- `market_context`：全市场 regime、long/short/flat breadth、每个标的的信号方向与置信度。
- `market`：当前标的价格、波动率、订单流等指标。
- `votes`：只含信号模型提出方向的策略投票，不含反向策略投票。
- `calibration`：宿主注入的历史同 confidence 分段的实盘胜率参考（`bucket_low`/`bucket_high`/`n`/`wins`/`win_rate`/`avg_pnl`/`sufficient`）；模型自身默认填 `null`，提示词会说明这是分桶参考数据而非概率校准。

`ReviewPacket::prompt()` 明确要求：

1. 用不超过 60 个中文字符总结送入数据。
2. **只复核 `quant.direction` 这一个方向的数据**，不需要重新选方向。
3. 判断这个方向当前是否值得开仓；`worth_trading=true` 表示同意开仓。
4. AI 可以返回 `flat` 或反方向表达否决；只有 `direction` 等于 `quant.direction` 且 `worth_trading=true` 才允许开仓。
5. 反向或不值得开仓的 AI 结果写入 `review_feedback`；仅当候选策略共识置信度不低于 `ai_veto_penalty_min_confidence`（`EngineConfig` 默认 0.0，生产 manifest 为 0.18）时才轻微降权并累计否决统计，低于阈值只留痕不惩罚；反向 ≥2 次或不值得 ≥3 次时生成降权/标签 patch，由 `auto_evolve()` 应用。
6. 输出 JSON：`summary, direction, worth_trading, confidence, reason, invalidation`。

`ReviewGate` 再执行硬门禁：

```text
worth_trading
AND quant 是 long/short
AND AI direction == quant direction
AND AI confidence >= min_confidence
```

AI 复核使用 **NanoQuant 项目内已配置的 AI 供应商模型**，由宿主实现 `AiReviewer` 并注入。NQ-Godkiller 不自带 AI 供应商密钥，只负责生成 `ReviewPacket`、60 字约束和同向门禁。

### 宿主 AI 复核桥

`serve` 写 `review_request` 后，宿主读取该事件、调用项目 AI Provider，并把结果追加到响应文件：

```json
{"signal_id": "gk-...", "response": {"summary": "不超过60字", "direction": "long", "worth_trading": true, "confidence": 0.8, "reason": "同向"}}
```

启动：

```bash
cargo run --features http -- serve \
  --stream data/decisions/nq-godkiller.jsonl \
  --review-inbox data/decisions/nq-godkiller-review.jsonl
```

`FileReviewBridge` 等匹配 `signal_id`；只有门禁通过才写 `ai_review_passed`。超时或方向不一致不会开仓。

项目内 AI 端点：

```text
POST /api/v1/ai/godkiller-review
body: {"packet": ReviewPacket}
```

NanoQuant 用已配置的 AI Provider 调用 `packet.prompt()`，返回 `{"ok":true,"response":{...}}`。NQ-Godkiller 可用 `ProjectAiReviewer` 连接：

```bash
NQ_GODKILLER_PROJECT_URL=http://127.0.0.1:8899 \
NQ_GODKILLER_PROJECT_TOKEN=<token> \
cargo run --features http -- serve ...
```

宿主也可以不用文件桥，直接调用：

```rust
let packet = model.review_packet(&decision, &signal_plan, &news);
let ai = project_ai_provider.review(&packet)?; // 项目内 AI Provider
let decision = model.accept_ai_review(&signal_plan, &packet, ai)?;
```

`accept_ai_review` 是唯一会发 `ai_review_passed` 的入口；没有 AI 响应就不会开仓。

## 实时决策流

`DecisionEvent` 事件：

- `signal`：本轮所有标的决策，先写流。
- `review_request`：送入宿主 AI 的复核包，只含信号模型提出方向的投票；完整多方向投票保留在 `signal` 事件。
- `review_result`：AI 原始返回 + 门禁结果。
- `ai_review_passed`：允许开仓的意图。
- `close`：平仓反馈。
- `reflection`：权重变化与反思。

`JsonlSink` 追加写 JSONL；`MemorySink` 用于测试和回放。

## 信号模型联网

信号模型自身可联网，用于新闻情绪、策略来源抓取与研究：

- `HttpNewsProvider`：接 1ms.news，生成 `NewsSnapshot`。
- `HttpOnlineProvider`：URL 抓取、GitHub 仓库搜索（DuckDuckGo 兜底），返回 `SourceHit`。
- 开启 `http` feature 后生效；`serve --news-live` 每轮调用新闻接口，但 `HttpNewsProvider` 按缓存间隔刷新。
- 缓存间隔不新增配置项：宿主读取 **参数配置 → 交易执行 → 扫描与持仓 → 轮询间隔**（`engine.cycle_interval_sec`），调用 `with_poll_interval(seconds)` 注入；默认 15 秒仅用于独立运行。
- **不自动搜索**。`serve` 不会后台搜索策略来源，只按 `--news-live` 拉新闻。
- 需要研究时显式执行：`research` 跑一轮，`search` 查一次，`fetch` 抓一个 URL。
- 研究只收集和去重来源；不会自动改策略。策略新增与修改仍走 `add` / `patch` 的严格校验。
- 策略 JSON 的 `source.url` 记录公开来源，便于审计与再研究。

## NanoQuant 接线

模型输出可直接转成 SDK 标准批次：

```rust
let batch = nq_godkiller::to_signal_batch(&round_result);
batch.validate(round_result.as_of, "nq-godkiller-1.0.0")?;
```

宿主建议：

1. `FeatureFrame` 由现有 runtime 构造。
2. `MarketExtras` 填入基差、清算、大户多空比等扩展字段。
3. `JsonlSink` 指向 `data/decisions/nq-godkiller.jsonl`。
4. `AiReviewer` 适配 `ai_review::EngineAiReviewer`，prompt 使用 `ReviewPacket::prompt()`。
5. `close_trade` 由平仓事件调用。
6. 宿主 `runtime.rs` 已接入：按轮评估策略、加载神经权重、生成 `ReviewPacket` 供现有 AI 复核端点使用。

## 神经推理层

- 模型文件：`model/nq_godkiller_sor.json`（由 GPU 训练脚本 `train_gpu_sor.py` 导出，权重来源 `model/nq_godkiller_sor.pt`；2026-12-22 重训加入 label smoothing 0.1 与 2025 验证早停，`best_epoch=4`）。
- 59 维特征顺序：`1h`、`15m`、`30m`、`4h` 各 14 维（`ret1/2/4/8/16/32`、`vol8/vol32`、`ema_gap`、`rsi`、`vol_ratio`、`range_pos`、`atr`、`taker_buy`）+ `basis_bps`、`premium_bps`、`funding_rate`。
- 特征口径与 `D:\nanoquant-training\build_dataset.py::tf_features` 对齐：滚动窗口包含当前 bar、`vol8/vol32` 为样本标准差（ddof=1）、`taker_buy` 先取 `taker_buy_quote_volume / quote_volume` 的 4 根滚动均值再 clip 到 `[0,1]`。
- 前向包含训练时的 `Linear → LayerNorm → exact GELU` 与末层 `softmax`；旧版仅线性层的 artifact 会被 `NeuralModel::validate` 拒绝。
- fail-closed：特征不足 40 根、`quote_volume <= 0`（不再用 `0.5` 近似）、RSI 无下跌样本、价格区间为 0、模型文件缺失或结构异常时，该标的本轮不给神经方向，也不会生成神经覆盖后的开仓意图。
- 宿主数据链路：`nanoquant` 从 REST/WS K 线解析逐根 `quote_volume` 与 `taker_buy_quote_volume`，并把 `market_context.basis_pct × 100` 转为 `basis_bps` / `premium_bps`（bp）。
- 入场过滤：artifact 的 `filter`（`1h_rsi_min=55`、`1h_ret8_min=0.025`、`1h_ema_gap_min=0.01`）在 `predict` 中强制校验，模型只在训练时的 SOR 过滤分布内给出方向。
- 校准与阈值（训练 2023-01-01..2024-12-31，266,916 条 SOR 过滤样本；2025 全年用于早停与温度校准；2026-01-01..2026-11-30 为从未参与选择的 holdout，280,393 条 SOR 过滤样本；4h 前瞻，12bp 双边费用）：`temperature=2.808`；2025 验证 short ≥0.58 精度 66.4%、扣费后平均净收益 +46.0bp；2026 holdout short ≥0.58 精度 59.4%、扣费后平均净收益 +27.3bp、profit factor 1.28、覆盖 0.62%；`long` 方向仍禁用。默认 `EngineConfig.neural_min_confidence=0.58`、`neural_allowed_directions=["short"]`；完整报告见 `reports/neural_validation.json`（含 2025/2026 分阈值扫描与校准分桶）。

## 反馈学习与再训练闭环

- 神经驱动识别：复核包带 `neural_override`；宿主下单后把 `model_signal.neural.driven/direction/confidence/probs` 写入持仓特征，平仓 JSONL 反馈携带该字段。
- 在线反馈：`Evolver::on_close` 对神经驱动交易更新 `neural_stat` 与 `neural_scale`（盈利升、亏损降）；AI 反向/不值得开仓否决仅在候选策略共识置信度达到 `ai_veto_penalty_min_confidence` 时同步惩罚 `neural_scale`，低置信否决只留痕不惩罚；连续 3 笔神经驱动亏损触发 24 小时神经覆盖暂停（`neural_paused_until`）。`neural_scale` 作为覆盖置信度的乘数参与 `neural_min_confidence` 门槛判断。
- 持久化与重载：`neural_scale`、`neural_paused_until`、`neural_stat`、`neural_model_fingerprint` 随 `state.json` 保存，重启恢复。
- 再训练闭环：`ModelState::neural_retrain_suggested()` 在暂停 ≥2 次或 ≥20 笔且亏损/净收益不合格时返回 true（运行时告警）；模型 JSON 重新训练/校准后 `NeuralModel::fingerprint()` 变化，`attach_neural_model` 会自动清零旧在线反馈状态并持久化。
- 运维检查：`nq-godkiller status --file <state.json>` 输出权重、`inference_scale`、`neural_scale`、暂停时间、神经统计、状态文件字节数、`retrain_suggested`。
- 监控：运行时记录 `model` 阶段耗时，并在 `model_signals` 状态写入 `elapsed_ms`、`state_bytes`、`neural_scale`、`neural_paused_until`、`neural_retrain_suggested`；状态文件超过 4MB 时告警。

## 状态

- 当前是独立可编译 crate，默认与 `--features http` 均通过测试。
- 主服务 `nanoquant` 已接入 NQ-Godkiller，旧策略/旧模型 crate 已删除。
- 当前启用 8 条策略（BBRSI/XSR/LS/SOR/LQ/NM/OI24/PZ，以 `strategies/_index.json` 为准）；15 条归档；资金费策略与股票/组合因子已移除。
