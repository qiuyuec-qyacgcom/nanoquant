<script setup lang="ts">
/**
 * 信号模型：版本管理 + 模型进程运行态 + 事件流水。
 * ------------------------------------------------------------------
 * 统一模型的「身份」是 版本 + 权重文件 + 证据分支 + 声明式插件，
 * 因此版本行会展示权重引用、是否统一路径、插件与权重校验状态；
 * 轨迹与交易计划在「模型推理」页，进化与权重历史在「模型进化」页。
 */
import { computed, onMounted, ref } from 'vue'
import { getToken, http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { fmt, timeStr } from '../utils/format'

interface ModelMetrics {
  last_evaluate_at?: number
  last_latency_ms?: number
  last_signal_count?: number
  last_available?: boolean
  last_reason?: string
  model_pid?: number
  lifetime_evaluations?: number
  lifetime_failures?: number
}

interface ModelIdentity {
  sdk_version: string | null
  role: string | null
  description: string | null
  weights: { file: string; sha256: string; format: string } | null
  weights_present: boolean
  weights_verified: boolean | null
  unified_path: boolean
  plugins: boolean
  binary_present: boolean
  is_builtin: boolean
}

interface VersionRow {
  id: number
  model_name: string
  version: string
  status: string
  source_sha256: string
  source_path: string
  binary_path: string
  created_at: number
  activated_at: number | null
  retired_at: number | null
  rollback_reason: string | null
  trigger: string
  build_log: string
  is_active: boolean
  is_previous: boolean
  deletable: boolean
  identity: ModelIdentity
  metrics?: ModelMetrics | null
  parameters?: Record<string, number>
}

interface Status {
  model_name: string
  active: VersionRow | null
  previous_version_id: number | null
  models_root: string
  upload_limit_bytes: number
  mode: string
  market: { enabled: boolean; base_url: string | null; backup_urls: string[] }
  failures: number
  family_gate: { retired: boolean; verdict: string | null; marker: string; blocks: string | null }
}

interface StatRow {
  model_version: string
  closed_positions: number
  net_pnl: number
  wins: number
  losses: number
  win_rate: number
}

interface RuntimePayload {
  mode: string
  state: {
    as_of: number
    model_version: string
    available: boolean
    reason: string
    signals: unknown[]
  } | null
  metrics: ModelMetrics | null
}

interface EventRow {
  id: number
  ts: number
  level: string
  message: string
  payload: unknown
}

const versions = ref<VersionRow[]>([])
const status = ref<Status | null>(null)
const stats = ref<StatRow[]>([])
const runtime = ref<RuntimePayload | null>(null)
const events = ref<EventRow[]>([])
const loading = ref(false)
const busy = ref('')
const error = ref('')
const notice = ref('')
const versionInput = ref('')
const fileInput = ref<HTMLInputElement | null>(null)
const openLog = ref<Record<number, boolean>>({})

const candidates = computed(() => versions.value.filter((item) => item.status === 'candidate').length)
const activeVersion = computed(
  () => status.value?.active || versions.value.find((item) => item.is_active) || null,
)
const uploadLimitMb = computed(() => Math.round((status.value?.upload_limit_bytes || 0) / 1024 / 1024))
const modelState = computed(() => runtime.value?.state || null)
const modelAvailable = computed(() => Boolean(modelState.value?.available))
/**
 * 模型进程状态分三档：未评估 / 不可用 / 存活但没出信号。
 * 「进程活着」不等于「模型在参与决策」，第三档必须单独点出来。
 */
const modelStatus = computed(() => {
  if (!modelState.value) return { text: '未评估', cls: 'warn' }
  if (!modelAvailable.value) return { text: '不可用', cls: 'down' }
  const signals = modelState.value?.signals?.length ?? 0
  if (signals === 0) return { text: '存活但无信号', cls: 'warn' }
  return { text: '可用', cls: 'up' }
})
/** 进程存活却一轮信号都没有：模型事实上没参与决策，需要显式提示。 */
const modelSilent = computed(
  () => modelAvailable.value && (modelState.value?.signals?.length ?? 0) === 0
)
/** active 版本的权重状态文案；没有 active 版本时给「未激活」。 */
const activeWeightsText = computed(() => {
  const row = activeVersion.value
  if (!row) return '未激活'
  const identity = row.identity
  if (!identity?.weights) return '无权重'
  if (!identity.weights_present) return '权重缺失'
  if (identity.weights_verified === false) return '校验失败'
  return '校验通过'
})
const activeIdentity = computed(() => activeVersion.value?.identity || null)

const statByVersion = computed(() => {
  const map = new Map<string, StatRow>()
  for (const row of stats.value) map.set(row.model_version, row)
  return map
})

function statsOf(row: VersionRow): StatRow | null {
  return statByVersion.value.get(`${row.model_name}-${row.version}`) || null
}

function pnlClass(value: number): string {
  if (value > 0) return 'up'
  if (value < 0) return 'down'
  return ''
}

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [list, current, board, model, eventRows] = await Promise.all([
      http.get<{ versions: VersionRow[] }>('/signal-model/versions'),
      http.get<Status>('/signal-model/status'),
      http.get<{ versions: StatRow[] }>('/signal-model/stats').catch(() => ({ versions: [] })),
      http.get<RuntimePayload>('/signal-model/runtime').catch(() => null),
      http.get<{ items: EventRow[] }>('/signal-model/events?limit=50').catch(() => ({ items: [] })),
    ])
    versions.value = list.versions || []
    status.value = current
    stats.value = board.versions || []
    runtime.value = model
    events.value = eventRows.items || []
    error.value = ''
  } catch (err: any) {
    if (!silent) error.value = err?.message || '加载信号模型失败'
  } finally {
    if (!silent) loading.value = false
  }
}

