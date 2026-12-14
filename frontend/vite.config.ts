import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// Config aligned with src-tauri/tauri.conf.json:
// - build.frontendDist = "../frontend/dist" (relative to src-tauri/) -> outDir below
// - build.devUrl = "http://127.0.0.1:1420" -> server.port/strictPort below
export default defineConfig({
  plugins: [react()],
  clearScreen: false, // Preserve Rust compiler output in the terminal.
  server: {
    port: 1420,
    strictPort: true,
    // items.id=1030 L-18: loopback only. `host: true` (added 2026-08-28 because
    // Vite bound only ::1 while the webview's "localhost" resolved to
    // 127.0.0.1) bound every interface, so the dev frontend was reachable from
    // the network. Binding 127.0.0.1 and pointing devUrl at the same address
    // fixes the original refusal without that exposure.
    host: '127.0.0.1',
    watch: {
      // Don't watch src-tauri -- avoids double-rebuild loops with cargo watch.
      ignored: ['**/src-tauri/**'],
    },
  },
  build: {
    outDir: 'dist',
  },
})
