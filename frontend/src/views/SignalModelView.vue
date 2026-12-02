<script setup lang="ts">
/**
 * 信号模型版本管理：列表、上传、构建、激活、回滚、导出与状态。
 * 权限沿用后台登录鉴权；构建耗时较长，按钮期间禁用并展示后端日志。
 */
import { computed, onMounted, ref } from 'vue'
import { useRoute } from 'vue-router'
import { getToken, http } from '../api/client'
import { useSilentRefresh } from '../composables/silentRefresh'
import { timeStr } from '../utils/format'

interface ModelMetrics {
  last_evaluate_at?: number
  last_latency_ms?: number
  last_signal_count?: number
  last_available?: boolean
  last_reason?: string
  lifetime_evaluations?: number
  lifetime_failures?: number
}

interface VersionRow {
  id: number
  model_name: string
  role?: string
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
  is_active: boolean
  is_previous: boolean
  metrics?: ModelMetrics | null
  parameters?: Record<string, number>
}

interface Status {
  model_name: string
  role?: string
  active: VersionRow | null
  previous_version_id: number | null
  models_root: string
  upload_limit_bytes: number
}

const versions = ref<VersionRow[]>([])
const status = ref<Status | null>(null)
const loading = ref(false)
const busy = ref('')
const error = ref('')
const notice = ref('')
const versionInput = ref('')
const fileInput = ref<HTMLInputElement | null>(null)
const route = useRoute()
const ROLES = [
  { value: 'signal_generation', label: '信号生成' },
  { value: 'ai_review', label: 'AI 复核' },
  { value: 'risk_judgement', label: '风险判断' },
  { value: 'execution_optimization', label: '执行优化' },
]
const wantedRole = String(route.query.role || '')
const role = ref(ROLES.some((item) => item.value === wantedRole) ? wantedRole : 'signal_generation')

const candidates = computed(() => versions.value.filter((item) => item.status === 'candidate').length)
const activeVersion = computed(() => status.value?.active || versions.value.find((item) => item.is_active) || null)
const uploadLimitMb = computed(() => Math.round((status.value?.upload_limit_bytes || 0) / 1024 / 1024))

async function load(silent = false) {
  if (!silent) loading.value = true
  try {
    const [list, current] = await Promise.all([
      http.get<{ versions: VersionRow[] }>(`/signal-model/versions?role=${role.value}`),
      http.get<Status>(`/signal-model/status?role=${role.value}`),
    ])
    versions.value = list.versions || []
    status.value = current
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
          <span class="tag tag-dim">{{ ROLES.find((item) => item.value === role)?.label || role }}</span>
          <select v-model="role" class="input" style="width: 130px; padding: 4px 8px" @change="load()">
            <option v-for="item in ROLES" :key="item.value" :value="item.value">{{ item.label }}</option>
          </select>
          <span v-if="activeVersion" class="tag tag-long">
            active {{ activeVersion.version }}
            <template v-if="activeVersion.activated_at"> · {{ timeStr(activeVersion.activated_at, false) }}</template>
          </span>
          <div class="spacer" />
          <span class="muted" style="font-size: 11px">每 30s 静默刷新 · 操作需确认</span>
        </div>
        <div class="hint" style="margin-top: 8px">
          模型以独立进程运行：上传源码包 → 隔离构建 → 契约测试通过后自动激活；连续 3 次运行失败自动回滚上一版本。
          激活只改变模型版本，不改变全局杠杆、保证金、仓位数与日亏熔断。
        </div>
        <div v-if="notice" class="hint" style="margin-top: 6px; color: var(--long)">{{ notice }}</div>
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
        <div class="kpi-label">上一版本</div>
        <div class="kpi-value mono">{{ status?.previous_version_id ?? '—' }}</div>
        <div class="kpi-foot">异常时自动回滚目标</div>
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
              <th style="width: 160px">版本</th>
              <th style="width: 90px">状态</th>
              <th style="width: 120px">SHA256</th>
              <th style="width: 100px">触发</th>
              <th style="width: 150px">时间</th>
              <th style="width: 150px">运行指标</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in versions" :key="row.id">
              <td>
                <div class="mono">{{ row.model_name }} {{ row.version }}</div>
                <div class="muted" style="font-size: 10px">#{{ row.id }}</div>
              </td>
              <td><span :class="tagClass(row)">{{ statusText(row) }}</span></td>
              <td class="mono muted" style="font-size: 10px">{{ row.source_sha256.slice(0, 12) }}…</td>
              <td class="mono muted">{{ row.trigger }}</td>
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
                <div v-if="row.parameters">
                  阈值 {{ row.parameters.entry_threshold ?? '—' }} · 止损
                  {{ row.parameters.stop_atr_multiple ?? '—' }}x
                </div>
                <span v-if="!row.metrics && !row.parameters">—</span>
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
                    v-if="!row.is_active && !row.is_previous && row.version !== '1.0.0'"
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
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
<style scoped>
.version-table {
  min-width: 1040px;
}
</style>