<script setup lang="ts">
/**
 * 策略与因子：主进程多策略评估 + 模型进程内部证据的对照面板。
 * ------------------------------------------------------------------
 * 统一信号模型上线后，10 个策略与 8 个因子在模型进程内部作为「证据」再跑一遍，
 * 由注意力门控决定权重；主进程的多策略评估仍然决定开仓门禁。两侧输入不同
 * （模型帧带扩展输入、footprint、单独拉取的主周期 K 线），数值不会逐位一致，
 * 因此本页把两套口径分开标注，并展示当前权重固定了哪些证据。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { useAppStore } from '../stores/app'
import { fmt, timeStr } from '../utils/format'

interface EvalRow {
  round_id: number
  symbol: string
  side: string
  score: number
  passed: boolean
  winner: boolean
  reason: string
}

interface EvalModule {
  kind: 'strategy' | 'factor'
  name: string
  rows: EvalRow[]
}

interface Payload {
  mode: string
  limit: number
  rounds: { id: number; ts: number; symbol_count: number }[]
  symbols: string[]
  modules: EvalModule[]
  composite_weights: { factor: string; weight: number }[]
}

interface ScoreItem {
  strategy: string
  samples: number
  wins: number
  win_rate: number
  total_pnl: number
  avg_pnl: number
  avg_roi_pct: number
  max_consecutive_losses: number
  last_closed_at: number
  cooldown_until: number
  cooldown_reason: string
  weight: number
}

interface ScorePayload {
  mode: string
  lookback: number
  weighting_enabled: boolean
  items: ScoreItem[]
}

interface RuntimeSignal {
  symbol: string
  action: string
  score: number
  factor_scores: [string, number][]
}

interface RuntimePayload {
  mode: string
  state: {
    as_of: number
    model_version: string
    available: boolean
    reason: string
    signals: RuntimeSignal[]
  } | null
  active: { version?: string } | null
}

interface WeightsPayload {
  active: { version?: string } | null
  weights: { file: string; sha256: string; format: string } | null
  plugins: boolean
  evidence: {
    version: number
    names: string[]
    thinking: Record<string, number>
  } | null
}

const app = useAppStore()
const mode = ref<'demo' | 'live'>('demo')
const payload = ref<Payload | null>(null)
const scoreboard = ref<ScorePayload | null>(null)
const runtime = ref<RuntimePayload | null>(null)
const weights = ref<WeightsPayload | null>(null)
const loading = ref(false)
const error = ref('')
const collapsed = ref<Record<string, boolean>>({})

const strategyLabels: Record<string, string> = {
  nq_qxqy: 'NQ-QXQY 模型',
  trend: '趋势策略',
  tsmom: '时序动量',
  regime_switch: '状态切换',
  volatility_breakout: '波动突破',
  trend_pullback: '趋势回调',
  breakout: '突破策略',
  mean_reversion: '均值回归',
  cross_section: '截面轮动',
  carry_funding: '资金费套利',
  news_event: '新闻事件',
  daily_long: '日线只做多',
  composite_factor: '综合因子',
}

const factorLabels: Record<string, string> = {
  trend: '趋势因子',
  mean_reversion: '均值回归因子',
  cross_section: '截面因子',
  breakout: '突破因子',
  carry_funding: '资金费因子',
  flow: '订单流因子',
  reversal: '反转因子',
  volume_vol: '波动量能因子',
}

const FACTOR_NAMES = [
  'trend',
  'mean_reversion',
  'cross_section',
  'breakout',
  'carry_funding',
  'flow',
  'reversal',
  'volume_vol',
]

const FACTOR_SHORT: Record<string, string> = {
  trend: '趋势',
  mean_reversion: '回归',
  cross_section: '截面',
  breakout: '突破',
  carry_funding: '资金费',
  flow: '订单流',
  reversal: '反转',
  volume_vol: '量能',
}

/** 模型进程内部作为证据运行的 10 个策略（主进程的 nq_qxqy 与 composite_factor 不在其中；Flow 族与清算反转已降级为执行/风控输入）。 */
const MODEL_EVIDENCE_STRATEGIES = new Set([
  'trend',
  'tsmom',
  'regime_switch',
  'volatility_breakout',
  'trend_pullback',
  'breakout',
  'mean_reversion',
  'cross_section',
  'carry_funding',
  'news_event',
])

