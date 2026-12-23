// The chat pane's calls about a parked run (items.id=1068), each answered by the real
// command or, in a dev build with the simulation switch on, by the in-memory fake
// (devSimulatedParkedRun.ts). The `import.meta.env.DEV` literal lets a production bundle
// drop the fake entirely.
import { emit } from '@tauri-apps/api/event'
import { commands } from '../bindings'
import { devSimulatedParkedRun, installAnswerReview } from './devSimulatedParkedRun'
import type { ParkReads } from './parkedRun'

export function listMessages(personaId: string, contextKey: string): ReturnType<typeof commands.listMessages> {
  const listed = commands.listMessages(personaId, contextKey)
  if (import.meta.env.DEV) {
    const sim = devSimulatedParkedRun()
    if (sim) {
      installAnswerReview(sim, (runId) => {
        void emit('run-status-update', { focus_run_id: runId, status: 'running', step_display_name: null })
      })
      return listed.then((r) => (r.status === 'ok' ? { ...r, data: sim.messages(r.data) } : r))
    }
  }
  return listed
}

export function getRunStatus(runId: string, personaId: string): ReturnType<typeof commands.getRunStatus> {
  if (import.meta.env.DEV) {
    const faked = devSimulatedParkedRun()?.status(runId)
    if (faked) return Promise.resolve({ status: 'ok', data: faked })
  }
  return commands.getRunStatus(runId, personaId)
}

export function resumeRun(runId: string, personaId: string): ReturnType<typeof commands.resumeRun> {
  if (import.meta.env.DEV) {
    if (devSimulatedParkedRun()?.resume(runId)) return Promise.resolve({ status: 'ok', data: runId })
  }
  return commands.resumeRun({ run_id: runId, persona_id: personaId })
}

export function parkReads(personaId: string): ParkReads {
  return {
    getRunStatus: (runId) => getRunStatus(runId, personaId),
    getRunPark: (runId) => {
      if (import.meta.env.DEV) {
        const faked = devSimulatedParkedRun()?.park(runId)
        if (faked) return Promise.resolve({ status: 'ok', data: faked })
      }
      return commands.getRunPark(personaId, runId)
    },
  }
}
