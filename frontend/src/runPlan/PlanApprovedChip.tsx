// The chip after an approval (items.id=904, design S1): what was approved for this chat
// and, for a paid choice, its per-run limit (PLAN_904 D1 C). A one-time chat also says
// its approval lasts only until Quiet Rabbit is closed (the memory home).
import { useTranslation } from 'react-i18next'
import type { CardKind } from './planCards'
import { approvedLine, approvedNotes } from './planText'
import './runPlan.css'

export interface PlanApprovedChipProps {
  kind: CardKind
  ceiling: bigint | null
  oneTimeChat: boolean
}

export function PlanApprovedChip({ kind, ceiling, oneTimeChat }: PlanApprovedChipProps) {
  const { t } = useTranslation()
  return (
    <output className="run-plan-approved">
      <span className="run-plan-approved__chip">{approvedLine(kind, ceiling, t)}</span>
      {approvedNotes(oneTimeChat, t).map((note) => (
        <span key={note} className="run-plan-approved__note">
          {note}
        </span>
      ))}
    </output>
  )
}
