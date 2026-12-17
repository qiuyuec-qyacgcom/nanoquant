<script setup lang="ts">
/**
 * 模型推理：回放引擎最近一轮统一信号模型的输出。
 * ---------------------------------------------------------------
 * 证据得分（ev.*）、注意力（att.*）、思考层（think.*）、序列概率（seq.*）
 * 与交易计划（目标距离 / 止损距离 / 入场偏移 / 预期持有时间，均为 ATR/bar 区间）
 * 全部来自模型进程，本页只做回放与展示，不触发任何评估。
 * 计划字段仅用于监控：预注册 U5 未通过前不得用于下单。
 */
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { fmt, timeStr } from '../utils/format'

interface PlanBand {
  target_atr_band: [number, number]
  entry_offset_atr_band: [number, number]
  stop_atr_band: [number, number]
  expected_hold_bars_band: [number, number]
  reward_risk_band: [number, number]
  timing_score: number
}

interface ModelSignal {
  symbol: string
  action: string
  score: number
  expected_edge_bps: number
  horizon_bars: number
  max_hold_minutes: number
  direction_probs: [number, number, number]
  direction_strength: number
  stop_atr_band: [number, number]
  factor_scores: [string, number][]
  plan_band?: PlanBand | null
}

interface RuntimeState {
  as_of: number
  model_version: string
  available: boolean
  reason: string
  signals: ModelSignal[]
}

interface RuntimeResponse {
  mode: string
  state: RuntimeState | null
  active: { version?: string; model_name?: string } | null
  metrics: {
    last_evaluate_at?: number
    last_latency_ms?: number
    last_signal_count?: number
    lifetime_evaluations?: number
    lifetime_failures?: number
  } | null
}

interface EvidenceRow {
  name: string
  score: number
  attention: number
}

