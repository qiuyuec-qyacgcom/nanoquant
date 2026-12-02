<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api } from '../api/client'

interface TuningRecord {
  id: number
  ts: number
  category: string
  domain: string
  model_name: string
  from_version: string
  to_version: string
  trigger: string
  status: string
  message: string
  reason: string
  changes: any
  error: string
}

const DOMAIN_LABELS: Record<string, string> = {
  signal_generation: '信号生成',
  ai_review: 'AI 复核',
  risk_judgement: '风险判断',
  execution_optimization: '执行优化',
  system: '系统参数',
}

const items = ref<TuningRecord[]>([])
const total = ref(0)
const category = ref('')
const domain = ref('')
const status = ref('')
const loading = ref(false)
const error = ref('')

const CATEGORY_LABELS: Record<string, string> = {
  model: '模型调参',
  system: '系统调参',
}

const summary = ref<{ category: string; domain: string; status: string; count: number }[]>([])
const summaryText = computed(() => {
  const grouped: Record<string, number> = {}
  for (const row of summary.value) {
    const key = `${CATEGORY_LABELS[row.category] || row.category}/${DOMAIN_LABELS[row.domain] || row.domain}`
    grouped[key] = (grouped[key] || 0) + row.count
  }
  return Object.entries(grouped).map(([label, count]) => `${label} ${count}`).join(' · ')
})

async function load() {
  loading.value = true
  error.value = ''
  try {
    const params = new URLSearchParams({ limit: '200' })
    if (category.value) params.set('category', category.value)
    if (domain.value) params.set('domain', domain.value)
    if (status.value) params.set('status', status.value)
    const [records, summ] = await Promise.all([
      api<{ items: TuningRecord[]; total: number }>(`/tuning/records?${params}`),
      api<{ items: { category: string; domain: string; status: string; count: number }[] }>('/tuning/summary?hours=168'),
    ])
    items.value = records.items || []
    total.value = records.total || 0
    summary.value = summ.items || []
  } catch (err: any) {
    error.value = err?.message || '调参记录加载失败'
  } finally {
    loading.value = false
  }
}

function domainLabel(value: string) {
  return DOMAIN_LABELS[value] || value || '—'
}

function categoryLabel(value: string) {
  return CATEGORY_LABELS[value] || value || '—'
}

function statusClass(value: string) {
  if (value === 'activated') return 'tag tag-long'
  if (value === 'failed') return 'tag tag-short'
  if (value === 'skipped') return 'tag tag-warn'
  return 'tag tag-dim'
}

function changeText(value: any) {
  if (!value || typeof value !== 'object') return '—'
  const entries = Object.entries(value)
  if (!entries.length) return '—'
  return entries
    .slice(0, 6)
    .map(([key, val]: [string, any]) => {
      if (val && typeof val === 'object' && 'before' in val && 'after' in val) {
        const reason = val.reason ? `（${val.reason}）` : ''
        return `${key}: ${val.before} → ${val.after}${reason}`
      }
      return `${key}: ${typeof val === 'object' ? JSON.stringify(val) : String(val)}`
    })
    .join(' · ')
}

function resultText(row: TuningRecord) {
  return row.message || row.reason || '—'
}

onMounted(load)
</script>

<template>
  <div class="stack" style="gap: 14px">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">调参记录</span>
        <span class="tag tag-dim">独立于实时运行流</span>
        <div class="spacer" />
        <span class="muted" style="font-size: 11px">{{ summaryText || '暂无调参记录' }}</span>
      </div>
      <div class="panel-body">
        <div class="toolbar">
          <select v-model="category" class="input" style="width: 130px" @change="load">
            <option value="">全部类型</option>
            <option value="model">模型调参</option>
            <option value="system">系统调参</option>
          </select>
          <select v-model="domain" class="input" style="width: 150px" @change="load">
            <option value="">全部职责</option>
            <option value="signal_generation">信号生成</option>
            <option value="ai_review">AI 复核</option>
            <option value="risk_judgement">风险判断</option>
            <option value="execution_optimization">执行优化</option>
            <option value="system">系统参数</option>
          </select>
          <select v-model="status" class="input" style="width: 130px" @change="load">
            <option value="">全部状态</option>
            <option value="activated">已激活</option>
            <option value="recorded">已记录</option>
            <option value="skipped">已跳过</option>
            <option value="failed">失败</option>
          </select>
          <button class="btn" :disabled="loading" @click="load">{{ loading ? '刷新中…' : '刷新' }}</button>
          <span class="spacer" />
          <span class="muted" style="font-size: 11px">共 {{ total }} 条</span>
        </div>
        <div v-if="error" class="hint" style="margin-top: 8px; color: var(--warn)">{{ error }}</div>
        <div class="table-scroll" style="margin-top: 10px">
          <table class="table">
            <thead>
              <tr>
                <th style="width: 150px">时间</th>
                <th style="width: 100px">职责</th>
                <th style="width: 150px">模型 / 版本</th>
                <th style="width: 90px">状态</th>
                <th>结果 / 原因</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in items" :key="row.id">
                <td class="muted mono" style="font-size: 11px">{{ new Date(row.ts * 1000).toLocaleString() }}</td>
                <td>
                  <span class="tag tag-dim">{{ categoryLabel(row.category) }}</span>
                  <span class="tag tag-dim" style="margin-left: 4px">{{ domainLabel(row.domain) }}</span>
                </td>
                <td class="mono" style="font-size: 11px">
                  {{ row.model_name || '—' }}
                  <div class="muted">{{ row.from_version || '—' }} → {{ row.to_version || '—' }}</div>
                </td>
                <td><span :class="statusClass(row.status)">{{ row.status }}</span></td>
                <td class="wrap" style="font-size: 11.5px">
                  <div>{{ resultText(row) }}</div>
                  <div v-if="row.reason && row.message" class="muted">原因：{{ row.reason }}</div>
                  <div class="muted mono" style="font-size: 10.5px; margin-top: 3px">{{ changeText(row.changes) }}</div>
                  <div v-if="row.error" class="muted" style="color: var(--warn)">{{ row.error }}</div>
                </td>
              </tr>
              <tr v-if="!items.length"><td colspan="5" class="muted" style="text-align: center">暂无调参记录</td></tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>
  </div>
</template>