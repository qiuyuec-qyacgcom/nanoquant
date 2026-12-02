# 多职责模型与每小时调参改造说明

**日期：** 2026-12-02  
**提交范围：** `58d0ed7..6830605`

## 1. 改造目标

- 恢复到参数配置页的非敏感参数，并补齐中文分类与说明。
- 模型按职责拆分，支持上传、构建、激活、回滚多个职责模型。
- 放开除杠杆上下限、安全/凭证/运行开关之外的参数自动调参。
- 每小时强制调参，四职责模型与 system 参数域分别生成参数快照并生效。
- 调参记录从实时运行流中剥离，改为独立调参 Dashboard。

## 2. 参数配置恢复

- `param_registry.rs`
  - `is_visible` 改为所有非敏感字段可见；敏感字段继续隐藏。
  - 删除旧 AI 调参字段 `allow_param_tuning`、`param_tuning_min_interval_sec`。
  - 新增 `tuning_range` 与 `is_tuning_protected`，供自动调参使用。
- `default_settings.json`
  - 删除已失效的 `strategy.mode=fusion` 与旧调参配置。
- `settingsCatalog.ts` / `settings/meta.ts`
  - 补齐 `evolution`、`journal`、`public` 分组。
  - 补全 `roi_min_r`、`trailing_arm_r`、`max_data_gaps`、`data_stale_mult`、`max_order_rtt_ms`、`request_timeout_sec`、自进化样本/健康度字段等中文标签与说明。
- `StrategyView.vue`
  - 取消 `engine.mode/enabled` 的前端隐藏，统一由参数注册表控制可见性。

## 3. 多职责模型架构

### 3.1 职责

新增四种职责：

| 职责 | 值 |
|---|---|
| 信号生成 | `signal_generation` |
| AI 复核 | `ai_review` |
| 风险判断 | `risk_judgement` |
| 执行优化 | `execution_optimization` |

同一职责同一时间只允许一个 ACTIVE 模型；不同职责并行运行。

### 3.2 数据与版本

- `signal_model/mod.rs`
  - 新增 `MODEL_ROLE_SIGNAL`、`MODEL_ROLE_AI_REVIEW`、`MODEL_ROLE_RISK`、`MODEL_ROLE_EXECUTION`、`MODEL_ROLES`。
- `schema.rs`
  - `model_versions` 新增 `role` 字段。
  - 新增 `model_role_active(role, version_id, previous_version_id, updated_at)`。
  - 旧 `model_active` 指针自动迁移到 `signal_generation`。
- `signal_model/registry.rs`
  - `ModelVersion` 增加 `role`。
  - 新增 `register_candidate_role`、`active_role`、`activate_role`、`rollback_role`。
  - 信号职责同步旧的 `model_active`，保持现有链路兼容。
  - 删除模型时同时保护职责 ACTIVE 与上一版本。
- `signal_model_api.rs`
  - `/signal-model/versions`、`/signal-model/status` 支持 `role` 参数。
  - 上传时从 manifest 读取职责并登记；激活/回滚按版本职责执行。
- `ModelManifest`（SDK）
  - 增加 `role`，旧 manifest 默认 `signal_generation`。

### 3.3 模型管理页

- `SignalModelView.vue`
  - 新增职责切换：信号生成 / AI 复核 / 风险判断 / 执行优化。
  - 列表、状态、激活、回滚按当前职责查询与执行。

## 4. 三类职责模型的运行时接入

### 4.1 AI 复核

- SDK：新增 `ReviewRequest` / `ReviewReply`。
- 新增 `signal_model/review_client.rs`、`signal_model/reviewer.rs`。
- `Runtime::new` 在存在 ACTIVE `ai_review` 模型且二进制存在时优先使用 `ModelAiReviewer`；否则回退现有 LLM `EngineAiReviewer`。
- 模型进程只读写长度前缀 JSON 帧，不接触数据库、API Key 或交易所凭证。

### 4.2 风险判断

- SDK：新增 `RiskRequest` / `RiskReply`。
- 新增 `signal_model/risk_client.rs`、`signal_model/risk_model.rs`。
- `runtime::apply_entries` 在生成订单前调用 ACTIVE 风险模型，支持批准 / 拒绝 / 缩量。
- 模型不存在或调用失败时回退内置风控，并写 `risk` 事件。

### 4.3 执行优化

- SDK：新增 `ExecutionRequest` / `ExecutionReply`。
- 新增 `signal_model/execution_client.rs`、`signal_model/execution_model.rs`。
- `runtime::apply_entries` 在订单落地前调用 ACTIVE 执行模型，支持市价 / 限价 / 等待 / 拆单。
- 模型不存在或调用失败时回退现有 RL / 默认执行，并写 `execution` 事件。

## 5. 每小时强制调参

- `signal_model/forge.rs`
  - `generate_hourly_role(db, role, mode)`：按职责读取 ACTIVE 模型、manifest 参数和最近交易样本。
  - 有样本走在线学习；无样本在参数边界内做 ±1% 小步探索。
  - 复用当前模型的二进制与源码，只生成新的参数快照版本，不重新编译。
  - 通过 `activate_role` 激活并写 `tuning_records`。
