<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { getToken, http } from '../api/client'
import Modal from '../components/Modal.vue'
import { useAppStore } from '../stores/app'
import { timeStr } from '../utils/format'

const app = useAppStore()
const options = ref<any>(null)
const jobs = ref<any[]>([])
const usage = ref<any>(null)
const busy = ref(false)
const name = ref('')
const encrypt = ref(true)
const selectedGroups = ref<string[]>([])
const selectedTables = ref<string[]>([])
const selectedFiles = ref<string[]>([])
const restoreTarget = ref<any>(null)
const restoring = ref(false)

const sizeText = computed(() => {
  const bytes = usage.value?.bytes || 0
  if (bytes > 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(2)} MB`
  return `${(bytes / 1024).toFixed(1)} KB`
})

const GROUP_LABELS: Record<string, string> = {
  engine: '引擎', risk: '风控', strategy: '策略', ai: 'AI', data: '数据源',
  news: '资讯', evolution: '自进化', backup: '备份', security: '安全', system: '系统',
  rl_exec: 'RL 执行',
}

async function load() {
  try {
    const firstLoad = !options.value
    const [opt, job, diag] = await Promise.all([
      http.get('/backup/options'),
      http.get('/backup/jobs'),
      http.get('/system/diagnostics').catch(() => null),
    ])
    options.value = opt
    jobs.value = job.items
    usage.value = {
      ...(job.usage || {}),
      free_bytes: diag?.free_bytes ?? job.usage?.free_bytes ?? 0,
    }
    if (firstLoad) {
      selectedGroups.value = [...opt.settings_groups]
      selectedTables.value = [...opt.default_tables]
    }
  } catch (err: any) {
    app.notify(err.message, 'error')
  }
}

function toggle(list: string[], value: string) {
  const idx = list.indexOf(value)
  if (idx >= 0) list.splice(idx, 1)
  else list.push(value)
}

async function create() {
  busy.value = true
  try {
    const res = await http.post('/backup/create', {
      name: name.value,
      settings_groups: selectedGroups.value,
      tables: selectedTables.value,
      files: selectedFiles.value,
      encrypt: encrypt.value,
    })
    app.notify(`备份完成 (${(res.size / 1024).toFixed(1)} KB)`, 'ok')
    name.value = ''
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    busy.value = false
  }
}

function openRestore(job: any) {
  restoreTarget.value = job
}

async function confirmRestore() {
  const job = restoreTarget.value
  if (!job) return
  restoring.value = true
  try {
    const res = await http.post(`/backup/${job.id}/restore`, { restore_settings: true, restore_tables: true, restore_files: true })
    app.notify(`还原完成: ${Object.keys(res.restored || {}).length} 项`, 'ok')
    restoreTarget.value = null
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  } finally {
    restoring.value = false
  }
}

const restoreManifest = computed(() => restoreTarget.value?.scope?.manifest || null)
const restoreGroups = computed<string[]>(() => restoreManifest.value?.settings_groups || [])
const restoreTables = computed<string[]>(() => restoreManifest.value?.tables || [])
const restoreFiles = computed<string[]>(() => restoreManifest.value?.files || [])
const restoreRowCounts = computed<Record<string, number>>(() => restoreManifest.value?.row_counts || {})

function selectAll(list: string[], values: string[]) {
  list.splice(0, list.length, ...values)
}
function clearList(list: string[]) {
  list.splice(0, list.length)
}

async function remove(job: any) {
  if (!confirm(`删除备份 #${job.id}?`)) return
  try {
    await http.del(`/backup/${job.id}`)
    await load()
  } catch (err: any) {
    app.notify(err.message, 'error')
  }
}

async function download(job: any) {
  try {
    const res = await fetch(`/api/v1/backup/${job.id}/download`, {
      headers: { Authorization: `Bearer ${getToken()}` },
    })
    if (!res.ok) throw new Error(`HTTP ${res.status}`)
    const blob = await res.blob()
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `nanoquant-backup-${job.id}.zip${job.encrypted ? '.enc' : ''}`
    a.click()
    URL.revokeObjectURL(url)
  } catch (err: any) {
    app.notify(`下载失败: ${err.message}`, 'error')
  }
}

const fileInput = ref<HTMLInputElement | null>(null)
const uploading = ref(false)

function pickUpload() {
  fileInput.value?.click()
}

async function onFileChange(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file) return
  uploading.value = true
  try {
    // 原始 body 上传（文件字节直传，不走 JSON 封装）
    const res = await fetch(`/api/v1/backup/upload?filename=${encodeURIComponent(file.name)}`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${getToken()}` },
      body: file,
    })
    const payload = await res.json().catch(() => ({}))
    if (!res.ok) throw new Error(payload.detail || `HTTP ${res.status}`)
    app.notify(`上传成功，可在记录里直接还原`, 'ok')
    await load()
  } catch (err: any) {
    app.notify(`上传失败: ${err.message}`, 'error')
  } finally {
    uploading.value = false
    input.value = ''
  }
}

onMounted(load)
</script>

<template>
  <div class="stack">
    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">备份文件</div>
        <div class="kpi-value">{{ usage?.files ?? 0 }}</div>
        <div class="kpi-foot">占用 {{ sizeText }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">保留策略</div>
        <div class="kpi-value">{{ app.settings.backup?.retention ?? 10 }}</div>
        <div class="kpi-foot">超出后自动清理最旧备份</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">默认加密</div>
        <div class="kpi-value">{{ app.settings.backup?.encrypt ? '开启' : '关闭' }}</div>
        <div class="kpi-foot">Fernet 对称加密, 主密钥在本机 data/.master_key</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">每日自动备份</div>
        <div class="kpi-value" :style="{ color: options?.auto?.enabled ? 'var(--up)' : 'var(--muted)' }">
          {{ options?.auto?.enabled ? '开启' : '关闭' }}
        </div>
        <div class="kpi-foot">
          <template v-if="!options?.auto?.enabled">到「参数配置 → 备份策略」打开</template>
          <template v-else-if="!options?.auto?.last_run_ts">尚未执行，下一轮检查（≤15 分钟）自动跑</template>
          <template v-else>上次 {{ timeStr(options.auto.last_run_ts, false) }}</template>
        </div>
      </div>
      <div class="kpi">
        <div class="kpi-label">可用空间</div>
        <div class="kpi-value">{{ ((usage?.free_bytes || 0) / 1024 ** 3).toFixed(1) }} GB</div>
        <div class="kpi-foot">数据盘剩余</div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd"><span class="panel-title">新建备份</span></div>
        <div class="panel-body stack" style="gap: 12px">
          <div class="field"><span class="label">备份名称 (可选)</span><input v-model="name" class="input" placeholder="留空则用时间戳" /></div>

          <div class="field">
            <span class="label">
              配置分组 <span class="muted">({{ selectedGroups.length }}/{{ options?.settings_groups?.length || 0 }})</span>
              <button class="btn btn-xs" style="margin-left: 6px" @click="selectAll(selectedGroups, options?.settings_groups || [])">全选</button>
              <button class="btn btn-xs" style="margin-left: 4px" @click="clearList(selectedGroups)">清空</button>
            </span>
            <div class="row row-wrap" style="gap: 5px">
              <button
                v-for="g in options?.settings_groups || []"
                :key="g"
                class="btn btn-xs"
                :class="{ 'btn-primary': selectedGroups.includes(g) }"
                @click="toggle(selectedGroups, g)"
              >
                {{ GROUP_LABELS[g] || g }}
              </button>
            </div>
          </div>

          <div class="field">
            <span class="label">
              数据表 <span class="muted">({{ selectedTables.length }}/{{ options?.tables?.length || 0 }})</span>
              <button class="btn btn-xs" style="margin-left: 6px" @click="selectAll(selectedTables, options?.tables || [])">全选</button>
              <button class="btn btn-xs" style="margin-left: 4px" @click="clearList(selectedTables)">清空</button>
            </span>
            <div class="row row-wrap" style="gap: 5px">
              <button
                v-for="t in options?.tables || []"
                :key="t"
                class="btn btn-xs"
                :class="{ 'btn-primary': selectedTables.includes(t) }"
                @click="toggle(selectedTables, t)"
              >
                {{ t }}
              </button>
            </div>
          </div>

          <div class="field" v-if="options?.files?.length">
            <span class="label">附加文件 <span class="muted">(可选)</span></span>
            <div class="scroll-y" style="max-height: 110px; border: 1px solid var(--line); border-radius: 7px; padding: 6px">
              <div v-for="f in options.files" :key="f" class="row" style="padding: 2px 0; font-size: 11px">
                <div class="switch" :class="{ on: selectedFiles.includes(f) }" style="transform: scale(0.7)" @click="toggle(selectedFiles, f)" />
                <span class="mono muted ellipsis">{{ f }}</span>
              </div>
            </div>
          </div>

          <div class="row">
            <div class="switch" :class="{ on: encrypt }" @click="encrypt = !encrypt" />
            <span class="label">加密备份</span>
            <div class="spacer" />
            <button class="btn btn-primary" :disabled="busy" @click="create">{{ busy ? '处理中…' : '立即备份' }}</button>
          </div>
          <div class="hint">
            本次范围：配置组 {{ selectedGroups.length }}/{{ options?.settings_groups?.length || 0 }} ·
            数据表 {{ selectedTables.length }}/{{ options?.tables?.length || 0 }}
            <template v-if="selectedTables.length < (options?.tables?.length || 0)">（未选 {{ (options?.tables?.length || 0) - selectedTables.length }} 张，<b>不是全量备份</b>）</template>
            <template v-else>（已选全部业务表，含 orders / positions / trades）</template>
            ；还原前会自动创建 pre-restore 快照。
          </div>
        </div>
      </div>

      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">备份记录</span>
          <div class="right" style="gap: 6px">
            <button class="btn btn-sm" :disabled="uploading" @click="pickUpload">{{ uploading ? '上传中…' : '上传备份' }}</button>
            <button class="btn btn-sm" @click="load">刷新</button>
          </div>
        </div>
        <input ref="fileInput" type="file" accept=".zip,.enc" style="display: none" @change="onFileChange" />
        <div class="panel-body flush table-scroll" style="max-height: 460px">
          <table class="table">
            <thead><tr><th>#</th><th title="列表按浏览器本地时区（北京时间）显示">时间（北京 UTC+8）</th><th>名称 / 文件名</th><th>大小</th><th>校验</th><th>操作</th></tr></thead>
            <tbody>
              <tr v-for="j in jobs" :key="j.id">
                <td class="mono">{{ j.id }}</td>
                <td class="mono muted">{{ timeStr(j.ts, false) }}</td>
                <td>
                  {{ j.name }}
                  <span v-if="j.encrypted" class="tag tag-blue" style="margin-left: 4px">加密</span>
                  <div v-if="j.filename" class="muted mono" style="font-size: 10px; margin-top: 2px" :title="j.file_path">{{ j.filename }}</div>
                </td>
                <td class="mono">{{ (j.size / 1024).toFixed(1) }} KB</td>
                <td>
                  <span v-if="!j.exists" class="tag tag-warn">文件丢失</span>
                  <span v-else-if="j.sha256_ok" class="tag tag-long">校验通过</span>
                  <span v-else class="tag tag-short">校验失败</span>
                </td>
                <td>
                  <div class="row" style="gap: 4px">
                    <button class="btn btn-xs" :disabled="!j.exists" @click="download(j)">下载</button>
                    <button class="btn btn-xs" :disabled="busy || !j.exists" @click="openRestore(j)">还原</button>
                    <button class="btn btn-xs btn-danger" @click="remove(j)">删</button>
                  </div>
                </td>
              </tr>
              <tr v-if="!jobs.length"><td colspan="6" class="empty">暂无备份</td></tr>
            </tbody>
          </table>
        </div>
        <div class="panel-body" style="padding-top: 0">
          <span class="hint">
            已完成 {{ jobs.length }} 次备份 · 文件位于 data/backups · 单文件 SHA256 校验，防止静默损坏。
            列表时间按北京时间（UTC+8）显示；文件名由创建方命名，自动更新备份已改用北京时间。
          </span>
        </div>
      </div>
    </div>

    <Modal v-if="restoreTarget" :title="`还原备份 #${restoreTarget.id} · ${restoreTarget.name}`" wide @close="restoreTarget = null">
      <div class="stack" style="gap: 12px">
        <div class="note error">
          还原会覆盖当前数据库中的对应配置分组与数据表，并写入备份中的模型文件；引擎运行中服务端会拒绝执行。
          服务端会先自动创建一份 pre-restore 快照用于回滚。
        </div>
        <div v-if="!restoreManifest" class="note warn">
          该备份包缺少可预览的 manifest，服务端只会按白名单还原包内实际存在的配置与数据表。
        </div>
        <template v-else>
          <div class="stack" style="gap: 4px">
            <span class="label">将覆盖配置分组（{{ restoreGroups.length }}）</span>
            <div class="row row-wrap" style="gap: 5px">
              <span v-for="group in restoreGroups" :key="group" class="tag tag-dim">{{ group }}</span>
              <span v-if="!restoreGroups.length" class="muted" style="font-size: 11px">无</span>
            </div>
          </div>
          <div class="stack" style="gap: 4px">
            <span class="label">将覆盖数据表（{{ restoreTables.length }}）</span>
            <div class="row row-wrap" style="gap: 5px">
              <span v-for="table in restoreTables" :key="table" class="tag tag-warn">
                {{ table }}<template v-if="restoreRowCounts[table] !== undefined"> · {{ restoreRowCounts[table] }} 行</template>
              </span>
              <span v-if="!restoreTables.length" class="muted" style="font-size: 11px">无</span>
            </div>
          </div>
          <div class="stack" style="gap: 4px">
            <span class="label">将写入模型文件（{{ restoreFiles.length }}）</span>
            <div class="row row-wrap" style="gap: 5px">
              <span v-for="file in restoreFiles" :key="file" class="tag tag-dim mono">{{ file }}</span>
              <span v-if="!restoreFiles.length" class="muted" style="font-size: 11px">无</span>
            </div>
          </div>
        </template>
      </div>
      <template #footer>
        <button class="btn btn-sm" :disabled="restoring" @click="restoreTarget = null">取消</button>
        <button class="btn btn-sm btn-danger" :disabled="restoring" @click="confirmRestore">
          {{ restoring ? '还原中…' : '确认还原并覆盖当前数据' }}
        </button>
      </template>
    </Modal>
  </div>
</template>
