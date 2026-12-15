<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'

import EChart from '../components/EChart.vue'
import EnvironmentSwitch from '../components/EnvironmentSwitch.vue'
import EventFeed from '../components/EventFeed.vue'
import { useSilentRefresh } from '../composables/silentRefresh'
import { useAppStore } from '../stores/app'
import { activeOrders, distancePct, isMakerOrder, orderPurposeLabel, positionLimitText, protectionForPosition, protectionStatus, protectionTagClass } from '../utils/dashboard'

import { duration, exitLabel, fmt, numClass, px, timeStr, usdt } from '../utils/format'
import { buildPositionRows } from '../utils/positions'
import { displayDirection, displayScore } from '../utils/signalAudit'

interface EquityPoint { ts: number; wallet: number; unrealized: number; available: number; margin_used: number; positions: number }

const app = useAppStore()
const eventLevel = ref('')
const eventCategory = ref('')
const hideScanEvents = ref(true)
const eventCategories = computed(() =>
  Array.from(new Set(app.events.map((event) => event.category).filter(Boolean))).sort(),
)
const visibleAppEvents = computed(() =>
  app.events.filter((event) => {
    if (eventLevel.value && event.level !== eventLevel.value) return false
    if (eventCategory.value && event.category !== eventCategory.value) return false
    if (hideScanEvents.value && !eventCategory.value && event.category === 'SYMBOL_SCAN') return false
    return true
  }),
)
const equity = ref<EquityPoint[]>([])
const trades = ref<any[]>([])
const signals = ref<any[]>([])
const modelStatus = ref<any>(null)
const modelStats = ref<any[]>([])
const usage = ref<any>(null)
const stages = ref<any>(null)
const halfAiRaw = ref<any>(null)
const protection = ref<any[]>([])
const orders = ref<any[]>([])
const busy = ref(false)
const showPosHelp = ref(false)
/** H 工作台：工作预设、持仓视图与行内抽屉。 */
type StudioPreset = 'monitor' | 'research' | 'ops'
const preset = ref<StudioPreset>('monitor')
const positionView = ref<'list' | 'table'>('list')
const selectedPosition = ref<any | null>(null)
const initialLoading = ref(true)

const PRESET_TEXT: Record<StudioPreset, string> = {
  monitor: '监控视图 · 聚焦持仓与执行',
  research: '研究视图 · 权益、AI 与信号优先',
  ops: '运维视图 · 风控与订单链路优先',
}
const presetCopy = computed(() => PRESET_TEXT[preset.value])

function selectPosition(position: any) {
  selectedPosition.value =
    positionProtectionRows.value.find((row) => row.id === position.id) || position
}

function closeDrawer() {
  selectedPosition.value = null
}

/** 成交表 AI 列：区分「AI 复核」与「复盘」两套状态。 */
function aiTradeLabel(trade: any): string {
  if (!trade?.ai_reviewed) return '未复核'
  const side = trade.ai_action === 'open_long'
    ? '多'
    : trade.ai_action === 'open_short'
      ? '空'
      : (trade.ai_action || 'AI')
  const parts = [side]

  const scale = Number(trade.ai_scale || 0)
  if (scale > 0 && Math.abs(scale - 1) > 1e-9) parts.push(`×${scale.toFixed(2)}`)
  return parts.join(' · ')
}

function aiTradeTitle(trade: any): string {
  if (!trade?.ai_reviewed) return '该笔未经过 AI 复核'
  const provider = trade.ai_provider || 'AI'
  const model = trade.ai_model ? ` / ${trade.ai_model}` : ''
  const latency = Number(trade.ai_latency_ms || 0)
  return `${provider}${model} · ${trade.ai_prompt_profile || 'prompt 未知'} · ${latency}ms\n${trade.ai_reason || ''}`
}

async function closeSelected() {
  const position = selectedPosition.value
  if (!position) return
  await closePosition(position.id)
  closeDrawer()
}

const status = computed(() => app.status)
const stats = computed(() => status.value?.stats || ({} as any))

const positions = computed(() => status.value?.positions || [])
/** 主仓在前、救援/对冲子腿紧随父仓，供列表/表格/保护表共用。 */
const positionRows = computed(() => buildPositionRows(positions.value))
const mainPositionCount = computed(() => positionRows.value.filter((row) => !row.is_leg).length)
/** 子腿 = 独立腿行 + 已并入主仓的实盘救援腿账。 */
const childLegCount = computed(
  () =>
    positionRows.value.length -
    mainPositionCount.value +
    positionRows.value.reduce(
      (sum, row) => sum + (Array.isArray(row.rescue_legs) ? row.rescue_legs.length : 0),
      0,
    ),
)

/**
 * 账户概览只取 /engine/status 的同一份实时快照：
 * 顶栏、仪表盘 KPI、持仓表都从这里取数，不再用公共报价二次重算。
 */
const account = computed(() => {
  const base: any = status.value?.account || {}
  const positionCount = Number(base.positions || 0)
  const positionsUnrealized = Number(base.positions_unrealized || 0)
  const snapshotUnrealized = Number(base.unrealized || 0)
  return {
    ...base,
    wallet: Number(base.wallet || 0),
    available: Number(base.available || 0),
    equity: Number(base.equity || 0),
    unrealized: positionCount > 0 ? positionsUnrealized : snapshotUnrealized,
    positions_unrealized: positionsUnrealized,
    margin_used: Number(base.margin_used || 0),
    floating_source: positionCount > 0 ? 'positionRisk' : 'snapshot',
  }
})

/** 当前持仓止盈止损：取交易所 STOP_MARKET / TAKE_PROFIT_MARKET 触发价。 */
const positionProtectionRows = computed(() =>
  positionRows.value.map((p) => {
    const mark = Number(p.mark_price || 0)
    const { stop, takeProfit } = protectionForPosition(p, protection.value)
    const sl = Number(stop?.trigger_price || 0)
    const tp = Number(takeProfit?.trigger_price || 0)
    return {
      ...p,
      exchange_sl_price: sl,
      exchange_tp_price: tp,
      sl_distance_pct: distancePct(mark, sl),
      tp_distance_pct: distancePct(mark, tp),
      protection_status: protectionStatus(p, stop, takeProfit),
    }
  }),
)

const activeOrderRows = computed(() =>
  activeOrders(orders.value).filter((order: any) => isMakerOrder(order)),
)

const cooldowns = computed(() => Object.entries(stats.value?.cooldowns || {}))
const cooldownLabel = (symbol: string) => (symbol === '__global__' ? '全局冷却' : symbol)
const dlq = computed(() => stats.value?.dead_letters || { pending: 0, stuck: 0, last_ts: 0 })

