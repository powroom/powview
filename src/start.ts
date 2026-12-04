import { createStart } from '@tanstack/react-start'

// The explorer is a highly interactive client app: render pages in the browser. This is the only
// setting the reference server still needs; its REST handlers live in src/routes/api, and its
// browser transport is src/api/client.ts (same-origin fetch to /api).
export const startInstance = createStart(() => ({
  defaultSsr: false,
}))