const rounds = computed(() => payload.value?.rounds || [])
const symbols = computed(() => payload.value?.symbols || [])
const strategyModules = computed(
  () => (payload.value?.modules || []).filter((item) => item.kind === 'strategy'),
)
const factorModules = computed(
  () => (payload.value?.modules || []).filter((item) => item.kind === 'factor'),
)
const latestRound = computed(() => rounds.value[0] || null)

const modelState = computed(() => runtime.value?.state || null)
const modelSignals = computed<RuntimeSignal[]>(() => modelState.value?.signals || [])
const modelAvailable = computed(() => Boolean(modelState.value?.available))
const modelStatusText = computed(() => {
  if (!modelState.value) return '—'
  if (!modelAvailable.value) return '不可用'
  if (!modelSignals.value.length) return '无信号'
  return '可用'
})
const modelStatusClass = computed(() => {
  if (!modelState.value) return ''
  if (!modelAvailable.value) return 'down'
  if (!modelSignals.value.length) return 'warn'
  return 'up'
})
/** 对比表的模型三列：本轮模型没输出时全为「—」，表头要讲清原因。 */
const comparisonHint = computed(() =>
  modelSignals.value.length
    ? '暴露两套评估的分歧'
    : '本轮模型无输出：模型方向 / 评分 / 证据三列为 —'
)
/** 记分牌里的策略名：unknown 是「没有归因」，不是策略名。 */
function scoreboardStrategyLabel(name: string) {
  if (name === 'unknown') return '未归因'
  return strategyLabels[name] || name
}
/** 模型信号行亏损时给出可执行提示，别让数字自己躺在表里。 */
const modelRowWarning = computed(() => {
  const row = (scoreboard.value?.items || []).find((item: any) => item.strategy === 'nq_qxqy')
  if (!row || !row.samples) return ''
  if (row.total_pnl >= 0) return ''
  return `模型信号近 ${row.samples} 笔累计亏损 ${row.total_pnl.toFixed(2)} USDT（胜率 ${(row.win_rate * 100).toFixed(0)}%，最大连亏 ${row.max_consecutive_losses}）。继续用它开仓前，先到「信号模型」页确认权重与版本；若确认停用，请在参数配置关闭 ensemble.nq_qxqy.enabled，不要用 AI shadow 替代风控。`
})

const evidenceNames = computed(() => new Set(weights.value?.evidence?.names || []))
const hasEvidenceBranch = computed(() => Boolean(weights.value?.evidence))

const cellMaps = computed(() => {
  const maps = new Map<string, Map<string, EvalRow>>()
  for (const module of payload.value?.modules || []) {
    const map = new Map<string, EvalRow>()
    for (const row of module.rows) map.set(`${row.round_id}:${row.symbol}`, row)
    maps.set(`${module.kind}:${module.name}`, map)
  }
  return maps
})

const totalSamples = computed(() =>
  (scoreboard.value?.items || []).reduce((sum, item) => sum + (item.samples || 0), 0),
)
const modelSamples = computed(
  () => (scoreboard.value?.items || []).find((item) => item.strategy === 'nq_qxqy')?.samples || 0,
)
const modelShare = computed(() =>
  totalSamples.value > 0 ? (modelSamples.value / totalSamples.value) * 100 : null,
)

const fixedEvidenceCount = computed(() => {
  let fixed = 0
  let blocked = 0
  for (const name of FACTOR_NAMES) {
    if (evidenceNames.value.has(`factor.${name}`)) fixed += 1
    else blocked += 1
  }
  for (const name of MODEL_EVIDENCE_STRATEGIES) {
    if (evidenceNames.value.has(`strategy.${name}`)) fixed += 1
    else blocked += 1
  }
  return { fixed, blocked }
})

function moduleLabel(module: EvalModule): string {
  const labels = module.kind === 'strategy' ? strategyLabels : factorLabels
  return labels[module.name] || module.name
}

function moduleKey(module: EvalModule): string {
  return `${module.kind}:${module.name}`
}

