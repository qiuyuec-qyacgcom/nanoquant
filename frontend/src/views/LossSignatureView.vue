<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { http } from '../api/client'
import { freshnessInfo } from '../utils/freshness'
import { timeStr } from '../utils/format'
import {
  activeEvidenceWarning,
  agreementText,
  evidenceOf,
  hitRankItems,
  scopeText,
} from '../utils/lossSignature'

interface Signature {
  id: number
  code: string
  name: string
  category: string
  feature_key: string
  operator: string
  threshold: number
  unit: string
  description: string
  evidence: any
  status: string
  enabled: boolean
  version: number
  source: string
  scope_side?: string
  scope_regime?: string
  scope_symbol?: string
  scope_timeframe?: string
  hits_7d: number
  shadow: { samples: number; losses: number; loss_rate_pct: number }
}

interface Candidate {
  id: number
  ts: number
  code: string
  name: string
  feature_key: string
  operator: string
  threshold: number
  sample_n: number
  loss_rate: number | null
  match_n?: number
  match_loss_rate?: number | null
  control_n?: number
  control_loss_rate?: number | null
  lift_pp?: number | null
  status: string
  note: string
}

const signatures = ref<Signature[]>([])
const candidates = ref<Candidate[]>([])
const watching = ref<Candidate[]>([])
const observations = ref<any[]>([])
const observationStats = ref<any>(null)
const hits = ref<any[]>([])
const hitsStats = ref<any[]>([])

const pending = ref(0)
const watchingCount = ref(0)
const minEvidence = ref(3)
const showWatching = ref(false)
const loading = ref(false)
const error = ref('')

const enabledCount = computed(() => signatures.value.filter((item) => item.enabled && item.status === 'active').length)
const staleCount = computed(() => signatures.value.filter((item) => evidenceOf(item).stale).length)
const activeEvidenceWarnings = computed(() => activeEvidenceWarning(signatures.value))
const hitRankings = computed(() => hitRankItems(hitsStats.value))
const obsFreshness = computed(() => freshnessInfo(Number(observationStats.value?.latest_ts || 0)))
const obsComparable = computed(() => Number(observationStats.value?.comparable ?? 0))
const obsBothEmpty = computed(() => Number(observationStats.value?.both_empty ?? 0))
const obsSmallSample = computed(() => obsComparable.value > 0 && obsComparable.value < 10)
const obsWindowEmpty = computed(() => {
  const latest = Number(observationStats.value?.latest_ts || 0)
  const inWindow = Number(observationStats.value?.window_latest_ts || 0)
  return latest > 0 && inWindow <= 0
})
const agreementLabel = computed(() => agreementText(observationStats.value))

const STATUS_LABEL: Record<string, string> = {
  active: '生效',
  candidate: '候选',
  stale: '失效提示',
  paused: '已停用',
  retired: '退役',
}

async function load() {
  loading.value = true
  error.value = ''
  try {
    const [lib, cand, watch, obs, hit] = await Promise.all([
      http.get('/loss-signatures'),
      http.get('/loss-signatures/candidates?status=pending'),
      http.get('/loss-signatures/candidates?status=watching'),
      http.get('/loss-signatures/observations?days=7'),
      http.get('/loss-signatures/hits?days=7'),
    ])
    signatures.value = lib.items || []
    candidates.value = cand.items || []
    watching.value = watch.items || []
    pending.value = cand.pending || 0
    watchingCount.value = watch.watching || watching.value.length
    minEvidence.value = cand.min_evidence_n || 3
    observations.value = obs.items || []
    observationStats.value = obs.stats || null
    hits.value = hit.items || []
    hitsStats.value = hit.stats || []

  } catch (err: any) {
    error.value = err?.message || String(err)
  } finally {
    loading.value = false
  }
}

async function toggle(signature: Signature) {
  const nextEnabled = !signature.enabled
  await http.post(`/loss-signatures/${signature.id}/status`, {
    // 关闭开关必须同时退出 active，不能保留“生效”状态；paused 不参与硬门禁。
    status: nextEnabled ? 'active' : 'paused',
    enabled: nextEnabled,
    reason: '库页面启停开关',
  })
  await load()
}

