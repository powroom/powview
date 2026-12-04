import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'
import { tanstackRouter } from '@tanstack/router-plugin/vite'
import viteReact, { reactCompilerPreset } from '@vitejs/plugin-react'
import babel from '@rolldown/plugin-babel'
import tailwindcss from '@tailwindcss/vite'

// The app version is baked into the build (src/lib/version.ts reads __POWVIEW_VERSION__).
const { version } = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8')) as { version: string }

/**
 * The client's route tree leaves out the reference server's own HTTP routes (src/routes/api and
 * src/routes/mcp.ts), which belong to the TypeScript server when it is built with
 * vite.reference.config.ts. Type checking still resolves `#routeTree` to the full tree in
 * src/routeTree.gen.ts (tsconfig paths), so those files keep their typed paths.
 */
function clientRouteTree(): Plugin {
  const tree = fileURLToPath(new URL('./routeTree.client.gen.ts', import.meta.url))
  return {
    name: 'powview-client-route-tree',
    enforce: 'pre',
    resolveId(id) {
      return id === '#routeTree' ? tree : null
    },
  }
}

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
  // The Rust server embeds the SPA from dist/spa (build.rs); dist/client stays the reference
  // server's own client output, so both builds can exist side by side.
  build: { outDir: 'dist/spa', emptyOutDir: true, minify: true },
  plugins: [
    clientRouteTree(),
    tanstackRouter({
      target: 'react',
      autoCodeSplitting: true,
      routesDirectory: './src/routes',
      generatedRouteTree: './routeTree.client.gen.ts',
      routeFileIgnorePattern: '^(api|mcp\\.tsx?)$',
    }),
    tailwindcss(),
    viteReact(),
    // a component the compiler bails out of would ship unmemoized, so it fails the build instead
    babel({
      presets: [reactCompilerPreset({ panicThreshold: 'all_errors' })],
    }),
  ],
})
