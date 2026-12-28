import { readFileSync } from 'node:fs'
import { defineConfig } from 'vite'
import { tanstackRouter } from '@tanstack/router-plugin/vite'
import viteReact, { reactCompilerPreset } from '@vitejs/plugin-react'
import babel from '@rolldown/plugin-babel'
import tailwindcss from '@tailwindcss/vite'

// The app version is baked into the build (src/lib/version.ts reads __POWVIEW_VERSION__).
const { version } = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8')) as { version: string }

export default defineConfig({
  // UI development: run the Rust server on its default port, then `bun run dev` here; same-origin
  // /api calls are proxied to it, so sign-in cookies work exactly like the served build.
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: process.env.POWVIEW_DEV_API ?? 'http://127.0.0.1:3333',
        changeOrigin: true,
      },
    },
  },
  resolve: { tsconfigPaths: true },
  define: { __POWVIEW_VERSION__: JSON.stringify(version) },
  // The Rust server embeds the SPA from dist/spa (build.rs).
  build: { outDir: 'dist/spa', emptyOutDir: true, minify: true },
  plugins: [
    // generates src/routeTree.gen.ts from src/routes (committed); must come before the React plugin
    tanstackRouter({ target: 'react', autoCodeSplitting: true }),
    tailwindcss(),
    viteReact(),
    // a component the compiler bails out of would ship unmemoized, so it fails the build instead
    // @babel/core stays at 7: under 8 the compiler fails on every default value of a prop
    // (https://github.com/facebook/react/issues/36868)
    babel({
      presets: [reactCompilerPreset({ panicThreshold: 'all_errors' })],
    }),
  ],
})