/** 执行质量 (下单延迟 / 入场滑点) + 止损熔断状态 */
const exec = computed(() => {
  const total = stages.value?.segments?.total || {}
  const rtt = stages.value?.order_rtt || {}
  const segmentCount = Number(total.count || 0)
  const orderCount = Number(rtt.samples || 0)
  return {
    // exec-core 没有本轮入场样本时，回退到订单表里的开仓 RTT，避免整块显示 --。
    latency_p50_ms: segmentCount ? Number(total.p50 || 0) : Number(rtt.p50 || 0),
    latency_p95_ms: segmentCount ? Number(total.p95 || 0) : Number(rtt.p95 || 0),
    latency_p99_ms: segmentCount ? Number(total.p99 || 0) : Number(rtt.p99 || 0),
    order_count: segmentCount || orderCount,
    guard: Number(stats.value?.stoploss_guard_remaining || 0),
  }
})

/** 下单关键路径分段 p99（执行内核七段指标，未连接/无样本时为 0） */
const p99 = computed(() => {
  const seg = stages.value?.segments || {}
  const rtt = stages.value?.order_rtt || {}
  return {
    count: Number(seg.total?.count || 0),
    total: Number(seg.total?.p99 || 0),
    persist: Number(seg.persist?.p99 || 0),
    protect: Number(seg.protect?.p99 || 0),
    sign: Number(seg.sign?.p99 || 0),
    persistCount: Number(seg.persist?.count || 0),
    protectCount: Number(seg.protect?.count || 0),
    signCount: Number(seg.sign?.count || 0),
    orderCount: Number(rtt.samples || 0),
    order50: Number(rtt.p50 || 0),
    order95: Number(rtt.p95 || 0),
    order99: Number(rtt.p99 || 0),
  }
})

/** 超短线执行指标: 近 N 笔持仓时长 + 当前点差闸门 */
const scalp = computed(() => {
  const list = trades.value || []
  const avgHold = list.length ? list.reduce((s, t) => s + Number(t.hold_seconds || 0), 0) / list.length : 0
  const strat: any = app.settings.strategy || {}
  return {
    count: list.length,
    avgHold,
    spread: Number(strat.max_spread_bps ?? 8),
  }
})

/** 半 AI 运行指标（/engine/stats 最近 24h）：AI 否决、scale 分布、fail-open、闸门、延迟、盘口健康度 */
const HALF_AI_GATE_LABELS: Record<string, string> = {
  funding_veto: '资金费率',
  news_veto: '负面资讯',
  position_limit: '持仓数上限',
  volatility_filter: '波动率过滤',
  volume_filter: '量能过滤',
  ai_loss_signature: '败率特征',
  ai_fail_open: 'AI 失败放行',

  ai_direction: 'AI 方向',
  other: '其他',
  none: '无闸门',
}


const halfAi = computed(() => {
  const h: any = halfAiRaw.value?.half_ai || {}
  const gates: Record<string, number> = h.gates || {}
  const ranked = Object.entries(gates)
    .filter(([key]) => key !== 'none')
    .sort((a, b) => Number(b[1]) - Number(a[1]))
  const topGate = ranked.length && Number(ranked[0][1]) > 0
    ? `${HALF_AI_GATE_LABELS[ranked[0][0]] || ranked[0][0]} ${ranked[0][1]}`
    : '--'
  const byProvider: Record<string, any> = h.ai_latency_by_provider || {}
  const topProviders = Object.entries(byProvider)
    .map(([name, row]) => ({
      name,
      samples: Number(row?.samples || 0),
      p95: Number(row?.p95_ms || 0),
    }))
    .filter((row) => row.samples > 0)
    .sort((a, b) => b.samples - a.samples)
    .slice(0, 2)
  return {
    total: Number(h.signals_total || 0),
    opened: Number(h.opened || 0),
    rejected: Number(h.rejected || 0),
    reviewed: Number(h.ai_reviewed || 0),
    vetoRate: Number(h.ai_veto_rate_pct || 0),
    scale05: Number(h.scale_0_5 || 0),
    scale075: Number(h.scale_0_75 || 0),
    scale09: Number(h.scale_0_9_1 || 0),
    scaleNone: Number(h.scale_none || 0),
    failOpen: Number(h.ai_fail_open || 0),
    highSkip: Number(h.high_score_skip || 0),
    promptFull: Number(h.ai_prompt_full || 0),
    promptSlim: Number(h.ai_prompt_slim || 0),
    topGate,
    p50: Number(h.ai_latency_p50_ms || 0),
    p95: Number(h.ai_latency_p95_ms || 0),
    p99: Number(h.ai_latency_p99_ms || 0),
    max: Number(h.ai_latency_max_ms || 0),
    samples: Number(h.ai_latency_samples || 0),
    providerP95: Number(h.ai_latency_p95_ms || 0),
    wallP95: Number(h.ai_wall_p95_ms || 0),
    queueP95: Number(h.ai_queue_p95_ms || 0),
    topProviders,
    bookStale: Number(h.book_stale_pct || 0),
    bookQueries: Number(h.book?.queries || 0),
  }
})

/** 图表配色统一读取全局 CSS 变量。 */
function cssVar(name: string, fallback: string) {
  const host = document.querySelector('.shell') as HTMLElement | null
  const value = getComputedStyle(host || document.documentElement).getPropertyValue(name).trim()
  return value || fallback
}

/** 权益曲线末点用实时账户快照补齐，避免图表与顶部 KPI 差一截。 */
const equityPoints = computed(() => {
  const points = [...equity.value]
  const live = account.value
  if (live.source !== 'live' || live.stale || !(live.updated_at > 0) || !(live.equity > 0)) {
    return points
  }
  const point = {
    ts: Number(live.updated_at),
    wallet: Number(live.wallet || 0),
    unrealized: Number(live.equity) - Number(live.wallet || 0),
    available: Number(live.available || 0),
    margin_used: Number(live.margin_used || 0),
    positions: Number(live.positions || 0),
  }
  if (!points.length) return [point]
  const last = points[points.length - 1]
  if (point.ts === last.ts) points[points.length - 1] = point
  else if (point.ts > last.ts) points.push(point)
  return points
})

