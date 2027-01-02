import { readFileSync } from 'node:fs'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'

// items.id=600 (Jason's ruling D4, 2026-12-19): the SIL Open Font License
// requires its text to travel with the fonts. The fonts are built into
// dist/assets/ under hashed names; this puts the two OFL texts and the fonts'
// NOTICE.txt there too, under fixed names, so every copy of the built
// interface carries them. The texts are copied unchanged; NOTICE.txt is named
// FONTS-NOTICE.txt there, because assets/ holds more than fonts.
const FONT_LICENCE_TEXTS: [string, string][] = [
  ['OFL-dm-sans.txt', 'OFL-dm-sans.txt'],
  ['OFL-dm-serif-display.txt', 'OFL-dm-serif-display.txt'],
  ['NOTICE.txt', 'FONTS-NOTICE.txt'],
]

function fontLicenceTexts(): Plugin {
  return {
    name: 'qr-font-licence-texts',
    apply: 'build',
    generateBundle() {
      for (const [from, to] of FONT_LICENCE_TEXTS) {
        this.emitFile({
          type: 'asset',
          fileName: `assets/${to}`,
          source: readFileSync(new URL(`./src/assets/fonts/${from}`, import.meta.url)),
        })
      }
    },
  }
}

// Config aligned with src-tauri/tauri.conf.json:
// - build.frontendDist = "../frontend/dist" (relative to src-tauri/) -> outDir below
// - build.devUrl = "http://127.0.0.1:1420" -> server.port/strictPort below
export default defineConfig({
  plugins: [react(), fontLicenceTexts()],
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
