<script setup lang="ts">
/**
 * 模型进化：权重进化闭环、权重替换历史与上下文历史覆盖。
 * ---------------------------------------------------------------
 * 全部只读：触发判定由后端按当前状态现算，本页不登记任务、不训练、不换权重、不激活。
 * 漂移与 ECE 观测来自离线 model-health 报告（ops model-evolve 写入状态），
 * 未跑过离线健康报告时显示为「未观测」，不代表没有漂移。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { fmt, timeStr } from '../utils/format'

interface EvolutionConfig {
  trades_threshold: number
  drawdown_pct: number
  max_age_days: number
  drift_alert: boolean
  ece_threshold: number
  train_days: number
  gate_days: number
  max_param_step: number
  auto_activate: boolean
  cooldown_hours: number
}

interface EvolutionState {
  last_run_ms: number
  closed_trades_since_last: number
  active_version: string
  last_drawdown_pct: number
  last_drift_alert: boolean
  last_ece: number | null
}

interface EvolutionRun {
  id: string
  created_ms: number
  active_version: string
  reasons: string[]
  decision: string
  detail: string
  candidate_version: string | null
}

interface EvolutionResponse {
  available: boolean
  config: EvolutionConfig
  state: EvolutionState | null
  triggers: string[]
  last_check_at: number
  runs: EvolutionRun[]
  /** active 版本激活后已平仓笔数：与引擎触发判定同口径。 */
  closed_trades_now?: number
}

interface WeightsEntry {
  file: string
  sha256: string
  format: string
  at_ms: number
  action: string
}

interface WeightsResponse {
  active: { version?: string; model_name?: string } | null
  weights: { file: string; sha256: string; format: string } | null
  history: WeightsEntry[]
  plugins: boolean
}

interface ContextKindStat {
  rows: number
  earliest_ms: number
  latest_ms: number
  symbols: number
}

interface ContextResponse {
  overview: {
    context_history: Record<string, ContextKindStat>
    news_messages: { rows: number; earliest_ms: number; latest_ms: number }
    retention_days: number
  }
  latest_market: { kind: string; as_of_ms: number; payload: Record<string, number> }[]
}

const REASON_LABEL: Record<string, string> = {
  closed_trades: '平仓笔数达标',
  drawdown: '账户回撤',
  version_age: '版本年龄',
  feature_drift: '特征漂移',
  calibration_drift: '校准漂移（ECE）',
}

const DECISION_LABEL: Record<string, { text: string; cls: string }> = {
  no_trigger: { text: '未触发', cls: 'tag-dim' },
  shadow: { text: '影子候选', cls: 'tag-blue' },
  await_approval: { text: '待人工批准', cls: 'tag-ai' },
  promote: { text: '允许晋升', cls: 'tag-long' },
  rejected: { text: '门禁拒绝', cls: 'tag-warn' },
  skipped: { text: '数据不足跳过', cls: 'tag-dim' },
}

const KIND_LABEL: Record<string, string> = {
  fear_greed: '恐惧贪婪',
  macro: '宏观',
  liquidation_ready: '清算流就绪',
  symbol_context: '标的外部上下文',
  liquidation: '清算统计',
  liquidation_cluster: '清算密集区',
  flow: '订单流',
  footprint: '盘口 footprint',
}

const ACTION_LABEL: Record<string, string> = {
  baseline: '安装前基线',
  install: '安装',
  rollback: '回滚',
}

const evolution = ref<EvolutionResponse | null>(null)
const weights = ref<WeightsResponse | null>(null)
const context = ref<ContextResponse | null>(null)
const loading = ref(false)
const error = ref('')

const config = computed<EvolutionConfig | null>(() => evolution.value?.config || null)
const state = computed<EvolutionState | null>(() => evolution.value?.state || null)

const lastRunText = computed(() => {
  const ms = state.value?.last_run_ms || 0
  return ms > 0 ? timeStr(Math.floor(ms / 1000), false) : '从未运行'
})

