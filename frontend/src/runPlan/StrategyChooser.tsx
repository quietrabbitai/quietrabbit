// The strategy chooser (items.id=904, design S1 to S4): the run plan as up to three
// cards, one approval with a spending limit. Free of ChatPane state, so the Focus screen
// (items.id=902) can host it too (PLAN_904 D3 A).
//
// `autoLocal` is the stop notice's "Write it on this computer" (PLAN_904 D2 A): when the
// local card can be chosen it is approved at once, with no further question; when it
// cannot, the cards are shown and the local card says why.
import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import type { RunPlanApprovalView } from '../bindings'
import { privacyChipLabel, privacyLevelColor, privacyLevelGlyphColor, privacyLevelRing } from '../cloudChatAccess/cloudChatAccessConfig'
import { cardChip, ceilingCheck, choiceFor, planCards, type CardKind, type PlanCard, type PlanChoice } from './planCards'
import { planErrorText } from './planErrors'
import { parseUsd } from './planMoney'
import {
  cardMode,
  cardName,
  ceilingLine,
  ceilingProblem,
  costLine,
  costNote,
  leavesLine,
  notChoosableLine,
  providerLine,
  qualityLine,
  timeLine,
  weakLine,
} from './planText'
import { useRunPlan } from './useRunPlan'
import './runPlan.css'

export interface StrategyChooserProps {
  personaId: string
  contextKey: string
  focusId: string
  autoLocal?: boolean
  onApproved: (approval: RunPlanApprovalView, kind: CardKind, ceiling: bigint | null) => void
  onClose: () => void
}

