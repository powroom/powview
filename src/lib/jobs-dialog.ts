import { create } from '@/lib/create-store'

/** Whether the jobs panel is open. Page state only, never persisted. */
export const useJobsDialog = create<{ open: boolean; setOpen: (open: boolean) => void }>()((set) => ({
  open: false,
  setOpen: (open) => set({ open }),
}))