function isCollapsed(module: EvalModule): boolean {
  return collapsed.value[moduleKey(module)] !== false
}

function toggle(module: EvalModule) {
  collapsed.value = { ...collapsed.value, [moduleKey(module)]: !isCollapsed(module) }
}

function setAllCollapsed(value: boolean) {
  const next: Record<string, boolean> = {}
  for (const module of payload.value?.modules || []) next[moduleKey(module)] = value
  collapsed.value = next
}

function moduleSummary(module: EvalModule): string {
  const roundId = latestRound.value?.id
  const rows = module.rows.filter((row) => row.round_id === roundId && row.side !== 'flat')
  const passed = rows.filter((row) => row.passed).length
  const winners = rows.filter((row) => row.winner).length
  const best = rows.reduce((max, row) => Math.max(max, row.score), 0)
  return `本轮触发 ${rows.length} · 通过 ${passed} · 胜出 ${winners} · 最高 ${fmt(best, 2)}`
}

/** 该策略/因子在模型权重里的状态：已固定、被屏蔽，或主进程专属。 */
function evidenceState(kind: 'strategy' | 'factor', name: string): { text: string; cls: string } {
  if (!hasEvidenceBranch.value) return { text: '旧路径（无证据分支）', cls: 'tag-dim' }
  if (kind === 'strategy' && !MODEL_EVIDENCE_STRATEGIES.has(name)) {
    return { text: '主进程专属', cls: 'tag-dim' }
  }
  return evidenceNames.value.has(`${kind}.${name}`)
    ? { text: '模型已固定', cls: 'tag-long' }
    : { text: '训练无支持·已屏蔽', cls: 'tag-warn' }
}

function cell(module: EvalModule, roundId: number, symbol: string): EvalRow {
  return (
    cellMaps.value.get(moduleKey(module))?.get(`${roundId}:${symbol}`) || {
      round_id: roundId,
      symbol,
      side: 'flat',
      score: 0,
      passed: false,
      winner: false,
      reason: '',
    }
  )
}

function sideText(side: string): string {
  if (side === 'long') return '多'
  if (side === 'short') return '空'
  return '—'
}

function cellClass(row: EvalRow): string[] {
  if (row.side === 'flat') return ['eval-cell', 'flat']
  return [
    'eval-cell',
    row.side === 'long' ? 'long' : 'short',
    row.passed ? 'passed' : 'unpassed',
    row.winner ? 'winner' : '',
  ]
}

function scoreMap(signal: RuntimeSignal): Map<string, number> {
  const map = new Map<string, number>()
  for (const item of signal.factor_scores || []) {
    if (Array.isArray(item) && item.length >= 2) map.set(String(item[0]), Number(item[1]))
  }
  return map
}

function modelFactor(signal: RuntimeSignal, name: string): number | null {
  const map = scoreMap(signal)
  return map.has(name) ? (map.get(name) as number) : null
}

function topEvidence(signal: RuntimeSignal, limit = 3): { name: string; score: number; attention: number }[] {
  const map = scoreMap(signal)
  const rows: { name: string; score: number; attention: number }[] = []
  for (const [name, value] of map) {
    if (!name.startsWith('ev.')) continue
    const key = name.slice(3)
    rows.push({ name: key, score: value, attention: map.get(`att.${key}`) ?? 0 })
  }
  rows.sort((left, right) => right.attention - left.attention)
  return rows.slice(0, limit)
}

/** 最新一轮里主进程胜出的策略行。 */
function winnerOf(symbol: string): { name: string; row: EvalRow } | null {
  const roundId = latestRound.value?.id
  if (roundId === undefined) return null
  for (const module of strategyModules.value) {
    const row = cell(module, roundId, symbol)
    if (row.winner) return { name: module.name, row }
  }
  return null
}

const comparisonRows = computed(() => {
  const names = new Set<string>(symbols.value)
  for (const signal of modelSignals.value) names.add(signal.symbol)
  return [...names].sort().map((symbol) => ({
    symbol,
    winner: winnerOf(symbol),
    model: modelSignals.value.find((signal) => signal.symbol === symbol) || null,
  }))
})

