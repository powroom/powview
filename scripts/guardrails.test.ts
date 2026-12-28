import { expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { join, relative } from 'node:path'

// Assembled at runtime so this file does not contain the needles itself.
const needles = [
  ['eslint', 'disable'].join('-'),
  ['oxlint', 'disable'].join('-'),
  ['@ts', 'ignore'].join('-'),
  ['@ts', 'expect', 'error'].join('-'),
  ['@ts', 'nocheck'].join('-'),
  ['biome', 'ignore'].join('-'),
]

// Rust code must not switch off a lint (use #[expect(..., reason = "...")] instead), and must not
// leave a placeholder or a debug print behind. Assembled at runtime for the same reason.
const rustNeedles = [['#[', 'allow('].join(''), ['todo', '!'].join(''), ['dbg', '!'].join('')]

const root = join(import.meta.dir, '..')
const glob = new Bun.Glob('**/*.{ts,tsx}')
const files = ['src', 'scripts'].flatMap((dir) => Array.from(glob.scanSync({ cwd: join(root, dir), absolute: true })))
const rustFiles = ['src', 'tests'].flatMap((dir) =>
  Array.from(new Bun.Glob(`*/${dir}/**/*.rs`).scanSync({ cwd: join(root, 'crates'), absolute: true })),
)

/** The lines of `file` that contain one of `words`, as `path:line contains word` messages. */
function findHits(file: string, words: string[]): string[] {
  const rel = relative(root, file)
  const hits: string[] = []
  readFileSync(file, 'utf8')
    .split('\n')
    .forEach((line, index) => {
      for (const word of words) {
        if (line.includes(word)) hits.push(`${rel}:${index + 1} contains ${word}`)
      }
    })
  return hits
}

test('no suppression comments in app code', () => {
  const hits: string[] = []
  for (const file of files) {
    const rel = relative(root, file)
    if (rel === 'src/routeTree.gen.ts' || rel.split('/').includes('node_modules')) continue
    hits.push(...findHits(file, needles))
  }
  expect(hits).toEqual([])
})

test('no lint switches, placeholders or debug prints in Rust code', () => {
  const hits: string[] = []
  for (const file of rustFiles) hits.push(...findHits(file, rustNeedles))
  expect(hits).toEqual([])
})

test('every script that a text tells to run exists', () => {
  const { scripts } = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')) as {
    scripts: Record<string, string>
  }
  const texts = [
    '*.md',
    'docs/*.md',
    '.github/**/*.{yml,md}',
    'Dockerfile',
    'src/**/*.{ts,tsx}',
    'crates/*/{build.rs,src/**/*.rs}',
  ].flatMap((pattern) => Array.from(new Bun.Glob(pattern).scanSync({ cwd: root, absolute: true, dot: true })))
  const unknown = texts.flatMap((file) =>
    Array.from(readFileSync(file, 'utf8').matchAll(/\bbun run ([a-z][\w:-]*)/g), ([, name]) => name)
      .filter((name) => !(name in scripts))
      .map((name) => `${relative(root, file)} names bun run ${name}`),
  )
  expect(unknown).toEqual([])
})

test('the npm package and the Rust workspace have the same version', () => {
  const npm = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')) as { version: string }
  const cargo = Bun.TOML.parse(readFileSync(join(root, 'crates/Cargo.toml'), 'utf8')) as {
    workspace: { package: { version: string } }
  }
  expect(cargo.workspace.package.version).toBe(npm.version)
})