/**
 * 平仓笔数口径：引擎触发判定用的是「active 版本激活后已平仓笔数」，
 * `closed_trades_since_last` 只在离线重训跑完后才归零，没跑过时恒为 0，不能当进度看。
 */
const closedTradesText = computed(() => {
  const now = evolution.value?.closed_trades_now
  if (typeof now === 'number') return String(now)
  return String(state.value?.closed_trades_since_last ?? 0)
})

/** 漂移状态：没观测过就写「未观测」，不能写成「未告警」。 */
const driftText = computed(() => {
  if (state.value?.last_drift_alert) return '告警'
  const observed = state.value?.last_ece !== null && state.value?.last_ece !== undefined
  return observed ? '正常' : '未观测'
})

const ageDays = computed(() => {
  const ms = state.value?.last_run_ms || 0
  if (ms <= 0) return null
  return Math.max(0, (Date.now() - ms) / 86_400_000)
})

const lastCheckText = computed(() => {
  const ts = evolution.value?.last_check_at || 0
  return ts > 0 ? timeStr(ts, false) : '--'
})

const kindRows = computed(() => {
  const kinds = context.value?.overview?.context_history || {}
  return Object.keys(kinds).map((kind) => ({ kind, ...kinds[kind] }))
})

function decisionLabel(decision: string): { text: string; cls: string } {
  return DECISION_LABEL[decision] || { text: decision, cls: 'tag-dim' }
}

function payloadText(payload: Record<string, number>): string {
  return Object.entries(payload || {})
    .map(([key, value]) => `${key} ${fmt(Number(value), 3)}`)
    .join(' · ')
}

function marketSnapshot(kind: string) {
  return (context.value?.latest_market || []).find((item) => item.kind === kind) || null
}

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [evolutionBody, weightsBody, contextBody] = await Promise.all([
      http.get<EvolutionResponse>('/signal-model/evolution'),
      http.get<WeightsResponse>('/signal-model/weights'),
      http.get<ContextResponse>('/signal-model/context'),
    ])
    evolution.value = evolutionBody
    weights.value = weightsBody
    context.value = contextBody
    error.value = ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载进化状态失败'
  } finally {
    if (!silent) loading.value = false
  }
}