interface Trace {
  evidence: EvidenceRow[]
  factors: { name: string; score: number }[]
  think: { key: string; label: string; value: number; signed: boolean }[]
  seq: { pUp: number; pDown: number; pFlat: number; pDir: number | null; hitRate: number | null; edgeX100: number | null }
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

const THINK_FIELDS: { key: string; label: string; signed: boolean }[] = [
  { key: 'think.consensus', label: '共识', signed: true },
  { key: 'think.dispersion', label: '分歧', signed: false },
  { key: 'think.mass', label: '证据质量', signed: false },
  { key: 'think.timing', label: '时机', signed: false },
  { key: 'think.target_atr_norm', label: '目标距离', signed: false },
  { key: 'think.eta_norm', label: '到达时间', signed: false },
  { key: 'think.entry_offset_norm', label: '入场偏移', signed: true },
  { key: 'think.reward_risk_norm', label: '盈亏比', signed: false },
]

interface DirectionStats {
  samples: number
  agree: number
  agree_rate: number
  agree_pnl: number
  disagree: number
  disagree_pnl: number
}

interface PlanEval {
  mode: string
  samples: number
  target_band_touch: number
  target_band_touch_rate: number
  hold_in_band: number
  hold_in_band_rate: number
  net_pnl: number
  win_rate: number
}

const payload = ref<RuntimeResponse | null>(null)
const direction = ref<DirectionStats | null>(null)
const planEval = ref<PlanEval | null>(null)
const loading = ref(false)
const error = ref('')
const selected = ref('')

const state = computed<RuntimeState | null>(() => payload.value?.state || null)
const signals = computed<ModelSignal[]>(() => state.value?.signals || [])
const directional = computed(() => signals.value.filter((signal) => signal.action !== 'flat'))
/** 累计评估次数：有评估却没输出，说明模型没参与决策，不能说「尚未评估」。 */
const evaluations = computed(() => Number(payload.value?.metrics?.lifetime_evaluations || 0))
/** 本轮状态的说明文本。 */
const stateReasonText = computed(() => {
  if (state.value?.reason) return state.value.reason
  if (evaluations.value > 0) {
    return `引擎已评估 ${evaluations.value} 次，但模型没有回传可展示的推理输出`
  }
  return '引擎尚未评估'
})
/** 空态说明：要讲清是「没跑」还是「跑了但没输出」。 */
const emptyReasonText = computed(() => {
  if (evaluations.value > 0) {
    return `引擎已评估 ${evaluations.value} 次，但模型没有产出推理轨迹：可能当前权重仍走旧序列路径（不回传证据/注意力/共识），或统一模型的概率阈值与自检全部弃权。想看轨迹需部署带证据分支的权重。`
  }
  return '暂无模型输出。引擎启动并完成一轮扫描后，这里会出现每个标的的推理轨迹。'
})

const current = computed<ModelSignal | null>(() => {
  const list = signals.value
  if (!list.length) return null
  return list.find((signal) => signal.symbol === selected.value) || directional.value[0] || list[0]
})

function scoreMap(signal: ModelSignal): Map<string, number> {
  const map = new Map<string, number>()
  for (const item of signal.factor_scores || []) {
    if (Array.isArray(item) && item.length >= 2) map.set(String(item[0]), Number(item[1]))
  }
  return map
}

function traceOf(signal: ModelSignal): Trace {
  const map = scoreMap(signal)
  const evidence: EvidenceRow[] = []
  for (const [name, value] of map) {
    if (!name.startsWith('ev.')) continue
    const key = name.slice(3)
    evidence.push({ name: key, score: value, attention: map.get(`att.${key}`) ?? 0 })
  }
  evidence.sort((left, right) => right.attention - left.attention)
  const factors = FACTOR_NAMES.filter((name) => map.has(name)).map((name) => ({
    name,
    score: map.get(name) as number,
  }))
  const think = THINK_FIELDS.filter((field) => map.has(field.key)).map((field) => ({
    key: field.key,
    label: field.label,
    value: map.get(field.key) as number,
    signed: field.signed,
  }))
  const numberOrNull = (key: string) => (map.has(key) ? (map.get(key) as number) : null)
  return {
    evidence,
    factors,
    think,
    seq: {
      pUp: map.get('seq.p_up') ?? 0,
      pDown: map.get('seq.p_down') ?? 0,
      pFlat: map.get('seq.p_flat') ?? 0,
      pDir: numberOrNull('seq.p_dir'),
      hitRate: numberOrNull('seq.hit_rate_est'),
      edgeX100: numberOrNull('seq.expected_return_bps_x100'),
    },
  }
}

const trace = computed<Trace | null>(() => (current.value ? traceOf(current.value) : null))

const asOfText = computed(() => {
  const asOf = state.value?.as_of
  return asOf ? timeStr(Math.floor(asOf / 1000), false) : '--'
})

function actionLabel(action: string): { text: string; cls: string } {
  if (action === 'long') return { text: '做多', cls: 'tag-long' }
  if (action === 'short') return { text: '做空', cls: 'tag-short' }
  return { text: '平盘', cls: 'tag-dim' }
}

/** 表格行用的轻量读取：只取一条轨迹字段，避免为每行构造完整 Trace。 */
function thinkValueFor(row: ModelSignal, key: string): number {
  for (const item of row.factor_scores || []) {
    if (Array.isArray(item) && item[0] === key) return Number(item[1])
  }
  return 0
}

function evidenceCount(row: ModelSignal): number {
  let count = 0
  for (const item of row.factor_scores || []) {
    if (Array.isArray(item) && String(item[0]).startsWith('ev.')) count += 1
  }
  return count
}

/** 有符号量（[-1,1]）：从中线向两侧填充。 */
function signedStyle(value: number) {
  const clamped = Math.max(-1, Math.min(1, value || 0))
  const width = Math.abs(clamped) * 50
  return { left: `${clamped >= 0 ? 50 : 50 - width}%`, width: `${width}%` }
}

/** 非负量（[0,1]）：从左侧填充。 */
function ratioStyle(value: number) {
  const clamped = Math.max(0, Math.min(1, value || 0))
  return { left: '0%', width: `${clamped * 100}%` }
}

function signClass(value: number | null | undefined): string {
  if (value === null || value === undefined || !value) return ''
  return value > 0 ? 'up' : 'down'
}

const STRENGTH_LABEL = ['中性', '弱', '中', '强']

function strengthText(level: number | undefined): string {
  return STRENGTH_LABEL[level ?? 0] || '—'
}

function bandText(band: [number, number] | undefined, digits = 2): string {
  if (!band) return '—'
  return `${fmt(band[0], digits)} ~ ${fmt(band[1], digits)}`
}

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [runtime, stats, plan] = await Promise.all([
      http.get<RuntimeResponse>('/signal-model/runtime'),
      http
        .get<{ model_direction?: DirectionStats }>('/signal-model/stats')
        .catch(() => null),
      http.get<PlanEval>('/signal-model/plan-eval').catch(() => null),
    ])
    payload.value = runtime
    direction.value = stats?.model_direction || null
    planEval.value = plan
    error.value = ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载模型运行态失败'
  } finally {
    if (!silent) loading.value = false
  }
}

