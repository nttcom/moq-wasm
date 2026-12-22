import react from '@vitejs/plugin-react'
import { defaultClientConditions, defineConfig } from 'vite'

export default defineConfig({
  plugins: [react()],
  resolve: {
    // The `source` export condition resolves `moq-wasm` to its TypeScript sources.
    conditions: ['source', ...defaultClientConditions]
  },
  server: {
    fs: {
      allow: ['..', '../..']
    },
    proxy: {
      '/api': process.env.CONSOLE_URL ?? 'http://127.0.0.1:8080'
    }
  }
})