function tagClass(row: VersionRow) {
  if (row.is_active || row.status === 'active') return 'tag tag-long'
  if (row.is_previous) return 'tag tag-ai'
  if (row.status === 'candidate') return 'tag tag-dim'
  if (row.status === 'failed') return 'tag tag-warn'
  return 'tag tag-dim'
}

function statusText(row: VersionRow) {
  if (row.is_active || row.status === 'active') return 'active'
  if (row.is_previous) return 'previous'
  return row.status
}

function identityTags(row: VersionRow): { text: string; cls: string }[] {
  const identity = row.identity
  const tags: { text: string; cls: string }[] = []
  if (!identity) return tags
  tags.push(
    identity.unified_path
      ? { text: '统一路径', cls: 'tag-long' }
      : { text: '旧序列路径', cls: 'tag-dim' },
  )
  if (identity.plugins) tags.push({ text: '声明式插件', cls: 'tag-blue' })
  if (identity.is_builtin) tags.push({ text: '内置基底', cls: 'tag-dim' })
  return tags
}

function weightsTag(row: VersionRow): { text: string; cls: string } {
  const identity = row.identity
  if (!identity?.weights) return { text: '无权重', cls: 'tag-warn' }
  if (!identity.weights_present) return { text: '权重缺失', cls: 'tag-warn' }
  if (identity.weights_verified === false) return { text: '校验失败', cls: 'tag-warn' }
  return { text: '校验通过', cls: 'tag-long' }
}

function toggleLog(id: number) {
  openLog.value = { ...openLog.value, [id]: !openLog.value[id] }
}

async function activate(row: VersionRow) {
  if (!confirm(`确认激活模型 ${row.model_name} ${row.version}？旧 active 将自动退役。`)) return
  busy.value = `activate-${row.id}`
  try {
    await http.post(`/signal-model/versions/${row.id}/activate`, { trigger: 'manual' })
    notice.value = `已激活 ${row.version}`
    await load(true)
  } catch (err: any) {
    error.value = err?.message || '激活失败'
  } finally {
    busy.value = ''
  }
}

async function rollback(row: VersionRow) {
  if (!confirm(`确认回滚到上一版本？当前 ${row.version} 将退役。`)) return
  busy.value = `rollback-${row.id}`
  try {
    await http.post(`/signal-model/versions/${row.id}/rollback`, {
      trigger: 'manual',
      reason: '管理员手动回滚',
    })
    notice.value = '已回滚到上一版本'
    await load(true)
  } catch (err: any) {
    error.value = err?.message || '回滚失败'
  } finally {
    busy.value = ''
  }
}

