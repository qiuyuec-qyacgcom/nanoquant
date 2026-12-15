<script setup lang="ts">
/**
 * 落库补偿面板: 查看异步落库最终失败的记录, 支持单条/批量重放与忽略.
 * 重放带幂等检查: 同 client_order_id 已落库时直接标记处理, 不会重复记账.
 */
import { computed, onMounted, ref } from 'vue'
import { useSilentRefresh } from '../composables/silentRefresh'
import { http } from '../api/client'
import { useAppStore } from '../stores/app'
import { timeStr } from '../utils/format'

interface FailureRow {
  id: number
  ts: number
  kind: string
  error: string
  attempts: number
  payload: any
  resolved?: boolean
}

const app = useAppStore()
const items = ref<FailureRow[]>([])
const stats = ref<any>({ pending: 0, total: 0, resolved: 0, stuck: 0, by_kind: [], history_by_kind: [], error_breakdown: [] })
const showResolved = ref(false)
const loading = ref(false)
const busyId = ref(0)
const replayingAll = ref(false)

const KIND_LABEL: Record<string, string> = {
  _persist_entry: '开仓落库',
  _persist_close: '平仓落库',
}

const summary = computed(() => ({
  pending: Number(stats.value?.pending ?? 0),
  total: Number(stats.value?.total ?? 0),
  resolved: Number(stats.value?.resolved ?? 0),
  stuck: Number(stats.value?.stuck ?? 0),
}))
const historyByKind = computed<any[]>(() => stats.value?.history_by_kind || [])
const errorBreakdown = computed<any[]>(() => stats.value?.error_breakdown || [])

function cid(row: FailureRow): string {
  const args = row.payload?.args || []
  return args[0]?.client_order_id || ''
}

async function load() {
  loading.value = true
  try {
    const res = await http.get(`/system/dead-letters?limit=50&include_resolved=${showResolved.value}`)
    items.value = res.items || []
    stats.value = res.summary || {}
  } catch (err: any) {
    app.notify(err?.message || '加载失败', 'error')
  } finally {
    loading.value = false
  }
}

function toggleResolved() {
  showResolved.value = !showResolved.value
  load()
}

async function replay(row: FailureRow) {
  busyId.value = row.id
  try {
    const res = await http.post(`/system/dead-letters/${row.id}/replay`)
    app.notify(res.status === 'skipped' ? '已幂等跳过（记录已落库）' : '重放成功', 'ok')
    await load()
  } catch (err: any) {
    app.notify(err?.message || '重放失败', 'error')
  } finally {
    busyId.value = 0
  }
}

async function ignore(row: FailureRow) {
  busyId.value = row.id
  try {
    await http.post(`/system/dead-letters/${row.id}/ignore`)
    app.notify('已标记为处理', 'ok')
    await load()
  } catch (err: any) {
    app.notify(err?.message || '操作失败', 'error')
  } finally {
    busyId.value = 0
  }
}

async function replayAll() {
  if (!summary.value.pending) return
  if (!confirm(`将重放当前最多 50 条未处理死信（当前待处理 ${summary.value.pending} 条）。\n重放会尝试重新写入数据库；已落库的会幂等跳过，不支持的类型会失败并保留。\n\n确认继续？`)) return
  replayingAll.value = true
  try {
    const res = await http.post('/system/dead-letters/replay-all?limit=50')
    app.notify(
      `共 ${res.total} 条：重放 ${res.replayed}、跳过 ${res.skipped}、失败 ${res.failed}`,
      res.failed ? 'error' : 'ok'
    )
    await load()
  } catch (err: any) {
    app.notify(err?.message || '批量重放失败', 'error')
  } finally {
    replayingAll.value = false
  }
}

onMounted(async () => {
  await load()
})

useSilentRefresh(load, 20000)
</script>

<template>
  <div class="stack" style="gap: 12px">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">落库补偿</span>
        <div class="right" style="flex-wrap: wrap; gap: 6px">
          <span class="tag" :class="summary.pending ? 'tag-warn' : 'tag-long'">
            {{ summary.pending ? `待处理 ${summary.pending}` : '全部已处理' }}
          </span>
          <span class="tag tag-dim">累计失败 {{ summary.total }} 条</span>
          <span class="tag tag-dim">已处理 {{ summary.resolved }} 条</span>
          <span v-if="summary.stuck" class="tag tag-short">卡死 {{ summary.stuck }} 条</span>
          <button class="btn btn-sm" :class="{ 'btn-primary': showResolved }" :disabled="loading" @click="toggleResolved">
            {{ showResolved ? '隐藏已处理' : '显示已处理' }}
          </button>
          <button class="btn btn-sm" :disabled="loading" @click="load">刷新</button>
          <button class="btn btn-sm btn-primary" :disabled="replayingAll || !summary.pending || !items.some((row) => !row.resolved)" @click="replayAll">
            {{ replayingAll ? '重放中…' : '全部重放' }}
          </button>
        </div>
      </div>
      <div class="panel-body">
        <div class="hint" style="margin-bottom: 10px">
          异步落库最终失败的记录会进入这里，等待补偿。重放前会校验 <code>client_order_id</code>：
          同号订单已落库则直接结案，不会重复记账；忽略仅标记状态，不写库。
        </div>
        <div class="row row-wrap" style="gap: 6px; margin-bottom: 10px">
          <span class="muted" style="font-size: 11px">历史类型分布：</span>
          <span v-for="row in historyByKind" :key="row.kind" class="tag tag-dim">
            {{ KIND_LABEL[row.kind] || row.kind }} · {{ row.count }}
          </span>
          <span v-if="!historyByKind.length" class="muted" style="font-size: 11px">暂无</span>
        </div>
        <div v-if="errorBreakdown.length" class="row row-wrap" style="gap: 6px; margin-bottom: 10px">
          <span class="muted" style="font-size: 11px">失败原因分布：</span>
          <span v-for="item in errorBreakdown" :key="item.error" class="tag tag-warn" :title="item.error">
            {{ item.error }} · {{ item.count }}
          </span>
        </div>
        <div v-if="!items.length" class="empty" style="padding: 40px">
          {{ loading ? '加载中…' : (showResolved ? '暂无落库失败记录' : `没有待补偿的记录（历史累计失败 ${summary.total} 条，已处理 ${summary.resolved} 条）`) }}
        </div>
        <div v-else class="table-scroll">
          <table class="table">
            <thead>
              <tr>
                <th>时间</th>
                <th>类型</th>
                <th>client_order_id</th>
                <th>错误</th>
                <th>尝试</th>
                <th></th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in items" :key="row.id">
                <td class="mono muted">{{ timeStr(row.ts) }}</td>
                <td>
                  {{ KIND_LABEL[row.kind] || row.kind }}
                  <span v-if="row.resolved" class="tag tag-dim" style="margin-left: 4px">已处理</span>
                </td>
                <td class="mono muted">{{ cid(row) || '—' }}</td>
                <td class="mono down" style="white-space: normal; max-width: 420px">{{ row.error }}</td>
                <td class="mono">{{ row.attempts }}</td>
                <td class="row" style="gap: 6px">
                  <template v-if="!row.resolved">
                    <button class="btn btn-xs" :disabled="busyId === row.id" @click="replay(row)">重放</button>
                    <button class="btn btn-xs" :disabled="busyId === row.id" @click="ignore(row)">忽略</button>
                  </template>
                  <span v-else class="muted" style="font-size: 11px">已结案</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.table {
  min-width: 860px;
}
code {
  font-size: 11px;
  color: var(--muted);
}
</style>
