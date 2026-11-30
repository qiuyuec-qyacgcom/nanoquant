# Astra 自进化心法全量迁移与融合计划

> 来源仓库：`qiuyuec-qyacgcom/astra-quant-agent`（2026-11-16 快照，v8.50 自进化中枢）
> 目标仓库：nanoquant（Rust 唯一执行内核 + Vue 3）
> 原则：功能全量对齐、算法按 Rust 重写、数据兼容旧表、前端保留现有路由

## 1. 结论：当前为什么"不能用"

nanoquant 现有 `evolution_api.rs` / `evolution_review.rs` 已实现心法 CRUD、审计、健康分和批量/全局复盘，但相比 astra 缺少以下承重件，导致用户侧看起来"完全不能用"：

1. **没有独立自进化模型配置**：自进化只能复用交易主脑的 provider 链，模型不可选、不可测、不可观察。
2. **没有证据链可观测性**：没有快照可观测性审计、证据覆盖率、缺口清单；复盘失败时只显示 NO_CHANGE，无法解释"为什么没有产出"。
3. **没有离场质量**：没有 MFE/MAE、回吐 R、兑现率、机制化出场表；心法只能停留在"止损太频繁"这类不可执行结论。
4. **没有完整报告契约**：前端看不到复盘报告 HUD、诊断洞察、行动项、快照审计、核心心法、长期记忆 Markdown。
5. **心法治理不完整**：缺少版本 CAS、REVISE/INVALIDATE 未复述条目的停用存档、cohort 健康分、完整防注入词表。
6. **调度链路单薄**：仅平仓触发，无定时/手动统一入口；无 `ledger_revision` 去重，容易重复调模型。
7. **前端没有工位**：现有页面只有 4 张 KPI + 简单列表，缺少 astra 的模型配置、开始时间过滤、证据链、HUD 状态带。

## 2. astra 能力矩阵与迁移映射

| # | astra 能力 | astra 实现 | nanoquant 现状 | 迁移动作 | 优先级 |
|---|---|---|---|---|---|
| E1 | 独立自进化模型配置 | `astra_backend/evolution_config.py` + `routers/strategy/prompts.py` | 无 | `app_settings.evolution` 扩展 `model_id/reasoning_effort/thinking_timeout/analysis_depth/start_time`；`GET/PUT /evolution/config` | P0 |
| E2 | 模型探测 | `POST /admin/evolution/test-model` | 无 | `POST /evolution/test-model`，返回 ok/model/latency/error | P0 |
| E3 | 开始时间过滤 | `load_closed_trades(evo_start)` | 无 | `load_trades` 增加 `closed_at >= start_time` | P0 |
| E4 | ledger_revision 去重 | `self_improvement_engine.py` | 无 | 用 trades 的 id/closed_at/pnl 生成 SHA256，报告相同则直接返回上轮报告 | P1 |
| E5 | 快照可观测性审计 | `scripts/evolution/observability.py` | 无 | 新增 `evolution_quality::audit_snapshot`（18 个 7 梯队因子） | P0 |
| E6 | 离场质量分析 | `scripts/evolution/exit_quality.py` | 无 | 新增 `evolution_quality::analyze_exit_quality`（MFE/MAE、give_back、efficiency、机制表、逐标的矩阵、时间止损） | P0 |
| E7 | 证据链覆盖率 | `scripts/evolution/report.py::derive_evidence_coverage` | 无 | 报告派生 `evidence_coverage_pct` / `exit_cause_coverage_pct` / `evidence_gap_reasons` | P0 |
| E8 | 多维战绩矩阵 | `_compute_multi_dimensional_breakdown` | `batch_stats` 只有 by_reason | 增加 by_symbol/by_side/by_reason/avg_hold/profit_factor/avg_win/avg_loss | P0 |
| E9 | 确定性兜底认知 | `derive_deterministic_insights` | `deterministic_insights` 简化版 | 增加赢小输大、离场结构、持仓时长、单标的期望、可观测性、离场质量 | P0 |
| E10 | 复盘提示词 | `compose_evolution_prompts` + `build_host_constitution` | `review_messages/global_messages` 简化 | 前置 observability/exit-quality/evidence brief；增加宿主宪章 | P0 |
| E11 | JSON 容错修复 | `repair_json_object` | `extract_json` 已有尾逗号/围栏处理 | 增加字符串内控制字符转义；格式失败同模型重试一次 | P1 |
| E12 | 心法防注入 | `evolution_shield.POISON_PATTERNS`（10 类） | 部分 DANGER_PHRASES | 对齐 10 类正则 + 禁止式豁免 + 退役因子门禁 | P0 |
| E13 | 心法版本 CAS | `expected_version` + 409/428 | 有 version 字段但无校验 | API 增加 `expected_version`，冲突返回 409 | P1 |
| E14 | 停用存档 | `_review_candidates` REVISE/INVALIDATE 未复述转 disabled | 无 | `upsert_lesson` 在 REVISE/INVALIDATE 时把未复述的启用条目 `enabled=0` 并写 evidence | P0 |
| E15 | cohort 健康分 | `lesson_health.py` | `refresh_health` 简化 | 按心法正文析出标的/方向/离场机制 cohort，用样本胜率+期望值打分并按样本回归 | P0 |
| E16 | 注入排序 | 健康分降序 | 已按 health 降序 | 保持并暴露 `health_basis/sample_size` | P1 |
| E17 | 报告契约 | `build_evolution_report` 20 键 | 简化的 batch/global 返回 | 统一 `evolution.last_report`，新增 `GET /evolution/report` | P0 |
| E18 | 管理工位 | `EvolutionPage.vue` 1388 行 | `EvolutionView.vue` 435 行 | HUD、报告、证据链、模型配置、心法库、运行记录 | P0 |
| E19 | 仪表盘视图 | `dashboard/EvolutionView.vue` 331 行 | 无独立仪表盘卡 | 在现有自进化页融合 HUD + 证据链 + 心法库 | P1 |
| E20 | 状态解析 | `evolutionStatus.ts` | 无 | 新增 `utils/evolutionStatus.ts`，统一 CHANGED/NO_CHANGE/FAILED/RUNNING | P1 |
| E21 | MFE/MAE 数据 | 平仓证据归档 | trades.features 无标准字段 | 平仓时写 `mfe_pct/mae_pct/exit_cause/exit_reason_source/entry_snapshot`；positions 增加 `trough_price` | P1 |
| E22 | 调度 | 外部 job 触发 | 平仓触发 + 手动 | 增加 `POST /evolution/run` 统一入口；保留平仓触发；可选定时任务 | P1 |

