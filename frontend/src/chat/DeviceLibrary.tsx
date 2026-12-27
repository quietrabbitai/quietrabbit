// The Tech Support device library screen (items.id=891 stage 7, decisions.id=509,
// 520, 944): the devices Tech Support keeps about the user's equipment, what it
// recorded about each, and the ways the user can correct or delete it. Opened from
// the small "Devices" entry in the Tech Support chat pane
// (CollectionConsentSection), next to the memory entry.
//
//   list          every device (name, kind, how many facts and open tickets)
//   device sheet  READ-ONLY view of what is recorded: facts in the backend's own
//                 order with their labels, the tickets and the configuration
//                 changes. Facts can be edited, cleared or added; the tickets and
//                 changes are shown, not edited.
//   rename        one name field
//   delete        a two-step purge: the backend counts what would go, the user
//                 confirms, and only then is it deleted
//
// Devices are named by their E- handle everywhere; no internal id is shown or
// sent. NOT here: archiving, adding a device by hand.
//
// SHARING THIS DEVICE'S DETAILS (items.id=952, decisions.id=964): a three-way choice
// on the sheet (Normal, Sensitive, Private), each with its one-line effect, saying it
// applies to future requests and that a paused request will need to be started
// again. The list row says Sensitive or Private in text (no new colour). The sheet
// marks a fact "Kept out" only from the backend's kept_out flag, which follows the
// catalogue's sensitivity tag: this screen holds no list of fields. The level
// changes only what goes to an outside service: the device stays listed and
// editable here. Wording from the item record, PLACEHOLDER for Chat-BRAND where
// marked in en.json review.
//
// THE DELETE CONFIRMATION SAYS PLAINLY what it deletes: what QuietRabbit recorded
// about the device (its facts, tickets and configuration changes). It does NOT say
// or imply that chat transcripts, earlier replies or the consent record are
// deleted, and it says they are not (deviceLibraryRules.test.ts pins both). The copy is
// PLACEHOLDER, owned by Chat-BRAND (items.id=839).
import { useState, useEffect, useRef } from 'react'
import { useTranslation } from 'react-i18next'
import type { TFunction } from 'i18next'
import type { DevicePrivacyLevel } from '../bindings'
import { EMPTY_FORMS, formsFor, isRetryable, type DeviceForms, type HeldForms } from './deviceLibraryRules'
import { useDeviceLibrary, type DeviceActionError } from './useDeviceLibrary'
import { CopyReviewModal } from '../copyReview/CopyReviewModal'
import { CopyReviewNotice } from '../copyReview/CopyReviewNotice'
import { useCopyGestures } from '../copyReview/useCopyGestures'
import { useCopyReview } from '../copyReview/useCopyReview'
import './DeviceLibrary.css'
import { HeldNotice } from '../navShell/HeldNotice'
import { mayBeSavedAnyway, notSavedKind, notSavedText, type HeldText } from '../lib/heldDetail.ts'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'

export interface DeviceLibraryProps {
  personaId: string
  focusId: string
  onClose: () => void
}

/** Plain-language copy for each error kind. A retryable one says to try again. */
function errorText(t: TFunction, error: DeviceActionError): string {
  switch (error.kind) {
    case 'not_found':
      return t('navShell.chat.devices.error.notFound')
    case 'name_in_use':
      return t('navShell.chat.devices.error.nameInUse')
    case 'invalid_name':
      return t('navShell.chat.devices.error.invalidName')
    case 'unknown_field':
      return t('navShell.chat.devices.error.unknownField')
    case 'invalid_value':
      return t('navShell.chat.devices.error.invalidValue')
    case 'runs_running':
      return t('navShell.chat.devices.error.runsRunning')
    case 'unavailable':
      return t('navShell.chat.devices.error.unavailable')
    case 'not_saved':
      return notSavedText(t as unknown as HeldText, notSavedKind(error.message) ?? 'password')
    case 'other':
      return t('navShell.chat.devices.error.other', { message: sharedErrorText(t, error.message) })
  }
}

