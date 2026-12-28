// The app version and the shapes of the update check the server reports.

/** Set at build time from package.json (vite.config.ts); the test setup (src/test-setup.ts) sets it for tests. */
export const APP_VERSION: string = __POWVIEW_VERSION__

/** How pow/view was installed. Set by the environment: POWVIEW_INSTALL=docker (the image), npm (the launcher), or unset. */
export type InstallMethod = 'docker' | 'npm' | 'source'

export interface ReleaseInfo {
  version: string
  url: string
  publishedAt: string
  notes: string
}

export interface UpdateInfo {
  current: string
  install: InstallMethod
  /** the newer release, or null when there is none (or the check is off or failed) */
  latest: ReleaseInfo | null
}
