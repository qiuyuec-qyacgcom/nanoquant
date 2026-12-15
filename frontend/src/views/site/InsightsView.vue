<script setup lang="ts">
/** 前台观点：1ms.news 资讯流与情绪概览。 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { publicNews } from '../../api/public'
import { timeStr } from '../../utils/format'
import { sanitizeNewsText, sentimentBreakdown, sentimentClass, sentimentLabel } from '../../utils/news'
import type { NewsItem, NewsOverview } from '../../types'

const items = ref<NewsItem[]>([])
const sentiment = ref<NewsOverview | null>(null)
const error = ref('')
let timer: number | null = null

const up = computed(() => sentiment.value?.sentiment.up ?? 0)
const down = computed(() => sentiment.value?.sentiment.down ?? 0)
const index = computed(() => sentiment.value?.sentiment_index ?? 0)
const indexClass = computed(() => (index.value > 0 ? 'num-up' : index.value < 0 ? 'num-down' : ''))

function label(value: string): string {
  return sentimentLabel(value)
}
function tagClass(value: string): string {
  return sentimentClass(value)
}
function clean(value?: string | null): string {
  return sanitizeNewsText(value || '')
}

async function load() {
  try {
    const data = await publicNews(40)
    items.value = data.items
    sentiment.value = data.sentiment
    error.value = ''
  } catch (err: any) {
    error.value = err?.message || '资讯暂不可用'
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
    <section class="panel">
      <div class="panel-body" style="padding: 26px 24px">
        <div class="row" style="gap: 10px; flex-wrap: wrap">
          <h1 style="font-size: 22px; margin: 0">观点与资讯</h1>
          <span class="tag tag-dim">1ms.news</span>
          <span class="tag tag-dim">秒级永续合约新闻</span>
        </div>
        <p class="muted" style="margin: 10px 0 0; line-height: 1.9">
          60+ 来源的标题、摘要、利好利空与交易对由 1ms.news 聚合；同一事件多来源合并为一条，情绪按来源多数票聚合，按时间倒序展示。
        </p>
      </div>
    </section>

    <div class="grid g3">
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">利好</div>
        <b class="mono" style="font-size: 24px; color: var(--long)">{{ up }}</b>
      </div></div>
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">利空</div>
        <b class="mono" style="font-size: 24px; color: var(--short)">{{ down }}</b>
      </div></div>
      <div class="panel"><div class="panel-body">
        <div class="muted" style="font-size: 11px">情绪指数</div>
        <b class="mono" :class="indexClass" style="font-size: 24px">{{ index.toFixed(3) }}</b>
        <div class="muted" style="font-size: 10.5px; margin-top: 4px">
          窗口 24h · 截至 {{ sentiment?.window_end ? timeStr(sentiment.window_end, false) : '--' }}
        </div>
      </div></div>
    </div>

    <div class="panel">
      <div class="panel-hd">
        <span class="panel-title">最新资讯</span>
        <div class="spacer" />
        <span class="muted" style="font-size: 11px">{{ items.length }} 条</span>
      </div>
      <div class="panel-body" style="padding: 0">
        <div v-if="error" class="hint" style="padding: 12px 20px; color: var(--warn)">{{ error }}</div>
        <div v-for="item in items" :key="item.id" class="stack" style="gap: 4px; padding: 12px 20px; border-bottom: 1px solid var(--line)">
          <div class="row" style="gap: 8px; flex-wrap: wrap">
            <span :class="tagClass(item.sentiment)">{{ label(item.sentiment) }}</span>
            <span class="muted mono" style="font-size: 11px">{{ item.source?.name || item.source?.id || '1ms.news' }}</span>
            <span class="muted mono" style="font-size: 11px">{{ item.time }}</span>
            <span v-if="item.event && item.event.messages > 1" class="tag tag-dim">事件 #{{ item.event.id }} · {{ item.event.messages }} 条报道</span>
            <span v-if="sentimentBreakdown(item.sentiment_counts)" class="muted" style="font-size: 10.5px">来源情绪：{{ sentimentBreakdown(item.sentiment_counts) }}</span>
            <div class="spacer" />
            <span v-if="item.symbols.length" class="mono" style="font-size: 11px">{{ item.symbols.join(' · ') }}</span>
          </div>
          <a v-if="item.url" :href="item.url" target="_blank" rel="noreferrer" style="font-size: 14px">
            {{ clean(item.title) }}
          </a>
          <b v-else style="font-size: 14px">{{ clean(item.title) }}</b>
          <div v-if="item.summary" class="muted" style="font-size: 12px; line-height: 1.7">{{ clean(item.summary) }}</div>
        </div>
        <div v-if="!items.length && !error" class="muted" style="padding: 20px; text-align: center">暂无资讯</div>
      </div>
    </div>
  </div>
</template>