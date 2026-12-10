import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

export default defineConfig({
  plugins: [vue()],
  server: {
    port: 5173,
    host: '0.0.0.0',
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:8899',
        changeOrigin: true,
        ws: true,
      },
    },
  },
  build: {
    outDir: 'dist',
    chunkSizeWarningLimit: 1600,
    rollupOptions: {
      output: {
        // 按模块路径分组，而不是把 `echarts` 整包列进 manualChunks：
        // 后者会强制引入未使用的图表类型，让按需引入白做。
        manualChunks(id) {
          if (!id.includes('node_modules')) return
          if (id.includes('klinecharts')) return 'klinecharts'
          if (/(vue|pinia)[\\/]/.test(id)) return 'vendor'
        },
      },
    },
  },
})