const equityOption = computed(() => {
  const points = equityPoints.value
  const panel = cssVar('--panel', '#111113')
  const line = cssVar('--line', 'rgba(255,255,255,.10)')
  const muted = cssVar('--muted', '#a1a1aa')
  const text = cssVar('--text', '#f4f4f5')
  const accent = cssVar('--accent', '#2ee6a6')
  return {
    grid: { left: 54, right: 18, top: 22, bottom: 28 },
    tooltip: {
      trigger: 'axis',
      backgroundColor: panel,
      borderColor: line,
      textStyle: { color: text, fontSize: 11 },
      valueFormatter: (v: number) => `${Number(v).toFixed(4)}`,
    },
    xAxis: {
      type: 'category',
      data: points.map((p) => timeStr(p.ts, false)),
      axisLine: { lineStyle: { color: line } },
      axisLabel: { color: muted, fontSize: 10, interval: Math.ceil(points.length / 8) },
    },
    yAxis: {
      type: 'value',
      scale: true,
      splitLine: { lineStyle: { color: line } },
      axisLabel: { color: muted, fontSize: 10, formatter: (v: number) => v.toFixed(3) },
    },
    series: [
      {
        name: '权益',
        type: 'line',
        smooth: true,
        showSymbol: false,
        data: points.map((p) => Number((p.wallet + p.unrealized).toFixed(6))),
        lineStyle: { width: 1.8, color: accent },
        itemStyle: { color: accent },
        areaStyle: { color: accent, opacity: 0.12 },
      },
    ],
  }
})

async function load() {

  const [eq, tr, sg, us, , ex, pr, od, hs, ms, mstat] = await Promise.allSettled([
    http.get('/engine/equity?hours=48'),
    http.get('/engine/trades?limit=10'),
    http.get('/engine/signals?limit=12'),
    http.get('/ai/usage'),
    app.loadEvents(40),
    http.get('/engine/execution'),
    http.get('/engine/protection'),
    http.get('/engine/orders?limit=30'),
    http.get('/engine/stats'),

    http.get('/signal-model/status'),
    http.get('/signal-model/stats'),
  ])
  if (eq.status === 'fulfilled') equity.value = eq.value.items
  if (tr.status === 'fulfilled') trades.value = tr.value.items
  if (sg.status === 'fulfilled') signals.value = sg.value.items
  if (us.status === 'fulfilled') usage.value = us.value
  if (ex.status === 'fulfilled') stages.value = ex.value
  if (pr.status === 'fulfilled') protection.value = pr.value.items || []
  if (od.status === 'fulfilled') orders.value = od.value.items || []
  if (hs.status === 'fulfilled') halfAiRaw.value = hs.value

  if (ms.status === 'fulfilled') modelStatus.value = ms.value
  if (mstat.status === 'fulfilled') modelStats.value = mstat.value.versions || []
  initialLoading.value = false
}