onMounted(() => void load())
useSilentRefresh(() => load(true), 20_000)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-body" style="padding: 16px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap">
          <span class="panel-title" style="font-size: 14px">模型推理</span>
          <span class="tag tag-dim">统一模型</span>
          <span class="tag tag-dim">证据 · 注意力 · 共识</span>
          <span class="tag tag-warn">计划仅监控</span>
          <span v-if="payload?.active?.version" class="tag tag-long">active {{ payload.active.version }}</span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">每 20s 静默刷新 · 只读</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          引擎每轮把模型进程的完整输出写进 engine_state，本页原样回放：证据得分、注意力权重、共识/分歧、
          序列概率与交易计划区间（目标距离、止损距离、入场偏移、预期持有时间）。计划字段只用于监控与事后评估，
          预注册 U5 未通过前不参与下单。
        </div>
        <div v-if="error" class="hint" style="margin-top: 6px; color: var(--warn)">{{ error }}</div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">active 版本</div>
        <div class="kpi-value mono">{{ payload?.active?.version || '—' }}</div>
        <div class="kpi-foot">{{ state?.model_version || payload?.active?.model_name || 'nq-qxqy' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">本轮状态</div>
        <div class="kpi-value" :class="state?.available ? 'up' : 'down'">
          {{ state ? (state.available ? '可用' : '不可用') : evaluations > 0 ? '无输出' : '未评估' }}
        </div>
        <div class="kpi-foot">{{ stateReasonText }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">输出信号</div>
        <div class="kpi-value">{{ signals.length }}</div>
        <div class="kpi-foot">带方向 {{ directional.length }} 个</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">评估时间</div>
        <div class="kpi-value mono" style="font-size: 15px">{{ asOfText }}</div>
        <div class="kpi-foot">模式 {{ payload?.mode || '—' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">推理延迟</div>
        <div class="kpi-value">{{ payload?.metrics?.last_latency_ms ?? '—' }}<span class="muted" style="font-size: 11px"> ms</span></div>
        <div class="kpi-foot">
          累计评估 {{ payload?.metrics?.lifetime_evaluations ?? 0 }} / 失败 {{ payload?.metrics?.lifetime_failures ?? 0 }}
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">模型方向归因与计划评估</span>
        <span class="muted" style="font-size: 11px">基于已平仓持仓 · 只读监控</span>
      </div>
      <div class="panel-body">
        <div class="grid" style="grid-template-columns: repeat(auto-fit, minmax(260px, 1fr)); gap: 12px">
          <div class="sub-panel">
            <div class="sub-title">模型方向 vs 实际开仓方向</div>
            <div class="stack" style="gap: 6px">
              <div class="kv"><span class="muted">样本</span><span class="mono">{{ direction?.samples ?? 0 }}</span></div>
              <div class="kv">
                <span class="muted">一致</span>
                <span class="mono">{{ direction?.agree ?? 0 }}（{{ direction ? fmt(direction.agree_rate * 100, 1) : '—' }}%）</span>
              </div>
              <div class="kv">
                <span class="muted">一致组盈亏</span>
                <span class="mono" :class="signClass(direction?.agree_pnl)">{{ fmt(direction?.agree_pnl, 2) }}</span>
              </div>
              <div class="kv">
                <span class="muted">不一致组盈亏</span>
                <span class="mono" :class="signClass(direction?.disagree_pnl)">{{ fmt(direction?.disagree_pnl, 2) }}</span>
              </div>
            </div>
          </div>

          <div class="sub-panel">
            <div class="sub-title">交易计划（区间估计 · 仅监控）</div>
            <div class="stack" style="gap: 6px">
              <div class="kv"><span class="muted">样本</span><span class="mono">{{ planEval?.samples ?? 0 }}</span></div>
              <div class="kv">
                <span class="muted">目标区间触及率</span>
                <span class="mono">{{ planEval ? fmt(planEval.target_band_touch_rate * 100, 1) + '%' : '—' }}</span>
              </div>
              <div class="kv">
                <span class="muted">持有区间命中率</span>
                <span class="mono">{{ planEval ? fmt(planEval.hold_in_band_rate * 100, 1) + '%' : '—' }}</span>
              </div>
              <div class="kv">
                <span class="muted">该组净盈亏 / 胜率</span>
                <span class="mono" :class="signClass(planEval?.net_pnl)">
                  {{ fmt(planEval?.net_pnl, 2) }} / {{ planEval ? fmt(planEval.win_rate * 100, 0) + '%' : '—' }}
                </span>
              </div>
            </div>
          </div>
        </div>
        <div class="hint" style="margin-top: 8px">
          方向归因只统计落库时带 <code>features.model_action</code> 的平仓；计划评估用 <code>features.model_plan_band</code>
          的目标 ATR 区间与预期持有 bar，对照实际平仓价与持仓时间。两者都只用于监控，区间计划不参与下单。
        </div>
      </div>
    </div>

    <div v-if="loading" class="empty" style="padding: 40px">加载中…</div>
    <div v-else-if="state && !state.available" class="panel">
      <div class="panel-body" style="padding: 20px">
        <div class="stack" style="gap: 6px">
          <span class="panel-title">本轮模型不可用</span>
          <span class="hint">{{ state.reason || '未知原因' }}</span>
          <span class="hint">引擎会继续跑多策略评估与风控链路，模型恢复后本页自动出现轨迹。</span>
        </div>
      </div>
    </div>
    <div v-else-if="!signals.length" class="empty" style="padding: 32px; line-height: 1.9">
      {{ emptyReasonText }}
    </div>

    <template v-else>
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">本轮模型输出</span>
          <div class="right">
            <span class="tag tag-dim">{{ signals.length }} 个标的</span>
            <button class="btn btn-sm" :disabled="loading" @click="load()">刷新</button>
          </div>
        </div>
        <div class="panel-body flush table-scroll">
          <table class="table reasoning-table">
            <thead>
              <tr>
                <th style="width: 110px">标的</th>
                <th style="width: 64px">方向</th>
                <th style="width: 70px">评分</th>
                <th style="width: 84px">边际 bps</th>
                <th style="width: 64px">强度</th>
                <th style="width: 76px">共识</th>
                <th style="width: 76px">分歧</th>
                <th style="width: 76px">时机</th>
                <th style="width: 96px">持有 bar</th>
                <th style="width: 96px">盈亏比</th>
                <th style="width: 76px">证据</th>
                <th>目标距离（ATR）</th>
              </tr>
            </thead>
            <tbody>
              <tr
                v-for="row in signals"
                :key="row.symbol"
                :class="{ 'is-selected': row.symbol === current?.symbol }"
                @click="selected = row.symbol"
              >
                <td class="mono">{{ row.symbol }}</td>
                <td><span class="tag" :class="actionLabel(row.action).cls">{{ actionLabel(row.action).text }}</span></td>
                <td class="mono">{{ fmt(row.score, 3) }}</td>
                <td class="mono">{{ fmt(row.expected_edge_bps, 1) }}</td>
                <td class="mono">{{ strengthText(row.direction_strength) }}</td>
                <td class="mono" :class="thinkValueFor(row, 'think.consensus') >= 0 ? 'up' : 'down'">
                  {{ fmt(thinkValueFor(row, 'think.consensus'), 3) }}
                </td>
                <td class="mono">{{ fmt(thinkValueFor(row, 'think.dispersion'), 3) }}</td>
                <td class="mono">{{ fmt(thinkValueFor(row, 'think.timing'), 3) }}</td>
                <td class="mono">{{ row.plan_band ? bandText(row.plan_band.expected_hold_bars_band, 0) : '—' }}</td>
                <td class="mono">{{ row.plan_band ? bandText(row.plan_band.reward_risk_band) : '—' }}</td>
                <td class="mono">{{ evidenceCount(row) }}</td>
                <td class="mono muted" style="font-size: 10.5px">
                  {{ row.plan_band ? bandText(row.plan_band.target_atr_band) + ' ATR' : '—' }}
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div v-if="current && trace" class="panel">
        <div class="panel-hd">
          <span class="panel-title">推理轨迹 · {{ current.symbol }}</span>
          <div class="right">
            <span class="tag" :class="actionLabel(current.action).cls">{{ actionLabel(current.action).text }}</span>
            <span class="tag tag-dim">评分 {{ fmt(current.score, 3) }}</span>
            <span class="tag tag-dim">持有 {{ current.horizon_bars }} bar</span>
          </div>
        </div>
        <div class="panel-body">
          <div class="grid" style="grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); gap: 12px">
            <div class="sub-panel">
              <div class="sub-title">交易计划（区间估计 · 仅监控）</div>
              <div v-if="current.plan_band" class="stack" style="gap: 6px">
                <div class="kv"><span class="muted">方向强度</span><span class="mono">{{ strengthText(current.direction_strength) }}</span></div>
                <div class="kv"><span class="muted">方向概率 up/down/flat</span><span class="mono">{{ fmt(current.direction_probs?.[0], 2) }} / {{ fmt(current.direction_probs?.[1], 2) }} / {{ fmt(current.direction_probs?.[2], 2) }}</span></div>
                <div class="kv"><span class="muted">目标距离</span><span class="mono">{{ bandText(current.plan_band.target_atr_band) }} ATR</span></div>
                <div class="kv"><span class="muted">止损/失效距离</span><span class="mono">{{ bandText(current.plan_band.stop_atr_band) }} ATR</span></div>
                <div class="kv"><span class="muted">入场偏移</span><span class="mono">{{ bandText(current.plan_band.entry_offset_atr_band) }} ATR</span></div>
                <div class="kv"><span class="muted">预期持有</span><span class="mono">{{ bandText(current.plan_band.expected_hold_bars_band, 0) }} bar</span></div>
                <div class="kv"><span class="muted">盈亏比</span><span class="mono">{{ bandText(current.plan_band.reward_risk_band) }}</span></div>
                <div class="kv"><span class="muted">时机分</span><span class="mono">{{ fmt(current.plan_band.timing_score, 3) }}</span></div>
              </div>
              <div v-else class="hint">该信号不带交易计划（flat 或旧权重）。</div>
            </div>

            <div class="sub-panel">
              <div class="sub-title">思考层</div>
              <div class="stack" style="gap: 6px">
                <div v-for="item in trace.think" :key="item.key" class="metric-row">
                  <span class="muted" style="width: 64px">{{ item.label }}</span>
                  <div class="track">
                    <div class="fill" :class="item.signed ? (item.value >= 0 ? 'pos' : 'neg') : 'neutral'" :style="item.signed ? signedStyle(item.value) : ratioStyle(item.value)" />
                    <div v-if="item.signed" class="mid" />
                  </div>
                  <span class="mono" style="width: 56px; text-align: right">{{ fmt(item.value, 3) }}</span>
                </div>
                <div v-if="!trace.think.length" class="hint">当前权重未输出思考层字段。</div>
              </div>
            </div>

            <div class="sub-panel">
              <div class="sub-title">序列概率</div>
              <div class="stack" style="gap: 6px">
                <div class="metric-row">
                  <span class="muted" style="width: 64px">p_up</span>
                  <div class="track"><div class="fill pos" :style="ratioStyle(trace.seq.pUp)" /></div>
                  <span class="mono" style="width: 56px; text-align: right">{{ fmt(trace.seq.pUp, 3) }}</span>
                </div>
                <div class="metric-row">
                  <span class="muted" style="width: 64px">p_down</span>
                  <div class="track"><div class="fill neg" :style="ratioStyle(trace.seq.pDown)" /></div>
                  <span class="mono" style="width: 56px; text-align: right">{{ fmt(trace.seq.pDown, 3) }}</span>
                </div>
                <div class="metric-row">
                  <span class="muted" style="width: 64px">p_flat</span>
                  <div class="track"><div class="fill neutral" :style="ratioStyle(trace.seq.pFlat)" /></div>
                  <span class="mono" style="width: 56px; text-align: right">{{ fmt(trace.seq.pFlat, 3) }}</span>
                </div>
                <div class="kv"><span class="muted">方向置信 p_dir</span><span class="mono">{{ trace.seq.pDir === null ? '—' : fmt(trace.seq.pDir, 3) }}</span></div>
                <div class="kv"><span class="muted">收缩命中率</span><span class="mono">{{ trace.seq.hitRate === null ? '—' : fmt(trace.seq.hitRate, 3) }}</span></div>
                <div class="kv"><span class="muted">期望收益 x100</span><span class="mono">{{ trace.seq.edgeX100 === null ? '—' : fmt(trace.seq.edgeX100, 3) }}</span></div>
              </div>
            </div>

            <div class="sub-panel">
              <div class="sub-title">证据（{{ trace.evidence.length }} 条 · 按注意力排序）</div>
              <div class="stack" style="gap: 6px">
                <div v-for="item in trace.evidence" :key="item.name" class="metric-row">
                  <span class="mono" style="width: 150px; font-size: 10.5px" :title="item.name">{{ item.name }}</span>
                  <div class="track">
                    <div class="fill" :class="item.score >= 0 ? 'pos' : 'neg'" :style="signedStyle(item.score)" />
                    <div class="mid" />
                  </div>
                  <span class="mono" style="width: 52px; text-align: right">{{ fmt(item.score, 2) }}</span>
                  <span class="mono muted" style="width: 52px; text-align: right" title="注意力权重">×{{ fmt(item.attention, 2) }}</span>
                </div>
                <div v-if="!trace.evidence.length" class="hint">本轮没有证据输出（证据全部不可用）。</div>
              </div>
            </div>

            <div class="sub-panel">
              <div class="sub-title">8 因子</div>
              <div class="stack" style="gap: 6px">
                <div v-for="item in trace.factors" :key="item.name" class="metric-row">
                  <span class="mono" style="width: 150px; font-size: 10.5px">{{ item.name }}</span>
                  <div class="track">
                    <div class="fill" :class="item.score >= 0 ? 'pos' : 'neg'" :style="signedStyle(item.score)" />
                    <div class="mid" />
                  </div>
                  <span class="mono" style="width: 52px; text-align: right">{{ fmt(item.score, 2) }}</span>
                </div>
                <div v-if="!trace.factors.length" class="hint">当前权重未输出因子分。</div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </template>
  </div>
</template>

<style scoped>
.reasoning-table {
  min-width: 980px;
}
.reasoning-table tbody tr {
  cursor: pointer;
}
.reasoning-table tbody tr.is-selected td {
  background: var(--accent-soft);
}
.sub-panel {
  background: var(--panel-2);
  border: 1px solid var(--line-soft);
  border-radius: var(--r-md);
  padding: 12px 14px;
}
.sub-title {
  font-size: 12px;
  color: var(--text-dim);
  margin-bottom: 8px;
}
.kv {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  font-size: 11px;
}
.metric-row {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 11px;
}
.track {
  position: relative;
  flex: 1;
  height: 6px;
  border-radius: 3px;
  background: var(--panel-3);
  overflow: hidden;
}
.fill {
  position: absolute;
  top: 0;
  bottom: 0;
  border-radius: 3px;
}
.fill.pos {
  background: var(--up);
}
.fill.neg {
  background: var(--down);
}
.fill.neutral {
  background: var(--accent-2);
}
.mid {
  position: absolute;
  left: 50%;
  top: 0;
  bottom: 0;
  width: 1px;
  background: var(--line-strong);
}
</style>
