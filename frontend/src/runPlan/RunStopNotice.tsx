// The stop notice of a parked run (items.id=904, design S6): "Nothing was sent." first,
// one sentence of reason, then its actions. The code itself is never shown.
import { useTranslation } from 'react-i18next'
import { stopActionLabel, stopNoticeText, type StopAction } from './planStops'
import './runPlan.css'

export interface RunStopNoticeProps {
  code: string
  /** The actions to offer, already filtered to what this chat can do. */
  actions: StopAction[]
  busy: boolean
  onAction: (action: StopAction) => void
}

export function RunStopNotice({ code, actions, busy, onAction }: RunStopNoticeProps) {
  const { t } = useTranslation()
  const { lines } = stopNoticeText(code, t)
  return (
    <output className="run-stop">
      <p className="run-stop__first">{lines[0]}</p>
      <p className="run-stop__reason">{lines[1]}</p>
      {actions.length > 0 && (
        <div className="run-stop__actions">
          {actions.map((a, i) => (
            <button
              key={a}
              type="button"
              className={i === 0 ? 'run-stop__primary' : 'run-stop__secondary'}
              disabled={busy}
              onClick={() => onAction(a)}
            >
              {stopActionLabel(a, t)}
            </button>
          ))}
        </div>
      )}
    </output>
  )
}