function pnlClass(value: number): string {
  if (value > 0) return 'pnl-up'
  if (value < 0) return 'pnl-down'
  return ''
}

function weightClass(value: number): string {
  if (value > 1.001) return 'pnl-up'
  if (value < 0.999) return 'pnl-down'
  return ''
}

function numClass(value: number | null): string {
  if (value === null || !value) return ''
  return value > 0 ? 'up' : 'down'
}

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [factors, board, model, weightInfo] = await Promise.all([
      http.get<Payload>(`/strategy-factors?mode=${mode.value}&limit=20`),
      http.get<ScorePayload>(`/strategy-scoreboard?mode=${mode.value}`),
      http.get<RuntimePayload>('/signal-model/runtime').catch(() => null),
      http.get<WeightsPayload>('/signal-model/weights').catch(() => null),
    ])
    payload.value = factors
    scoreboard.value = board
    runtime.value = model
    weights.value = weightInfo
    error.value = ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载策略与因子数据失败'
  } finally {
    if (!silent) loading.value = false
  }
}

async function switchMode() {
  await load()
}

onMounted(async () => {
  if (!app.status) {
    try {
      await app.loadStatus()
    } catch {
      /* 状态接口失败不阻塞页面 */
    }
  }
  if (app.status?.mode) mode.value = app.status.mode
  await load()
})

useSilentRefresh(() => load(true), 15_000)
</script>

