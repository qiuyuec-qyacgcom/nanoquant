import { createApp } from 'vue'
import { createPinia } from 'pinia'
import App from './App.vue'
import router from './router'
// 只打包拉丁子集：中文由系统字体回退，默认五套 unicode-range 会把字体产物放大数倍。
import '@fontsource/inter/latin-400.css'
import '@fontsource/inter/latin-500.css'
import '@fontsource/inter/latin-600.css'
import '@fontsource/jetbrains-mono/latin-400.css'
import '@fontsource/jetbrains-mono/latin-500.css'
import './styles/tokens.css'
import './styles/main.css'
import './styles/site.css'
import './styles/studio.css'

const app = createApp(App)
app.use(createPinia())
app.use(router)
app.mount('#app')