async function buildModel(row: VersionRow) {
  if (!confirm(`确认构建 ${row.version}？构建成功后会自动激活。`)) return
  busy.value = `build-${row.id}`
  notice.value = '构建中，请勿关闭页面…'
  try {
    const result = await http.post<any>(`/signal-model/versions/${row.id}/build`, {}, 900_000)
    if (result?.success === false) {
      error.value = `构建失败：${String(result.log || '').slice(-400)}`
    } else {
      notice.value = `构建并激活成功：${row.version}`
    }
    await load(true)
  } catch (err: any) {
    error.value = err?.message || '构建失败'
  } finally {
    busy.value = ''
  }
}

async function exportSource(row: VersionRow) {
  busy.value = `export-${row.id}`
  try {
    const res = await fetch(`/api/v1/signal-model/versions/${row.id}/export`, {
      headers: { Authorization: `Bearer ${getToken()}` },
    })
    if (!res.ok) {
      const text = await res.text()
      throw new Error(text.slice(0, 200) || `导出失败（${res.status}）`)
    }
    const blob = await res.blob()
    const url = URL.createObjectURL(blob)
    const anchor = document.createElement('a')
    anchor.href = url
    anchor.download = `${row.model_name}-${row.version}-source.tar.gz`
    anchor.click()
    URL.revokeObjectURL(url)
    notice.value = `已导出 ${row.version}`
  } catch (err: any) {
    error.value = err?.message || '导出失败'
  } finally {
    busy.value = ''
  }
}

async function deleteModel(row: VersionRow) {
  if (!confirm(`确认删除模型 ${row.version}？源码与二进制将一并删除，不可恢复。`)) return
  busy.value = `delete-${row.id}`
  try {
    await http.del(`/signal-model/versions/${row.id}`)
    notice.value = `已删除 ${row.version}`
    await load(true)
  } catch (err: any) {
    error.value = err?.message || '删除失败'
  } finally {
    busy.value = ''
  }
}

