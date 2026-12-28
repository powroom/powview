// Types for launcher.mjs, so the TypeScript tests can import it. Not shipped in the npm package.

export interface FileProbe {
  isFile(file: string): boolean
}

export interface ServeOptions {
  port: number | undefined
  host: string | undefined
  dataDir: string | undefined
  open: boolean
}

export type ParsedArgs =
  | { mode: 'serve'; options: ServeOptions }
  | { mode: 'cli'; args: string[] }
  | { mode: 'help' }
  | { mode: 'version' }
  | { mode: 'error'; message: string }

export interface ServeSettings {
  port: string
  host: string
  dataDir: string
  open: boolean
}

export interface ResolvedBinary {
  bin: string
  source: 'env' | 'cache' | 'download'
}

export interface ChildCommand {
  command: string
  args: string[]
  env: Record<string, string | undefined>
}

export type FetchLike = (url: string, init?: RequestInit) => Promise<Response>

export function compareVersions(a: string | null | undefined, b: string | null | undefined): -1 | 0 | 1 | null
export function parsePortFlag(value: string | null | undefined): number | null
export function parseArgs(argv: string[]): ParsedArgs
export function resolveDataDir(input: {
  flag?: string
  env: Record<string, string | undefined>
  homeDir: string
  platform: string
}): string
export function serveSettings(input: {
  options: ServeOptions
  env: Record<string, string | undefined>
  homeDir: string
  platform: string
}): ServeSettings
export function childEnv(
  baseEnv: Record<string, string | undefined>,
  dataDir: string,
): Record<string, string | undefined>
export function packageVersion(packageDir?: string): string
export function updateCheckOn(env: Record<string, string | undefined>): boolean
export function updateNotice(current: string | null | undefined, latest: string | null | undefined): string | null
export function latestRegistryVersion(input: {
  env: Record<string, string | undefined>
  fetchImpl?: FetchLike
}): Promise<string | null>
export function cliEnv(baseEnv: Record<string, string | undefined>, dataDir: string): Record<string, string | undefined>
export function serverUrl(host: string, port: string | number): string
export function binaryAsset(input: { platform: string; arch: string }): string | null
export function supportedBinaryPlatforms(): string[]
export function binaryCachePath(input: { version: string; asset: string; platform: string; homeDir: string }): string
export function binaryReleaseUrl(input: { version: string; asset: string; baseUrl?: string }): string
export function checksumFor(sumsText: string, asset: string): string | null
export function glibcProblem(glibc: string | undefined): string | null
export function resolveBinary(input: {
  env: Record<string, string | undefined>
  homeDir: string
  platform: string
  arch: string
  version: string
  glibc?: () => string | undefined
  fetchImpl?: FetchLike
  log?: (message: string) => void
}): Promise<ResolvedBinary>
export function serveCommand(input: {
  binary: string
  settings: ServeSettings
  baseEnv?: Record<string, string | undefined>
}): ChildCommand
export function cliCommand(input: {
  binary: string
  args: string[]
  dataDir: string
  baseEnv?: Record<string, string | undefined>
}): ChildCommand
export function missingPgTools(input: {
  env: Record<string, string | undefined>
  platform: string
  isFile: (file: string) => boolean
}): string[]
export function findAllOnPath(
  command: string,
  input: { pathValue: string | undefined; platform: string; isFile: (file: string) => boolean },
): string[]
export function waitForServer(
  url: string,
  options?: { isGone?: () => boolean; timeoutMs?: number; intervalMs?: number },
): Promise<boolean>
export function main(argv: string[], options?: { version?: string }): Promise<number>
