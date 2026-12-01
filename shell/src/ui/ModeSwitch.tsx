import { useId, useRef, useState, type KeyboardEvent } from "react";
import { Button } from "./Button";
import { ConfirmButton } from "./ConfirmButton";

/** The three settings, spelled as this control needs them. Structurally `AutopilotMode`. */
export type SwitchMode = "off" | "shadow" | "active";

export interface ModeSwitchProps {
  value: SwitchMode;
  /**
   * Whether the shadow proof for the third segment is enough — the daemon's arithmetic, never
   * recomputed. Never a lock: a proven offer is the hold interlock, an unproven one is a live
   * segment that warns first (`shortReason`) and lets the person go ahead anyway.
   */
  proven: boolean;
  /**
   * Why the proof is not enough, in the daemon's own terms (`promotionBlocker`, `lib/mode.ts`).
   * Said in the warning an unproven press opens; unused while `proven`.
   */
  shortReason: string;
  /**
   * What the armed segment says — short, one line, and it names the project
   * (`promotionConfirmLabel`, `lib/mode.ts`). Required, because a confirmation that does not name
   * what it is confirming is only a second click.
   *
   * A LABEL, not a sentence: it is drawn inside a segment of a fixed track, so anything long
   * enough to wrap grows the control under a resting pointer.
   */
  actArmedLabel: string;
  /**
   * The sentence the live region says when the third segment arms.
   *
   * Not `actArmedLabel`: that is a few words in a fixed track, while this is what the choice
   * MEANS and the only thing a non-visual user gets. The caller prints the same sentence.
   */
  actConsequence: string;
  /**
   * Told when the third segment arms and disarms, straight from `ConfirmButton`, so the caller
   * can render the consequence sentence at the right moment.
   */
  onArmedChange?: (armed: boolean) => void;
  /**
   * The consequence sentence the caller prints under the control, named for a screen reader.
   *
   * Passed ALWAYS, not only while armed: the caller renders the element at rest, hidden, because
   * a description added at the moment of arming lands on an already-focused button and is not
   * re-announced by major screen readers.
   */
  actDescribedBy?: string;
  /**
   * What each segment means, shown only on hover or focus as the segment's `title`.
   * Keeps the track to its short labels: no sentence has to sit beside it.
   */
  titles?: Partial<Record<SwitchMode, string>>;
  /** A write is in flight; every segment is inert. */
  busy?: boolean;
  /**
   * Inert segments keep their tab stop: `aria-disabled="true"` and a click that does nothing,
   * instead of native `disabled`.
   *
   * Inert means the pressed segment, all three while `busy`, the pressed "Let it act" once the
   * project is `active`. Native `disabled` drops focus to `<body>` the moment the segment you
   * just pressed becomes the setting, and it takes a busy segment out of the tab order together
   * with the `actDescribedBy` sentence that describes it.
   */
  focusableWhenInert?: boolean;
  /**
   * Span the container: the track takes the full width and the three segments share it equally.
   * Only adds the `ui-switch-fill` class; the page stylesheet decides what it means.
   */
  fill?: boolean;
  onChoose: (mode: SwitchMode) => void;
}

/**
 * One control for a project's autonomy, used by every surface that sets it.
 *
 * Three positions of one thing, in verbs — `Turn off`, `Watch in shadow`, `Let it act`.
 * `lib/mode.ts` owns what the words MEAN and the promotion arithmetic; this owns what the choice
 * looks like.
 *
 * **`aria-pressed` on buttons inside a `role="group"`, and deliberately not a radio group.** A
 * radio group announces "3 of 3" and expects selection to be instant, and the third segment is a
 * two-step interlock whose label changes mid-interaction — a radio that renamed itself when you
 * focused it would be a worse lie than a pressed button. `aria-pressed` says exactly what is true:
 * this is the setting now.
 *
 * Only the two SETTING segments carry it, and the interlock carries none: an armed
 * `ConfirmButton` reporting `aria-pressed="true"` would tell a screen reader the project is acting
 * on its own at the exact moment it is not. Armed is the label swap plus `.ui-confirm-armed`; the
 * setting is `aria-pressed`.
 *
 * **The consequence sentence is the CALLER's to render, under the control.** A long armed label
 * wraps inside the fixed track and grows the row under a pointer with seconds left to press. So
 * this takes a short `actArmedLabel` and hands the armed flag back through `onArmedChange`;
 * `Autopilot.tsx` and `project/Settings.tsx` print the sentence. Nothing above the button moves.
 *
 * The caller renders that element AT REST, hidden (`.sr-only`, absolutely positioned, so it
 * takes no track and the row keeps its height), and swaps the class when armed. This control
 * does both halves of the sentence's other life: it SAYS it, through `actConsequence` on the
 * interlock's live region, and it POINTS at it, through `actDescribedBy`, from the first
 * render — a description that arrives with the arming arrives too late to be heard.
 *
 * The third segment is the one that differs, three ways. With enough shadow proof it is a
 * `ConfirmButton` — letting a project act on its own is the setting here that is hardest to take
 * back. Without it, it is a live plain segment (never green, never locked: the owner's rule is
 * that nothing blocks activating) whose press opens a warning naming what is missing, with
 * "Activate anyway" and "Cancel". And it is a plain pressed segment once it IS the setting,
 * because there is then nothing left to confirm.
 *
 * The warning is a disclosure of that segment (`aria-expanded`/`aria-controls`): pressing the
 * segment again, Cancel, or Escape folds it away and returns the focus to the segment, choosing
 * another segment closes it, and "Activate anyway" does nothing while a write is in flight.
 *
 * `focusableWhenInert` exists for one caller, the Autopilot carousel: it shows one switch on
 * screen at a time, so the focus on the segment somebody just pressed has to survive the change
 * that press made, rather than falling to `<body>` when that segment becomes the setting.
 */
