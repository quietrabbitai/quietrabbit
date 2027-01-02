// items.id=321 / decisions.id=729 -- the one setting of a Focus a person can
// change: where it can send things (max_permitted_tier), used by the Focus
// settings screen (FocusSettingsPane, opened from YourFocuses). items.id=501
// slice 3 removed the second, inline "ceilingOnly" use (the Raise-ceiling
// affordance of the retired per-reply review) along with its `mode` and
// `suggestedMaxPermittedTier` props.
//
// items.id=580 with 400 (decisions.id=1052 point 2): the "Privacy tier" control
// is not shown until items.id=446 settles what it means, and a save sends null
// for it, so a value nobody can see is never written. The confirmation still
// names it if the backend ever says it would loosen.
//
// items.id=533: FrictionGateDetail and its parser moved to
// ./frictionGateDetail.ts (a non-JSX module, importable by a plain Node
// test) -- see that file's own header for why it's hand-declared rather
// than generated, and for the sync-with-persona.rs convention.
//
// items.id=448: max_permitted_tier fields (here and throughout this file)
// retyped from a 1/2/3 ordinal to the 4-value ExternalAccess enum
// (local_only/anonymous_required/anonymous_preferred/unrestricted),
// matching commands/persona.rs's live retype.
// items.id=533: privacy_tier fields retyped the same way, to the 3-value
// PrivacyPreference enum (red/yellow/green).

