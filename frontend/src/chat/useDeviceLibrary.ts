// State for the Tech Support device library screen (items.id=891 stage 7), one
// instance per (Persona, Focus): the list, the open device's sheet, the user's
// edits and the two-step purge (preview, then confirm). Every call goes through
// deviceLibraryApi (the real commands or the dev fake) and every device is named
// by its handle. An answer that arrives after the user left its device changes
// nothing on screen (items.id=952, deviceLibraryRules.ts "Late answers").
import { notSavedKind } from '../lib/heldDetail.ts'
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react'
import type { DevicePrivacyLevel, DevicePurgeSummary, DeviceSheet, DeviceSummary } from '../bindings'
import {
  listDevices,
  previewPurge,
  purgeOneDevice,
  readDeviceSheet,
  removeDeviceFact,
  renameOneDevice,
  saveDeviceFact,
  releaseDeviceFact,
  setDeviceLevel,
} from './deviceLibraryApi'
import {
  canPurge,
  deviceErrorKind,
  deviceVisits,
  levelNoticeDismissed,
  levelNotSaved,
  levelSaved,
  levelSaveStore,
  settlePreview,
  settlePurge,
  settleWrite,
  unsavedLevels,
  type DeviceErrorKind,
  type DeviceVisit,
} from './deviceLibraryRules'

export interface DeviceActionError {
  kind: DeviceErrorKind
  message: string
}

export type PurgeStage =
  | { phase: 'idle' }
  | { phase: 'previewing' }
  | { phase: 'confirming'; handle: string; counts: DevicePurgeSummary }
  | { phase: 'purging'; handle: string; counts: DevicePurgeSummary }

export interface DeviceLibraryController {
  listStatus: 'loading' | 'ready' | 'error'
  devices: DeviceSummary[]
  listError: string | null
  /** The open device's handle, or null on the list. */
  selected: string | null
  sheet: DeviceSheet | null
  sheetStatus: 'idle' | 'loading' | 'ready' | 'error'
  sheetError: string | null
  busy: boolean
  actionError: DeviceActionError | null
  purge: PurgeStage
  /** Set after a purge that worked: the counts the screen shows once. */
  purged: DevicePurgeSummary | null
  open: (handle: string) => void
  back: () => void
  rename: (newName: string) => Promise<boolean>
  saveFact: (field: string, value: string, notOne?: boolean) => Promise<boolean>
  /** The value a refused save was for, so "It isn't one" can send it again. */
  refused: { field: string; value: string; kind: string } | null
  releaseFact: (factId: string) => Promise<boolean>
  clearFact: (field: string) => Promise<void>
  /** items.id=952: set the open device's privacy level. */
  setLevel: (level: DevicePrivacyLevel) => Promise<boolean>
  /** items.id=952: the handles of devices whose level could not be saved. */
  unsavedLevels: string[]
  dismissUnsavedLevel: (handle: string) => void
  beginPurge: () => Promise<void>
  cancelPurge: () => void
  confirmPurge: () => Promise<void>
  dismissPurged: () => void
}

// items.id=952: module level, so the line survives closing the screen.
const levelFailures = levelSaveStore()

