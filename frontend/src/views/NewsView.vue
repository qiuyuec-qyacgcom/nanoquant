<script setup lang="ts">
/**
 * 1ms.news 资讯终端：REST 查询 + SSE 实时由后端维护，这里只做事件详情、分页与 Key 管理。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api } from '../api/client'
import { timeStr } from '../utils/format'
import { sanitizeNewsText, sentimentBreakdown, sentimentClass, sentimentLabel } from '../utils/news'
import type {
  NewsDigest,
  NewsEvent,
  NewsItem,
  NewsOverview,
  NewsSource,
  NewsStatus,
} from '../types'

const HOURS = 24
const LIST_LIMIT = 200
const PAGE_SIZE = 20

const items = ref<NewsItem[]>([])
const overview = ref<NewsOverview | null>(null)
const status = ref<NewsStatus | null>(null)
const sources = ref<NewsSource[]>([])
const digests = ref<NewsDigest[]>([])
const selected = ref<NewsEvent | null>(null)
const error = ref('')
const notice = ref('')
const busy = ref('')
const keyInput = ref('')
const page = ref(1)
let timer: number | null = null

const keyConfigured = computed(() => !!status.value?.configured)
const up = computed(() => overview.value?.sentiment.up ?? 0)
const down = computed(() => overview.value?.sentiment.down ?? 0)
const neutral = computed(() => overview.value?.sentiment.neutral ?? 0)
const pageCount = computed(() => Math.max(1, Math.ceil(items.value.length / PAGE_SIZE)))
const pagedItems = computed(() =>
  items.value.slice((page.value - 1) * PAGE_SIZE, page.value * PAGE_SIZE),
)

function goPage(next: number) {
  page.value = Math.min(Math.max(1, next), pageCount.value)
}

function clean(value?: string | null): string {
  return sanitizeNewsText(value || '')
}

const newsTimeFormat = new Intl.DateTimeFormat('zh-CN', {
  timeZone: 'Asia/Shanghai',
  year: 'numeric',
  month: '2-digit',
  day: '2-digit',
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hour12: false,
})

function displayTime(item: { ts?: number; time?: string }): string {
  const ms = item.ts ?? (item.time ? Date.parse(item.time) : Number.NaN)
  if (!Number.isFinite(ms)) return item.time || '—'
  return newsTimeFormat.format(new Date(ms))
}

function queryString(): string {
  return new URLSearchParams({ limit: String(LIST_LIMIT), hours: String(HOURS) }).toString()
}

async function load() {
  try {
    error.value = ''
    const [list, ov, st] = await Promise.all([
      api<{ items: NewsItem[] }>(`/news?${queryString()}`),
      api<NewsOverview>(`/news/overview?hours=${HOURS}`),
      api<NewsStatus>('/news/diagnostics'),
    ])
    items.value = [...list.items].sort(
      (a, b) => Number(b.ts) - Number(a.ts) || Number(b.id) - Number(a.id),
    )
    overview.value = ov
    status.value = st
    page.value = Math.min(page.value, pageCount.value)
  } catch (err: any) {
    error.value = err?.message || '加载资讯失败'
  }
}

async function openEvent(id: number) {
  busy.value = 'event'
  try {
    selected.value = await api<NewsEvent>(`/news/events/${id}`)
  } catch (err: any) {
    error.value = err?.message || '事件详情加载失败'
  } finally {
    if (busy.value === 'event') busy.value = ''
  }
}

async function loadSources() {
  busy.value = 'sources'
  try {
    sources.value = (await api<{ items: NewsSource[] }>('/news/sources')).items
  } catch (err: any) {
    error.value = err?.message || '来源目录加载失败'
  } finally {
    if (busy.value === 'sources') busy.value = ''
  }
}

async function loadDigests() {
  busy.value = 'digests'
  try {
    digests.value = (await api<{ items: NewsDigest[] }>('/news/digests')).items
  } catch (err: any) {
    error.value = err?.message || '每小时精选加载失败'
  } finally {
    if (busy.value === 'digests') busy.value = ''
  }
}

async function saveKey() {
  if (!keyInput.value.trim()) {
    error.value = '请填写 1ms.news API Key'
    return
  }
  busy.value = 'key'
  try {
    const result = await api<{ prefix: string }>('/news/key', {
      method: 'PUT',
      body: JSON.stringify({ key: keyInput.value.trim() }),
    })
    keyInput.value = ''
    notice.value = `Key 已保存（${result.prefix}）`
    await load()
  } catch (err: any) {
    error.value = err?.message || '保存 Key 失败'
  } finally {
    if (busy.value === 'key') busy.value = ''
  }
}

async function applyKey() {
  busy.value = 'key'
  try {
    const result = await api<{ key: string; prefix: string }>('/news/key/request', { method: 'POST' })
    notice.value = `已申请免费 Key：${result.key}（只显示一次，请立即保存）`
    await load()
  } catch (err: any) {
    error.value = err?.message || '申请 Key 失败'
  } finally {
    if (busy.value === 'key') busy.value = ''
  }
}

async function clearKey() {
  busy.value = 'key'
  try {
    await api('/news/key', { method: 'DELETE' })
    notice.value = 'Key 已清除，当前使用匿名限速'
    await load()
  } catch (err: any) {
    error.value = err?.message || '清除 Key 失败'
  } finally {
    if (busy.value === 'key') busy.value = ''
  }
}

onMounted(() => {
  load()
  void loadDigests()
  void loadSources()
  timer = window.setInterval(load, 60_000)
})
onBeforeUnmount(() => {
  if (timer !== null) window.clearInterval(timer)
})
</script>

<template>
  <div class="stack" style="gap: 14px">
    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">1ms.news API Key</span>
        <div class="spacer" />
        <span v-if="status" class="tag" :class="keyConfigured ? 'tag-long' : 'tag-dim'">
          {{ keyConfigured ? `Key ${status.prefix}` : '匿名限速' }}
        </span>
      </div>
      <div class="panel-body" style="padding: 14px 20px">
        <div class="row" style="gap: 8px; flex-wrap: wrap; align-items: center">
          <input v-model="keyInput" type="password" class="input mono" placeholder="1ms_live_..." style="width: 260px" />
          <button class="btn btn-primary" :disabled="busy === 'key'" @click="saveKey">保存 Key</button>
          <button class="btn" :disabled="busy === 'key'" @click="applyKey">申请免费 Key</button>
          <button class="btn" :disabled="busy === 'key'" @click="clearKey">清除</button>
          <span class="muted" style="font-size: 11px">
            免费申请、无需登录；不填则匿名限速。Key 加密保存，只显示前缀。
          </span>
        </div>
        <div v-if="notice" class="hint" style="margin-top: 8px">{{ notice }}</div>
        <div v-if="error" class="hint" style="margin-top: 6px; color: var(--warn)">{{ error }}</div>
      </div>
    </div>

    <div class="kpi-grid">
      <div class="kpi">
        <div class="kpi-label">利好消息</div>
        <div class="kpi-value up">{{ up }}</div>
        <div class="kpi-foot">窗口 24h · 截至 {{ overview?.window_end ? timeStr(overview.window_end, false) : '--' }}</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">利空消息</div>
        <div class="kpi-value down">{{ down }}</div>
        <div class="kpi-foot">命中交易对时可触发负面否决</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">中性消息</div>
        <div class="kpi-value">{{ neutral }}</div>
        <div class="kpi-foot">不参与否决，只作为 AI 上下文</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">事件 / 来源</div>
        <div class="kpi-value">{{ overview?.events ?? 0 }} <span class="muted" style="font-size: 14px">/ {{ overview?.sources ?? 0 }}</span></div>
        <div class="kpi-foot">REST 对账与 SSE 实时并行</div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">最新资讯</span>
        <span class="tag tag-dim">REST + SSE</span>
        <span class="tag tag-dim" title="同一事件的多来源报道合并为一行，情绪按来源多数票聚合">同事件已合并</span>
        <div class="spacer" />
        <span class="muted" style="font-size: 11px">共 {{ items.length }} 条 · 每页 {{ PAGE_SIZE }} 条</span>
      </div>
      <div class="panel-body flush table-scroll">
        <table class="table news-table">
          <thead>
            <tr>
              <th style="width: 150px">时间（北京）</th>
              <th style="width: 70px">情绪</th>
              <th>标题 / 摘要</th>
              <th style="width: 130px">交易对</th>
              <th style="width: 110px">来源</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in pagedItems" :key="item.id">
              <td class="muted mono" style="font-size: 11px">{{ displayTime(item) }}</td>
              <td><span :class="sentimentClass(item.sentiment)">{{ sentimentLabel(item.sentiment) }}</span></td>
              <td>
                <a v-if="item.url" :href="item.url" target="_blank" rel="noreferrer" class="mono">{{ clean(item.title) }}</a>
                <b v-else>{{ clean(item.title) }}</b>
                <div v-if="item.summary" class="muted" style="font-size: 11px; margin-top: 3px">{{ clean(item.summary) }}</div>
                <div v-if="sentimentBreakdown(item.sentiment_counts)" class="muted" style="font-size: 10px; margin-top: 3px">
                  来源情绪：{{ sentimentBreakdown(item.sentiment_counts) }}
                </div>
                <button
                  v-if="item.event"
                  class="btn"
                  style="margin-top: 4px; font-size: 10px; padding: 1px 6px"
                  @click="openEvent(item.event.id)"
                >
                  事件 #{{ item.event.id }} · {{ item.event.messages }} 条报道
                </button>
              </td>
              <td class="mono" style="font-size: 11px">{{ item.symbols.join(', ') || '—' }}</td>
              <td class="muted" style="font-size: 11px">{{ item.source?.name || item.source?.id || '—' }}</td>
            </tr>
            <tr v-if="!pagedItems.length"><td colspan="5" class="muted" style="text-align: center">暂无资讯，后台会按 1ms.news 自动同步</td></tr>
          </tbody>
        </table>
        <div class="row" style="gap: 8px; align-items: center; padding: 10px 12px; border-top: 1px solid var(--line)">
          <span class="muted" style="font-size: 11px">第 {{ page }} / {{ pageCount }} 页</span>
          <div class="spacer" />
          <button class="btn" :disabled="page <= 1" @click="goPage(page - 1)">上一页</button>
          <button class="btn" :disabled="page >= pageCount" @click="goPage(page + 1)">下一页</button>
        </div>
      </div>
    </div>

    <div v-if="selected" class="panel">
      <div class="panel-hd">
        <span class="panel-title">事件 #{{ selected.id }} · {{ clean(selected.title) }}</span>
        <div class="spacer" />
        <button class="btn" @click="selected = null">关闭</button>
      </div>
      <div class="panel-body">
        <div class="muted" style="font-size: 11px; margin-bottom: 8px">
          {{ selected.sources }} 个来源 · {{ selected.messages }} 条报道；列表按事件聚合展示，以下保留各来源原始标签
        </div>
        <div v-for="item in selected.items" :key="item.id" class="stack" style="gap: 3px; padding: 6px 0; border-bottom: 1px solid var(--line)">
          <div class="row" style="gap: 6px">
            <span :class="sentimentClass(item.sentiment)">{{ sentimentLabel(item.sentiment) }}</span>
            <span class="muted mono" style="font-size: 11px">{{ item.source?.name || item.source?.id }}</span>
            <span class="muted mono" style="font-size: 11px">{{ displayTime(item) }}</span>
          </div>
          <a v-if="item.url" :href="item.url" target="_blank" rel="noreferrer">{{ clean(item.title) }}</a>
          <b v-else>{{ clean(item.title) }}</b>
          <div class="muted" style="font-size: 11.5px">{{ clean(item.summary) }}</div>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">每小时精选</span>
          <div class="spacer" />
          <button class="btn" :disabled="busy === 'digests'" @click="loadDigests">{{ busy === 'digests' ? '刷新中…' : '刷新' }}</button>
        </div>
        <div class="panel-body">
          <div v-if="!digests.length" class="muted" style="font-size: 11px">{{ busy === 'digests' ? '正在加载 1ms.news 整点精选…' : '暂无整点精选（可点右上角刷新）' }}</div>
          <div v-for="digest in digests" :key="digest.hour_start" class="stack" style="gap: 6px; margin-bottom: 10px">
            <div class="muted mono" style="font-size: 11px">{{ digest.hour_start }} → {{ digest.hour_end }} · {{ digest.message_count }} 条</div>
            <div v-for="(entry, index) in digest.items" :key="index">
              <span :class="sentimentClass(entry.sentiment)">{{ sentimentLabel(entry.sentiment) }}</span>
              {{ entry.text }}
            </div>
          </div>
        </div>
      </div>
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">来源目录</span>
          <div class="spacer" />
          <button class="btn" :disabled="busy === 'sources'" @click="loadSources">{{ busy === 'sources' ? '刷新中…' : '刷新' }}</button>
        </div>
        <div class="panel-body">
          <div v-if="!sources.length" class="muted" style="font-size: 11px">{{ busy === 'sources' ? '正在加载来源目录…' : '暂无来源目录（可点右上角刷新）' }}</div>
          <div v-for="item in sources" :key="item.id" class="row" style="gap: 8px; padding: 3px 0">
            <span class="mono" style="font-size: 11px">{{ item.id }}</span>
            <span class="muted" style="font-size: 11px">{{ item.name }}</span>
            <div class="spacer" />
            <span class="tag tag-dim">{{ item.type }} · {{ item.recent_messages ?? 0 }}</span>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>