import { useCallback, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import {
  commands,
  type ExternalAccess,
  type FocusInfo,
  type PrivacyPreference,
  type UpdateFocusSettingsRequest,
} from '../bindings'
import { parseFrictionGateDetail, type FrictionGateDetail } from './frictionGateDetail.ts'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'

// items.id=533: labels re-keyed from the old navShell.focusSettings.tier${n}Label
// dynamic-key form to one key per variant (tierRedLabel/tierYellowLabel/
// tierGreenLabel) -- English text carried over unchanged, including the
// retired "Tier 1.5/2" wording in tierYellowLabel; that copy fix is a
// separate, deliberately untouched decision (see en.json).
function privacyTierLabelKey(value: PrivacyPreference): string {
  switch (value) {
    case 'red':
      return 'navShell.focusSettings.tierRedLabel'
    case 'yellow':
      return 'navShell.focusSettings.tierYellowLabel'
    case 'green':
      return 'navShell.focusSettings.tierGreenLabel'
  }
}

// items.id=448: max_permitted_tier's 4 ExternalAccess values, replacing the
// old shared TIER_VALUES=[1,2,3] this select used to reuse from the
// privacy-tier list. anonymous_preferred is a genuinely new option with no
// legacy 1/2/3 slot (PROVIDER_REGISTRY_AND_TIER_MODEL_SPEC.md Part 6b).
const MAX_PERMITTED_TIER_VALUES: ExternalAccess[] = [
  'local_only',
  'anonymous_required',
  'anonymous_preferred',
  'unrestricted',
]

// items.id=448: plain-language labels, not "anonymous"/"external" (backend
// vocabulary) -- mirrors the plain-language pattern already shipped on
// cloudChatSelector's own badges ("No login required" / "Account required,
// data retained"). Decided live with Jason this session; see this draft's
// own "Vocabulary decisions" section for the full reasoning trail.
function maxPermittedTierLabelKey(value: ExternalAccess): string {
  switch (value) {
    case 'local_only':
      return 'navShell.focusSettings.maxPermittedTierLocalOnlyLabel'
    case 'anonymous_required':
      return 'navShell.focusSettings.maxPermittedTierAnonymousRequiredLabel'
    case 'anonymous_preferred':
      return 'navShell.focusSettings.maxPermittedTierAnonymousPreferredLabel'
    case 'unrestricted':
      return 'navShell.focusSettings.maxPermittedTierUnrestrictedLabel'
  }
}

export interface FocusSettingsControlsProps {
  userId: string
  personaId: string
  focusId: string
  /** Fires after a save applies cleanly, whether directly or via the
   *  friction-gate's "proceed" resolution -- callers use this to retry
   *  whatever action the old settings had blocked. */
  onSaved?: (info: FocusInfo) => void
}

export function FocusSettingsControls({
  userId,
  personaId,
  focusId,
  onSaved,
}: FocusSettingsControlsProps) {
  const { t } = useTranslation()
  const [settings, setSettings] = useState<FocusInfo | null>(null)
  // items.id=448: default 'anonymous_required' -- the practical equivalent
  // of the old numeric default (2), via ExternalAccess::from_legacy_tier's
  // own 2->AnonymousRequired mapping. Overwritten immediately once real
  // settings load (see the effect below), same as the old numeric default
  // was.
  const [draftMaxPermittedTier, setDraftMaxPermittedTier] =
    useState<ExternalAccess>('anonymous_required')
  const [loadError, setLoadError] = useState<string | null>(null)
  const [saveError, setSaveError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const [saved, setSaved] = useState(false)
  const [pendingGate, setPendingGate] = useState<FrictionGateDetail | null>(null)
  const [pendingRequest, setPendingRequest] = useState<UpdateFocusSettingsRequest | null>(null)

  useEffect(() => {
    let cancelled = false
    setSettings(null)
    setLoadError(null)
    setSaved(false)
    commands.getFocusSettings(personaId, focusId).then((result) => {
      if (cancelled) return
      if (result.status === 'ok') {
        setSettings(result.data)
        setDraftMaxPermittedTier(result.data.max_permitted_tier)
      } else {
        setLoadError(result.error)
      }
    })
    return () => {
      cancelled = true
    }
  }, [userId, personaId, focusId])

  // The question takes the focus when it opens; its answer gives it back to the
  // setting (the buttons that had it are gone or disabled by then).
  const gateRef = useRef<HTMLDivElement>(null)
  const selectRef = useRef<HTMLSelectElement>(null)
  const asking = pendingGate !== null
  const asked = useRef(false)
  useEffect(() => {
    if (asking) gateRef.current?.focus()
    else if (asked.current) selectRef.current?.focus()
    asked.current = asking
  }, [asking])

  const applyResult = useCallback(
    (info: FocusInfo) => {
      setSettings(info)
      setDraftMaxPermittedTier(info.max_permitted_tier)
      setPendingGate(null)
      setPendingRequest(null)
      setSaveError(null)
      setSaved(true)
      onSaved?.(info)
    },
    [onSaved],
  )

  const handleSave = () => {
    const request: UpdateFocusSettingsRequest = {
      persona_id: personaId,
      focus_id: focusId,
      context_flow: null,
      library_visibility: null,
      privacy_tier: null,
      max_permitted_tier: draftMaxPermittedTier,
      focus_profile: null,
    }
    setSaving(true)
    setSaveError(null)
    commands.updateFocusSettings(request).then((result) => {
      setSaving(false)
      if (result.status === 'ok') {
        applyResult(result.data)
        return
      }
      const detail = parseFrictionGateDetail(result.error)
      if (detail) {
        setPendingGate(detail)
        setPendingRequest(request)
      } else {
        setSaveError(result.error)
      }
    })
  }

  const handleGateDecision = (decision: 'proceed' | 'cancel') => {
    if (!pendingRequest || !pendingGate) return
    setSaving(true)
    commands
      .submitFrictionGateDecision({
        decision,
        nonce: pendingGate.nonce,
        original_request: pendingRequest,
      })
      .then((result) => {
        setSaving(false)
        if (result.status !== 'ok') {
          // items.id=638: any answer uses up the nonce, so this confirmation
          // can't be answered again. The draft stays, ready to save again.
          setPendingGate(null)
          setPendingRequest(null)
          setSaveError(result.error)
          return
        }
        if (result.data) {
          applyResult(result.data)
          return
        }
        // decision === 'cancel' -- backend still recorded it for audit;
        // revert the draft to the last-known-saved values.
        setPendingGate(null)
        setPendingRequest(null)
        if (settings) setDraftMaxPermittedTier(settings.max_permitted_tier)
      })
  }

  if (loadError) {
    return <p role="alert">{t('navShell.focusSettings.loadError', { message: sharedErrorText(t, loadError) })}</p>
  }
  if (!settings) {
    return <p>{t('navShell.focusSettings.loading')}</p>
  }

  const maxPermittedTierId = `focus-settings-max-permitted-tier-${personaId}-${focusId}`
  const gateHeadingId = `focus-settings-gate-${personaId}-${focusId}`

  return (
    <div className="focus-settings-controls">
      <div>
        <label htmlFor={maxPermittedTierId}>
          {t('navShell.focusSettings.maxPermittedTierLabel')}
        </label>
        <select
          ref={selectRef}
          id={maxPermittedTierId}
          value={draftMaxPermittedTier}
          // What the open question names is what its answer applies.
          disabled={saving || asking}
          onChange={(event) => {
            setDraftMaxPermittedTier(event.target.value as ExternalAccess)
            setSaved(false)
          }}
        >
          {MAX_PERMITTED_TIER_VALUES.map((tier) => (
            <option key={tier} value={tier}>
              {t(maxPermittedTierLabelKey(tier))}
            </option>
          ))}
        </select>
        <p className="focus-settings-controls__note">{t('navShell.focusSettings.ownLimitNote')}</p>
      </div>

      <button
        type="button"
        onClick={handleSave}
        disabled={saving || asking || draftMaxPermittedTier === settings.max_permitted_tier}
      >
        {t('navShell.focusSettings.saveButton')}
      </button>
      {/* <output> has role="status"; it stays mounted so that it is announced. */}
      <output>{saved && t('navShell.focusSettings.saved')}</output>

      {saveError && (
        <p role="alert">{t('navShell.focusSettings.saveError', { message: sharedErrorText(t, saveError) })}</p>
      )}

      {pendingGate && (
        <div
          ref={gateRef}
          role="alertdialog"
          aria-labelledby={gateHeadingId}
          tabIndex={-1}
          className="focus-settings-controls__gate-confirm"
        >
          <p id={gateHeadingId}>{t('navShell.focusSettings.gateConfirmHeading')}</p>
          <ul>
            {pendingGate.privacy_would_loosen && (
              <li>
                {t('navShell.focusSettings.gateConfirmPrivacyTier', {
                  from: t(privacyTierLabelKey(pendingGate.existing_privacy_tier)),
                  to: t(
                    privacyTierLabelKey(
                      pendingGate.requested_privacy_tier ?? pendingGate.existing_privacy_tier,
                    ),
                  ),
                })}
              </li>
            )}
            {pendingGate.moves_to_protected && (
              <li>{t('navShell.focusSettings.gateConfirmProtected')}</li>
            )}
            {pendingGate.max_permitted_tier_would_loosen && (
              <li>
                {t('navShell.focusSettings.gateConfirmMaxPermittedTier', {
                  from: t(maxPermittedTierLabelKey(pendingGate.existing_max_permitted_tier)),
                  to: t(
                    maxPermittedTierLabelKey(
                      pendingGate.requested_max_permitted_tier ??
                        pendingGate.existing_max_permitted_tier,
                    ),
                  ),
                })}
              </li>
            )}
          </ul>
          <button type="button" onClick={() => handleGateDecision('proceed')} disabled={saving}>
            {t('navShell.focusSettings.confirmProceed')}
          </button>
          <button type="button" onClick={() => handleGateDecision('cancel')} disabled={saving}>
            {t('navShell.focusSettings.confirmCancel')}
          </button>
        </div>
      )}
    </div>
  )
}