onMounted(() => void load())
useSilentRefresh(() => load(true), 30_000)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-body" style="padding: 16px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap">
          <span class="panel-title" style="font-size: 14px">模型进化</span>
          <span class="tag tag-dim">触发 → 离线重训 → 门禁 → 替换权重</span>
          <span class="tag tag-dim">生产不做在线训练</span>
          <span v-if="weights?.active?.version" class="tag tag-long">active {{ weights.active.version }}</span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">每 30s 静默刷新 · 只读</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          引擎每小时按平仓笔数、账户回撤、版本年龄、漂移与 ECE 评估一次触发条件；部署进化脚本（<code>NQ_EVOLVE_SCRIPT</code>）后，
          触发会由离线脚本完成导出 → 重训 → 门禁，门禁通过才替换权重文件，权重不原地覆盖。本页只展示状态与记录，
          不登记任务、不训练、不激活。
        </div>
        <div v-if="error" class="hint" style="margin-top: 6px; color: var(--warn)">{{ error }}</div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">上次进化</div>
        <div class="kpi-value mono" style="font-size: 15px">{{ lastRunText }}</div>
        <div class="kpi-foot">最近检查 {{ lastCheckText }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">进化运行</div>
        <div class="kpi-value">{{ evolution?.runs?.length ?? 0 }}<span class="muted" style="font-size: 11px"> 次</span></div>
        <div class="kpi-foot">引擎每小时判定触发；离线脚本未部署时用 ops model-evolve 登记任务、ops model-train 重训</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">平仓笔数</div>
        <div class="kpi-value">
          {{ closedTradesText }}<span class="muted" style="font-size: 11px"> / {{ config?.trades_threshold ?? '—' }}</span>
        </div>
        <div class="kpi-foot">达到阈值即触发</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">账户回撤</div>
        <div class="kpi-value" :class="(state?.last_drawdown_pct ?? 0) > (config?.drawdown_pct ?? 100) ? 'down' : ''">
          {{ fmt(state?.last_drawdown_pct ?? 0, 2) }}<span class="muted" style="font-size: 11px">% / {{ config?.drawdown_pct ?? '—' }}%</span>
        </div>
        <div class="kpi-foot">相对权益峰值</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">距上次运行</div>
        <div class="kpi-value">
          {{ ageDays === null ? '—' : fmt(ageDays, 1) }}<span class="muted" style="font-size: 11px"> 天 / {{ config?.max_age_days ?? '—' }}</span>
        </div>
        <div class="kpi-foot">冷却 {{ config?.cooldown_hours ?? '—' }} 小时</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">漂移 / ECE</div>
        <div class="kpi-value" :class="state?.last_drift_alert ? 'down' : ''">
          {{ driftText }}
        </div>
        <div class="kpi-foot">
          ECE {{ state?.last_ece === null || state?.last_ece === undefined ? '未观测' : fmt(state.last_ece, 3) }}
          / {{ config?.ece_threshold ?? '—' }}
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">当前触发判定</span>
        <div class="right">
          <span class="tag tag-dim">自动晋升 {{ config?.auto_activate ? '开启' : '关闭（需人工批准）' }}</span>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 8px">
        <div v-if="evolution && !evolution.available" class="hint">
          进化表尚未建立（引擎首次评估后自动创建）。
        </div>
        <div v-else class="row" style="gap: 8px; flex-wrap: wrap">
          <template v-if="evolution?.triggers?.length">
            <span v-for="reason in evolution.triggers" :key="reason" class="tag tag-warn">
              {{ REASON_LABEL[reason] || reason }}
            </span>
          </template>
          <span v-else class="tag tag-dim">未达阈值或处于冷却期</span>
        </div>
        <div class="hint">
          漂移与 ECE 观测来自离线 model-health 报告，仅在 <code>ops model-evolve</code> 运行时写入状态；
          未跑过离线报告时显示「未观测」，不代表没有漂移。
        </div>
        <div class="hint">
          训练窗口 {{ config?.train_days ?? '—' }} 天 · 门禁窗口 {{ config?.gate_days ?? '—' }} 天 ·
          单次参数变化上限 {{ config ? fmt(config.max_param_step * 100, 1) : '—' }}%
        </div>
      </div>
    </div>

    <div v-if="loading" class="empty" style="padding: 40px">加载中…</div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">进化运行记录</span>
        <span class="muted" style="font-size: 11px">最近 {{ evolution?.runs?.length || 0 }} 条</span>
      </div>
      <div class="panel-body flush table-scroll">
        <div v-if="!evolution?.runs?.length" class="empty" style="padding: 28px">暂无进化运行记录</div>
        <table v-else class="table">
          <thead>
            <tr>
              <th style="width: 220px">任务</th>
              <th style="width: 130px">创建时间</th>
              <th style="width: 150px">针对版本</th>
              <th style="width: 180px">触发原因</th>
              <th style="width: 110px">判定</th>
              <th class="wrap">说明</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="run in evolution.runs" :key="run.id">
              <td class="mono" style="font-size: 10.5px">{{ run.id }}</td>
              <td class="mono muted">{{ timeStr(Math.floor(run.created_ms / 1000), false) }}</td>
              <td class="mono">{{ run.active_version }}</td>
              <td>
                <div class="row" style="gap: 4px; flex-wrap: wrap">
                  <span v-for="reason in run.reasons" :key="reason" class="tag tag-dim">
                    {{ REASON_LABEL[reason] || reason }}
                  </span>
                </div>
              </td>
              <td><span class="tag" :class="decisionLabel(run.decision).cls">{{ decisionLabel(run.decision).text }}</span></td>
              <td class="muted" style="font-size: 11px; white-space: normal">
                {{ run.detail || '—' }}
                <span v-if="run.candidate_version" class="mono"> · 候选 {{ run.candidate_version }}</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">权重与替换历史</span>
        <div class="right">
          <span class="tag" :class="weights?.plugins ? 'tag-long' : 'tag-dim'">
            声明式插件 {{ weights?.plugins ? '已装载' : '未启用' }}
          </span>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 10px">
        <div class="row" style="gap: 16px; flex-wrap: wrap; font-size: 11px">
          <span class="muted">当前权重</span>
          <span class="mono">{{ weights?.weights?.file || '—' }}</span>
          <span class="muted">格式</span>
          <span class="mono">{{ weights?.weights?.format || '—' }}</span>
          <span class="muted">SHA256</span>
          <span class="mono">{{ weights?.weights?.sha256 ? weights.weights.sha256.slice(0, 16) + '…' : '—' }}</span>
        </div>
        <div v-if="!weights?.history?.length" class="hint">该版本目录还没有权重替换记录（仍使用部署时的权重）。</div>
        <div v-else class="table-scroll">
          <table class="table">
            <thead>
              <tr>
                <th style="width: 200px">权重文件</th>
                <th style="width: 160px">SHA256</th>
                <th style="width: 110px">动作</th>
                <th style="width: 140px">时间</th>
                <th>格式</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="entry in weights.history" :key="`${entry.file}-${entry.at_ms}`">
                <td class="mono" style="font-size: 10.5px">{{ entry.file }}</td>
                <td class="mono muted" style="font-size: 10.5px">{{ entry.sha256.slice(0, 16) }}…</td>
                <td>
                  <span class="tag" :class="entry.action === 'rollback' ? 'tag-warn' : entry.action === 'install' ? 'tag-long' : 'tag-dim'">
                    {{ ACTION_LABEL[entry.action] || entry.action }}
                  </span>
                </td>
                <td class="mono muted">{{ entry.at_ms ? timeStr(Math.floor(entry.at_ms / 1000), false) : '—' }}</td>
                <td class="mono muted">{{ entry.format }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">上下文历史覆盖</span>
        <div class="right">
          <span class="tag tag-dim">保留 {{ context?.overview?.retention_days ?? 30 }} 天</span>
          <span class="tag tag-dim">新闻 {{ context?.overview?.news_messages?.rows ?? 0 }} 行</span>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 10px">
        <div v-if="!kindRows.length" class="hint">
          主库尚无上下文快照。引擎跑过一轮后，恐惧贪婪、宏观、清算、订单流与盘口快照会按节流与心跳落库。
        </div>
        <div v-else class="table-scroll">
          <table class="table">
            <thead>
              <tr>
                <th style="width: 180px">类别</th>
                <th style="width: 90px">行数</th>
                <th style="width: 90px">标的数</th>
                <th style="width: 140px">最早</th>
                <th style="width: 140px">最新</th>
                <th>最新市场级快照</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in kindRows" :key="row.kind">
                <td>{{ KIND_LABEL[row.kind] || row.kind }}</td>
                <td class="mono">{{ row.rows }}</td>
                <td class="mono">{{ row.symbols }}</td>
                <td class="mono muted">{{ row.earliest_ms ? timeStr(Math.floor(row.earliest_ms / 1000), false) : '—' }}</td>
                <td class="mono muted">{{ row.latest_ms ? timeStr(Math.floor(row.latest_ms / 1000), false) : '—' }}</td>
                <td class="mono muted" style="font-size: 10.5px; white-space: normal">
                  <template v-if="marketSnapshot(row.kind)">
                    {{ payloadText(marketSnapshot(row.kind)!.payload) }}
                  </template>
                  <template v-else>—</template>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>
  </div>
</template>