export function useDeviceLibrary(personaId: string, focusId: string): DeviceLibraryController {
  const [listStatus, setListStatus] = useState<DeviceLibraryController['listStatus']>('loading')
  const [devices, setDevices] = useState<DeviceSummary[]>([])
  const [listError, setListError] = useState<string | null>(null)
  const [selected, setSelected] = useState<string | null>(null)
  const [sheet, setSheet] = useState<DeviceSheet | null>(null)
  const [sheetStatus, setSheetStatus] = useState<DeviceLibraryController['sheetStatus']>('idle')
  const [sheetError, setSheetError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [actionError, setActionError] = useState<DeviceActionError | null>(null)
  const [refused, setRefused] = useState<DeviceLibraryController['refused']>(null)
  const [purge, setPurge] = useState<PurgeStage>({ phase: 'idle' })
  const [purged, setPurged] = useState<DevicePurgeSummary | null>(null)
  // Request tokens: an answer for a Persona, Focus or device that is no longer
  // shown is dropped.
  const listToken = useRef(0)
  const sheetToken = useRef(0)
  const [visits] = useState(deviceVisits)
  const scope = `${personaId}|${focusId}`
  const levelSaves = useSyncExternalStore(levelFailures.subscribe, () => levelFailures.get(scope))

  const loadList = useCallback(() => {
    const token = ++listToken.current
    return listDevices(personaId, focusId).then((r) => {
      if (token !== listToken.current) return
      if (r.status === 'ok') {
        setDevices(r.data)
        setListError(null)
        setListStatus('ready')
      } else {
        setListError(r.error)
        setListStatus('error')
      }
    })
  }, [personaId, focusId])

  const loadSheet = useCallback(
    (handle: string) => {
      const token = ++sheetToken.current
      setSheetStatus('loading')
      return readDeviceSheet(personaId, focusId, handle).then((r) => {
        if (token !== sheetToken.current) return
        if (r.status === 'ok') {
          setSheet(r.data)
          setSheetError(null)
          setSheetStatus('ready')
        } else {
          setSheet(null)
          setSheetError(r.error)
          setSheetStatus('error')
        }
      })
    },
    [personaId, focusId],
  )

  // The caller remounts this hook's component (a `key`) when the Persona or the
  // Focus changes, so state never carries over and this only has to fetch.
  useEffect(() => {
    void loadList()
  }, [loadList])

  const fail = useCallback((code: string) => {
    setActionError({ kind: deviceErrorKind(code), message: code })
  }, [])

  const open = useCallback(
    (handle: string) => {
      visits.show(handle)
      setSelected(handle)
      setSheet(null)
      setBusy(false)
      setActionError(null)
      setPurge({ phase: 'idle' })
      setPurged(null)
      void loadSheet(handle)
    },
    [visits, loadSheet],
  )

  const back = useCallback(() => {
    visits.show(null)
    sheetToken.current++
    setSelected(null)
    setSheet(null)
    setSheetStatus('idle')
    setBusy(false)
    setActionError(null)
    setPurge({ phase: 'idle' })
    void loadList()
  }, [visits, loadList])

  // The four writes: busy while in flight, then the sheet is read again.
  const write = useCallback(
    (
      at: DeviceVisit,
      handle: string,
      call: () => ReturnType<typeof removeDeviceFact | typeof renameOneDevice | typeof saveDeviceFact>,
      failed: (code: string) => void,
    ) => {
      setBusy(true)
      setActionError(null)
      return settleWrite(at, call(), {
        idle: () => setBusy(false),
        failed,
        reload: () => loadSheet(handle),
        refreshList: loadList,
      })
    },
    [loadSheet, loadList],
  )

  const rename = useCallback(
    async (newName: string) => {
      if (!selected) return false
      return write(
        visits.begin(selected),
        selected,
        () => renameOneDevice(personaId, focusId, selected, newName),
        fail,
      )
    },
    [selected, personaId, focusId, visits, write, fail],
  )

  const saveFact = useCallback(
    async (field: string, value: string, notOne = false) => {
      if (!selected) return false
      setRefused(null)
      return write(
        visits.begin(selected),
        selected,
        () => saveDeviceFact(personaId, focusId, selected, field, value, notOne),
        (code) => {
          const kind = notSavedKind(code)
          if (kind !== null) setRefused({ field, value, kind })
          fail(code)
        },
      )
    },
    [selected, personaId, focusId, visits, write, fail],
  )

  const releaseFact = useCallback(
    async (factId: string) => {
      if (!selected) return false
      return write(
        visits.begin(selected),
        selected,
        () => releaseDeviceFact(personaId, factId),
        fail,
      )
    },
    [selected, personaId, visits, write, fail],
  )

  const clearFact = useCallback(
    async (field: string) => {
      if (!selected) return
      await write(
        visits.begin(selected),
        selected,
        () => removeDeviceFact(personaId, focusId, selected, field),
        fail,
      )
    },
    [selected, personaId, focusId, visits, write, fail],
  )

  // items.id=952: a save that fails is also kept for the device list, whether or not
  // the user is still on the device.
  const setLevel = useCallback(
    async (level: DevicePrivacyLevel) => {
      if (!selected) return false
      const request = levelFailures.nextRequest()
      const save = () =>
        setDeviceLevel(personaId, focusId, selected, level).then((r) => {
          const note = r.status === 'ok' ? levelSaved : levelNotSaved
          levelFailures.update(scope, (s) => note(s, selected, request))
          return r
        })
      return write(
        visits.begin(selected),
        selected,
        save,
        fail,
      )
    },
    [selected, personaId, focusId, scope, visits, write, fail],
  )

  const dismissUnsavedLevel = useCallback(
    (handle: string) => levelFailures.update(scope, (s) => levelNoticeDismissed(s, handle)),
    [scope],
  )

  // Step one of a purge: ask the backend what it would remove, then show it.
  const beginPurge = useCallback(async () => {
    if (!selected) return
    const at = visits.begin(selected)
    setActionError(null)
    setPurge({ phase: 'previewing' })
    await settlePreview(at, previewPurge(personaId, focusId, selected), {
      failed: (code) => {
        setPurge({ phase: 'idle' })
        fail(code)
      },
      confirm: (counts) => setPurge({ phase: 'confirming', handle: selected, counts }),
    })
  }, [selected, personaId, focusId, visits, fail])

  const cancelPurge = useCallback(() => setPurge({ phase: 'idle' }), [])

  // Step two: the user confirmed. A refusal because a chat is still going leaves
  // the confirmation showing so the user can press Delete again.
  const confirmPurge = useCallback(async () => {
    if (!selected || purge.phase !== 'confirming') return
    if (!canPurge(selected, sheet?.device.handle, purge.handle)) return
    const { counts } = purge
    const at = visits.begin(selected)
    setActionError(null)
    setPurge({ phase: 'purging', handle: selected, counts })
    await settlePurge(at, purgeOneDevice(personaId, focusId, selected), {
      failed: (code) => {
        setPurge({ phase: 'confirming', handle: selected, counts })
        fail(code)
      },
      leave: (removed) => {
        visits.show(null)
        sheetToken.current++
        setPurged(removed)
        setPurge({ phase: 'idle' })
        setSelected(null)
        setSheet(null)
        setSheetStatus('idle')
        setBusy(false)
        setActionError(null)
      },
      refreshList: loadList,
    })
  }, [selected, sheet, purge, personaId, focusId, visits, loadList, fail])

  const dismissPurged = useCallback(() => setPurged(null), [])

  return {
    listStatus,
    devices,
    listError,
    selected,
    sheet,
    sheetStatus,
    sheetError,
    busy,
    actionError,
    refused: actionError?.kind === 'not_saved' ? refused : null,
    releaseFact,
    purge,
    purged,
    open,
    back,
    rename,
    saveFact,
    clearFact,
    setLevel,
    unsavedLevels: unsavedLevels(levelSaves),
    dismissUnsavedLevel,
    beginPurge,
    cancelPurge,
    confirmPurge,
    dismissPurged,
  }
}