export function ModeSwitch({
  value,
  proven,
  shortReason,
  actArmedLabel,
  actConsequence,
  onArmedChange,
  actDescribedBy,
  titles,
  busy,
  focusableWhenInert,
  fill,
  onChoose,
}: ModeSwitchProps) {
  const focusable = focusableWhenInert === true;
  // Without the opt-in an inert segment is `disabled`; with it the segment keeps its tab stop and
  // uses `aria-disabled`, and `choose` below makes the press do nothing.
  function inertness(inert: boolean | undefined) {
    return focusable
      ? { "aria-disabled": inert === true ? ("true" as const) : undefined }
      : { disabled: inert };
  }
  const [warning, setWarning] = useState(false);
  // The warning is only ever drawn for an offer that is not proven and not already the setting.
  // When that stops being true the state is cleared too, not merely hidden, so a project that
  // becomes unproven again later does not reopen a warning nobody asked for.
  const eligible = !proven && value !== "active";
  if (warning && !eligible) setWarning(false);
  const warningOpen = warning && eligible;
  const warningId = useId();
  const consequenceId = useId();
  const offer = useRef<HTMLButtonElement>(null);
  function choose(mode: SwitchMode, inert: boolean | undefined) {
    if (inert === true) return;
    // Another segment is a different decision: the warning about the third one goes with it.
    setWarning(false);
    onChoose(mode);
  }
  // Closing the warning unmounts the button that was pressed, which would drop the focus to
  // `<body>`; it goes back to the segment that opened it instead.
  function dismiss() {
    offer.current?.focus();
    setWarning(false);
  }
  function activateAnyway() {
    // A write is already in flight: a second POST must not leave from here.
    if (busy === true) return;
    offer.current?.focus();
    setWarning(false);
    onChoose("active");
  }
  function onEscape(event: KeyboardEvent<HTMLElement>) {
    if (event.key !== "Escape" || !warningOpen) return;
    event.stopPropagation();
    dismiss();
  }
  const offInert = value === "off" || busy;
  const shadowInert = value === "shadow" || busy;
  const track = (
    <div
      className={fill === true ? "ui-switch ui-switch-fill" : "ui-switch"}
      role="group" aria-label="Autopilot mode" onKeyDown={onEscape}>
      <button
        type="button"
        className="ui-switch-seg"
        aria-pressed={value === "off"}
        title={titles?.off}
        {...inertness(offInert)}
        onClick={() => choose("off", offInert)}
      >
        Turn off
      </button>
      <button
        type="button"
        className="ui-switch-seg"
        aria-pressed={value === "shadow"}
        title={titles?.shadow}
        {...inertness(shadowInert)}
        onClick={() => choose("shadow", shadowInert)}
      >
        Watch in shadow
      </button>
      {value === "active" ? (
        <button
          type="button"
          className="ui-switch-seg"
          aria-pressed
          title={titles?.active}
          {...inertness(true)}
        >
          Let it act
        </button>
      ) : proven ? (
        // Wrapped rather than classed: `ConfirmButton` takes no `className`. The wrapper is the
        // segment as far as the track is concerned.
        <span className="ui-switch-seg-wrap">
          <ConfirmButton
            label="Let it act"
            confirmLabel={actArmedLabel}
            sayAs={actConsequence}
            variant="approve"
            disabled={focusable ? undefined : busy}
            unavailable={focusable ? busy === true : undefined}
            onArmedChange={onArmedChange}
            describedBy={actDescribedBy}
            title={titles?.active}
            onConfirm={() => onChoose("active")}
          />
        </span>
      ) : (
        // Not proven: a live segment, not green (nothing here is earned), whose press asks
        // "are you sure?" through the warning below instead of holding.
        <button
          ref={offer}
          type="button"
          className="ui-switch-seg"
          aria-describedby={actDescribedBy}
          aria-expanded={warningOpen}
          aria-controls={warningOpen ? warningId : undefined}
          title={titles?.active}
          {...inertness(busy)}
          onClick={() => {
            if (busy === true) return;
            // A second press folds the warning away again.
            setWarning((open) => !open);
          }}
        >
          Let it act
        </button>
      )}
    </div>
  );
  if (!eligible) return track;
  const reason = shortReason.trim();
  const said = `Not enough shadow evidence: ${reason}${/[.!?…]$/.test(reason) ? "" : "."}`;
  return (
    <>
      {track}
      {/* Mounted before it has anything to say, because a live region that arrives already full
          is not reliably announced. It says the warning once, when it opens. */}
      <span role="status" className="sr-only">
        {warningOpen ? `${said} ${actConsequence}` : ""}
      </span>
      {warningOpen ? (
        <div
          id={warningId}
          className="ui-switch-warning"
          role="group"
          aria-label="Not enough shadow evidence"
          onKeyDown={onEscape}
        >
          <p className="ui-switch-warning-text">{said}</p>
          <p className="ui-switch-warning-text" id={consequenceId}>
            {actConsequence}
          </p>
          <div className="ui-switch-warning-actions">
            <Button
              aria-describedby={consequenceId}
              aria-disabled={busy === true ? "true" : undefined}
              onClick={activateAnyway}
            >
              Activate anyway
            </Button>
            <Button onClick={dismiss}>Cancel</Button>
          </div>
        </div>
      ) : null}
    </>
  );
}