async function removeSignature(signature: Signature) {
  if (!window.confirm(`确定删除 ${signature.code}？删除后该特征不再参与门禁，历史命中记录保留。`)) return
  await http.del(`/loss-signatures/${signature.id}`)
  await load()
}

async function editThreshold(signature: Signature) {
  const raw = window.prompt(`修改 ${signature.code} 阈值（当前 ${signature.threshold} ${signature.unit}）`, String(signature.threshold))
  if (raw === null || raw.trim() === '') return
  const threshold = Number(raw)
  if (!Number.isFinite(threshold)) {
    window.alert('阈值必须是有限数值')
    return
  }
  const reason = window.prompt('修改理由（必填）') || ''
  if (!reason.trim()) {
    window.alert('修改阈值必须填写理由')
    return
  }
  await http.post(`/loss-signatures/${signature.id}/threshold`, { threshold, reason })
  await load()
}

function promptScope() {
  const scope_side = (window.prompt('方向范围 scope_side：留空=多空都适用；long / short', '') || '').trim()
  const scope_regime = (
    window.prompt('regime 范围：留空=全部；trend / range / chaos / unknown', '') || ''
  ).trim()
  const scope_symbol = (window.prompt('标的范围：留空=全部；例如 BTCUSDT', '') || '').trim().toUpperCase()
  const scope_timeframe = (window.prompt('周期范围：留空=全部；例如 1h / 4h / 15m', '') || '').trim()
  return { scope_side, scope_regime, scope_symbol, scope_timeframe }
}

async function approve(candidate: Candidate) {
  if (candidate.sample_n < minEvidence.value) {
    window.alert(`证据不足：当前 ${candidate.sample_n} 条，至少需要 ${minEvidence.value} 条独立亏损样本`)
    return
  }
  const code = window.prompt('批准后使用的 code（例如 S8）', candidate.code)
  if (!code) return
  const featureKey = window.prompt('特征键 feature_key（候选 features 中的数值键，可任意命名）', candidate.feature_key)
  if (!featureKey) return
  const operator = window.prompt('方向：gt=大于阈值命中，lt=小于阈值命中', candidate.operator || 'gt')
  if (!operator) return
  const raw = window.prompt('阈值', String(candidate.threshold))
  if (raw === null || !Number.isFinite(Number(raw))) {
    window.alert('阈值必须是有限数值')
    return
  }
  await http.post(`/loss-signatures/candidates/${candidate.id}/approve`, {
    code,
    feature_key: featureKey,
    operator,
    threshold: Number(raw),
    reviewer: 'manual',
    note: candidate.note,
    ...promptScope(),
  })
  await load()
}

async function createSignature() {
  const code = window.prompt('新条目 code（唯一，例如 S8）') || ''
  if (!code.trim()) return
  const featureKey = window.prompt('特征键 feature_key（候选 features 中的数值键，可任意命名）') || ''
  if (!featureKey.trim()) return
  const operator = window.prompt('方向：gt=大于阈值命中，lt=小于阈值命中', 'gt') || ''
  if (!operator.trim()) return
  const raw = window.prompt('阈值', '0')
  if (raw === null || !Number.isFinite(Number(raw))) {
    window.alert('阈值必须是有限数值')
    return
  }
  const name = window.prompt('名称（留空则用特征键）', featureKey) || featureKey
  const reason = window.prompt('新增理由（必填）') || ''
  if (!reason.trim()) {
    window.alert('新增条目必须填写理由')
    return
  }
  await http.post('/loss-signatures', {
    code,
    name,
    feature_key: featureKey,
    operator,
    threshold: Number(raw),
    reason,
    ...promptScope(),
  })
  await load()
}

function opText(operator: string) {
  return operator === 'lt' ? '<' : '>'
}

function fmtPct(value: number | null | undefined) {
  return typeof value === 'number' && Number.isFinite(value) ? `${value.toFixed(1)}%` : '—'
}