export function StrategyChooser({ personaId, contextKey, focusId, autoLocal = false, onApproved, onClose }: StrategyChooserProps) {
  const { t } = useTranslation()
  const { state, approve } = useRunPlan(personaId, contextKey, focusId)
  const plan = state.phase === 'ready' ? state.plan : null
  const cards = useMemo(() => (plan ? planCards(plan) : null), [plan])
  const [choice, setChoice] = useState<PlanChoice | null>(null)
  const autoTried = useRef(false)

  // The choice and the typed limit start over only for a plan that differs (choiceFor).
  // Set during render, so a new plan is never drawn with the old figure.
  const current = plan ? choiceFor(choice, plan, autoLocal) : choice
  if (current !== choice) setChoice(current)
  const chosen = current?.chosen ?? null
  const ceilingText = current?.ceilingText ?? ''
  const change = (part: Partial<PlanChoice>) => current && setChoice({ ...current, ...part })

  const card: PlanCard | null = cards?.cards.find((c) => c.kind === chosen && c.choosable) ?? null
  const ceiling = card?.ceiling ? parseUsd(ceilingText) : null
  const problem = card ? ceilingCheck(card, ceiling) : 'ok'

  const submit = (c: PlanCard, amount: bigint) => {
    approve(c, amount).then((approval) => {
      if (approval) onApproved(approval, c.kind, c.ceiling ? amount : null)
    })
  }

  // "Write it on this computer": approve the local card at once when it can be chosen.
  useEffect(() => {
    if (!autoLocal || autoTried.current || !cards || state.phase !== 'ready') return
    autoTried.current = true
    const local = cards.cards[0]
    if (local.choosable) submit(local, 0n)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [autoLocal, cards, state.phase])

  if (state.phase === 'loading') {
    return (
      <section className="run-plan" aria-busy="true">
        <p className="run-plan__status">{t('plan.loading')}</p>
      </section>
    )
  }
  if (state.phase === 'failed' || !cards) {
    return (
      <section className="run-plan">
        <p role="alert" className="run-plan__error">
          {planErrorText(state.phase === 'failed' ? state.error : 'plan_unavailable', t)}
        </p>
        <div className="run-plan__actions">
          <button type="button" className="run-plan__secondary" onClick={onClose}>
            {t('plan.notNow')}
          </button>
        </div>
      </section>
    )
  }

  const weak = weakLine(cards, t)
  const canApprove = card !== null && problem === 'ok' && !state.busy
  const facts = state.facts

  return (
    <section className="run-plan" aria-labelledby={`run-plan-title-${contextKey}`}>
      <h2 className="run-plan__title" id={`run-plan-title-${contextKey}`}>
        {t('plan.title')}
      </h2>
      {/* items.id=1088: this part scrolls; the title and the buttons stay. */}
      <div className="run-plan__body" role="group" aria-labelledby={`run-plan-title-${contextKey}`} tabIndex={0}>
        <p className="run-plan__lead">{t('plan.pick')}</p>
        {state.changed && (
          <output className="run-plan__note">{t('plan.error.plan_changed')}</output>
        )}
        {weak && <p className="run-plan__note">{weak}</p>}
        <div className="run-plan__cards" role="radiogroup" aria-label={t('plan.title')}>
          {cards.cards.map((c) => {
            const chip = cardChip(c, facts)
            const why = notChoosableLine(c, t)
            const provider = providerLine(c, facts, t)
            const note = costNote(c, t)
            const selected = chosen === c.kind && c.choosable
            return (
              <label
                key={c.kind}
                className={`run-plan__card${selected ? ' run-plan__card--selected' : ''}${c.choosable ? '' : ' run-plan__card--unavailable'}`}
              >
                <span className="run-plan__card-head">
                  <input
                    type="radio"
                    name={`run-plan-${contextKey}`}
                    className="run-plan__radio"
                    checked={selected}
                    disabled={!c.choosable || state.busy}
                    onChange={() => change({ chosen: c.kind })}
                  />
                  <span className="run-plan__name">{cardName(c.kind, t)}</span>
                  <span className="run-plan__mode">{cardMode(c.kind, t)}</span>
                  {chip?.kind === 'local_model' && <span className="run-plan__chip">{t('plan.chip.local')}</span>}
                  {chip?.kind === 'level' && (
                    <span
                      className="run-plan__chip"
                      style={{
                        backgroundColor: privacyLevelColor(chip.level),
                        color: privacyLevelGlyphColor(chip.level),
                        boxShadow: privacyLevelRing(chip.level),
                      }}
                    >
                      {privacyChipLabel(chip.level, t)}
                    </span>
                  )}
                </span>
                {provider && <span className="run-plan__provider">{provider}</span>}
                {cards.preselected === c.kind && <span className="run-plan__suggested">{t('plan.suggested')}</span>}
                <dl className="run-plan__facts">
                  <dt>{t('plan.fact.cost')}</dt>
                  <dd>
                    {costLine(c, t)}
                    {note && <span className="run-plan__cost-note">{note}</span>}
                  </dd>
                  <dt>{t('plan.fact.time')}</dt>
                  <dd>{timeLine(c, t)}</dd>
                  <dt>{t('plan.fact.leaves')}</dt>
                  <dd>{leavesLine(c, t)}</dd>
                  <dt>{t('plan.fact.quality')}</dt>
                  <dd>{qualityLine(c, t)}</dd>
                </dl>
                {why && <span className="run-plan__why">{why}</span>}
              </label>
            )
          })}
        </div>
        {card?.ceiling && (
          <div className="run-plan__ceiling">
            <p className="run-plan__ceiling-line">{ceilingLine(ceiling ?? card.ceiling.default, t)}</p>
            <label className="run-plan__ceiling-label" htmlFor={`run-plan-ceiling-${contextKey}`}>
              {t('plan.ceilingInput.label')}
            </label>
            <input
              id={`run-plan-ceiling-${contextKey}`}
              className="run-plan__ceiling-input"
              inputMode="decimal"
              value={ceilingText}
              disabled={state.busy}
              onChange={(e) => change({ ceilingText: e.target.value })}
            />
            {ceilingProblem(card, problem, t) && (
              <p role="alert" className="run-plan__error">
                {ceilingProblem(card, problem, t)}
              </p>
            )}
          </div>
        )}
      </div>
      {state.error && (
        <p role="alert" className="run-plan__error">
          {planErrorText(state.error, t)}
        </p>
      )}
      <div className="run-plan__actions">
        <button
          type="button"
          className="run-plan__primary"
          disabled={!canApprove}
          onClick={() => {
            if (card) submit(card, card.ceiling ? (ceiling ?? card.ceiling.default) : 0n)
          }}
        >
          {t('plan.approve')}
        </button>
        <button type="button" className="run-plan__secondary" disabled={state.busy} onClick={onClose}>
          {t('plan.notNow')}
        </button>
      </div>
    </section>
  )
}