- `runtime.rs`
  - `maybe_hourly_tune` 每小时遍历 ACTIVE 的四个职责模型。
  - 同一小时只触发一次，单个职责失败不影响其他职责。
- `tuning_engine.rs`
  - system 参数域每小时对 `engine/news/system/evolution` 中已注册数值边界、且未被保护的非敏感参数做有界 ±1% 探索。
  - 直接写回 `app_settings` 并记录 `tuning_records(domain=system)`。
  - 运行开关、告警/Webhook、API/密钥、杠杆上下限等仍为人工保护项。

## 6. 独立调参 Dashboard

- 新增 `tuning_records` 表：
  - `ts`、`domain`、`model_name`、`from_version`、`to_version`、`trigger`、`status`、`reason`、`changes_json`、`error`、`created_at`。
- 新增 `tuning_api.rs`：
  - `GET /api/v1/tuning/records?domain=&status=&limit=&offset=`
  - `GET /api/v1/tuning/summary?hours=`
- 新增 `TuningView.vue`，路由 `#/admin/ai/tuning`，分组「AI 治理 → 调参记录」。
- 调参记录只写 `tuning_records`，不再写实时运行事件流。

## 7. 主要文件清单

### 后端

| 文件 | 修改 |
|---|---|
| `rust/nanoquant/src/param_registry.rs` | 可见性、调参边界与保护项 |
| `rust/nanoquant/src/default_settings.json` | 删除旧调参/旧策略字段 |
| `rust/nanoquant/src/schema.rs` | `model_versions.role`、`model_role_active`、`tuning_records` |
| `rust/nanoquant/src/signal_model/registry.rs` | 职责注册、ACTIVE/回滚、删除保护 |
| `rust/nanoquant/src/signal_model_api.rs` | 职责过滤、上传/激活/回滚接口 |
| `rust/nanoquant/src/signal_model/builtin.rs` | 内置模型按职责激活 |
| `rust/nanoquant/src/signal_model/forge.rs` | 每小时按职责调参 |
| `rust/nanoquant/src/signal_model/review_client.rs` | AI 复核模型客户端 |
| `rust/nanoquant/src/signal_model/reviewer.rs` | AI 复核适配器 |
| `rust/nanoquant/src/signal_model/risk_client.rs` | 风险模型客户端 |
| `rust/nanoquant/src/signal_model/risk_model.rs` | 风险模型适配器 |
| `rust/nanoquant/src/signal_model/execution_client.rs` | 执行模型客户端 |
| `rust/nanoquant/src/signal_model/execution_model.rs` | 执行模型适配器 |
| `rust/nanoquant/src/tuning_api.rs` | 调参记录 API |
| `rust/nanoquant/src/tuning_engine.rs` | system 参数域调参 |
| `rust/nanoquant/src/runtime.rs` | AI/风险/执行接入与小时调度 |
| `rust/nanoquant/src/main.rs` | 注册调参 API/模块 |
| `rust/nanoquant-model-sdk/src/lib.rs` | 职责、Review/Risk/Execution 契约 |

### 前端

| 文件 | 修改 |
|---|---|
| `frontend/src/views/settingsCatalog.ts` | 全量参数分组与字段恢复 |
| `frontend/src/views/settings/meta.ts` | 中文字段标签与说明 |
| `frontend/src/views/StrategyView.vue` | 取消运行时开关前端隐藏 |
| `frontend/src/views/SignalModelView.vue` | 职责切换与角色模型管理 |
| `frontend/src/views/TuningView.vue` | 独立调参记录 Dashboard |
| `frontend/src/router/routes.ts` | 新增调参路由 |
| `frontend/src/workspaces.ts` | 新增 AI 治理调参入口 |

## 8. 验证

- 后端全量测试：`996 passed; 0 failed; 2 ignored`。
- 前端：`89 passed`、`typecheck`、`build` 通过。
- 主要提交：
  - `58d0ed7` 参数配置恢复
  - `5673ea1` 职责字段与角色过滤基础
  - `0649683` 调参记录与 Dashboard
  - `ea26a2e` 角色级激活与模型管理页
  - `7855ec4` 职责删除保护
  - `ea3c2de` AI 复核模型接入
  - `e693f1d` 风险判断模型接入
  - `c447a8d` 执行优化模型接入
  - `50c497d` 四职责每小时调参
  - `6830605` system 参数域调参

## 9. 已知边界

- 四职责模型必须提供对应角色协议；没有 ACTIVE 模型时：信号生成 fail-closed，AI/风险/执行回退现有实现。
- 职责模型当前通过短生命周期子进程调用，模型需自行实现 `--serve` 与 `NQ_MODEL_ROLE` 角色协议。
- system 参数域当前自动探索已注册数值参数；布尔/枚举/字符串/JSON 保持人工保护，避免自动切换运行模式。
- 调参 Dashboard 当前提供记录查询；按记录回滚按钮尚未接入。