/** items.id=952: the three levels, least strict first. */
const LEVELS: DevicePrivacyLevel[] = ['normal', 'sensitive', 'private']

/** A level's name and its one-line effect. */
function levelCopy(t: TFunction, level: DevicePrivacyLevel): { label: string; effect: string } {
  switch (level) {
    case 'normal':
      return {
        label: t('navShell.chat.devices.level.normal'),
        effect: t('navShell.chat.devices.level.normalEffect'),
      }
    case 'sensitive':
      return {
        label: t('navShell.chat.devices.level.sensitive'),
        effect: t('navShell.chat.devices.level.sensitiveEffect'),
      }
    case 'private':
      return {
        label: t('navShell.chat.devices.level.private'),
        effect: t('navShell.chat.devices.level.privateEffect'),
      }
  }
}

/** The list row's text mark for a level other than Normal. */
function levelMark(t: TFunction, level: DevicePrivacyLevel): string | null {
  if (level === 'sensitive') return t('navShell.chat.devices.level.markSensitive')
  if (level === 'private') return t('navShell.chat.devices.level.markPrivate')
  return null
}

export function DeviceLibrary({ personaId, focusId, onClose }: DeviceLibraryProps) {
  const { t } = useTranslation()
  const lib = useDeviceLibrary(personaId, focusId)
  const [held, setHeld] = useState<HeldForms>({ device: null, forms: EMPTY_FORMS })
  // Set during render, so another device's sheet is never drawn with this text.
  const current = formsFor(held, lib.selected)
  if (current !== held) setHeld(current)
  const { renaming, renameDraft, editingField, editDraft, addField, addValue } = current.forms
  const fill = (part: Partial<DeviceForms>) => setHeld((h) => ({ ...h, forms: { ...h.forms, ...part } }))

  // items.id=1087: saved text leaves only through the copy review. The Edit and
  // Rename boxes are inputs, which the review does not see (the user opened one
  // to edit that detail).
  const copyReview = useCopyReview(personaId, 'fail')
  const contentRef = useRef<HTMLElement>(null)
  const blockDrag = useCopyGestures(
    () => contentRef.current,
    (text) => copyReview.run(text, 'native'),
  )
  // A pending copy goes with the device it was taken from.
  const { reset: dropCopy } = copyReview
  useEffect(() => dropCopy(), [dropCopy, personaId, lib.selected])

  const sheet = lib.sheet
  const error = lib.actionError

  return (
    <>
    <section
      className="device-library"
      aria-labelledby="device-library-heading"
      ref={contentRef}
      onDragStart={blockDrag}
    >
      <CopyReviewNotice review={copyReview} />
      <h3 id="device-library-heading" className="device-library__heading">
        {t('navShell.chat.devices.heading')}
      </h3>

      {lib.purged && (
        <output className="device-library__purged">
          {t('navShell.chat.devices.purged', {
            facts: lib.purged.facts,
            cases: lib.purged.cases,
            changes: lib.purged.changes,
          })}
          <button type="button" onClick={lib.dismissPurged}>
            {t('navShell.chat.devices.dismiss')}
          </button>
        </output>
      )}

      {error && (
        <p role="alert" className="device-library__error">
          {errorText(t, error)}
          {lib.refused !== null && mayBeSavedAnyway(lib.refused.kind) && (
            <button
              type="button"
              disabled={lib.busy}
              onClick={() =>
                lib.refused && void lib.saveFact(lib.refused.field, lib.refused.value, true)
              }
            >
              {t('navShell.held.notOne')}
            </button>
          )}
        </p>
      )}

      {lib.selected === null && (
        <>
          {lib.unsavedLevels.map((handle) => {
            const d = lib.devices.find((x) => x.handle === handle)
            return (
              d && (
                <p key={handle} role="alert" className="device-library__error">
                  {t('navShell.chat.devices.levelUnsaved', {
                    name: d.display_name,
                    level: levelCopy(t, d.privacy_level).label,
                  })}
                  <button type="button" onClick={() => lib.dismissUnsavedLevel(handle)}>
                    {t('navShell.chat.devices.dismiss')}
                  </button>
                </p>
              )
            )
          })}
          {lib.listStatus === 'loading' && (
            <p className="device-library__note">{t('navShell.chat.devices.loading')}</p>
          )}
          {lib.listStatus === 'error' && (
            <p role="alert" className="device-library__error">
              {t('navShell.chat.devices.loadError', { message: sharedErrorText(t, lib.listError ?? '') })}
            </p>
          )}
          {lib.listStatus === 'ready' && lib.devices.length === 0 && (
            <p className="device-library__note">{t('navShell.chat.devices.empty')}</p>
          )}
          {lib.listStatus === 'ready' && lib.devices.length > 0 && (
            <ul className="device-library__list">
              {lib.devices.map((d) => (
                <li key={d.handle} className="device-library__item">
                  <button
                    type="button"
                    className="device-library__open"
                    onClick={() => lib.open(d.handle)}
                  >
                    <span className="device-library__name">{d.display_name}</span>
                    {d.subject_class && (
                      <span className="device-library__kind">{d.subject_class}</span>
                    )}
                    {levelMark(t, d.privacy_level) && (
                      <span className="device-library__level-mark">{levelMark(t, d.privacy_level)}</span>
                    )}
                    <span className="device-library__counts">
                      {t('navShell.chat.devices.counts', {
                        facts: d.fact_count,
                        open: d.open_case_count,
                      })}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </>
      )}

      {lib.selected !== null && (
        <>
          {lib.sheetStatus === 'loading' && (
            <p className="device-library__note">{t('navShell.chat.devices.loading')}</p>
          )}
          {lib.sheetStatus === 'error' && (
            <p role="alert" className="device-library__error">
              {t('navShell.chat.devices.sheetError', { message: sharedErrorText(t, lib.sheetError ?? '') })}
            </p>
          )}
          {sheet && (
            <div className="device-library__sheet">
              <div className="device-library__title-row">
                <h4 className="device-library__device-name">{sheet.device.display_name}</h4>
                {!renaming && (
                  <button
                    type="button"
                    disabled={lib.busy}
                    onClick={() => {
                      fill({ renameDraft: sheet.device.display_name, renaming: true })
                    }}
                  >
                    {t('navShell.chat.devices.rename')}
                  </button>
                )}
              </div>
              {renaming && (
                <form
                  className="device-library__form"
                  onSubmit={(e) => {
                    e.preventDefault()
                    void lib.rename(renameDraft).then((done) => {
                      if (done) fill({ renaming: false })
                    })
                  }}
                >
                  <label className="device-library__label" htmlFor="device-library-rename">
                    {t('navShell.chat.devices.renameLabel')}
                  </label>
                  <input
                    id="device-library-rename"
                    className="device-library__input"
                    value={renameDraft}
                    maxLength={120}
                    onChange={(e) => fill({ renameDraft: e.target.value })}
                  />
                  <button type="submit" disabled={lib.busy || renameDraft.trim() === ''}>
                    {t('navShell.chat.devices.save')}
                  </button>
                  <button type="button" onClick={() => fill({ renaming: false })}>
                    {t('navShell.chat.devices.cancel')}
                  </button>
                </form>
              )}

              <h5 className="device-library__section">{t('navShell.chat.devices.factsHeading')}</h5>
              {sheet.facts.length === 0 && (
                <p className="device-library__note">{t('navShell.chat.devices.noFacts')}</p>
              )}
              <ul className="device-library__facts">
                {sheet.facts.map((f) => (
                  <li key={f.field_name} className="device-library__fact">
                    <span className="device-library__fact-label">{f.label}</span>
                    {editingField === f.field_name ? (
                      <form
                        className="device-library__form"
                        onSubmit={(e) => {
                          e.preventDefault()
                          void lib.saveFact(f.field_name, editDraft).then((done) => {
                            if (done) fill({ editingField: null })
                          })
                        }}
                      >
                        <input
                          className="device-library__input"
                          aria-label={f.label}
                          value={editDraft}
                          onChange={(e) => fill({ editDraft: e.target.value })}
                        />
                        <button type="submit" disabled={lib.busy || editDraft.trim() === ''}>
                          {t('navShell.chat.devices.save')}
                        </button>
                        <button type="button" onClick={() => fill({ editingField: null })}>
                          {t('navShell.chat.devices.cancel')}
                        </button>
                      </form>
                    ) : (
                      <>
                        <span className="device-library__fact-value">{f.value}</span>
                        {f.kept_out && (
                          <span className="device-library__kept-out">
                            {t('navShell.chat.devices.keptOut')}
                          </span>
                        )}
                        {f.held !== null && (
                          <HeldNotice
                            key={f.id}
                            held={f.held}
                            busy={lib.busy}
                            onRelease={() => void lib.releaseFact(f.id)}
                          />
                        )}
                        <button
                          type="button"
                          disabled={lib.busy}
                          onClick={() => {
                            fill({ editDraft: f.value, editingField: f.field_name })
                          }}
                        >
                          {t('navShell.chat.devices.edit')}
                        </button>
                        <button
                          type="button"
                          disabled={lib.busy}
                          onClick={() => void lib.clearFact(f.field_name)}
                        >
                          {t('navShell.chat.devices.clear')}
                        </button>
                      </>
                    )}
                  </li>
                ))}
              </ul>

              {sheet.addable_facts.length > 0 && (
                <form
                  className="device-library__form"
                  onSubmit={(e) => {
                    e.preventDefault()
                    void lib.saveFact(addField, addValue).then((done) => {
                      if (done) fill({ addField: '', addValue: '' })
                    })
                  }}
                >
                  <label className="device-library__label" htmlFor="device-library-add-field">
                    {t('navShell.chat.devices.addLabel')}
                  </label>
                  <select
                    id="device-library-add-field"
                    className="device-library__input"
                    value={addField}
                    onChange={(e) => fill({ addField: e.target.value })}
                  >
                    <option value="">{t('navShell.chat.devices.addChoose')}</option>
                    {sheet.addable_facts.map((a) => (
                      <option key={a.field_name} value={a.field_name}>
                        {a.label}
                      </option>
                    ))}
                  </select>
                  <input
                    className="device-library__input"
                    aria-label={t('navShell.chat.devices.addValueLabel')}
                    value={addValue}
                    onChange={(e) => fill({ addValue: e.target.value })}
                  />
                  <button
                    type="submit"
                    disabled={lib.busy || addField === '' || addValue.trim() === ''}
                  >
                    {t('navShell.chat.devices.add')}
                  </button>
                </form>
              )}

              <h5 className="device-library__section">{t('navShell.chat.devices.level.heading')}</h5>
              {/* items.id=1088: the line at the top is out of sight from here. */}
              {lib.unsavedLevels.includes(sheet.device.handle) && (
                <p role="alert" className="device-library__error">
                  {t('navShell.chat.devices.levelUnsaved', {
                    name: sheet.device.display_name,
                    level: levelCopy(t, sheet.device.privacy_level).label,
                  })}
                </p>
              )}
              <fieldset className="device-library__levels" disabled={lib.busy}>
                <legend className="device-library__label">{t('navShell.chat.devices.level.legend')}</legend>
                {LEVELS.map((level) => (
                  <label key={level} className="device-library__level">
                    <input
                      type="radio"
                      name="device-library-level"
                      value={level}
                      checked={sheet.device.privacy_level === level}
                      onChange={() => void lib.setLevel(level)}
                    />
                    <span className="device-library__level-label">{levelCopy(t, level).label}</span>
                    <span className="device-library__level-effect">{levelCopy(t, level).effect}</span>
                  </label>
                ))}
                <p className="device-library__note">{t('navShell.chat.devices.level.future')}</p>
                <p className="device-library__note">{t('navShell.chat.devices.level.paused')}</p>
              </fieldset>

              <h5 className="device-library__section">{t('navShell.chat.devices.casesHeading')}</h5>
              {sheet.cases.length === 0 && (
                <p className="device-library__note">{t('navShell.chat.devices.noCases')}</p>
              )}
              <ul className="device-library__records">
                {sheet.cases.map((c, i) => (
                  <li key={`${i}:${c.opened_at}`} className="device-library__record">
                    {t('navShell.chat.devices.caseLine', {
                      state: c.state,
                      symptoms: c.symptoms,
                      opened: c.opened_at,
                    })}
                  </li>
                ))}
              </ul>

              <h5 className="device-library__section">{t('navShell.chat.devices.changesHeading')}</h5>
              {sheet.changes.length === 0 && (
                <p className="device-library__note">{t('navShell.chat.devices.noChanges')}</p>
              )}
              <ul className="device-library__records">
                {sheet.changes.map((c, i) => (
                  <li key={`${i}:${c.changed_at}`} className="device-library__record">
                    {t('navShell.chat.devices.changeLine', {
                      description: c.description,
                      status: c.status,
                      changed: c.changed_at,
                    })}
                  </li>
                ))}
              </ul>

              {lib.purge.phase === 'idle' && (
                <div className="device-library__footer">
                  <button type="button" disabled={lib.busy} onClick={() => void lib.beginPurge()}>
                    {t('navShell.chat.devices.delete')}
                  </button>
                </div>
              )}
              {lib.purge.phase === 'previewing' && (
                <p className="device-library__note">{t('navShell.chat.devices.checking')}</p>
              )}
              {(lib.purge.phase === 'confirming' || lib.purge.phase === 'purging') && (
                <div
                  className="device-library__confirm"
                  role="alertdialog"
                  aria-modal="true"
                  aria-labelledby="device-library-confirm-title"
                >
                  <p id="device-library-confirm-title" className="device-library__confirm-title">
                    {t('navShell.chat.devices.confirmTitle', { name: sheet.device.display_name })}
                  </p>
                  <p className="device-library__confirm-body">
                    {t('navShell.chat.devices.confirmBody', {
                      name: sheet.device.display_name,
                      facts: lib.purge.counts.facts,
                      cases: lib.purge.counts.cases,
                      changes: lib.purge.counts.changes,
                    })}
                  </p>
                  <p className="device-library__confirm-body">
                    {t('navShell.chat.devices.confirmNotDeleted')}
                  </p>
                  <p className="device-library__confirm-body">
                    {t('navShell.chat.devices.confirmPermanent')}
                  </p>
                  <div className="device-library__footer">
                    <button
                      type="button"
                      disabled={lib.purge.phase === 'purging'}
                      onClick={lib.cancelPurge}
                    >
                      {t('navShell.chat.devices.cancel')}
                    </button>
                    <button
                      type="button"
                      className="device-library__danger"
                      disabled={lib.purge.phase === 'purging'}
                      onClick={() => void lib.confirmPurge()}
                    >
                      {lib.purge.phase === 'purging'
                        ? t('navShell.chat.devices.deleting')
                        : error && isRetryableError(error)
                          ? t('navShell.chat.devices.tryAgain')
                          : t('navShell.chat.devices.confirmDelete')}
                    </button>
                  </div>
                </div>
              )}
            </div>
          )}
          <div className="device-library__footer">
            <button type="button" onClick={lib.back}>
              {t('navShell.chat.devices.back')}
            </button>
          </div>
        </>
      )}

      {lib.selected === null && (
        <div className="device-library__footer">
          <button type="button" onClick={onClose}>
            {t('navShell.chat.devices.close')}
          </button>
        </div>
      )}
    </section>
    <CopyReviewModal
      review={copyReview}
      labels={{ focusContext: t('copyReview.focusContextDeviceLibrary') }}
    />
    </>
  )
}

function isRetryableError(error: DeviceActionError): boolean {
  return isRetryable(error.kind)
}
