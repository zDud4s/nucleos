import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { Kbd } from "./Kbd";
import { LearnMore } from "./LearnMore";
import { docsKnown } from "../app/docs-link";

/** How long the pointer must rest on a trigger before a hover tip opens. */
const HOVER_OPEN_DELAY_MS = 700;
/** How long a tip with a link stays after the pointer leaves, so it can reach the link. */
const HOVER_CLOSE_DELAY_MS = 150;

/** What a render-prop trigger is handed, so it can wire its own control to the tip. */
export interface TipState {
  /** The id of the tooltip element — for `aria-describedby` / `aria-controls`. */
  tipId: string;
  /** The tip is showing, for any reason. */
  open: boolean;
  /** A press is holding it open (what touch and a keyboard activation produce). */
  pinned: boolean;
  /** Pin or unpin it. */
  toggle: () => void;
}

export interface TipProps {
  /** The reasoning. It floats over the page, so reading it moves nothing. */
  tip: ReactNode;
  /**
   * The trigger. Plain content is wrapped in a focusable span; a function receives the
   * state and draws its own control (that is how `Quiet` keeps its "why?" button).
   * Omit it, with a `name`, to get the ⓘ mark.
   */
  children?: ReactNode | ((state: TipState) => ReactNode);
  /** The accessible name of the ⓘ mark. Used only when there are no `children`. */
  name?: string;
  /** A keyboard shortcut for what the trigger does ("⌘K", or ["Ctrl","K"]); drawn as a Kbd chip in the tip. */
  shortcut?: string | string[];
  /** Keep the tip in the document while closed, for a description that is always read. */
  persist?: boolean;
  /** Extra class for the root. */
  className?: string;
  /** A docs page (like `use/remote-access/`); adds a "Learn more" link when the docs are bundled. */
  docs?: string;
}

/**
 * A tip: reasoning that opens beside the thing it explains, without moving anything.
 *
 * It opens on hover, on keyboard focus and on a press (touch has no hover, and the press is
 * what every older test already used). Escape closes it from anywhere, without taking focus
 * off the trigger. A pinned tip also closes on a press elsewhere. The trigger is described
 * by the tip through `aria-describedby`, and the tip sits inside the root so the pointer can
 * travel from the trigger onto the text without the tip going away.
 *
 * The tip's text is in the document only while it shows (a closed one costs no DOM and no
 * pixels) unless `persist` keeps it there, hidden.
 */
export function Tip({ tip, children, name, shortcut, persist, className, docs }: TipProps) {
  const tipId = useId();
  const [root, setRoot] = useState<HTMLSpanElement | null>(null);
  const [hover, setHover] = useState(false);
  const [focus, setFocus] = useState(false);
  const [pinned, setPinned] = useState(false);
  const open = hover || focus || pinned;

  // Decided from the startup probe while closed and frozen while open, so a probe that settles
  // late never grows a popup the user is already reading.
  const linkRef = useRef(false);
  if (!open) linkRef.current = docs !== undefined && docsKnown() === true;
  const hasLink = linkRef.current;

  const hoverTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pressed = useRef(false);
  const refocusing = useRef(false);
  const clearHoverTimer = () => {
    if (hoverTimer.current !== null) clearTimeout(hoverTimer.current);
    hoverTimer.current = null;
  };
  useEffect(() => clearHoverTimer, []);

  const close = useCallback(() => {
    if (hoverTimer.current !== null) clearTimeout(hoverTimer.current);
    hoverTimer.current = null;
    setHover(false);
    setFocus(false);
    setPinned(false);
  }, []);
  const toggle = useCallback(() => setPinned((value) => !value), []);

  // Escape and an outside press only matter while the tip is up, so the listeners only exist then.
  useEffect(() => {
    if (!open) return;
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key !== "Escape") return;
      close();
      // A popover with a link may have focus inside it, which is about to unmount.
      const trigger = root?.firstElementChild;
      if (hasLink && trigger instanceof HTMLElement && document.activeElement !== trigger) {
        refocusing.current = true; // the refocus must not reopen it
        trigger.focus();
        refocusing.current = false;
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open, close, hasLink, root]);
  useEffect(() => {
    if (!pinned) return;
    const onPress = (event: Event) => {
      const target = event.target;
      if (target instanceof Node && root !== null && root.contains(target)) return;
      setPinned(false);
    };
    document.addEventListener("pointerdown", onPress);
    return () => document.removeEventListener("pointerdown", onPress);
  }, [pinned, root]);

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.key === "Escape" && open) close();
  };

  // A popover with a link is not a description: it is controlled by, not described to, the trigger.
  const triggerAria = hasLink
    ? { "aria-controls": tipId }
    : { "aria-describedby": tipId };

  let trigger: ReactNode;
  if (typeof children === "function") {
    trigger = children({ tipId, open, pinned, toggle });
  } else if (children === undefined || children === null || children === false) {
    trigger = (
      <button
        type="button"
        className="ui-tip-mark"
        aria-label={name}
        {...triggerAria}
        onClick={toggle}
      />
    );
  } else {
    trigger = (
      <span
        className="ui-tip-text"
        role="button"
        tabIndex={0}
        aria-expanded={hasLink ? open : pinned}
        {...triggerAria}
        onClick={toggle}
        onKeyDown={(event) => {
          // Enter and Space pin the tip like a click does, as a native button would.
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            toggle();
          }
        }}
      >
        {children}
      </span>
    );
  }

  return (
    <span
      className={className === undefined ? "ui-tip" : `ui-tip ${className}`}
      ref={setRoot}
      onMouseEnter={() => {
        clearHoverTimer();
        hoverTimer.current = setTimeout(() => {
          hoverTimer.current = null;
          setHover(true);
        }, HOVER_OPEN_DELAY_MS);
      }}
      onMouseLeave={() => {
        // Leaving cancels a pending open. A plain tip closes at once; one with a link lingers
        // briefly so the pointer can cross onto it.
        clearHoverTimer();
        if (!hasLink) {
          setHover(false);
          return;
        }
        hoverTimer.current = setTimeout(() => {
          hoverTimer.current = null;
          setHover(false);
        }, HOVER_CLOSE_DELAY_MS);
      }}
      onPointerDown={(event) => {
        // A mouse press focuses the trigger; that focus must not keep the tip up after the
        // pointer leaves. Keyboard focus (no press first) still opens it.
        if (event.pointerType !== "touch") pressed.current = true;
      }}
      onFocus={() => {
        if (refocusing.current) return;
        if (pressed.current) {
          pressed.current = false;
          return;
        }
        setFocus(true);
      }}
      onBlur={(event) => {
        pressed.current = false;
        // Focus moving within the root (trigger to link) is not leaving.
        const next = event.relatedTarget;
        if (next instanceof Node && event.currentTarget.contains(next)) return;
        setFocus(false);
      }}
      onKeyDown={(event) => {
        pressed.current = false;
        onKeyDown(event);
      }}
    >
      {trigger}
      <span
        className="ui-tip-pop"
        id={tipId}
        role={hasLink ? "dialog" : "tooltip"}
        aria-label={hasLink ? "Details" : undefined}
        hidden={!open}
      >
        {open || persist === true ? <span className="ui-tip-box">
            {tip}
            {shortcut === undefined ? null : (
              <>
                {" "}
                {typeof shortcut === "string" ? <Kbd>{shortcut}</Kbd> : <Kbd keys={shortcut} />}
              </>
            )}
            {docs === undefined || !hasLink ? null : (
              <>
                {" "}
                <LearnMore page={docs} />
              </>
            )}
          </span> : null}
      </span>
    </span>
  );
}
