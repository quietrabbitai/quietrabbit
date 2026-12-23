// The calls the parked-run read makes (items.id=1068).
import { commands } from '../bindings'
import type { ParkReads } from './parkedRun'

export function parkReads(personaId: string): ParkReads {
  return {
    getRunStatus: (runId) => commands.getRunStatus(runId, personaId),
    getRunPark: (runId) => commands.getRunPark(personaId, runId),
  }
}