async function uploadSource() {
  const file = fileInput.value?.files?.[0]
  if (!file) {
    error.value = '请选择 source.tar.gz'
    return
  }
  const version = versionInput.value.trim()
  if (!/^[0-9A-Za-z._-]+$/.test(version) || version.includes('..')) {
    error.value = '版本号只能包含字母、数字、点、下划线与短横线'
    return
  }
  busy.value = 'upload'
  try {
    const res = await fetch(
      `/api/v1/signal-model/upload?model_name=nq-qxqy&version=${encodeURIComponent(version)}`,
      {
        method: 'POST',
        headers: {
          Authorization: `Bearer ${getToken()}`,
          'Content-Type': 'application/gzip',
        },
        body: file,
      },
    )
    const text = await res.text()
    if (!res.ok) throw new Error(text.slice(0, 300) || `上传失败（${res.status}）`)
    notice.value = `已上传候选 ${version}，请在列表中点「构建」`
    versionInput.value = ''
    if (fileInput.value) fileInput.value.value = ''
    await load(true)
  } catch (err: any) {
    error.value = err?.message || '上传失败'
  } finally {
    busy.value = ''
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
          <span class="panel-title" style="font-size: 14px">模型管理</span>
          <span class="tag tag-dim">版本与运行态</span>
          <span v-if="activeVersion" class="tag tag-long">
            active {{ activeVersion.version }}
            <template v-if="activeVersion.activated_at"> · {{ timeStr(activeVersion.activated_at, false) }}</template>
          </span>
          <span v-if="status?.mode" class="tag tag-dim">{{ status.mode === 'live' ? '实盘' : '模拟盘' }}</span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">每 30s 静默刷新 · 操作需确认</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          模型以独立进程运行：上传源码包 → 隔离构建 → 契约测试通过后自动激活；连续 3 次运行失败自动回滚上一版本。
          激活只改变模型版本，不改变全局杠杆、保证金、仓位数与日亏熔断。
          推理轨迹与交易计划见「模型推理」，进化与权重历史见「模型进化」。
        </div>
        <div v-if="notice" class="hint" style="margin-top: 6px; color: var(--up)">{{ notice }}</div>
        <div v-if="error" class="hint" style="margin-top: 6px; color: var(--warn)">{{ error }}</div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">active 版本</div>
        <div class="kpi-value mono">{{ activeVersion?.version || '—' }}</div>
        <div class="kpi-foot">{{ activeVersion?.model_name || 'nq-qxqy' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">候选版本</div>
        <div class="kpi-value">{{ candidates }}</div>
        <div class="kpi-foot">等待构建/契约测试</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">连续失败</div>
        <div class="kpi-value" :class="(status?.failures || 0) > 0 ? 'down' : ''">{{ status?.failures ?? 0 }}</div>
        <div class="kpi-foot">满 3 次自动回滚上一版本</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">模型进程</div>
        <div class="kpi-value" :class="modelStatus.cls">{{ modelStatus.text }}</div>
        <div class="kpi-foot">PID {{ runtime?.metrics?.model_pid ?? '—' }} · {{ status?.mode === 'live' ? '实盘' : '模拟盘' }}</div>
      </div>
    </div>

    <div v-if="modelSilent" class="panel">
      <div class="panel-body">
        <div class="note warn">
          <b>模型进程活着，但本轮没有产出任何方向信号。</b>
          累计评估 {{ runtime?.metrics?.lifetime_evaluations ?? 0 }} 次、失败 {{ runtime?.metrics?.lifetime_failures ?? 0 }} 次、
          本轮信号 {{ modelState?.signals?.length ?? 0 }} 个{{ modelState?.signals?.length ? '' : '，权重状态：' + activeWeightsText }}。
          零信号不一定是故障：统一模型的概率阈值或共识 / 时机 / 盈亏比自检可能全部弃权，也可能当前权重仍走旧序列路径。
          请先核对上方的权重与路径状态，再到「信号审计」页查看本轮拒因；证据与注意力轨迹见「模型推理」页。
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">运行态</span></div>
      <div class="panel-body">
        <div class="grid" style="grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); gap: 12px">
          <div class="sub-panel">
            <div class="sub-title">模型进程</div>
            <div class="stack" style="gap: 6px">
              <div class="kv"><span class="muted">最近评估</span><span class="mono">{{ modelState?.as_of ? timeStr(Math.floor(modelState.as_of / 1000), false) : '—' }}</span></div>
              <div class="kv"><span class="muted">延迟</span><span class="mono">{{ runtime?.metrics?.last_latency_ms ?? '—' }} ms</span></div>
              <div class="kv"><span class="muted">本轮信号</span><span class="mono">{{ modelState?.signals?.length ?? 0 }}</span></div>
              <div class="kv"><span class="muted">累计评估 / 失败</span><span class="mono">{{ runtime?.metrics?.lifetime_evaluations ?? 0 }} / {{ runtime?.metrics?.lifetime_failures ?? 0 }}</span></div>
              <div v-if="modelState && !modelState.available" class="hint" style="color: var(--warn)">
                不可用原因：{{ modelState.reason || '未知' }}
              </div>
            </div>
          </div>

          <div class="sub-panel">
            <div class="sub-title">权重与插件（active）</div>
            <div class="stack" style="gap: 6px">
              <div class="kv"><span class="muted">权重文件</span><span class="mono">{{ activeIdentity?.weights?.file || '—' }}</span></div>
              <div class="kv"><span class="muted">格式</span><span class="mono">{{ activeIdentity?.weights?.format || '—' }}</span></div>
              <div class="kv">
                <span class="muted">校验</span>
                <span>
                  <span v-if="activeIdentity" class="tag" :class="weightsTag(activeVersion!).cls">{{ weightsTag(activeVersion!).text }}</span>
                  <span v-else class="muted">—</span>
                </span>
              </div>
              <div class="kv"><span class="muted">路径</span><span>{{ activeIdentity?.unified_path ? '统一路径（含证据分支）' : '旧序列路径' }}</span></div>
              <div class="kv"><span class="muted">声明式插件</span><span>{{ activeIdentity?.plugins ? '已装载 plugins.json' : '未启用' }}</span></div>
              <div class="kv"><span class="muted">SDK 契约</span><span class="mono">{{ activeIdentity?.sdk_version || '—' }}</span></div>
            </div>
          </div>

          <div class="sub-panel">
            <div class="sub-title">联网市场状态与退役闸门</div>
            <div class="stack" style="gap: 6px">
              <div class="kv"><span class="muted">联网</span><span>{{ status?.market?.enabled ? '开启' : '关闭' }}</span></div>
              <div class="kv"><span class="muted">行情地址</span><span class="mono" style="font-size: 10.5px">{{ status?.market?.base_url || '—' }}</span></div>
              <div class="kv"><span class="muted">备用地址</span><span class="mono" style="font-size: 10.5px">{{ status?.market?.backup_urls?.length ? status.market.backup_urls.join('，') : '无' }}</span></div>
              <div class="kv">
                <span class="muted">退役闸门</span>
                <span>
                  <span class="tag" :class="status?.family_gate?.retired ? 'tag-warn' : 'tag-dim'">
                    {{ status?.family_gate?.retired ? `已退役（${status.family_gate.verdict || '未注明'}）` : '未启用' }}
                  </span>
                </span>
              </div>
              <div v-if="status?.family_gate?.retired" class="hint">{{ status.family_gate.blocks }}</div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">上传新版本</span></div>
      <div class="panel-body" style="padding: 14px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap; align-items: center">
          <input v-model="versionInput" class="input mono" placeholder="版本号，例如 1.0.1" style="width: 180px" />
          <input ref="fileInput" type="file" accept=".gz,application/gzip" />
          <button class="btn" :disabled="busy === 'upload'" @click="uploadSource">
            {{ busy === 'upload' ? '上传中…' : '上传源码包' }}
          </button>
          <span class="muted" style="font-size: 11px">
            tar.gz 内需含 manifest.json；上限 {{ uploadLimitMb }} MB
          </span>
        </div>
        <div class="hint" style="margin-top: 6px">
          上传只带源码与 manifest，<b>不带权重与 plugins.json</b>。统一模型需要版本目录里有与
          <code>manifest.weights.sha256</code> 匹配的权重文件，否则运行时校验失败、模型不可用；
          内置 1.0.0 由 <code>scripts/install.sh</code> 部署权重。
        </div>
        <div class="hint" style="margin-top: 4px">
          模型目录：<span class="mono">{{ status?.models_root || '—' }}</span>
        </div>
      </div>
    </div>

    <div v-if="loading" class="empty" style="padding: 40px">加载中…</div>
    <div v-else-if="!versions.length" class="empty" style="padding: 32px; line-height: 1.9">
      暂无模型版本。VPS 更新后请先运行 <code>sudo bash scripts/install.sh</code> 重建内置 1.0.0；
      或上传 source.tar.gz 后点「构建」再「激活」。
    </div>

    <div v-else class="panel">
      <div class="panel-hd">
        <span class="panel-title">版本列表</span>
        <span class="muted" style="font-size: 11px">{{ versions.length }} 个版本</span>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table version-table">
          <thead>
            <tr>
              <th style="width: 170px">版本 / 身份</th>
              <th style="width: 90px">状态</th>
              <th style="width: 120px">权重</th>
              <th style="width: 110px">已平仓表现</th>
              <th style="width: 150px">时间</th>
              <th style="width: 150px">运行指标</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in versions" :key="row.id">
              <td>
                <div class="mono">{{ row.model_name }} {{ row.version }}</div>
                <div class="row" style="gap: 4px; flex-wrap: wrap; margin-top: 4px">
                  <span v-for="tag in identityTags(row)" :key="tag.text" class="tag" :class="tag.cls">{{ tag.text }}</span>
                </div>
                <div class="muted" style="font-size: 10px; margin-top: 2px">#{{ row.id }} · {{ row.trigger }}</div>
              </td>
              <td><span :class="tagClass(row)">{{ statusText(row) }}</span></td>
              <td>
                <span class="tag" :class="weightsTag(row).cls">{{ weightsTag(row).text }}</span>
                <div class="mono muted" style="font-size: 10px; margin-top: 2px">
                  {{ row.identity?.weights?.file || '—' }}
                </div>
              </td>
              <td>
                <template v-if="statsOf(row)">
                  <div class="mono" :class="pnlClass(statsOf(row)!.net_pnl)">{{ fmt(statsOf(row)!.net_pnl, 2) }}</div>
                  <div class="muted" style="font-size: 10px">
                    {{ statsOf(row)!.closed_positions }} 笔 · 胜率 {{ (statsOf(row)!.win_rate * 100).toFixed(0) }}%
                  </div>
                </template>
                <span v-else class="muted">—</span>
              </td>
              <td class="muted" style="font-size: 11px">
                <div>创建 {{ timeStr(row.created_at, false) }}</div>
                <div v-if="row.activated_at">激活 {{ timeStr(row.activated_at, false) }}</div>
                <div v-if="row.retired_at">退役 {{ timeStr(row.retired_at, false) }}</div>
              </td>
              <td class="muted" style="font-size: 11px">
                <template v-if="row.metrics">
                  <div>
                    评估 {{ row.metrics.lifetime_evaluations ?? 0 }} / 失败
                    {{ row.metrics.lifetime_failures ?? 0 }}
                  </div>
                  <div>
                    延迟 {{ row.metrics.last_latency_ms ?? 0 }}ms · 信号
                    {{ row.metrics.last_signal_count ?? 0 }}
                  </div>
                  <div v-if="row.metrics.last_available === false" style="color: var(--warn)">
                    最近失败：{{ row.metrics.last_reason || '未知原因' }}
                  </div>
                </template>
                <div v-if="row.parameters && Object.keys(row.parameters).length">
                  阈值 {{ row.parameters.entry_threshold ?? '—' }} · 止损
                  {{ row.parameters.stop_atr_multiple ?? '—' }}x
                </div>
                <div v-else-if="row.identity?.unified_path" class="muted">参数在权重文件内</div>
                <span v-if="!row.metrics && !row.parameters && !row.identity?.unified_path">—</span>
              </td>
              <td>
                <div class="row" style="gap: 6px; flex-wrap: wrap">
                  <button
                    v-if="row.status === 'candidate'"
                    class="btn btn-primary"
                    :disabled="!!busy"
                    @click="buildModel(row)"
                  >
                    {{ busy === `build-${row.id}` ? '构建中…' : '构建' }}
                  </button>
                  <button
                    v-if="row.status === 'candidate'"
                    class="btn"
                    :disabled="!!busy"
                    @click="activate(row)"
                  >
                    激活
                  </button>
                  <button
                    v-if="row.is_active"
                    class="btn"
                    :disabled="!!busy"
                    @click="rollback(row)"
                  >
                    回滚
                  </button>
                  <button class="btn" :disabled="!!busy" @click="exportSource(row)">导出</button>
                  <button
                    v-if="row.build_log"
                    class="btn"
                    :disabled="!!busy"
                    @click="toggleLog(row.id)"
                  >
                    {{ openLog[row.id] ? '收起日志' : '构建日志' }}
                  </button>
                  <button
                    v-if="row.deletable"
                    class="btn"
                    :disabled="!!busy"
                    @click="deleteModel(row)"
                  >
                    {{ busy === `delete-${row.id}` ? '删除中…' : '删除' }}
                  </button>
                </div>
                <div v-if="row.rollback_reason" class="hint" style="font-size: 10px; margin-top: 4px">
                  {{ row.rollback_reason }}
                </div>
                <pre v-if="openLog[row.id]" class="build-log">{{ row.build_log }}</pre>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">模型事件</span>
        <span class="muted" style="font-size: 11px">上传 / 构建 / 契约 / 权重替换 / 自动回滚 · 最近 {{ events.length }} 条</span>
      </div>
      <div class="panel-body flush table-scroll">
        <div v-if="!events.length" class="empty" style="padding: 24px">暂无模型事件</div>
        <table v-else class="table">
          <thead>
            <tr>
              <th style="width: 140px">时间</th>
              <th style="width: 70px">级别</th>
              <th>事件</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in events" :key="row.id">
              <td class="mono muted">{{ timeStr(row.ts, false) }}</td>
              <td>
                <span class="tag" :class="row.level === 'error' ? 'tag-warn' : row.level === 'warn' ? 'tag-ai' : 'tag-dim'">
                  {{ row.level }}
                </span>
              </td>
              <td class="muted" style="font-size: 11px; white-space: normal">{{ row.message }}</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>

<style scoped>
.version-table {
  min-width: 1180px;
}
.kpi-value.warn {
  color: var(--warn);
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
.build-log {
  margin-top: 6px;
  max-width: 520px;
  max-height: 220px;
  overflow: auto;
  padding: 8px;
  border-radius: var(--r-sm);
  background: var(--surface-input);
  color: var(--muted);
  font-size: 10px;
  line-height: 1.5;
  white-space: pre-wrap;
  word-break: break-all;
}
</style>
