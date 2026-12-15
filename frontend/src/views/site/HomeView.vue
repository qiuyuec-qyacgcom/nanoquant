<script setup lang="ts">
/**
 * 前台首页 (落地页)
 * -----------------------------------------------------------------
 * 与「行情 / 观点 / 关于」三个模块做职责切分，不再重复堆数据：
 * - 行情：K 线工作站（标的池驱动）
 * - 观点：资讯流 / 情绪
 * - 关于：开仓链路 / 技术栈 / 风险声明
 * 首页只负责：品牌与定位、实时运行状态、能力概览、脱敏绩效、入口引导。
 *
 * 版式参考 astra-quant-agent 的 LandingView（Hero + 状态卡 + 能力网格 + CTA）。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { publicOverview, publicPerformance } from '../../api/public'
import { numClass, timeStr } from '../../utils/format'
import KlineBoard from '../../components/KlineBoard.vue'

const overview = ref<any>(null)
const perf = ref<any>(null)

const engineOn = computed(() => !!overview.value?.engine?.enabled)
const envLabel = computed(() => (overview.value?.engine?.mode === 'live' ? '实盘 · 币安主网' : '模拟盘 · 币安测试网'))
const poolCount = computed(() => overview.value?.symbol_count ?? 0)
const sentiment = computed(() => overview.value?.news?.sentiment_index ?? 0)
const sentimentHint = computed(() => {
  const news = overview.value?.news
  if (!news) return ''
  const up = Number(news.sentiment?.up ?? 0)
  const down = Number(news.sentiment?.down ?? 0)
  const total = Number(news.total ?? 0)
  const cutoff = news.window_end ? `，截至 ${timeStr(news.window_end, false)}` : ''
  return `24h 滚动窗口${cutoff}：利好 ${up} 条、利空 ${down} 条、共 ${total} 条；情绪指数 =（利好 − 利空）/ 总数，范围 -1（全利空）到 +1（全利好）`
})
/** 公开接口给出的真实配置：主周期与扫描周期，首页文案不再写死。 */
const timeframe = computed(() => String(overview.value?.engine?.timeframe || '15m'))
const cycleSec = computed(() => Number(overview.value?.engine?.cycle_interval_sec || 300))


const capabilities = computed(() => [
  { title: `${timeframe.value} 周期短线执行`, desc: `主周期 ${timeframe.value}，${cycleSec.value} 秒一轮扫描；盘口点差超限直接放弃，不让滑点吃掉本就微薄的利润。` },
  { title: '风控闸门', desc: '权益 / 日内亏损 / 回撤 / 连亏 / 持仓数 / 冷却 / 时段，任一不通过即拒绝，并记录可读原因。' },
  { title: 'AI 复核，震荡市可调结构', desc: '普通行情只决定同意、否决或降仓；震荡市可给出 ATR 止盈止损并在 1–8 倍内下调杠杆，方向与保证金仍由本地规则决定。' },
  { title: '模拟盘 / 实盘同构', desc: '模拟盘对接币安测试网，实盘对接主网，同一套风控与执行链路，切换环境不改策略。' },
])

async function load() {
  const [o, p] = await Promise.allSettled([publicOverview(), publicPerformance()])
  if (o.status === 'fulfilled') overview.value = o.value
  if (p.status === 'fulfilled') perf.value = p.value
}

let timer: number | undefined
onMounted(async () => {
  await load()
  timer = window.setInterval(load, 20000)
})
onBeforeUnmount(() => window.clearInterval(timer))
</script>