async function cycleNow() {
  busy.value = true
  try {
    const res = await http.post('/engine/cycle-now')
    app.notify(`已执行一轮: ${JSON.stringify(res.result)}`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}



async function closePosition(id: number) {
  if (!confirm('确认平掉该仓位?')) return
  try {
    await http.post(`/engine/positions/${id}/close`, { reason: 'manual' })
    app.notify('平仓指令已提交', 'ok')
    // 平仓接口会同步刷新账户快照；立刻拉一次状态，再补一次。
    await app.loadStatus()
    await load()
    window.setTimeout(() => {
      void app.loadStatus()
    }, 1200)
  } catch (err: any) {
    app.notify(err.message, 'error')
  }
}


onMounted(async () => {
  await app.loadStatus()
  await load()
})

useSilentRefresh(load, 3000)
</script>

<template>
  <div class="studio">
    <div class="studio-bar">
      <div class="studio-heading">
        <h2>概览工作台</h2>
        <p>{{ presetCopy }}</p>
      </div>
      <div class="studio-actions">
        <div class="studio-seg" role="group" aria-label="工作视图">
          <button type="button" :class="{ on: preset === 'monitor' }" @click="preset = 'monitor'">监控</button>
          <button type="button" :class="{ on: preset === 'research' }" @click="preset = 'research'">研究</button>
          <button type="button" :class="{ on: preset === 'ops' }" @click="preset = 'ops'">运维</button>
        </div>
        <span class="tag tag-dim">{{ status?.mode === 'live' ? 'LIVE' : 'DEMO' }} · {{ status?.cycle_interval_sec || 15 }}s</span>
      </div>
    </div>

    <div class="kpi-grid studio-kpis">
      <div class="kpi">
        <div class="kpi-label">账户权益 <span class="tag" :class="status?.mode === 'live' ? 'tag-short' : 'tag-long'">{{ status?.mode === 'live' ? '实盘' : '模拟盘' }}</span></div>
        <div class="kpi-value">{{ fmt(account.equity, 4) }}</div>
        <div class="kpi-foot">钱包 {{ fmt(account.wallet, 4) }} · 可用 {{ fmt(account.available, 4) }} · {{ account.source === 'live' ? '实时' : account.source === 'snapshot' ? '快照' : account.source === 'ledger' ? '账本' : '初始' }}<span v-if="account.stale"> · 陈旧</span></div>
      </div>
      <div class="kpi">
        <div class="kpi-label">浮动盈亏</div>
        <div class="kpi-value" :class="numClass(account.unrealized)">{{ usdt(account.unrealized, 4) }}</div>
        <div class="kpi-foot">占用保证金 {{ fmt(account.margin_used, 4) }} USDT · {{ account.floating_source === 'positionRisk' ? '持仓实时值' : '账户快照' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">近 200 笔已实现</div>
        <div class="kpi-value" :class="numClass(stats.realized_pnl)">{{ usdt(stats.realized_pnl, 4) }}</div>
        <div class="kpi-foot">{{ stats.trades || 0 }} 笔闭环 · 胜率 {{ (stats.win_rate || 0).toFixed(1) }}%</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">在仓 / 上限</div>
        <div class="kpi-value">{{ mainPositionCount }} <span class="muted" style="font-size: 14px">/ {{ positionLimitText(account) }}</span></div>
        <div class="kpi-foot">连亏 {{ stats.consecutive_losses || 0 }} 笔 · 冷却 {{ cooldowns.length }} 项</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">AI 用量 (30 天)</div>
        <div class="kpi-value">{{ usage?.total_30d?.calls ?? 0 }} <span class="muted" style="font-size: 14px">次</span></div>
        <div class="kpi-foot">近 24h {{ usage?.total_30d?.calls_24h ?? 0 }} 次 · 只统计调用次数</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">信号模型</div>
        <div class="kpi-value mono">{{ modelStatus?.active?.version || '未激活' }}</div>
        <div class="kpi-foot">{{ modelStatus?.active ? 'active · ' + (modelStatus.active.model_name || 'nq-qxqy') : '等待构建/激活' }} · {{ modelStats.length }} 个版本有平仓记录</div>
      </div>
    </div>

    <div class="studio-grid" :data-preset="preset" :class="{ 'is-loading': initialLoading }">
    <div class="grid g2 studio-row">
      <div class="panel studio-card span2" data-card="equity">
        <div class="panel-hd">
          <span class="panel-title">权益曲线 · 48H</span>
          <div class="right"><span class="tag tag-dim">{{ equityPoints.length }} 个采样点</span></div>
        </div>
        <div class="panel-body">
          <EChart v-if="equityPoints.length > 1" :option="equityOption" height="240px" />
          <div v-else class="empty">权益采样将在引擎运行后每 60 秒记录一次</div>
        </div>
      </div>

      <div class="panel studio-card" data-card="engine">
        <div class="panel-hd">
          <span class="panel-title">引擎控制</span>
          <div class="right">
            <span class="dot" :class="status?.running ? (status?.enabled ? 'on' : 'off') : 'err'" />
            <span class="muted" style="font-size: 11px">
              {{ status?.running ? (status?.enabled ? `运行中 · ${status?.last_cycle_ms}ms` : '待命') : (status?.enabled ? '已开启 · 无心跳' : '未运行') }}
            </span>
          </div>
        </div>
        <div class="panel-body stack" style="gap: 14px">
          <div class="row" style="flex-wrap: wrap">
            <span class="label" style="width: 76px">交易环境</span>
            <EnvironmentSwitch compact :show-meta="false" @changed="load" />
            <div class="spacer" />
            <button class="btn btn-sm" :disabled="busy" @click="cycleNow">立即执行一轮</button>
          </div>
          <div class="engine-status-grid">
            <div class="kv">
              <span>交易环境</span>
              <span>{{ status?.env_label || (status?.mode === 'live' ? '实盘 · 币安主网' : '模拟盘 · 币安测试网') }}</span>
            </div>
            <div class="kv">
              <span>账户同步</span>
              <span :class="{ down: (status?.account as any)?.error }">
                {{ (status?.account as any)?.error ? '不可用：' + (status?.account as any)?.error : '已同步' }}
              </span>
            </div>
            <div class="kv">
              <span>心跳</span>
              <span>{{ (status?.heartbeat_age ?? -1) >= 0 ? status?.heartbeat_age + 's 前' : '无心跳' }}</span>
            </div>
            <div class="kv">
              <span>上一轮耗时</span>
              <span>{{ status?.last_cycle_ms ?? 0 }}ms</span>
            </div>
            <div v-if="status?.liveness_threshold_sec" class="kv">
              <span>判活阈值 / 扫描周期</span>
              <span>{{ status.liveness_threshold_sec }}s / {{ status.cycle_interval_sec }}s</span>
            </div>
          </div>

          <div class="grid g3" style="gap: 10px">

            <div class="metric"><span>杠杆区间</span><span>{{ app.settings.risk?.min_leverage ?? '-' }}–{{ app.settings.risk?.max_leverage ?? '-' }}x</span></div>
            <div class="metric"><span>日内亏损上限</span><span>{{ app.settings.risk?.daily_loss_limit_pct ?? '-' }}%</span></div>
          </div>
          <div v-if="cooldowns.length" class="stack" style="gap: 6px">
            <div v-for="[sym, cd] in cooldowns" :key="sym" class="row" style="font-size: 11px">
              <span class="tag tag-warn">{{ cooldownLabel(sym) }}</span>
              <span class="muted">{{ (cd as any).reason }} · 剩余 {{ duration((cd as any).remaining) }}</span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <div class="panel studio-card" data-card="execution">
      <div class="panel-hd">
        <span class="panel-title">超短线执行</span>
        <div class="right">
          <router-link v-if="dlq.pending" to="/admin/settings/dead-letters" class="tag tag-warn">
            待补偿 {{ dlq.pending }}{{ dlq.stuck ? ` (滞留 ${dlq.stuck})` : '' }}
          </router-link>
          <span class="tag tag-dim">近 {{ scalp.count }} 笔</span>
          <router-link to="/admin/settings/params?group=strategy" class="btn btn-xs">调参</router-link>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 12px">
        <div class="metric-group-title">超短线指标</div>
        <div class="grid g3" style="gap: 10px">
          <div class="metric">
            <span>点差闸门</span>
            <span class="mono" :class="scalp.spread ? 'up' : 'flat'">{{ scalp.spread ? scalp.spread + ' bps' : '关闭' }}</span>
          </div>
          <div class="metric">
            <span>平均持仓</span>
            <span class="mono">{{ scalp.avgHold ? duration(scalp.avgHold) : '--' }}</span>
          </div>
          <div class="metric">
            <span>止损熔断</span>
            <span class="mono" :class="exec.guard > 0 ? 'down' : 'up'">
              {{ exec.guard > 0 ? '暂停 ' + exec.guard + 's' : '正常' }}
            </span>
          </div>
        </div>
        <div class="metric-group-title">执行质量</div>
        <div class="grid g3" style="gap: 10px">
          <div class="metric">
            <span>下单延迟 P50</span>
            <span class="mono">{{ exec.latency_p50_ms ? exec.latency_p50_ms + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>下单延迟 P95</span>
            <span class="mono">{{ exec.latency_p95_ms ? exec.latency_p95_ms + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>下单延迟 P99</span>
            <span class="mono">{{ exec.latency_p99_ms ? exec.latency_p99_ms + 'ms' : '--' }}</span>
          </div>
        </div>
        <div class="metric-group-title">延迟分段</div>
        <div class="grid g4" style="gap: 10px">
          <div class="metric">
            <span title="开仓请求到回报的端到端延迟，最近 500 笔开仓订单的 p50 / p95 / p99">下单 RTT</span>
            <span class="mono">
              {{
                p99.orderCount
                  ? `${p99.order50} / ${p99.order95} / ${p99.order99}ms · n=${p99.orderCount}`
                  : '--'
              }}
            </span>
          </div>
          <div class="metric">
            <span>写库 p99</span>
            <span class="mono">{{ p99.persistCount ? p99.persist + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>保护单 p99</span>
            <span class="mono">{{ p99.protectCount ? p99.protect + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>签名 p99</span>
            <span class="mono">{{ p99.signCount ? p99.sign + 'ms' : '--' }}</span>
          </div>
        </div>
        <div class="hint">
          点差闸门在开仓前用买一/卖一价校验；执行内核无入场样本时，下单延迟 P50/P95/P99 回退到开仓订单 RTT。
          止损熔断在窗口内多次止损后全局暂停开仓。
        </div>
      </div>
    </div>

    <div class="panel studio-card" data-card="halfai">
      <div class="panel-hd">
        <span class="panel-title">半 AI 运行 · 24H</span>
        <div class="right">
          <span class="tag tag-dim">{{ halfAi.total }} 条信号</span>
          <span class="tag tag-dim">开 {{ halfAi.opened }} · 拒 {{ halfAi.rejected }}</span>
        </div>
      </div>
      <div class="panel-body stack" style="gap: 12px">
        <div class="metric-group-title">复核概览</div>
        <div class="grid g4" style="gap: 10px">
          <div class="metric">
            <span>AI 否决率</span>
            <span
              class="mono"
              :class="halfAi.vetoRate > 0 ? 'down' : 'flat'"
              :title="`AI 复核信号中否决占比（窗口内 ${halfAi.reviewed} 条 AI 复核）`"
            >{{ halfAi.vetoRate.toFixed(1) }}%</span>
          </div>
          <div class="metric">
            <span>fail-open</span>
            <span class="mono" :class="halfAi.failOpen ? 'down' : 'up'">{{ halfAi.failOpen }} 次</span>
          </div>
          <div class="metric">
            <span>高分区跳过</span>
            <span class="mono">{{ halfAi.highSkip }} 次</span>
          </div>
          <div class="metric">
            <span>Top 闸门</span>
            <span class="mono">{{ halfAi.topGate }}</span>
          </div>
        </div>
        <div class="metric-group-title">仓位缩放分布</div>
        <div class="grid g4" style="gap: 10px">
          <div class="metric"><span>scale 0.5</span><span class="mono">{{ halfAi.scale05 }}</span></div>
          <div class="metric"><span>scale 0.75</span><span class="mono">{{ halfAi.scale075 }}</span></div>
          <div class="metric"><span>scale 0.9~1</span><span class="mono">{{ halfAi.scale09 }}</span></div>
          <div class="metric"><span>scale 无</span><span class="mono muted">{{ halfAi.scaleNone }}</span></div>
        </div>
        <div class="metric-group-title">提示词档位</div>
        <div class="grid g2" style="gap: 10px">
          <div class="metric"><span>提示词 完整</span><span class="mono">{{ halfAi.promptFull }}</span></div>
          <div class="metric"><span>提示词 瘦身</span><span class="mono">{{ halfAi.promptSlim }}</span></div>
        </div>
        <div class="metric-group-title">延迟分位</div>
        <div class="grid g4" style="gap: 10px">
          <div class="metric">
            <span>AI 延迟 P50</span>
            <span class="mono">{{ halfAi.p50 ? halfAi.p50 + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>AI 延迟 P95</span>
            <span class="mono" :class="halfAi.p95 > 3000 ? 'down' : 'flat'">{{ halfAi.p95 ? halfAi.p95 + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span title="nearest-rank 分位；样本很少时 P99 可能等于最大值，需结合样本数解读">AI 延迟 P99</span>
            <span class="mono" :class="halfAi.p99 > 3000 ? 'down' : 'flat'">{{ halfAi.p99 ? halfAi.p99 + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span>AI 延迟 max</span>
            <span class="mono" :class="halfAi.max > 3000 ? 'down' : 'flat'">{{ halfAi.max ? halfAi.max + 'ms' : '--' }}</span>
          </div>
        </div>
        <div class="grid g3" style="gap: 10px">
          <div class="metric">
            <span title="候选进入复核到真正开始调用的等待，含线程调度与锁竞争">排队 P95</span>
            <span class="mono" :class="halfAi.queueP95 > 3000 ? 'down' : 'flat'">{{ halfAi.queueP95 ? halfAi.queueP95 + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span title="整次复核总耗时，含排队、供应商调用与解析">总耗时 P95</span>
            <span class="mono" :class="halfAi.wallP95 > 3000 ? 'down' : 'flat'">{{ halfAi.wallP95 ? halfAi.wallP95 + 'ms' : '--' }}</span>
          </div>
          <div class="metric">
            <span title="供应商 HTTP 耗时 P95，全环境样本">供应商 P95</span>
            <span class="mono" :class="halfAi.providerP95 > 3000 ? 'down' : 'flat'">{{ halfAi.providerP95 ? halfAi.providerP95 + 'ms' : '--' }}</span>
          </div>
        </div>
        <div class="grid g2" style="gap: 10px">
          <div class="metric">
            <span>{{ halfAi.topProviders[0] ? halfAi.topProviders[0].name + ' P95' : '供应商 P95' }}</span>
            <span class="mono" :class="halfAi.topProviders[0]?.p95 > 3000 ? 'down' : 'flat'">
              {{ halfAi.topProviders[0]?.p95 ? halfAi.topProviders[0].p95 + 'ms' : '--' }}
            </span>
          </div>
          <div class="metric">
            <span>{{ halfAi.topProviders[1] ? halfAi.topProviders[1].name + ' P95' : '供应商 P95（Top2）' }}</span>
            <span class="mono" :class="halfAi.topProviders[1]?.p95 > 3000 ? 'down' : 'flat'">
              {{ halfAi.topProviders[1]?.p95 ? halfAi.topProviders[1].p95 + 'ms' : '--' }}
            </span>
          </div>
        </div>
        <div class="grid g3" style="gap: 10px">
          <div class="metric">
            <span title="窗口内正延迟的 AI 调用条数，样本越少 P99 越接近最大值">AI 延迟样本</span>
            <span class="mono">{{ halfAi.samples }} 条</span>
          </div>
          <div class="metric">
            <span>盘口 stale（进程累计）</span>
            <span class="mono" :class="halfAi.bookStale > 0 ? 'down' : 'up'">{{ halfAi.bookStale.toFixed(1) }}%</span>
          </div>
          <div class="metric">
            <span>盘口读取</span>
            <span class="mono muted">{{ halfAi.bookQueries }} 次</span>
          </div>
        </div>
              </div>
    </div>

<div class="panel studio-card span2" data-card="positions">
      <div class="panel-hd">
        <span class="panel-title">当前持仓</span>
        <div class="right">
          <div class="studio-views" role="group" aria-label="持仓视图">
            <button type="button" :class="{ on: positionView === 'list' }" @click="positionView = 'list'">列表</button>
            <button type="button" :class="{ on: positionView === 'table' }" @click="positionView = 'table'">表格</button>
          </div>
          <span class="tag tag-dim">{{ mainPositionCount }} 个<span v-if="childLegCount > 0"> · {{ childLegCount }} 子腿</span></span>
          <button class="btn btn-xs" @click="showPosHelp = !showPosHelp">{{ showPosHelp ? '收起说明' : '口径说明' }}</button>
        </div>
      </div>
      <div v-if="showPosHelp" class="panel-body" style="padding-bottom: 0">
        <div class="note" style="margin: 0; font-size: 11.5px; line-height: 1.9">
          <b>持仓</b>：一笔尚未平掉的合约头寸，由「开仓」产生、由「平仓」结束。
          <b>数量</b>是币的数量（不是 USDT）；<b>名义额</b>=数量×标记价，是这笔仓位的真实市场敞口；
          <b>保证金</b>=名义额÷杠杆，是账户被占用的资金；
          <b>浮盈亏</b>优先取交易所 positionRisk 的未实现盈亏（按 markPrice 结算，与保护单口径一致）；
          同步超过 90 秒才回退到按最新成交价估算；
          <b>ROI</b>=浮盈亏÷保证金，即保证金收益率（杠杆会放大该比例）；
          <b>强平价</b>为按逐仓近似公式估算，仅供参考，实际以交易所为准。
        </div>
      </div>
      <div v-if="positionView === 'list'" class="panel-body">
        <div class="pos-list">
          <template v-for="p in positionProtectionRows" :key="p.id">
            <button
              type="button"
              class="pos-row"
              :class="{ 'position-leg-row': p.is_leg }"
              @click="selectPosition(p)"
            >
              <span class="pos-symbol">
                <span v-if="p.is_leg" class="leg-branch">└</span>
                <i :class="{ short: p.side !== 'long' }" />{{ p.symbol }}
                <span v-if="p.is_leg" class="tag tag-dim leg-tag">{{ p.leg_label }}</span>
              </span>
              <span class="tag pos-side" :class="p.side === 'long' ? 'tag-long' : 'tag-short'">
                {{ p.side === 'long' ? '做多' : '做空' }}
              </span>
              <span class="mono pos-qty">{{ p.qty }}</span>
              <span class="mono" :class="numClass(p.unrealized)">{{ usdt(p.unrealized, 4) }}</span>
              <span class="tag pos-state" :class="protectionTagClass(p.protection_status)">
                {{ p.protection_status }}
              </span>
            </button>
            <div
              v-for="(leg, index) in (p.rescue_legs || [])"
              :key="`${p.id}-rescue-${index}`"
              class="pos-leg-line mono"
            >
              <span class="leg-branch">└</span>救援腿 · 数量 {{ leg.qty }} · 成交 {{ px(leg.price) }} · {{ leg.ts ? timeStr(leg.ts) : '--' }}
            </div>
          </template>
          <div v-if="!positionProtectionRows.length" class="empty">暂无持仓 · 引擎会在信号与风控同时满足时自动开仓</div>
        </div>
        <div class="hint" style="margin-top: 10px">点击行在右侧查看详情并可直接平仓；切到「表格」查看全部字段。</div>
      </div>
      <div v-else class="panel-body flush table-scroll">
        <table class="table" style="min-width: 1080px">
          <thead>
            <tr>
              <th>标的</th>
              <th>方向</th>
              <th title="币的数量, 由名义额 ÷ 价格并按交易所步进取整得到">数量</th>
              <th title="数量 × 标记价, 即真实市场敞口">名义额</th>
              <th>开仓价</th>
              <th title="交易所 markPrice, 盈亏与保护单均按此价结算">标记价</th>
              <th title="开仓时确定的杠杆; 保证金 = 名义额 ÷ 杠杆">杠杆</th>
              <th title="数量 × 开仓价 ÷ 杠杆, 该仓位占用的保证金">保证金</th>
              <th title="硬止损 / 止盈目标价; 触发由引擎每轮比对或交易所保护单执行">止损 / 止盈</th>
              <th title="按逐仓公式估算的强平价, 仅供参考">强平(估)</th>
              <th title="与顶部「浮动盈亏」同一次请求实时读取 positionRisk，两者应一致；括号内为占保证金的收益率">浮盈亏 (ROI)</th>
              <th title="从开仓到现在的时长">持仓时长</th>

              <th></th>
            </tr>
          </thead>
          <tbody>
            <template v-for="p in positionRows" :key="p.id">
            <tr
              :class="{ 'position-leg-row': p.is_leg }"
              style="cursor: pointer"
              @click="selectPosition(p)"
            >
              <td>
                <span v-if="p.is_leg" class="leg-branch">└</span>
                <b>{{ p.symbol }}</b>
                <span v-if="p.is_leg" class="tag tag-dim leg-tag">{{ p.leg_label }}</span>
                <span
                  v-if="p.partial_tp"
                  class="tag tag-dim"
                  style="margin-left: 6px"
                  title="已在目标 R 倍数处平掉一部分，剩余仓位继续持有并受移动止损保护"
                >已部分止盈</span>
              </td>
              <td><span class="tag" :class="p.side === 'long' ? 'tag-long' : 'tag-short'">{{ p.side === 'long' ? '做多' : '做空' }}</span></td>
              <td class="mono">{{ p.qty }}</td>
              <td class="mono">{{ fmt(p.notional ?? p.qty * p.mark_price, 2) }}</td>
              <td class="mono">{{ px(p.entry_price) }}</td>
              <td class="mono">{{ px(p.mark_price) }}</td>
              <td class="mono">{{ p.leverage }}x</td>
              <td class="mono muted">{{ fmt(p.margin, 3) }}</td>
              <td class="mono muted">{{ px(p.sl_price) }} / {{ px(p.tp_price) }}</td>
              <td class="mono muted">{{ px(p.liquidation_price) }}</td>
              <td class="mono" :class="numClass(p.unrealized)">
                {{ usdt(p.unrealized, 5) }}
                <span class="muted" style="font-size: 10px">({{ (p.roi_pct ?? 0).toFixed(1) }}%)</span>
                <span
                  v-if="p.unrealized_source === 'estimated'"
                  class="tag tag-warn"
                  style="margin-left: 4px"
                  title="本次请求未能从交易所读到该仓位，按本地标记价估算"
                >估算</span>
              </td>
              <td class="mono muted">{{ duration((Date.now() / 1000) - p.opened_at) }}</td>

              <td class="right"><button class="btn btn-xs btn-danger" @click.stop="closePosition(p.id)">平仓</button></td>
            </tr>
            <tr
              v-for="(leg, index) in (p.rescue_legs || [])"
              :key="`${p.id}-rescue-${index}`"
              class="position-leg-row"
            >
              <td colspan="13" class="mono muted" style="padding-left: 38px">
                <span class="leg-branch">└</span>
                救援腿 · 数量 {{ leg.qty }} · 成交 {{ px(leg.price) }} · {{ leg.ts ? timeStr(leg.ts) : '--' }}
              </td>
            </tr>
            </template>
            <tr v-if="!positionRows.length">
              <td colspan="13" class="empty">暂无持仓 · 引擎会在信号与风控同时满足时自动开仓</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel studio-card span2" data-card="protection">
      <div class="panel-hd">
        <span class="panel-title">当前持仓止盈止损</span>
        <div class="right">
          <span class="tag tag-dim">{{ mainPositionCount }} 仓<span v-if="childLegCount > 0"> + {{ childLegCount }} 子腿</span></span>
          <span class="muted" style="font-size: 10.5px">交易所 STOP_MARKET / TAKE_PROFIT_MARKET 触发价；未挂显示 --</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table">
          <thead>
            <tr>
              <th>标的</th><th>方向</th><th>杠杆</th><th>数量</th><th>标记价</th><th>交易所止损</th><th>交易所止盈</th><th title="标记价到交易所止损触发价还差多少">距止损</th><th title="标记价到交易所止盈触发价还差多少">距止盈</th><th>保护</th>
            </tr>
          </thead>
          <tbody>
            <template v-for="p in positionProtectionRows" :key="p.id">
            <tr :class="{ 'position-leg-row': p.is_leg }">
              <td>
                <span v-if="p.is_leg" class="leg-branch">└</span>
                <b>{{ p.symbol }}</b>
                <span v-if="p.is_leg" class="tag tag-dim leg-tag">{{ p.leg_label }}</span>
              </td>
              <td><span class="tag" :class="p.side === 'long' ? 'tag-long' : 'tag-short'">{{ p.side === 'long' ? '做多' : '做空' }}</span></td>
              <td class="mono">{{ p.leverage }}x</td>
              <td class="mono">{{ p.qty }}</td>
              <td class="mono">{{ px(p.mark_price) }}</td>
              <td class="mono">{{ p.exchange_sl_price > 0 ? px(p.exchange_sl_price) : '--' }}</td>
              <td class="mono">{{ p.exchange_tp_price > 0 ? px(p.exchange_tp_price) : '--' }}</td>
              <td class="mono muted">{{ p.sl_distance_pct != null ? `${p.sl_distance_pct.toFixed(2)}%` : '--' }}</td>
              <td class="mono muted">{{ p.tp_distance_pct != null ? `${p.tp_distance_pct.toFixed(2)}%` : '--' }}</td>
              <td><span class="tag" :class="protectionTagClass(p.protection_status)">{{ p.protection_status }}</span></td>
            </tr>
            <tr
              v-for="(leg, index) in (p.rescue_legs || [])"
              :key="`${p.id}-rescue-${index}`"
              class="position-leg-row"
            >
              <td colspan="10" class="mono muted" style="padding-left: 38px">
                <span class="leg-branch">└</span>
                救援腿 · 数量 {{ leg.qty }} · 成交 {{ px(leg.price) }}
              </td>
            </tr>
            </template>
            <tr v-if="!positionProtectionRows.length">
              <td colspan="10" class="empty">当前没有持仓 · 交易所保护单挂出后这里显示触发价</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel studio-card span2" data-card="maker">
      <div class="panel-hd">
        <span class="panel-title">当前挂单（Maker）</span>
        <div class="right">
          <span class="tag tag-dim">{{ activeOrderRows.length }} 条</span>
          <span class="muted" style="font-size: 10.5px">含 LIMIT/post-only 挂单；市价和保护单不在此列</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 260px">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>标的</th><th>方向</th><th>用途</th><th>类型</th><th>数量</th><th>触发/委托价</th><th>状态</th></tr>
          </thead>
          <tbody>
            <tr v-for="o in activeOrderRows" :key="o.id">
              <td class="mono muted">{{ timeStr(o.ts, false) }}</td>
              <td><b>{{ o.symbol }}</b></td>
              <td><span class="tag" :class="o.side === 'BUY' ? 'tag-long' : 'tag-short'">{{ o.side === 'BUY' ? '买' : '卖' }}</span></td>
              <td class="muted">{{ orderPurposeLabel(o.purpose) }}</td>
              <td class="muted">{{ o.order_type }}</td>
              <td class="mono">{{ o.qty || '--' }}</td>
              <td class="mono">{{ o.price ? px(o.price) : '--' }}</td>
              <td><span class="tag tag-dim">{{ o.status || '--' }}</span></td>
            </tr>
            <tr v-if="!activeOrderRows.length">
              <td colspan="8" class="empty">当前没有未完成挂单 · 市价单和保护单不在此列</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="grid g2 studio-row">
      <div class="panel studio-card" data-card="trades">
        <div class="panel-hd">
          <span class="panel-title">最近成交</span>
          <div class="right"><span class="tag tag-dim">近 10 笔</span></div>
        </div>
        <div class="panel-body flush table-scroll" style="max-height: 300px">
          <table class="table">
            <thead><tr><th>时间</th><th>标的</th><th>方向</th><th>出场</th><th>盈亏</th><th>AI</th><th>复盘</th></tr></thead>
            <tbody>
              <tr v-for="t in trades" :key="t.id">
                <td class="mono muted">{{ timeStr(t.closed_at, false) }}</td>
                <td><b>{{ t.symbol }}</b></td>
                <td>
                  <span class="tag" :class="t.side === 'long' ? 'tag-long' : 'tag-short'">{{ t.side === 'long' ? '多' : '空' }}</span>

                </td>
                <td class="muted">{{ exitLabel(t.exit_reason, t.pnl) }}</td>
                <td class="mono" :class="numClass(t.pnl)">{{ usdt(t.pnl, 5) }}</td>
                <td><span class="tag" :class="t.ai_reviewed ? 'tag-ai' : 'tag-dim'" :title="aiTradeTitle(t)">{{ aiTradeLabel(t) }}</span></td>
                <td>
                  <span class="tag" :class="t.reviewed ? 'tag-long' : 'tag-dim'">{{ t.reviewed ? '已复盘' : '待复盘' }}</span>
                </td>
              </tr>
              <tr v-if="!trades.length"><td colspan="7" class="empty">暂无成交记录</td></tr>
            </tbody>
          </table>
        </div>
      </div>

      <div class="panel studio-card" data-card="events">
        <div class="panel-hd" style="flex-wrap: wrap; row-gap: 6px">
          <span class="panel-title">实时事件</span>
          <div class="right" style="flex-wrap: wrap; gap: 6px">
            <select v-model="eventLevel" class="select" style="width: 92px; padding: 3px 6px; font-size: 11px">
              <option value="">全部级别</option>
              <option value="info">info</option>
              <option value="warn">warn</option>
              <option value="error">error</option>
            </select>
            <select v-model="eventCategory" class="select" style="width: 120px; padding: 3px 6px; font-size: 11px">
              <option value="">全部分类</option>
              <option v-for="category in eventCategories" :key="category" :value="category">{{ category }}</option>
            </select>
            <button class="btn btn-xs" :class="{ 'btn-primary': hideScanEvents }" title="默认隐藏换池扫描噪音" @click="hideScanEvents = !hideScanEvents">
              {{ hideScanEvents ? '隐藏换池' : '显示换池' }}
            </button>
            <span class="tag tag-dim">{{ visibleAppEvents.length }} / {{ app.events.length }}</span>
          </div>
        </div>
        <div class="panel-body"><EventFeed :events="visibleAppEvents" height="260px" /></div>
      </div>
    </div>

    <div class="panel studio-card span2" data-card="orderflow">
      <div class="panel-hd">
        <span class="panel-title">委托流水</span>
        <div class="right">
          <span class="tag tag-dim">最近 {{ orders.length }} 条</span>
          <span class="tag tag-dim" title="挂单回执只有 NEW，成交/撤销由后台每 60s 回查交易所补齐">状态由交易所回查收敛</span>
        </div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 260px">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>标的</th><th>方向</th><th>类型</th><th>数量</th><th>价格</th><th>状态</th></tr>
          </thead>
          <tbody>
            <tr v-for="o in orders" :key="o.id">
              <td class="mono muted">{{ timeStr(o.ts, false) }}</td>
              <td><b>{{ o.symbol }}</b></td>
              <td><span class="tag" :class="o.side === 'BUY' ? 'tag-long' : 'tag-short'">{{ o.side === 'BUY' ? '买' : '卖' }}</span></td>
              <td class="muted">{{ o.order_type }}</td>

              <td class="mono">{{ o.qty || '--' }}</td>
              <td class="mono">{{ o.price ? px(o.price) : '--' }}</td>
              <td>
                <span
                  class="tag"
                  :class="{
                    'tag-long': o.status === 'FILLED',
                    'tag-short': ['CANCELED', 'CANCELLED', 'EXPIRED', 'REJECTED'].includes(o.status),
                    'tag-dim': !['FILLED', 'CANCELED', 'CANCELLED', 'EXPIRED', 'REJECTED'].includes(o.status),
                  }"
                >{{ o.status || '--' }}</span>
              </td>
            </tr>
            <tr v-if="!orders.length"><td colspan="7" class="empty">暂无委托记录</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel studio-card span2" data-card="signals">
      <div class="panel-hd">
        <span class="panel-title">信号审计 · 为什么开/不开仓</span>
        <div class="right"><span class="tag tag-dim">最近 {{ signals.length }} 条</span></div>
      </div>
      <div class="panel-body flush table-scroll" style="max-height: 320px">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>标的</th><th>方向</th><th>分数</th><th>AI 裁决</th><th>最终决策</th><th>说明</th></tr>
          </thead>
          <tbody>
            <tr v-for="s in signals" :key="s.id">
              <td class="mono muted">{{ timeStr(s.ts, false) }}</td>
              <td>{{ s.symbol }}</td>
              <td>
                <span class="tag" :class="s.direction === 'long' ? 'tag-long' : s.direction === 'short' ? 'tag-short' : 'tag-dim'">
                  {{ displayDirection(s).text }}
                </span>
              </td>
              <td class="mono">{{ displayScore(s).text }}</td>
              <td>
                <span v-if="s.ai_action" class="tag tag-ai">{{ s.ai_action }}</span>
                <span v-else class="muted">-</span>
              </td>
              <td>
                <span class="tag" :class="s.decision === 'opened' ? 'tag-long' : s.decision === 'rejected' ? 'tag-warn' : 'tag-dim'">
                  {{ s.decision }}
                </span>
              </td>
              <td class="muted ellipsis" style="max-width: 420px">{{ s.reject_reason || s.ai_reason || '—' }}</td>
            </tr>
            <tr v-if="!signals.length"><td colspan="7" class="empty">暂无信号, 引擎启动后每轮扫描会在此留痕</td></tr>
          </tbody>
        </table>
      </div>
    </div>
    </div>

    <template v-if="selectedPosition">
      <div class="studio-mask" @click="closeDrawer" />
      <aside class="studio-drawer" role="dialog" aria-modal="true" aria-label="持仓详情">
        <div class="studio-drawer-head">
          <h3>{{ selectedPosition.symbol }}</h3>
          <button class="btn btn-xs btn-ghost" type="button" @click="closeDrawer">关闭</button>
        </div>
        <p class="studio-drawer-sub">
          {{ selectedPosition.side === 'long' ? 'LONG' : 'SHORT' }} · {{ selectedPosition.leverage }}× ·
          {{ selectedPosition.protection_status }}
        </p>
        <div class="studio-kv"><span>入场价</span><b>{{ px(selectedPosition.entry_price) }}</b></div>
        <div class="studio-kv"><span>标记价</span><b>{{ px(selectedPosition.mark_price) }}</b></div>
        <div class="studio-kv"><span>数量</span><b>{{ selectedPosition.qty }}</b></div>
        <div class="studio-kv"><span>止损 / 止盈</span><b>{{ px(selectedPosition.sl_price) }} / {{ px(selectedPosition.tp_price) }}</b></div>
        <div class="studio-kv">
          <span>交易所保护价</span>
          <b>
            {{ selectedPosition.exchange_sl_price > 0 ? px(selectedPosition.exchange_sl_price) : '--' }} /
            {{ selectedPosition.exchange_tp_price > 0 ? px(selectedPosition.exchange_tp_price) : '--' }}
          </b>
        </div>
        <div class="studio-kv">
          <span>浮盈亏 (ROI)</span>
          <b :class="numClass(selectedPosition.unrealized)">
            {{ usdt(selectedPosition.unrealized, 4) }} ({{ (selectedPosition.roi_pct ?? 0).toFixed(1) }}%)
          </b>
        </div>
        <div class="studio-kv">
          <span>持仓时长</span>
          <b>{{ duration((Date.now() / 1000) - selectedPosition.opened_at) }}</b>
        </div>
        <div class="studio-drawer-actions">
          <button class="btn btn-xs btn-danger" type="button" @click="closeSelected">平仓</button>
          <router-link class="btn btn-xs" to="/admin/trading/signals">查看信号</router-link>
        </div>
        <p class="studio-drawer-note">行内下钻，不跳页；字段与持仓表同源。移动端自动变为全屏抽屉。</p>
      </aside>
    </template>
  </div>
</template>
<style scoped>
.engine-status-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
  gap: 10px 16px;
  padding: 10px 12px;
  border: 1px solid var(--line-soft);
  border-radius: 10px;
  background: color-mix(in srgb, var(--panel-2) 42%, transparent);
}
.metric-group-title {
  display: flex;
  align-items: center;
  gap: 8px;
  padding-top: 2px;
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.04em;
  color: var(--text-dim);
}
.metric-group-title::before {
  content: '';
  width: 3px;
  height: 12px;
  border-radius: 2px;
  background: var(--accent);
}
/* 救援/对冲子腿：缩进挂在主仓下面，像子菜单一样展开。 */
.position-leg-row {
  background: color-mix(in srgb, var(--panel-2) 35%, transparent);
}
.pos-row.position-leg-row {
  padding-left: 26px;
}
.pos-leg-line {
  padding: 4px 12px 4px 38px;
  font-size: 10.5px;
  color: var(--muted);
}
.leg-branch {
  margin-right: 6px;
  color: var(--muted);
  font-family: var(--mono);
}
.leg-tag {
  margin-left: 6px;
  font-size: 10px;
}
</style>