function fmtLift(value: number | null | undefined) {
  return typeof value === 'number' && Number.isFinite(value)
    ? `${value > 0 ? '+' : ''}${value.toFixed(1)}pp`
    : '—'
}

async function reject(candidate: Candidate) {
  const note = window.prompt('驳回理由', '') || ''
  await http.post(`/loss-signatures/candidates/${candidate.id}/reject`, { reviewer: 'manual', note })
  await load()
}

function statusClass(status: string) {
  if (status === 'active') return 'tag-long'
  if (status === 'stale') return 'tag-short'
  return 'tag-dim'
}

onMounted(load)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-hd">
        <div class="stack" style="gap: 3px">
          <span class="panel-title">败率特征库 · 硬门禁判据</span>
          <span class="hint">
            开仓前引擎读取 status=active 且 enabled=1 的条目，命中任一即拒绝且不调用 AI。
            新增条目必须走候选审核并人工批准；关闭开关会进入“已停用”，不再参与硬门禁；删除后该特征退出硬门禁，历史命中记录保留。阈值修改必须填写理由。
          </span>
        </div>
        <div class="right">
          <span class="tag tag-dim">生效 {{ enabledCount }}</span>
          <span class="tag tag-short">失效提示 {{ staleCount }}</span>
          <span
            v-if="activeEvidenceWarnings.length"
            class="tag tag-warn"
            :title="`正在拦截实盘开仓但影子证据未达门槛：${activeEvidenceWarnings.join('、')}`"
          >生效但证据不足 {{ activeEvidenceWarnings.length }}</span>
          <span class="tag tag-dim">待审 {{ pending }}</span>
          <span class="tag tag-dim">观察中 {{ watchingCount }}</span>
          <button class="btn btn-sm" :disabled="loading" @click="createSignature">新增条目</button>
          <button class="btn btn-sm" :disabled="loading" @click="load">{{ loading ? '刷新中…' : '刷新' }}</button>
        </div>
      </div>
      <div v-if="activeEvidenceWarnings.length" class="panel-body" style="padding-bottom: 0">
        <div class="note warn">
          {{ activeEvidenceWarnings.join('、') }} 处于生效状态并会拦截实盘开仓，但影子证据未达有效性门槛（命中样本不足 20 或对照组不足 50）。证据不足不等于规则无效，是否停用需人工判断。
        </div>
      </div>
      <div v-if="error" class="panel-body"><div class="note down">{{ error }}</div></div>
      <div class="panel-body" style="overflow: auto">
        <table class="table">
          <thead>
            <tr>
              <th>code</th><th>名称</th><th>特征键</th><th>方向</th><th>阈值</th><th>范围</th><th>证据</th><th>7 天命中</th>
              <th>影子回测</th><th>状态</th><th>开关</th><th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in signatures" :key="row.id">
              <td class="mono">{{ row.code }}</td>
              <td>{{ row.name }}</td>
              <td class="mono">{{ row.feature_key }}</td>
              <td class="mono">{{ opText(row.operator) }}</td>
              <td class="mono">{{ row.threshold }} {{ row.unit }}</td>
              <td class="mono">{{ scopeText(row) }}</td>
              <td class="mono">
                <template v-if="evidenceOf(row).n !== null">
                  n={{ evidenceOf(row).n }} · 亏损 {{ fmtPct(evidenceOf(row).loss_rate) }}
                  · 对照 {{ fmtPct(evidenceOf(row).control_loss_rate) }}
                  · 提升 {{ fmtLift(evidenceOf(row).lift_pp) }}
                </template>
                <span v-else class="muted">无影子证据</span>
                <span v-if="evidenceOf(row).stale" class="tag tag-short" style="margin-left: 4px">stale</span>
                <span
                  v-else-if="evidenceOf(row).n !== null && !evidenceOf(row).valid"
                  class="tag tag-warn"
                  style="margin-left: 4px"
                  :title="
                    evidenceOf(row).hasShadow
                      ? '影子样本或对照组不足门槛，证据不参与有效性判断，但规则仍会拦单'
                      : '历史样本证据，尚未经过影子回测验证'
                  "
                >{{ evidenceOf(row).hasShadow ? '证据不足' : '未影子验证' }}</span>
              </td>
              <td class="mono" title="含条目停用前的历史命中；只有生效中的条目会产生新命中">{{ row.hits_7d }}</td>
              <td class="mono">
                <template v-if="row.shadow.samples > 0">{{ row.shadow.samples }} 笔 / 亏 {{ row.shadow.loss_rate_pct.toFixed(1) }}%</template>
                <template v-else>--</template>
              </td>
              <td><span class="tag" :class="statusClass(row.status)">{{ STATUS_LABEL[row.status] || row.status }}</span></td>
              <td>
                <div class="switch" :class="{ on: row.enabled }" @click="toggle(row)" />
              </td>
              <td>
                <button class="btn btn-xs" @click="editThreshold(row)">改阈值</button>
                <button class="btn btn-xs" style="margin-left: 4px" @click="removeSignature(row)">删除</button>
              </td>
            </tr>
            <tr v-if="!signatures.length"><td colspan="12" class="empty">库为空；检查 schema 种子是否写入</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <div class="stack" style="gap: 3px">
          <span class="panel-title">待审新特征</span>
          <span class="hint">只有累计 ≥ {{ minEvidence }} 条独立亏损样本才会进入待审；先看亏率、对照亏率和提升再决定。</span>
        </div>
        <span class="tag tag-dim">{{ pending }} 条</span>
      </div>
      <div class="panel-body" style="overflow: auto">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>候选 code</th><th>特征键</th><th>方向</th><th>阈值</th><th>样本</th><th>亏率</th><th>对照亏率</th><th>提升</th><th>说明</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in candidates" :key="row.id">
              <td class="mono">{{ timeStr(row.ts) }}</td>
              <td class="mono">{{ row.code }}</td>
              <td class="mono">{{ row.feature_key }}</td>
              <td class="mono">{{ opText(row.operator) }}</td>
              <td class="mono">{{ row.threshold }}</td>
              <td class="mono">{{ row.sample_n }}</td>
              <td class="mono">{{ fmtPct(row.match_loss_rate) }}</td>
              <td class="mono">{{ fmtPct(row.control_loss_rate) }}</td>
              <td class="mono" :class="(row.lift_pp ?? 0) > 0 ? 'up' : (row.lift_pp ?? 0) < 0 ? 'down' : ''">{{ fmtLift(row.lift_pp) }}</td>
              <td>{{ row.note }}</td>
              <td>
                <button class="btn btn-xs" :disabled="row.sample_n < minEvidence" @click="approve(row)">批准</button>
                <button class="btn btn-xs" style="margin-left: 4px" @click="reject(row)">驳回</button>
              </td>
            </tr>
            <tr v-if="!candidates.length"><td colspan="11" class="empty">没有达到证据门槛的待审候选</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <div class="stack" style="gap: 3px">
          <span class="panel-title">观察中特征</span>
          <span class="hint">同一笔亏损可能提取多条特征；未达到 {{ minEvidence }} 条独立亏损样本前只观察，不进入待审。</span>
        </div>
        <div class="right">
          <span class="tag tag-dim">{{ watchingCount }} 条</span>
          <button class="btn btn-sm" @click="showWatching = !showWatching">{{ showWatching ? '收起' : '查看' }}</button>
        </div>
      </div>
      <div v-if="showWatching" class="panel-body" style="overflow: auto">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>特征键</th><th>方向</th><th>阈值</th><th>样本</th><th>亏率</th><th>对照亏率</th><th>说明</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in watching" :key="row.id">
              <td class="mono">{{ timeStr(row.ts) }}</td>
              <td class="mono">{{ row.feature_key }}</td>
              <td class="mono">{{ opText(row.operator) }}</td>
              <td class="mono">{{ row.threshold }}</td>
              <td class="mono">{{ row.sample_n }}</td>
              <td class="mono">{{ fmtPct(row.match_loss_rate) }}</td>
              <td class="mono">{{ fmtPct(row.control_loss_rate) }}</td>
              <td>{{ row.note }}</td>
              <td><button class="btn btn-xs" @click="reject(row)">忽略</button></td>
            </tr>
            <tr v-if="!watching.length"><td colspan="9" class="empty">没有观察中的特征</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <div class="stack" style="gap: 3px">
          <span class="panel-title">平仓后归因观察 · 查询近 7 天</span>
          <span class="hint">
            一致率只统计至少一方命中库内判据的观察；引擎与 AI 命中集合完全相同才计为一致，双方都未命中单独计数、不计入一致率。
          </span>
        </div>
        <div class="right" style="flex-wrap: wrap; gap: 6px">
          <span class="tag" :class="obsFreshness.stale ? 'tag-warn' : 'tag-dim'">{{ obsFreshness.text }}</span>
          <span class="tag tag-dim">总观察 {{ observationStats?.total ?? observations.length }}</span>
          <span class="tag" :class="obsComparable > 0 ? 'tag-dim' : 'tag-warn'">AI 一致率 {{ agreementLabel }}</span>
          <span v-if="obsSmallSample" class="tag tag-warn" title="可比样本不足 10 条，一致率仅供参考">样本少</span>
          <span v-if="obsBothEmpty > 0" class="tag tag-dim" title="引擎与 AI 都没命中库内判据，不计入一致率">双方均无命中 {{ obsBothEmpty }}</span>
          <span v-if="obsWindowEmpty" class="tag tag-warn">近 7 天无记录</span>
        </div>
      </div>
      <div class="panel-body" style="overflow: auto">
        <table class="table">
          <thead>
            <tr><th>时间</th><th>标的</th><th>方向</th><th>退出</th><th>ROI%</th><th>引擎命中</th><th>AI 命中</th><th>verdict</th><th>AI 结论</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in observations" :key="row.id">
              <td class="mono">{{ timeStr(row.ts) }}</td>
              <td class="mono">{{ row.symbol }}</td>
              <td :class="row.direction === 'long' ? 'up' : 'down'">{{ row.direction === 'long' ? '多' : '空' }}</td>
              <td class="mono">{{ row.exit_reason }}</td>
              <td class="mono" :class="row.roi_pct >= 0 ? 'up' : 'down'">{{ row.roi_pct.toFixed(2) }}</td>
              <td class="mono">{{ (row.engine_matched || []).join(', ') || '—' }}</td>
              <td class="mono">{{ (row.ai_matched || []).join(', ') || '—' }}</td>
              <td>
                <span class="tag" :class="row.verdict === 'same' ? 'tag-long' : row.verdict === 'new' ? 'tag-dim' : 'tag-short'">{{ row.verdict }}</span>
                <span v-if="row.ai_disagreement" class="tag tag-short" style="margin-left: 4px">不一致</span>
              </td>
              <td style="max-width: 260px; overflow: hidden; text-overflow: ellipsis">{{ row.ai_reason || '—' }}</td>
            </tr>
            <tr v-if="!observations.length"><td colspan="9" class="empty">暂无归因观察</td></tr>
          </tbody>
        </table>
        <div class="hint" style="margin-top: 8px">
          最近 7 天命中流水：{{ hits.length }} 条 · 判据排行（含停用前历史命中）：
          <div class="hits-ranking">
            <span
              v-for="item in hitRankings"
              :key="item.code"
              class="tag"
              :class="item.active ? 'tag-dim' : 'tag-warn'"
              :title="
                item.active
                  ? `${item.code} ${item.name} 当前生效`
                  : `${item.code} ${item.name} 已不在生效状态，此处为近 7 天历史命中，不会再产生新命中`
              "
            >
              <span class="mono">{{ item.code }}</span>
              <span class="mono">{{ item.hits }} 次</span>
              <span v-if="!item.active">{{ item.statusLabel }}（历史）</span>
            </span>
            <span v-if="!hitRankings.length" class="muted">暂无命中</span>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.hits-ranking {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-top: 6px;
}
</style>
