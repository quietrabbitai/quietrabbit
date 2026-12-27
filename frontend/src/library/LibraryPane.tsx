// Real Library output-viewer -- items.id=404 reworked this from a bare
// list -> full-pane-detail view (a click replaced the whole list with
// LibraryOutputDetail, Back button to return) into the row-stack/
// action-pane pattern History (HistoryScreen.tsx) uses: rows stay listed,
// selecting one reveals its own [View]/[Copy] actions inline, and a
// bottom action-pane (not a full-pane swap) shows whichever action was
// clicked -- "adapted for documents" per the design doc's own framing of
// Library's internal rework (items.id=397(a)). The mockup
// (Working/LIBRARY_ROW_INTEGRATION_MOCKUP_20260902.html) only shows this
// pattern applied to identity-hierarchy rows, not documents -- this
// mapping (row = one document, actions = View/Copy, matching the two real
// actions this screen already had) is this item's own extrapolation of
// "same pattern" onto Library's existing two actions, not something the
// mockup itself specifies.
//
// items.id=568 (decisions.id=834): this component no longer owns its own
// persona selection. The consolidated Library screen (HistoryScreen.tsx)
// now mounts one PersonaPillRow (Library's own local-filter variant, per
// decisions.id=833) governing every one of its views, not just Documents
// -- so that selector moved up to the parent. This component just takes
// the already-resolved `personaId` as a prop; the parent only mounts it
// once a persona is actually selected, so there's no null case to handle
// here any more. (Previously: items.id=543 gave this component its own
// local persona filter, decoupled from activePersonaId, specifically so
// browsing Library couldn't silently switch/lose the user's open Chat
// conversation -- that reasoning is unchanged, it's just enforced one
// level up now.)

import { isDamagedFileText, thrownText } from '../lib/commandError'
import { useCallback, useEffect, useRef, useState, useLayoutEffect } from 'react'
import { open } from '@tauri-apps/plugin-dialog'
import { useTranslation } from 'react-i18next'
import { commands, type OutputInfo } from '../bindings'
import { DraftNote } from '../chat/DraftNote'
import { DocumentRow, getDocumentLinkName } from './DocumentRow'
import { latestReads, type ReadToken } from '../lib/reads'
import './LibraryPane.css'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'
import { importOutcome, importReport } from './importOutcome.ts'
import { escapeClosesView } from './viewClose.ts'
import { ExportPanel } from './ExportPanel'
import { BroughtIntoView } from './BroughtIntoView'
import { useCopyReview } from '../copyReview/useCopyReview'
import { useCopyGestures } from '../copyReview/useCopyGestures'
import { CopyReviewModal } from '../copyReview/CopyReviewModal'
import { CopyReviewNotice } from '../copyReview/CopyReviewNotice'

export interface LibraryPaneProps {
  userId: string
  /** The persona this Documents view is scoped to -- resolved by the
   *  parent Library screen's own PersonaPillRow selection. The parent
   *  never mounts this component without one selected. */
  personaId: string
}

type LibraryAction = 'view' | 'import' | 'export' | null

// items.id=558: the two Library views -- qr_generated is the existing
// default, external_ingested is the new Imported view. Mirrors
// OutputInfo.source's own two values (items.id=383) exactly, so this type
// is passed straight through to listOutputs' `source` param.
type LibrarySourceView = 'qr_generated' | 'external_ingested'

// items.id=573 -- DocumentRow lineage display + cross-row navigation,
// per DOCUMENTROW_LINEAGE_DESIGN_20260924.md's Transitions section.
interface DocumentLineage {
  backward: OutputInfo | null
  forward: OutputInfo[]
}

