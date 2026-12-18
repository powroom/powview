/**
 * Assembles npm-package/: the folder that `npm publish` uploads as the `powview` package.
 *
 * Run by `bun run build:npm`. Only the files listed here are copied, so no source, tests,
 * node_modules, source maps or server code ship. The package contains the launcher only: at run
 * time it downloads the native Rust binary for the platform from GitHub Releases. The package has
 * no dependencies and no scripts: nothing runs on install.
 */
import { chmod, copyFile, mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('..', import.meta.url))
const outDir = path.join(root, 'npm-package')

const rootPackage = JSON.parse(await readFile(path.join(root, 'package.json'), 'utf8')) as { version: string }

const required = ['npm/bin/powview.mjs', 'npm/lib/launcher.mjs']

async function exists(relative: string): Promise<boolean> {
  return stat(path.join(root, relative))
    .then(() => true)
    .catch(() => false)
}

for (const relative of required) {
  if (!(await exists(relative))) {
    throw new Error(`Missing ${relative}. The repository checkout is incomplete.`)
  }
}

await rm(outDir, { recursive: true, force: true })
await mkdir(path.join(outDir, 'bin'), { recursive: true })
await mkdir(path.join(outDir, 'lib'), { recursive: true })

await copyFile(path.join(root, 'npm', 'bin', 'powview.mjs'), path.join(outDir, 'bin', 'powview.mjs'))
await chmod(path.join(outDir, 'bin', 'powview.mjs'), 0o755)
await copyFile(path.join(root, 'npm', 'lib', 'launcher.mjs'), path.join(outDir, 'lib', 'launcher.mjs'))
// The npm page has no repository files next to the README, so relative links and images point to
// GitHub instead, at this version's tag: images to the raw file, links to the file page.
const repoUrl = 'https://github.com/powroom/powview'
const rawUrl = 'https://raw.githubusercontent.com/powroom/powview'
const tag = `v${rootPackage.version}`
const readme = await readFile(path.join(root, 'README.md'), 'utf8')
await writeFile(
  path.join(outDir, 'README.md'),
  readme.replace(
    /(!?)\[([^\]]*)\]\((?!https?:|#|mailto:)([^)\s]+)\)/g,
    (_match, bang: string, text: string, target: string) =>
      bang ? `![${text}](${rawUrl}/${tag}/${target})` : `[${text}](${repoUrl}/blob/${tag}/${target})`,
  ),
)

// Apache-2.0 asks every copy to carry the license and the NOTICE file.
await copyFile(path.join(root, 'LICENSE'), path.join(outDir, 'LICENSE'))
await copyFile(path.join(root, 'NOTICE'), path.join(outDir, 'NOTICE'))

const manifest = {
  name: 'powview',
  version: rootPackage.version,
  description: 'A web app for browsing and managing PostgreSQL databases. Start it with npx powview.',
  type: 'module',
  bin: { powview: 'bin/powview.mjs' },
  files: ['bin', 'lib', 'README.md', 'LICENSE', 'NOTICE'],
  engines: { node: '>=18' },
  keywords: ['postgresql', 'postgres', 'database', 'sql', 'admin', 'web-ui'],
  repository: { type: 'git', url: 'git+https://github.com/powroom/powview.git' },
  homepage: 'https://github.com/powroom/powview#readme',
  bugs: { url: 'https://github.com/powroom/powview/issues' },
  license: 'Apache-2.0',
}
await writeFile(path.join(outDir, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`)

// The package is the launcher only: a stray dist/ or start.js would put the TypeScript server
// back into what users install, and a large package would mean a build output leaked in.
const shipped: { path: string; bytes: number }[] = []
async function walk(dir: string, prefix = ''): Promise<void> {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const relative = prefix === '' ? entry.name : `${prefix}/${entry.name}`
    if (entry.isDirectory()) await walk(path.join(dir, entry.name), relative)
    else shipped.push({ path: relative, bytes: (await stat(path.join(dir, entry.name))).size })
  }
}
await walk(outDir)
const forbidden = shipped.filter(
  (file) => file.path === 'start.js' || file.path.startsWith('dist/') || file.path.includes('node_modules'),
)
if (forbidden.length > 0) {
  throw new Error(`The npm package must not contain server code: ${forbidden.map((file) => file.path).join(', ')}`)
}
const totalBytes = shipped.reduce((sum, file) => sum + file.bytes, 0)
if (totalBytes > 256 * 1024) {
  throw new Error(`The npm package grew to ${totalBytes} bytes; the launcher only should stay under 256 KiB`)
}
console.log(
  `Assembled ${path.relative(root, outDir)}/ for powview ${rootPackage.version} (${shipped.length} files, ${totalBytes} bytes)`,
)