<template>
  <div class="stack" style="gap: 18px">
    <!-- Hero: 定位 + 实时状态终端 -->
    <section class="landing-hero panel">
      <div class="landing-grid">
        <div class="landing-copy">
          <div class="row" style="gap: 8px; flex-wrap: wrap">
            <span class="tag tag-blue">MICRO CAPITAL · BINANCE FUTURES</span>
            <span class="tag tag-dim">{{ timeframe }} 周期</span>
          </div>
          <h1 class="landing-title">
            先活下来，<br />再谈<span>收益</span>。
          </h1>
          <p class="landing-desc">
            信号 → 风控闸门 → AI 复核 → 币安永续下单 → 自动复盘。
            每一笔“为什么没开仓”都能在信号审计里找到原因，而不是黑盒调参。
          </p>
          <div class="row" style="gap: 8px; flex-wrap: wrap">
            <router-link to="/insights" class="btn btn-primary">观点与资讯</router-link>
            <router-link to="/admin/overview/dashboard" class="btn">进入后台</router-link>
          </div>
          <div class="landing-stats">
            <div class="landing-stat"><b>{{ timeframe }}</b><span>主周期</span></div>
            <div class="landing-stat"><b>{{ poolCount }}</b><span>跟踪标的</span></div>
            <div class="landing-stat"><b>{{ overview?.engine?.mode === 'live' ? 'LIVE' : 'DEMO' }}</b><span>交易环境</span></div>
            <div class="landing-stat"><b>{{ perf?.enabled ? perf.trades : '未公开' }}</b><span>闭环交易</span></div>
          </div>
        </div>

        <aside class="status-card">
          <div class="row" style="gap: 8px">
            <span class="dot" :class="engineOn ? 'on' : 'off'" />
            <b style="font-size: 12.5px">引擎{{ engineOn ? '运行中' : '待命' }}</b>
            <div class="spacer" />
            <span class="tag" :class="overview?.engine?.mode === 'live' ? 'tag-short' : 'tag-long'">{{ envLabel }}</span>
          </div>

          <div class="status-line"><span>跟踪标的</span><b class="mono">{{ poolCount }} 个</b></div>
          <div class="status-line"><span>标的顺序</span><b class="mono">按添加顺序</b></div>
          <div class="status-line"><span>最近一轮</span><b class="mono">{{ timeStr(overview?.engine?.last_cycle_ts || 0) }}</b></div>
          <div class="status-line" :title="sentimentHint"><span>资讯情绪</span><b class="mono" :class="numClass(sentiment)">{{ sentiment.toFixed(3) }}</b></div>
          <div v-if="sentimentHint" class="muted" style="font-size: 10px; line-height: 1.6">{{ sentimentHint }}</div>

          <router-link to="/charts" class="status-cta">
            打开行情终端
            <span>→</span>
          </router-link>
        </aside>
      </div>
    </section>

    <!-- K 线工作台 (前台首页): 标的池驱动, 公开数据源, 无需登录 -->
    <section class="home-kline">
      <KlineBoard />
    </section>

    <!-- 能力概览 -->
    <section>
      <div class="section-title">为什么是这套系统</div>
      <div class="grid g4" style="gap: 12px">
        <div v-for="c in capabilities" :key="c.title" class="panel feature">
          <div class="panel-body">
            <div style="font-size: 13px; font-weight: 600; margin-bottom: 7px">{{ c.title }}</div>
            <div class="muted" style="font-size: 11.5px; line-height: 1.85">{{ c.desc }}</div>
          </div>
        </div>
      </div>
    </section>

    <!-- 脱敏绩效 -->
    <section v-if="perf?.enabled" class="panel">
      <div class="panel-hd">
        <span class="panel-title">策略绩效（脱敏）</span>
        <div class="right"><span class="tag tag-dim">不展示金额</span></div>
      </div>
      <div class="panel-body grid g4" style="gap: 12px">
        <div class="metric"><span>闭环交易</span><span class="mono">{{ perf.trades }}</span></div>
        <div class="metric"><span>胜率</span><span class="mono">{{ perf.win_rate }}%</span></div>
        <div class="metric"><span>盈亏比</span><span class="mono">{{ perf.profit_factor }}</span></div>
        <div class="metric"><span>平均持仓</span><span class="mono">{{ perf.avg_hold_seconds }}s</span></div>
      </div>
    </section>

    <!-- 入口分流 -->
    <section class="grid g3">
      <router-link to="/charts" class="panel entry">
        <div class="panel-body">
          <div class="entry-ico">▤</div>
          <div class="entry-title">行情终端</div>
          <div class="entry-desc">标的池驱动的 K 线工作站：MA / BOLL / MACD / RSI，WebSocket 实时推送，断线时 20 秒兜底刷新。</div>
        </div>
      </router-link>
      <router-link to="/insights" class="panel entry">
        <div class="panel-body">
          <div class="entry-ico">✦</div>
          <div class="entry-title">观点与资讯</div>
          <div class="entry-desc">1ms.news 秒级资讯、利好利空与事件合并，解释每一次进出场的依据。</div>
        </div>
      </router-link>
      <router-link to="/about" class="panel entry">
        <div class="panel-body">
          <div class="entry-ico">ⓘ</div>
          <div class="entry-title">关于系统</div>
          <div class="entry-desc">开仓链路、技术栈与风险声明；先看清楚，再决定是否接入。</div>
        </div>
      </router-link>
    </section>

  </div>