// Backward-link semantics differ by relationship type and are NOT
// symmetric in the backend: get_predecessor only answers the `update`
// case (reverse lookup on superseded_by). `fork`'s backward link is a
// direct field read -- parent_output_id is already on the row, fetched
// via a plain getOutput call rather than get_predecessor. `prime`/
// `reference` never have a backward link. `continue_draft` gets no
// lineage UI at all (same row before/after -- nothing relational to
// display), so it skips fetching entirely rather than just hiding the
// result.
function useDocumentLineage(
  output: OutputInfo | null,
  userId: string,
  personaId: string,
): DocumentLineage {
  const [lineage, setLineage] = useState<DocumentLineage>({ backward: null, forward: [] })

  useEffect(() => {
    if (output === null || output.document_relationship === 'continue_draft') {
      setLineage({ backward: null, forward: [] })
      return
    }

    let cancelled = false

    const backward: Promise<OutputInfo | null> =
      output.document_relationship === 'fork' && output.parent_output_id !== null
        ? commands
            .getOutput(output.parent_output_id,personaId)
            .then((r) => (r.status === 'ok' ? r.data : null))
        : output.document_relationship === 'update'
          ? commands
              .getPredecessor(output.id,personaId)
              .then((r) => (r.status === 'ok' ? r.data : null))
          : Promise.resolve(null)

    const forward = commands
      .listForwardLinks(output.id,personaId)
      .then((r) => (r.status === 'ok' ? r.data : []))

    Promise.all([backward, forward]).then(([b, f]) => {
      if (!cancelled) setLineage({ backward: b, forward: f })
    })

    return () => {
      cancelled = true
    }
  }, [output, userId, personaId])

  return lineage
}

// Shared by both navigation surfaces (row-actions inline area and the
// document header shown while View is open) -- renders nothing if there's
// nothing to show, matching the "earn its place" framing for a row with no
// real lineage. `openView` distinguishes Surface 1 (select-in-place) from
// Surface 2 (jump-into-View) per the design doc's Transitions section.
function LineageLinks({
  lineage,
  onNavigate,
  openView,
}: {
  lineage: DocumentLineage
  onNavigate: (target: OutputInfo, openView: boolean) => void
  openView: boolean
}) {
  const { t } = useTranslation()

  if (lineage.backward === null && lineage.forward.length === 0) return null

  return (
    <>
      {lineage.backward && (
        <button
          type="button"
          className="library-pane__lineage-link"
          onClick={() => onNavigate(lineage.backward as OutputInfo, openView)}
        >
          {t('navShell.libraryPane.lineageBackwardLink', {
            name: getDocumentLinkName(lineage.backward, t),
          })}
        </button>
      )}
      {lineage.forward.map((target) => (
        <button
          key={target.id}
          type="button"
          className="library-pane__lineage-link"
          onClick={() => onNavigate(target, openView)}
        >
          {t('navShell.libraryPane.lineageForwardLink', {
            name: getDocumentLinkName(target, t),
          })}
        </button>
      ))}
    </>
  )
}