## 3. 分阶段实施

### 阶段 E0：数据与配置基础（P0）
- `app_settings.evolution` 扩展 5 个字段，默认值写入 `default_settings.json` 与 `param_registry`（中文说明）。
- 新增 `/evolution/config` GET/PUT、`/evolution/test-model` POST。
- `load_trades` 支持 `start_time` 与 `mode` 过滤。
- schema 兼容：不破坏现有 `mantras`/`trades` 表；新增字段全部走 evidence JSON 或 `ALTER TABLE ADD COLUMN` 幂等迁移。

### 阶段 E1：分析引擎（P0）
- 新增 `rust/nanoquant/src/evolution_quality.rs`：observability、exit quality、evidence coverage、multi-dimensional breakdown。
- `evolution_review.rs` 的 `TradeRow` 读取 `features` 中的证据字段；无证据时输出"不可评估"而不是 0。
- 报告生成：`build_report()` 统一 20+ 键；写入 `engine_state['evolution.last_report']`。
- 新增 `GET /evolution/report`。

### 阶段 E2：心法治理（P0）
- 对齐 astra 10 类 POISON_PATTERNS 与退役因子表。
- `upsert_lesson` 支持停用存档、版本递增、REVISE/INVALIDATE 语义。
- `refresh_health` 改为 cohort 评分（标的/方向/离场机制），低于阈值归档为 `enabled=0`。
- 注入只取启用、未过期、健康分排序；返回 `health_basis/sample_size`。

### 阶段 E3：前端工位（P0）
- `EvolutionView.vue` 增加：HUD 5 指标、状态徽章、复盘报告（诊断/行动）、证据链覆盖率与缺口、快照审计、离场质量、心法库（健康分/样本/依据/启停/编辑）、模型配置、开始时间过滤、运行记录。
- 新增 `frontend/src/utils/evolutionStatus.ts`。
- 保留现有 `/admin/ai/evolution` 路由与视觉体系。

### 阶段 E4：数据采集与调度（P1）
- `positions` 增加 `trough_price`，更新 mark price 时同步更新 peak/trough。
- 平仓写 `trades.features` 时写入 `mfe_pct/mae_pct/exit_cause/exit_reason_source/entry_snapshot`。
- `POST /evolution/run` 统一手动/定时入口，参数 `force`、`kind=batch|global`。
- 平仓触发保留，增加进程内去重与失败事件。

### 阶段 E5：测试与验收（P0）
- Rust 单测：observability 四档、exit quality 空证据、evidence coverage 封顶、health cohort、审计红线、停用存档、报告键集。
- 前端 vitest：evolutionStatus 状态映射、报告字段渲染容错。
- 回归：`cargo test --release --no-run` 后直接运行测试二进制；`npm run typecheck && npm test && npm run build`。
- 线上验收：心法页有报告/证据链/模型配置；完成 ≥10 笔平仓后自动产出心法或明确"证据不足"原因。

## 4. 验收门

| 门 | 条件 |
|---|---|
| A0 | `GET /evolution/config` 返回模型列表与开始时间；保存后下次复盘生效 |
| A1 | `GET /evolution/report` 返回完整报告；无交易时返回明确空态而非 500 |
| A2 | 平仓 ≥10 笔后 `POST /evolution/run` 产出 deterministic insights；AI 可用时产出心法或 NO_CHANGE + 原因 |
| A3 | 心法库显示 health/sample/basis；低分且样本达标自动归档；归档可在面板恢复 |
| A4 | 前端构建通过，页面无 `[object Object]`，证据缺失显示「不可评估」 |
| A5 | 全量测试通过，不改变交易/风控行为 |

## 5. 风险与回滚

- 不改交易主链路的风控/下单参数；自进化只读平仓台账。
- `refresh_health` 归档是 `enabled=0` 留痕，不物理删除，可人工恢复。
- 新字段全部 `ALTER TABLE ... DEFAULT` 或 evidence JSON，旧库可直接启动。
- AI 失败不阻断复盘：确定性洞察兜底，`change_status=NO_CHANGE`。
- 前端保留原 API 路径，旧数据（无 health_basis）按 fallback 分显示。