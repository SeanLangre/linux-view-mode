import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

// https://vite.dev/config/
export default defineConfig({
  plugins: [react()],
  build: {
    // The app, and the SVT Play player page (it bundles hls.js; the YouTube and Twitch pages are plain files in public/).
    rollupOptions: { input: { main: 'index.html', svt: 'svt.html' } },
    // hls.js alone is ~580 kB; it only loads on the player page.
    chunkSizeWarningLimit: 700,
  },
  server: {
    host: '127.0.0.1',
    // The Rust backend (`cargo run` in the repo root).
    proxy: { '/api': { target: 'http://127.0.0.1:7878', changeOrigin: true } },
  },
})
