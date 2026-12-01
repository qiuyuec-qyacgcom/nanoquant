<script setup lang="ts">
/**
 * 1ms.news 资讯终端：REST 查询 + SSE 实时由后端维护，这里只做筛选、事件详情与 Key 管理。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api } from '../api/client'
import type {
  NewsDigest,
  NewsEvent,
  NewsItem,
  NewsOverview,
  NewsSource,
  NewsStatus,
} from '../types'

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
const sentiment = ref('')
const symbol = ref('')
const source = ref('')
const hours = ref(24)
let timer: number | null = null

const keyConfigured = computed(() => !!status.value?.configured)
const up = computed(() => overview.value?.sentiment.up ?? 0)
const down = computed(() => overview.value?.sentiment.down ?? 0)
const neutral = computed(() => overview.value?.sentiment.neutral ?? 0)

function sentimentLabel(value: string): string {
  if (value === 'up') return '利好'
  if (value === 'down') return '利空'
  return '中性'
}

function sentimentClass(value: string): string {
  if (value === 'up') return 'tag tag-long'
  if (value === 'down') return 'tag tag-short'
  return 'tag tag-dim'
}

function queryString(): string {
  const params = new URLSearchParams({ limit: '100', hours: String(hours.value) })
  if (sentiment.value) params.set('sentiment', sentiment.value)
  if (symbol.value.trim()) params.set('symbol', symbol.value.trim().toUpperCase())
  if (source.value) params.set('source', source.value)
  return params.toString()
}

async function load() {
  try {
    error.value = ''
    const [list, ov, st] = await Promise.all([
      api<{ items: NewsItem[] }>(`/news?${queryString()}`),
      api<NewsOverview>(`/news/overview?hours=${hours.value}`),
      api<NewsStatus>('/news/diagnostics'),
    ])
    items.value = list.items
    overview.value = ov
    status.value = st
  } catch (err: any) {
    error.value = err?.message || '加载资讯失败'
  }
}

async function refresh() {
  busy.value = 'refresh'
  try {
    const result = await api<{ ok: boolean; inserted: number }>('/news/refresh', { method: 'POST' })
    notice.value = result.ok ? `已同步 ${result.inserted} 条` : '资讯未启用'
    await load()
  } catch (err: any) {
    error.value = err?.message || '刷新失败'
  } finally {
    busy.value = ''
  }
}

async function openEvent(id: number) {
  busy.value = 'event'
  try {
    selected.value = await api<NewsEvent>(`/news/events/${id}`)
  } catch (err: any) {
    error.value = err?.message || '事件详情加载失败'
  } finally {
    busy.value = ''
  }
}

async function loadSources() {
  busy.value = 'sources'
  try {
    sources.value = (await api<{ items: NewsSource[] }>('/news/sources')).items
  } catch (err: any) {
    error.value = err?.message || '来源目录加载失败'
  } finally {
    busy.value = ''
  }
}

async function loadDigests() {
  busy.value = 'digests'
  try {
    digests.value = (await api<{ items: NewsDigest[] }>('/news/digests')).items
  } catch (err: any) {
    error.value = err?.message || '每小时精选加载失败'
  } finally {
    busy.value = ''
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
    busy.value = ''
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
    busy.value = ''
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
    busy.value = ''
  }
}

onMounted(() => {
  load()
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
        <span class="panel-title">1ms.news 资讯</span>
        <div class="spacer" />
        <span class="tag tag-dim">REST + SSE</span>
        <span v-if="status" class="tag" :class="keyConfigured ? 'tag-long' : 'tag-dim'">
          {{ keyConfigured ? `Key ${status.prefix}` : '匿名限速' }}
        </span>
        <span v-if="status" class="tag tag-dim">{{ status.mode.toUpperCase() }}</span>
      </div>
      <div class="panel-body" style="padding: 14px 20px">
        <div class="row" style="gap: 10px; flex-wrap: wrap; align-items: center">
          <select v-model="sentiment" class="input" style="width: 110px">
            <option value="">全部情绪</option>
            <option value="up">利好</option>
            <option value="down">利空</option>
            <option value="neutral">中性</option>
          </select>
          <select v-model.number="hours" class="input" style="width: 110px">
            <option :value="1">1 小时</option>
            <option :value="6">6 小时</option>
            <option :value="24">24 小时</option>
            <option :value="72">72 小时</option>
            <option :value="168">7 天</option>
          </select>
          <input v-model="symbol" class="input mono" placeholder="BTCUSDT" style="width: 130px" />
          <input v-model="source" class="input mono" placeholder="来源 id" style="width: 150px" />
          <button class="btn" :disabled="!!busy" @click="load">筛选</button>
          <button class="btn" :disabled="busy === 'refresh'" @click="refresh">立即同步</button>
          <span v-if="notice" class="muted" style="font-size: 11px">{{ notice }}</span>
        </div>
        <div v-if="error" class="hint" style="margin-top: 8px; color: var(--warn)">{{ error }}</div>
        <div v-if="status?.last_error" class="hint" style="margin-top: 6px; color: var(--warn)">
          最近同步错误：{{ status.last_error }}
        </div>
      </div>
    </div>

    <div class="panel">
      <div class="panel-hd"><span class="panel-title">1ms.news API Key</span></div>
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
      </div>
    </div>

    <div class="grid g4">
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">利好</div>
        <b class="mono" style="font-size: 22px; color: var(--long)">{{ up }}</b>
      </div></div>
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">利空</div>
        <b class="mono" style="font-size: 22px; color: var(--short)">{{ down }}</b>
      </div></div>
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">中性</div>
        <b class="mono" style="font-size: 22px">{{ neutral }}</b>
      </div></div>
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">事件 / 来源</div>
        <b class="mono" style="font-size: 22px">{{ overview?.events ?? 0 }} / {{ overview?.sources ?? 0 }}</b>
      </div></div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">最新资讯</span>
        <div class="spacer" />
        <span class="muted" style="font-size: 11px">共 {{ items.length }} 条</span>
      </div>
      <div class="panel-body" style="padding: 0">
        <table class="table">
          <thead>
            <tr>
              <th style="width: 140px">时间</th>
              <th style="width: 70px">情绪</th>
              <th>标题 / 摘要</th>
              <th style="width: 130px">交易对</th>
              <th style="width: 110px">来源</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in items" :key="item.id">
              <td class="muted mono" style="font-size: 11px">{{ item.time || new Date(item.ts).toLocaleString() }}</td>
              <td><span :class="sentimentClass(item.sentiment)">{{ sentimentLabel(item.sentiment) }}</span></td>
              <td>
                <a v-if="item.url" :href="item.url" target="_blank" rel="noreferrer" class="mono">{{ item.title }}</a>
                <b v-else>{{ item.title }}</b>
                <div v-if="item.summary" class="muted" style="font-size: 11px; margin-top: 3px">{{ item.summary }}</div>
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
            <tr v-if="!items.length"><td colspan="5" class="muted" style="text-align: center">暂无资讯，点击「立即同步」</td></tr>
          </tbody>
        </table>
      </div>
    </div>

    <div v-if="selected" class="panel">
      <div class="panel-hd">
        <span class="panel-title">事件 #{{ selected.id }} · {{ selected.title }}</span>
        <div class="spacer" />
        <button class="btn" @click="selected = null">关闭</button>
      </div>
      <div class="panel-body">
        <div class="muted" style="font-size: 11px; margin-bottom: 8px">
          {{ selected.sources }} 个来源 · {{ selected.messages }} 条报道
        </div>
        <div v-for="item in selected.items" :key="item.id" class="stack" style="gap: 3px; padding: 6px 0; border-bottom: 1px solid var(--line)">
          <div class="row" style="gap: 6px">
            <span :class="sentimentClass(item.sentiment)">{{ sentimentLabel(item.sentiment) }}</span>
            <span class="muted mono" style="font-size: 11px">{{ item.source?.name || item.source?.id }}</span>
            <span class="muted mono" style="font-size: 11px">{{ item.time }}</span>
          </div>
          <a v-if="item.url" :href="item.url" target="_blank" rel="noreferrer">{{ item.title }}</a>
          <b v-else>{{ item.title }}</b>
          <div class="muted" style="font-size: 11.5px">{{ item.summary }}</div>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="panel">
        <div class="panel-hd">
          <span class="panel-title">每小时精选</span>
          <div class="spacer" />
          <button class="btn" :disabled="busy === 'digests'" @click="loadDigests">加载</button>
        </div>
        <div class="panel-body">
          <div v-if="!digests.length" class="muted" style="font-size: 11px">点「加载」查看 1ms.news 整点精选。</div>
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
          <button class="btn" :disabled="busy === 'sources'" @click="loadSources">加载</button>
        </div>
        <div class="panel-body">
          <div v-if="!sources.length" class="muted" style="font-size: 11px">点「加载」查看 Telegram / 交易所 / 网站来源。</div>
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