</template>

<style scoped>
.landing-hero {
  overflow: hidden;
  background:
    radial-gradient(120% 140% at 0% 0%, color-mix(in srgb, var(--accent) 14%, transparent), transparent 55%),
    radial-gradient(90% 120% at 100% 0%, color-mix(in srgb, var(--accent) 7%, transparent), transparent 60%),
    var(--panel);
}
.landing-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 320px;
  gap: 30px;
  padding: 38px 34px 30px;
  align-items: center;
}
.landing-title {
  margin: 16px 0 12px;
  font-family: var(--sans);
  font-size: 46px;
  line-height: 1.02;
  letter-spacing: -0.055em;
  font-weight: 600;
  color: var(--text);
}
.landing-title span {
  color: var(--accent);
}
.landing-desc {
  margin: 0 0 18px;
  max-width: 610px;
  font-size: 12.5px;
  line-height: 1.95;
  color: var(--muted);
}
.landing-stats {
  display: flex;
  gap: 26px;
  margin-top: 22px;
  flex-wrap: wrap;
}
.landing-stat {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.landing-stat b {
  font-family: var(--mono);
  font-size: 20px;
  font-weight: 500;
  color: var(--text);
}
.landing-stat span {
  font-size: 9.5px;
  color: var(--muted);
  font-family: var(--mono);
  letter-spacing: 0.05em;
  text-transform: uppercase;
}
.status-card {
  position: relative;
  display: flex;
  flex-direction: column;
  gap: 9px;
  padding: 16px;
  border: 1px solid var(--line-strong);
  border-radius: 2px;
  background: linear-gradient(180deg, var(--panel-2), var(--panel));
  color: var(--text);
  box-shadow: 0 18px 42px rgba(0, 0, 0, 0.28);
}
.status-card::before {
  content: '';
  position: absolute;
  top: -1px;
  left: -1px;
  width: 14px;
  height: 14px;
  border-top: 1px solid var(--accent);
  border-left: 1px solid var(--accent);
}
.status-line {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 11.5px;
  padding: 5px 0;
  border-bottom: 1px dashed var(--line);
}
.status-line span {
  color: var(--muted);
}
.status-line b {
  font-weight: 500;
  color: var(--text);
  font-family: var(--mono);
}
.status-card .tag {
  color: var(--muted);
  border-color: var(--line);
  background: transparent;
}
.status-cta {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-top: 4px;
  padding: 9px 11px;
  border-radius: var(--r-sm);
  background: var(--accent-soft);
  border: 1px solid color-mix(in srgb, var(--accent) 30%, transparent);
  color: var(--accent);
  font-family: var(--mono);
  font-size: 10px;
  text-decoration: none;
}
.status-cta:hover {
  background: var(--accent-soft);
}
.entry {
  text-decoration: none;
  color: inherit;
  transition: border-color 0.15s, transform 0.15s;
}
.entry:hover {
  border-color: color-mix(in srgb, var(--accent) 42%, transparent);
  transform: translateY(-1px);
}
.entry-ico {
  width: 30px;
  height: 30px;
  display: grid;
  place-items: center;
  border-radius: 2px;
  background: var(--accent-soft);
  color: var(--accent);
  margin-bottom: 10px;
}
.entry-title {
  font-size: 13px;
  font-weight: 600;
  margin-bottom: 6px;
  color: var(--text);
}
.entry-desc {
  font-size: 11.5px;
  line-height: 1.8;
  color: var(--muted);
}
@media (max-width: 900px) {
  .landing-grid {
    grid-template-columns: minmax(0, 1fr);
    padding: 24px 18px;
  }
  .landing-title {
    font-size: 32px;
  }
  .status-card {
    order: 2;
  }
}
</style>