<template>
  <div class="stack">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略与因子 · 逐轮评估</span>
        <div class="right" style="gap: 8px">
          <select v-model="mode" class="select" style="width: 108px" @change="switchMode">
            <option value="demo">模拟盘</option>
            <option value="live">实盘</option>
          </select>
          <button class="btn btn-sm" :disabled="loading" @click="load()">
            {{ loading ? '刷新中…' : '刷新' }}
          </button>
        </div>
      </div>
      <div class="panel-body">
        <div class="hint" style="line-height: 1.75">
          主进程每轮把标的池内每个标的送进 <b>12 个策略</b>，并由 <b>8 个内置因子</b>按固定权重合成 1 个
          「综合因子」独立候选（合计 {{ strategyModules.length }} 个候选），与策略一起竞争最高分——<b>这一套决定开仓门禁</b>。
          统一信号模型在模型进程内部把 <b>10 个策略 + 8 个因子</b>再跑一遍作为「证据」，由注意力门控决定权重——
          <b>这一套输出模型方向、评分与交易计划</b>（是否作为独立候选由 <code>ensemble.nq_qxqy.enabled</code> 控制）。两侧输入不同（模型帧带订单流/新闻/清算/宏观扩展输入与 footprint），
          数值不会逐位一致，本页把两套口径分开标注。
        </div>
        <div v-if="error" class="note error" style="margin-top: 10px">{{ error }}</div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">评估轮次</div>
        <div class="kpi-value">{{ rounds.length }}</div>
        <div class="kpi-foot">标的 {{ symbols.length }} 个 · {{ payload?.mode || '—' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型状态</div>
        <div class="kpi-value" :class="modelStatusClass">
          {{ modelStatusText }}
        </div>
        <div class="kpi-foot">{{ modelState?.model_version || weights?.active?.version || '未激活' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型内证据</div>
        <div class="kpi-value">{{ fixedEvidenceCount.fixed }}</div>
        <div class="kpi-foot">
          已固定 · 被屏蔽 {{ fixedEvidenceCount.blocked }} 条
        </div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型信号归因</div>
        <div class="kpi-value">{{ modelShare === null ? '—' : fmt(modelShare, 0) }}<span class="muted" style="font-size: 11px">%</span></div>
        <div class="kpi-foot">记分牌 {{ modelSamples }} / {{ totalSamples }} 笔</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">模型内证据与因子（模型进程口径）</span>
        <div class="right">
          <span class="tag tag-dim">{{ modelSignals.length }} 个标的</span>
          <span v-if="modelState?.as_of" class="tag tag-dim mono">{{ timeStr(Math.floor(modelState.as_of / 1000), false) }}</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll">
        <div v-if="!modelState" class="empty" style="padding: 24px">引擎尚未产出模型快照</div>
        <div v-else-if="!modelAvailable" class="empty" style="padding: 24px">本轮模型不可用：{{ modelState.reason || '未知原因' }}</div>
        <div v-else-if="!modelSignals.length" class="empty" style="padding: 24px">本轮模型没有输出信号</div>
        <table v-else class="table model-table">
          <thead>
            <tr>
              <th style="width: 110px">标的</th>
              <th style="width: 64px">方向</th>
              <th style="width: 70px">评分</th>
              <th v-for="name in FACTOR_NAMES" :key="name" style="width: 62px">{{ FACTOR_SHORT[name] }}</th>
              <th>注意力最高的证据</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="signal in modelSignals" :key="signal.symbol">
              <td class="mono">{{ signal.symbol }}</td>
              <td>
                <span class="tag" :class="signal.action === 'long' ? 'tag-long' : signal.action === 'short' ? 'tag-short' : 'tag-dim'">
                  {{ sideText(signal.action) }}
                </span>
              </td>
              <td class="mono">{{ fmt(signal.score, 3) }}</td>
              <td
                v-for="name in FACTOR_NAMES"
                :key="name"
                class="mono"
                :class="numClass(modelFactor(signal, name))"
              >
                {{ modelFactor(signal, name) === null ? '—' : fmt(modelFactor(signal, name), 2) }}
              </td>
              <td class="mono muted" style="font-size: 10.5px">
                <span v-for="item in topEvidence(signal)" :key="item.name" class="evidence-chip">
                  {{ item.name }} ×{{ fmt(item.attention, 2) }}
                </span>
                <span v-if="!topEvidence(signal).length">—</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">主进程胜出策略 vs 模型证据（最新一轮）</span>
        <span class="muted" style="font-size: 11px">{{ comparisonHint }}</span>
      </div>
      <div class="panel-body flush table-scroll">
        <div v-if="!comparisonRows.length" class="empty" style="padding: 24px">暂无评估数据</div>
        <table v-else class="table">
          <thead>
            <tr>
              <th style="width: 110px">标的</th>
              <th style="width: 150px">主进程胜出</th>
              <th style="width: 70px">分数</th>
              <th style="width: 80px">模型方向</th>
              <th style="width: 70px">模型评分</th>
              <th>模型最高注意力证据</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in comparisonRows" :key="row.symbol">
              <td class="mono">{{ row.symbol }}</td>
              <td>
                <template v-if="row.winner">
                  <span class="tag tag-dim">{{ strategyLabels[row.winner.name] || row.winner.name }}</span>
                </template>
                <span v-else class="muted">—</span>
              </td>
              <td class="mono">{{ row.winner ? fmt(row.winner.row.score, 2) : '—' }}</td>
              <td>
                <span
                  v-if="row.model"
                  class="tag"
                  :class="row.model.action === 'long' ? 'tag-long' : row.model.action === 'short' ? 'tag-short' : 'tag-dim'"
                >
                  {{ sideText(row.model.action) }}
                </span>
                <span v-else class="muted">—</span>
              </td>
              <td class="mono">{{ row.model ? fmt(row.model.score, 3) : '—' }}</td>
              <td class="mono muted" style="font-size: 10.5px">
                <template v-if="row.model">
                  <span v-for="item in topEvidence(row.model, 2)" :key="item.name" class="evidence-chip">
                    {{ item.name }} ×{{ fmt(item.attention, 2) }}
                  </span>
                  <span v-if="!topEvidence(row.model, 2).length">—</span>
                </template>
                <span v-else class="muted">—</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">综合因子权重（主进程固定权重）</span>
        <span class="tag tag-warn">与模型权重文件无关</span>
      </div>
      <div class="panel-body">
        <div class="row" style="gap: 8px; flex-wrap: wrap">
          <span
            v-for="item in payload?.composite_weights || []"
            :key="item.factor"
            class="tag tag-dim mono"
          >
            {{ factorLabels[item.factor] || item.factor }} {{ fmt(item.weight, 3) }}
          </span>
        </div>
        <div class="hint" style="margin-top: 8px">
          综合因子候选按该权重对 8 个因子加权平均（可由 <code>ensemble.composite_factor.weight_&lt;因子&gt;</code> 覆盖）；
          模型内部的因子权重在权重文件的证据分支里，两者互不影响。
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略记分牌</span>
        <span class="tag tag-dim mono">
          最近 {{ scoreboard?.lookback || 0 }} 笔/策略 · 权重{{ scoreboard?.weighting_enabled ? '生效' : '关闭' }}
        </span>
      </div>
      <div v-if="scoreboard?.items?.length" class="panel-body flush table-scroll">
        <table class="table">
          <thead>
            <tr>
              <th>策略</th>
              <th>样本</th>
              <th>胜率</th>
              <th>总盈亏</th>
              <th>平均盈亏</th>
              <th>平均 ROI</th>
              <th>最大连亏</th>
              <th>动态权重</th>
              <th>冷却</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in scoreboard?.items || []" :key="item.strategy">
              <td>
                {{ scoreboardStrategyLabel(item.strategy) }}
                <span v-if="item.strategy === 'nq_qxqy'" class="tag tag-dim" style="margin-left: 4px">模型信号</span>
                <span
                  v-else-if="item.strategy === 'unknown'"
                  class="tag tag-warn"
                  style="margin-left: 4px"
                  title="这些仓位没有策略归因：多为交易所接管或旧数据补录，不应算到任何策略头上"
                >未归因</span>
              </td>
              <td class="mono">{{ item.samples }}</td>
              <td class="mono">{{ (item.win_rate * 100).toFixed(0) }}%</td>
              <td class="mono" :class="pnlClass(item.total_pnl)">
                {{ item.total_pnl.toFixed(2) }}
              </td>
              <td class="mono" :class="pnlClass(item.avg_pnl)">
                {{ item.avg_pnl.toFixed(2) }}
              </td>
              <td class="mono" :class="pnlClass(item.avg_roi_pct)">
                {{ item.avg_roi_pct.toFixed(2) }}%
              </td>
              <td class="mono">{{ item.max_consecutive_losses }}</td>
              <td class="mono" :class="weightClass(item.weight)">{{ item.weight.toFixed(2) }}</td>
              <td>
                <span v-if="item.cooldown_until" class="tag tag-dim" :title="item.cooldown_reason">
                  冷却中
                </span>
                <span v-else class="muted">—</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div v-else class="panel-body empty">暂无成交归因数据</div>
      <div class="panel-body" style="padding-top: 0">
        <div class="hint">
          记分牌按主进程胜出策略名归因（<code>trades.strategy_type</code>）。模型信号胜出的平仓全部记在
          「NQ-QXQY 模型」行，其余策略行的盈亏不代表模型内部证据的表现。
        </div>
        <div v-if="modelRowWarning" class="note warn" style="margin-top: 8px">{{ modelRowWarning }}</div>
      </div>
    </div>

    <div v-if="!rounds.length && !loading" class="panel">
      <div class="panel-body empty">暂无评估数据，等待引擎跑完一轮扫描。</div>
    </div>

    <template v-if="rounds.length">
      <div class="section-title">
        主进程策略与综合因子（{{ strategyModules.length }} 个候选）
        <span class="muted" style="font-weight: 400; font-size: 11px">
          最近 {{ rounds.length }} 轮 · 标的 {{ symbols.length }} 个 · 默认收起
        </span>
        <div class="spacer" />
        <button class="btn btn-xs" @click="setAllCollapsed(false)">全部展开</button>
        <button class="btn btn-xs" @click="setAllCollapsed(true)">全部收起</button>
      </div>
      <div v-for="module in strategyModules" :key="`strategy-${module.name}`" class="panel">
        <div class="panel-hd clickable" @click="toggle(module)">
          <span class="panel-title">{{ isCollapsed(module) ? '▸' : '▾' }} {{ moduleLabel(module) }}</span>
          <span class="tag tag-dim mono">{{ module.name }}</span>
          <span class="tag" :class="evidenceState(module.kind, module.name).cls">
            {{ evidenceState(module.kind, module.name).text }}
          </span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">{{ moduleSummary(module) }}</span>
        </div>
        <div v-if="!isCollapsed(module)" class="panel-body flush table-scroll">
          <table class="table eval-table">
            <thead>
              <tr>
                <th class="round-col">轮次</th>
                <th v-for="symbol in symbols" :key="symbol" class="mono">{{ symbol }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="round in rounds" :key="round.id">
                <td class="round-col mono muted">{{ timeStr(round.ts) }}</td>
                <td
                  v-for="symbol in symbols"
                  :key="symbol"
                  :class="cellClass(cell(module, round.id, symbol))"
                  :title="cell(module, round.id, symbol).reason"
                >
                  <span v-if="cell(module, round.id, symbol).winner" class="winner-star">★</span>
                  <span class="side">{{ sideText(cell(module, round.id, symbol).side) }}</span>
                  <span
                    v-if="cell(module, round.id, symbol).side !== 'flat'"
                    class="score mono"
                  >{{ cell(module, round.id, symbol).score.toFixed(2) }}</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div class="section-title">
        主进程诊断因子（{{ factorModules.length }}）
        <span class="muted" style="font-weight: 400; font-size: 11px">
          主进程口径，不参与竞争；与模型内部因子值可能不同
        </span>
      </div>
      <div v-for="module in factorModules" :key="`factor-${module.name}`" class="panel">
        <div class="panel-hd clickable" @click="toggle(module)">
          <span class="panel-title">{{ isCollapsed(module) ? '▸' : '▾' }} {{ moduleLabel(module) }}</span>
          <span class="tag tag-dim mono">{{ module.name }}</span>
          <span class="tag" :class="evidenceState(module.kind, module.name).cls">
            {{ evidenceState(module.kind, module.name).text }}
          </span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">{{ moduleSummary(module) }}</span>
        </div>
        <div v-if="!isCollapsed(module)" class="panel-body flush table-scroll">
          <table class="table eval-table">
            <thead>
              <tr>
                <th class="round-col">轮次</th>
                <th v-for="symbol in symbols" :key="symbol" class="mono">{{ symbol }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="round in rounds" :key="round.id">
                <td class="round-col mono muted">{{ timeStr(round.ts) }}</td>
                <td
                  v-for="symbol in symbols"
                  :key="symbol"
                  :class="cellClass(cell(module, round.id, symbol))"
                  :title="cell(module, round.id, symbol).reason"
                >
                  <span class="side">{{ sideText(cell(module, round.id, symbol).side) }}</span>
                  <span
                    v-if="cell(module, round.id, symbol).side !== 'flat'"
                    class="score mono"
                  >{{ cell(module, round.id, symbol).score.toFixed(2) }}</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>
  </div>
</template>

<style scoped>
.section-title {
  display: flex;
  align-items: baseline;
  gap: 8px;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-dim);
  margin: 4px 0 -2px;
}
.panel-hd.clickable {
  cursor: pointer;
}
.eval-table th,
.eval-table td {
  text-align: center;
  white-space: nowrap;
}
.eval-table .round-col {
  position: sticky;
  left: 0;
  z-index: 1;
  text-align: left;
  background: var(--panel);
}
.eval-cell {
  position: relative;
  min-width: 74px;
  font-size: 11px;
}
.eval-cell .side {
  font-weight: 600;
}
.eval-cell .score {
  margin-left: 4px;
  color: var(--muted);
}
.eval-cell.long .side {
  color: var(--up);
}
.eval-cell.short .side {
  color: var(--down);
}
.eval-cell.flat .score {
  color: var(--muted);
}
.eval-cell.passed {
  background: color-mix(in srgb, var(--accent) 7%, transparent);
}
.eval-cell.winner {
  box-shadow: inset 0 0 0 1px var(--accent);
}
.winner-star {
  position: absolute;
  top: 1px;
  right: 3px;
  font-size: 9px;
  color: var(--accent);
}
.pnl-up {
  color: var(--up);
}
.pnl-down {
  color: var(--down);
}
.model-table {
  min-width: 1080px;
}
.evidence-chip {
  display: inline-block;
  margin-right: 6px;
  padding: 1px 6px;
  border-radius: var(--r-pill);
  background: var(--panel-3);
}
.kpi-value.warn {
  color: var(--warn);
}
</style>