export function LibraryPane({ userId, personaId }: LibraryPaneProps) {
  const { t } = useTranslation()
  const [sourceView, setSourceView] = useState<LibrarySourceView>('qr_generated')
  const [otherSourceHasDocs, setOtherSourceHasDocs] = useState(false)
  // Handoff 4 task 16 (FE-4): one token set per read, newest answer wins.
  const [listReads] = useState(latestReads)
  const [probeReads] = useState(latestReads)
  const [viewReads] = useState(latestReads)
  const [outputs, setOutputs] = useState<OutputInfo[]>([])
  const [listError, setListError] = useState<string | null>(null)
  const [selectedOutputId, setSelectedOutputId] = useState<string | null>(null)
  const [action, setAction] = useState<LibraryAction>(null)
  const [viewedOutput, setViewedOutput] = useState<OutputInfo | null>(null)
  const [viewError, setViewError] = useState<string | null>(null)
  // items.id=498 (decisions.id=1011 point 6): copying is sharing, so the whole
  // document and selected text go through the same review as chat. A long
  // document outlasts the clipboard's click window and ends in "Copy now".
  const copyReview = useCopyReview(personaId, 'offer')
  const { run: runCopyReview, reset: resetCopyReview, state: copyState } = copyReview
  const [copyReads] = useState(latestReads)
  // Why the document's text could not be read for a copy.
  const [copyError, setCopyError] = useState<string | null>(null)
  const contentRef = useRef<HTMLPreElement>(null)
  const blockContentDrag = useCopyGestures(
    () => contentRef.current,
    (text) => runCopyReview(text, 'native'),
  )
  // Drops a copy that is pending: its document is no longer the one chosen.
  const dropCopy = useCallback(() => {
    copyReads.cancel()
    resetCopyReview()
    setCopyError(null)
  }, [copyReads, resetCopyReview])
  const [importStatus, setImportStatus] = useState<
    'pending' | 'success' | 'error' | 'duplicate' | null
  >(null)
  const [importError, setImportError] = useState<string | null>(null)
  // items.id=596: the earlier import with the same content, and the picked file,
  // so "Import anyway" can send it again with import_duplicate set.
  const [duplicateOf, setDuplicateOf] = useState<{
    outputId: string
    name: string | null
    path: string
  } | null>(null)

  // items.id=1088: an import belongs to the selection it was started on. One that
  // ends after that selection is left reports above the list instead.
  const [importReads] = useState(latestReads)
  const [lateImport, setLateImport] = useState<{
    personaId: string
    status: 'error' | 'duplicate'
    detail: string | null
  } | null>(null)
  // One token per selection, not per import: a second import of the same
  // document does not silence the first.
  const selectionRead = useRef<ReadToken | null>(null)
  const importRead = useCallback(
    () => (selectionRead.current ??= importReads.begin()),
    [importReads],
  )
  const personaRef = useRef(personaId)
  const sourceViewRef = useRef(sourceView)
  useEffect(() => {
    personaRef.current = personaId
    sourceViewRef.current = sourceView
  })

  // Drops what was started for the selection being left.
  const dropSelectionReads = useCallback(() => {
    dropCopy()
    importReads.cancel()
    selectionRead.current = null
    setLateImport(null)
  }, [dropCopy, importReads])

  // items.id=573: set when a lineage link jumps across the qr_generated/
  // external_ingested toggle -- the sourceView-change effect below resets
  // selection and re-fetches `outputs` from scratch, so the actual
  // selection can't happen until the target is confirmed present in that
  // fresh list (see the effect further down).
  const [pendingLineageTarget, setPendingLineageTarget] = useState<{
    outputId: string
    openView: boolean
  } | null>(null)

  const resetSelection = useCallback(() => {
    setSelectedOutputId(null)
    setAction(null)
    setViewedOutput(null)
    setViewError(null)
    dropSelectionReads()
    setImportStatus(null)
    setImportError(null)
  }, [dropSelectionReads])

  // items.id=558: switching Persona always lands back on the default
  // qr_generated view, per the design's own "resetting to the default
  // qr_generated view on persona switch" -- an Imported-view selection
  // from one Persona shouldn't silently carry over to the next.
  useEffect(() => {
    setSourceView('qr_generated')
  }, [userId, personaId])

  // Re-fetch on mount / identity / source-view change, mirrors ChatPane.tsx's
  // own identity-keyed re-fetch effect.
  useEffect(() => {
    setOutputs([])
    setListError(null)
    resetSelection()

    // items.id=404 / items.id=558: passes all 6 params explicitly. `source`
    // is sourceView itself now rather than a hardcoded null -- list_outputs
    // treats a missing source as 'qr_generated' anyway, but making the
    // param explicit keeps this call site honest about which of the two
    // views it's asking for.
    // Handoff 4 task 16 (FE-4): an older list never overwrites a newer one.
    const read = listReads.begin()
    commands.listOutputs(personaId, null, null, null, sourceView).then((result) => {
      if (read.stale) return
      if (result.status === 'ok') {
        setOutputs(result.data)
      } else {
        setListError(result.error)
      }
    })
    return () => listReads.cancel()
  }, [userId, personaId, sourceView, resetSelection, listReads])

  // items.id=558: probes the *other* source so the "View imported
  // documents ->" / "View library ->" entry point can stay hidden unless
  // it actually leads somewhere.
  useEffect(() => {
    setOtherSourceHasDocs(false)

    const otherSource: LibrarySourceView =
      sourceView === 'qr_generated' ? 'external_ingested' : 'qr_generated'
    const read = probeReads.begin()
    commands.listOutputs(personaId, null, null, null, otherSource).then((result) => {
      if (read.stale) return
      if (result.status === 'ok') {
        setOtherSourceHasDocs(result.data.length > 0)
      }
    })
    return () => probeReads.cancel()
  }, [userId, personaId, sourceView, probeReads])

  // View action -- re-fetches via getOutput rather than trusting the list
  // row's own cached content, matching ChatPane's reconcile-over-cache
  // discipline and giving Privacy Guardian a fresh per-access check point.
  useEffect(() => {
    if (action !== 'view' || selectedOutputId === null) return
    setViewedOutput(null)
    setViewError(null)
    const read = viewReads.begin()
    commands.getOutput(selectedOutputId,personaId).then((result) => {
      if (read.stale) return
      if (result.status === 'ok') {
        setViewedOutput(result.data)
      } else {
        setViewError(result.error)
      }
    })
    return () => viewReads.cancel()
  }, [action, selectedOutputId, userId, personaId, viewReads])

  // items.id=573, Surface 1 -- inline actions area: computed for whichever
  // row is selected, regardless of which action (if any) is currently open.
  const selectedOutput = outputs.find((o) => o.id === selectedOutputId) ?? null
  const selectedLineage = useDocumentLineage(selectedOutput, userId, personaId)

  // items.id=573, Surface 2 -- document header: computed for the row
  // actually being viewed, gated on View being open so Import doesn't
  // trigger a wasted lineage fetch.
  const viewedLineage = useDocumentLineage(
    action === 'view' ? viewedOutput : null,
    userId,
    personaId,
  )

  // Shared by handleSelectRow-equivalent lineage jumps (Surface 1: openView
  // false, mimics handleSelectRow exactly; Surface 2: openView true, jumps
  // straight into View) and by the cross-sourceView completion effect below.
  const applyLineageSelection = useCallback((outputId: string, openView: boolean) => {
    setSelectedOutputId(outputId)
    setAction(openView ? 'view' : null)
    setViewedOutput(null)
    setViewError(null)
    dropSelectionReads()
    setImportStatus(null)
    setImportError(null)
  }, [dropSelectionReads])

  // Completes a cross-sourceView lineage jump once the target is confirmed
  // present in the freshly-loaded `outputs` list (see navigateToLineageTarget
  // below for why this can't happen in the same tick as setSourceView).
  useEffect(() => {
    if (!pendingLineageTarget) return
    const match = outputs.find((o) => o.id === pendingLineageTarget.outputId)
    if (!match) return
    applyLineageSelection(match.id, pendingLineageTarget.openView)
    setPendingLineageTarget(null)
  }, [outputs, pendingLineageTarget, applyLineageSelection])

  // items.id=1088: back to the list, at the row the document was opened from.
  // items.id=1098: an open document takes the place of the list, so its row can
  // be focused only once the list is shown again. The export panel closes with
  // the list on screen: its row is focused at once, and nothing is stored.
  const paneRef = useRef<HTMLElement>(null)
  const viewRef = useRef<HTMLDivElement>(null)
  const closeRef = useRef<HTMLButtonElement>(null)
  const returnTo = useRef<string | null>(null)
  const viewing = action === 'view'
  const toRow = useCallback((outputId: string | null) => {
    const row = paneRef.current?.querySelector<HTMLElement>(`[data-output-id="${outputId}"]`)
    row?.scrollIntoView({ block: 'nearest' })
    row?.focus()
  }, [])
  const closeView = useCallback(() => {
    if (viewing) returnTo.current = selectedOutputId
    else toRow(selectedOutputId)
    setAction(null)
    setViewedOutput(null)
    setViewError(null)
  }, [viewing, selectedOutputId, toRow])

  useLayoutEffect(() => {
    if (viewing) {
      // The button that opened it is hidden now: the keyboard follows.
      viewRef.current?.scrollIntoView({ block: 'nearest' })
      closeRef.current?.focus({ preventScroll: true })
      return
    }
    if (returnTo.current === null) return
    toRow(returnTo.current)
    returnTo.current = null
  }, [viewing, selectedOutputId, toRow])

  // 'Copy document': the stored text, read fresh, then the review.
  const handleCopy = useCallback(() => {
    if (selectedOutputId === null) return
    setCopyError(null)
    const read = copyReads.begin()
    commands.getOutput(selectedOutputId, personaId).then((result) => {
      if (read.stale) return
      if (result.status !== 'ok') {
        setCopyError(result.error)
      } else if (result.data.content === null) {
        setCopyError(t('copyReview.noText'))
      } else {
        runCopyReview(result.data.content, 'button')
      }
    })
  }, [selectedOutputId, personaId, copyReads, runCopyReview, t])

  // Import new version (decisions.id=827/items.id=565): the native picker
  // itself is the only gate -- no extra confirmation dialog, and no
  // sensitivity/focus picker either. decisions.id=827 confirmed the button
  // only renders when a document is selected (enforced again below in JSX),
  // so the Focus and sensitivity always have a source to inherit from -- there's
  // no unselected case for a picker to disambiguate. Every picked file is
  // passed to store_ingested_document as file_path (never content, unlike
  // the old hidden-input/File.text() flow this replaces) -- the backend
  // already mirrors text extensions and real-extracts PDF/.docx
  // (items.id=386) uniformly off the file's own extension regardless of
  // which parameter supplied it, so no extension allowlist is needed
  // client-side any more. This also fixes original_filename for text files:
  // the content path always hardcoded "pasted-content.txt".
  // Stores the picked file and links it as the selected document's new version.
  // items.id=596: an exact duplicate of an earlier import in this Persona is not
  // stored unless importDuplicate is set; the pane shows a notice instead.
  const runImport = useCallback(
    (path: string, importDuplicate: boolean, read: ReadToken = importRead()) => {
      if (selectedOutputId === null) return
      const selected = outputs.find((o) => o.id === selectedOutputId)

      // items.id=1088: every status of this import goes through here.
      const report = (status: 'pending' | 'success' | 'error' | 'duplicate', detail: string | null) => {
        const where = importReport(status, read.stale, personaRef.current === personaId)
        if (where === 'here') {
          setAction('import')
          setImportStatus(status)
          setImportError(status === 'error' ? detail : null)
        } else if (where === 'above' && (status === 'error' || status === 'duplicate')) {
          setLateImport({ personaId, status, detail })
        }
      }

      setLateImport(null)
      if (!read.stale) setDuplicateOf(null)
      report('pending', null)

      if (!selected) {
        report('error', t('navShell.libraryPane.importMissingFocusError'))
        return
      }

      // The file is stored and linked whatever is selected by then.
      return commands
        .storeIngestedDocument(
          personaId,
          selected.home_focus_id,
          selected.project_entity_id,
          selected.sensitivity,
          null,
          path,
          importDuplicate,
        )
        .then((storeResult) => {
          if (storeResult.status !== 'ok') {
            report('error', storeResult.error)
            return
          }
          const outcome = importOutcome(storeResult.data)
          if (outcome.kind === 'duplicate') {
            if (!read.stale) {
              setDuplicateOf({
                outputId: outcome.earlierOutputId,
                name: outcome.earlierName,
                path,
              })
            }
            report('duplicate', outcome.earlierName)
            return
          }
          if (outcome.kind === 'malformed') {
            report('error', '')
            return
          }
          return commands
            .updateActiveDocument(outcome.outputId, selectedOutputId, personaId)
            .then((linkResult) => {
              if (linkResult.status !== 'ok') {
                report('error', linkResult.error)
                return
              }
              report('success', null)
              if (personaRef.current !== personaId) return
              const list = listReads.begin()
              commands.listOutputs(personaId, null, null, null, sourceViewRef.current).then((result) => {
                if (list.stale) return
                if (result.status === 'ok') setOutputs(result.data)
              })
            })
        })
        .catch((err: unknown) => report('error', thrownText(err)))
    },
    [selectedOutputId, personaId, outputs, t, importRead, listReads],
  )

  const handleImportClick = useCallback(() => {
    if (selectedOutputId === null) return
    // Taken before the picker: the selection can change while it is open.
    const read = importRead()

    open({ multiple: false, directory: false })
      .then((path) => {
        if (path === null) return // dialog cancelled
        return runImport(path, false, read)
      })
      .catch((err: unknown) => {
        if (read.stale) return
        setAction('import')
        setImportStatus('error')
        setImportError(thrownText(err))
      })
  }, [selectedOutputId, runImport, importRead])

  // items.id=596: "Import anyway" sends the same file again, allowing the duplicate.
  const handleImportAnyway = useCallback(() => {
    if (duplicateOf === null) return
    void runImport(duplicateOf.path, true)
  }, [duplicateOf, runImport])

  // items.id=1051: a saved export shows its mark on the row.
  const refreshList = useCallback(() => {
    const read = listReads.begin()
    commands.listOutputs(personaId, null, null, null, sourceViewRef.current).then((result) => {
      if (read.stale) return
      if (result.status === 'ok') setOutputs(result.data)
    })
  }, [personaId, listReads])

  // items.id=558: the discoverable entry point toggles between the two
  // views -- no separate "close" affordance needed, since re-clicking it
  // from the Imported view just flips straight back.
  const handleToggleSourceView = () => {
    setSourceView((prev) => (prev === 'qr_generated' ? 'external_ingested' : 'qr_generated'))
  }

  const handleSelectRow = (outputId: string) => {
    if (outputId === selectedOutputId) {
      resetSelection()
      return
    }
    setSelectedOutputId(outputId)
    setAction(null)
    setViewedOutput(null)
    setViewError(null)
    dropSelectionReads()
    setImportStatus(null)
    setImportError(null)
  }

  // items.id=573: entry point for both lineage surfaces. A link may cross
  // the qr_generated/external_ingested toggle (decisions.id=826, Update is
  // bidirectional across source types) -- when it does, setSourceView fires
  // first and the pending-target effect above finishes the selection once
  // the new list has loaded, since the sourceView-change effect resets
  // selection and refetches `outputs` from scratch in the same tick.
  const navigateToLineageTarget = useCallback(
    (target: OutputInfo, openView: boolean) => {
      const targetSourceView = target.source as LibrarySourceView
      if (targetSourceView !== sourceView) {
        setPendingLineageTarget({ outputId: target.id, openView })
        setSourceView(targetSourceView)
        return
      }
      applyLineageSelection(target.id, openView)
    },
    [sourceView, applyLineageSelection],
  )

  // items.id=596: "Open it" on the duplicate notice goes to the earlier import,
  // which is always in the Imported view, the same way a lineage link does.
  const handleOpenDuplicate = useCallback(() => {
    if (duplicateOf === null) return
    const target = duplicateOf.outputId
    setDuplicateOf(null)
    setImportStatus(null)
    if (sourceView !== 'external_ingested') {
      setPendingLineageTarget({ outputId: target, openView: true })
      setSourceView('external_ingested')
      return
    }
    applyLineageSelection(target, true)
  }, [duplicateOf, sourceView, applyLineageSelection])

  const otherSourceLinkKey =
    sourceView === 'qr_generated'
      ? 'navShell.libraryPane.viewImportedLink'
      : 'navShell.libraryPane.viewLibraryLink'

  // items.id=1098: what belongs to the chosen row is drawn under it. While its
  // document is open, the copy notice stands beside Close instead.
  const copyNotice = (copyError !== null || copyState.phase !== 'idle') && (
    <div className="library-pane__action-pane">
      {copyError !== null && (
        <p role="alert" className="library-pane__copy-error">
          {sharedErrorText(t, copyError)}
        </p>
      )}
      <CopyReviewNotice review={copyReview} />
    </div>
  )
  const rowPanels = (
    <>
      {copyNotice && <BroughtIntoView>{copyNotice}</BroughtIntoView>}
      {action === 'export' && selectedOutputId !== null && (
        <BroughtIntoView key={selectedOutputId}>
          <ExportPanel
            outputId={selectedOutputId}
            personaId={personaId}
            onSaved={refreshList}
            onClose={closeView}
          />
        </BroughtIntoView>
      )}
      {action === 'import' && (
        <BroughtIntoView>
          <div className="library-pane__action-pane">
            {importStatus === 'pending' && <p>{t('navShell.libraryPane.importPending')}</p>}
            {importStatus === 'success' && <p>{t('navShell.libraryPane.importSuccess')}</p>}
            {importStatus === 'duplicate' && duplicateOf !== null && (
              <output>
                <p>
                  {duplicateOf.name === null
                    ? t('navShell.libraryPane.importDuplicateNoticeNoName')
                    : t('navShell.libraryPane.importDuplicateNotice', { name: duplicateOf.name })}
                </p>
                <button type="button" onClick={handleOpenDuplicate}>
                  {t('navShell.libraryPane.importDuplicateOpen')}
                </button>
                <button type="button" onClick={handleImportAnyway}>
                  {t('navShell.libraryPane.importDuplicateImportAnyway')}
                </button>
              </output>
            )}
            {importStatus === 'error' && (
              <p role="alert" className="library-pane__copy-error">
                {sharedErrorText(t, importError ?? '')}
              </p>
            )}
          </div>
        </BroughtIntoView>
      )}
    </>
  )
  const rowListed = outputs.some((o) => o.id === selectedOutputId)

  return (
    <section
      className="library-pane"
      aria-label={t('navShell.libraryPane.listHeading')}
      ref={paneRef}
      onKeyDown={(e) => {
        const saving = paneRef.current?.querySelector('[data-export-saving]') != null
        if (!escapeClosesView(e.key, action, copyState.phase, saving)) return
        e.preventDefault()
        closeView()
      }}
    >
      <div className="library-pane__heading-row">
        <h2 className="library-pane__heading">
          {t(
            sourceView === 'qr_generated'
              ? 'navShell.libraryPane.listHeading'
              : 'navShell.libraryPane.importedListHeading',
          )}
        </h2>
        {/* items.id=558: shown next to the heading once there's a list
         *  to look at; when the current view is empty this same link
         *  collapses into the empty-state message below instead. */}
        {otherSourceHasDocs && outputs.length > 0 && (
          <button
            type="button"
            className="library-pane__link-button"
            onClick={handleToggleSourceView}
          >
            {t(otherSourceLinkKey)}
          </button>
        )}
      </div>
      {isDamagedFileText(listError) && <p>{t('screenErrors.hiddenWhileDamaged')}</p>}
      {listError && !isDamagedFileText(listError) && (
        <p role="alert">{t('navShell.libraryPane.listLoadError', { message: sharedErrorText(t, listError) })}</p>
      )}
      {outputs.length === 0 && !listError && (
        <p>
          {t(
            sourceView === 'qr_generated'
              ? 'navShell.libraryPane.emptyList'
              : 'navShell.libraryPane.emptyListImported',
          )}
          {otherSourceHasDocs && (
            <>
              {' '}
              <button
                type="button"
                className="library-pane__link-button"
                onClick={handleToggleSourceView}
              >
                {t(otherSourceLinkKey)}
              </button>
            </>
          )}
        </p>
      )}
      {lateImport !== null && lateImport.personaId === personaId && (
        <p role="alert" className="library-pane__copy-error">
          {lateImport.status === 'error'
            ? t('navShell.libraryPane.importElsewhereError', {
                message: sharedErrorText(t, lateImport.detail ?? ''),
              })
            : lateImport.detail === null
              ? t('navShell.libraryPane.importDuplicateNoticeNoName')
              : t('navShell.libraryPane.importDuplicateNotice', { name: lateImport.detail })}
        </p>
      )}
      {outputs.length > 0 && (
        <ul className="library-pane__list" hidden={viewing}>
          {outputs.map((output) => (
            <li key={output.id} className="library-pane__list-item">
              <DocumentRow
                output={output}
                selected={output.id === selectedOutputId}
                onSelect={() => handleSelectRow(output.id)}
              />
              {output.id === selectedOutputId && (
                <div className="library-pane__row-actions">
                  <button type="button" onClick={() => setAction('view')}>
                    {t('navShell.libraryPane.viewButton')}
                  </button>
                  <button
                    type="button"
                    onClick={handleCopy}
                    disabled={
                      copyState.phase === 'scanning' || copyState.phase === 'awaiting-consent'
                    }
                  >
                    {t('navShell.libraryPane.copyButton')}
                  </button>
                  {/* decisions.id=1011: the user's own documents, not imports. */}
                  {output.source === 'qr_generated' && (
                    <button type="button" onClick={() => setAction('export')}>
                      {t('navShell.libraryPane.export.button')}
                    </button>
                  )}
                  <span className="library-pane__row-actions-divider" aria-hidden="true" />
                  <button type="button" onClick={handleImportClick}>
                    {t('navShell.libraryPane.importButton')}
                  </button>
                </div>
              )}
              {output.id === selectedOutputId &&
                (selectedLineage.backward !== null || selectedLineage.forward.length > 0) && (
                  <div className="library-pane__row-lineage">
                    <LineageLinks
                      lineage={selectedLineage}
                      onNavigate={navigateToLineageTarget}
                      openView={false}
                    />
                  </div>
                )}
              {output.id === selectedOutputId && !viewing && rowPanels}
            </li>
          ))}
        </ul>
      )}

      {viewing && (
        // Focusable, so a click on the text keeps the keyboard in the pane.
        <div className="library-pane__action-pane library-pane__view" tabIndex={-1} ref={viewRef}>
          <div className="library-pane__view-bar">
            <button type="button" className="library-pane__close" onClick={closeView} ref={closeRef}>
              {t('navShell.libraryPane.closeView')}
            </button>
            {copyNotice}
          </div>
          {(viewedLineage.backward !== null || viewedLineage.forward.length > 0) && (
            <div className="library-pane__document-header">
              <LineageLinks lineage={viewedLineage} onNavigate={navigateToLineageTarget} openView={true} />
            </div>
          )}
          {viewError && (
            <p role="alert">
              {t('navShell.libraryPane.detailLoadError', { message: sharedErrorText(t, viewError) })}
            </p>
          )}
          {/* items.id=1090: why an import shows no text. */}
          {viewedOutput && viewedOutput.text_state !== null && (
            <p>{t(`navShell.libraryPane.textState.${viewedOutput.text_state}`)}</p>
          )}
          {viewedOutput && (
            <pre
              className="library-pane__content"
              ref={contentRef}
              onDragStart={blockContentDrag}
            >
              {viewedOutput.content}
            </pre>
          )}
          {viewedOutput?.source === 'qr_generated' &&
            viewedOutput.home_focus_id === 'writing-assistant' &&
            viewedOutput.content !== null && <DraftNote />}
        </div>
      )}
      {/* A chosen document that the list does not hold keeps its panels. */}
      {!rowListed && !viewing && rowPanels}
      <CopyReviewModal
        review={copyReview}
        labels={{ focusContext: t('copyReview.focusContext') }}
      />
    </section>
  )
}
