/**
 * Writes .br and .gz copies next to the compressible files in a build output directory, so the
 * server can serve them without compressing on every request. A copy is kept only when it is
 * smaller than the original. Run by `bun run build:client` right after vite build; the directory
 * defaults to dist/spa and can be given as the first argument.
 */
import { readdir, rm, stat } from 'node:fs/promises'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { constants, brotliCompressSync } from 'node:zlib'

/** File extensions (without the dot) that get .br and .gz copies at build time. */
const PRECOMPRESS_EXTENSIONS: ReadonlySet<string> = new Set([
  'js',
  'css',
  'html',
  'svg',
  'json',
  'txt',
  'map',
  'xml',
  'webmanifest',
])

/** Smaller files are not worth precompressing. */
export const PRECOMPRESS_MIN_BYTES = 1024

/** Whether a build output file gets precompressed copies. */
export function shouldPrecompress(fileName: string, size: number): boolean {
  const dot = fileName.lastIndexOf('.')
  if (dot < 0) return false
  const ext = fileName.slice(dot + 1).toLowerCase()
  return PRECOMPRESS_EXTENSIONS.has(ext) && size > PRECOMPRESS_MIN_BYTES
}

async function* walk(dir: string): AsyncGenerator<string> {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) yield* walk(full)
    else if (entry.isFile()) yield full
  }
}

/**
 * The folder to precompress: the argument, which is relative to the repository root or absolute,
 * else dist/spa under the root.
 */
export function clientDirectory(argument: string | undefined, root: string): string {
  return path.resolve(root, argument ?? 'dist/spa')
}

/** Writes the copy only when smaller than the original. Otherwise removes any stale copy. */
async function writeCopy(target: string, body: Uint8Array, originalSize: number): Promise<boolean> {
  if (body.length < originalSize) {
    await Bun.write(target, body)
    return true
  }
  await rm(target, { force: true })
  return false
}

if (import.meta.main) {
  const root = fileURLToPath(new URL('..', import.meta.url))
  const clientDir = clientDirectory(process.argv[2], root)
  try {
    await stat(clientDir)
  } catch {
    throw new Error(`precompress: ${clientDir} not found. Run vite build first.`)
  }

  let candidates = 0
  let copies = 0
  for await (const file of walk(clientDir)) {
    const { size } = await stat(file)
    if (!shouldPrecompress(path.basename(file), size)) continue
    candidates++
    const body = await Bun.file(file).bytes()
    const br = brotliCompressSync(body, { params: { [constants.BROTLI_PARAM_QUALITY]: 11 } })
    const gz = Bun.gzipSync(body, { level: 9 })
    if (await writeCopy(`${file}.br`, br, size)) copies++
    if (await writeCopy(`${file}.gz`, gz, size)) copies++
  }
  console.log(`precompress: ${candidates} files, ${copies} compressed copies written`)
}
