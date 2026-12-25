import { useEffect, useState } from "react";
import { Link, useRouterState } from "@tanstack/react-router";
import { Ellipsis } from "lucide-react";
import { keyboardInset } from "../../lib/useKeyboardInset";
import { prefetchHandlers } from "../../lib/prefetch";
import { NAV_ITEMS, PHONE_TABS, type NavBadge } from "../nav";
import { BADGE_NOUN, isActive, spokenName } from "../Sidebar";
import { MoreSheet, moreHasAlert } from "./MoreSheet";
import "./phone.css";

const TEXT_FIELD = 'input:not([type="checkbox"]):not([type="radio"]):not([type="button"]):not([type="submit"]), textarea, [contenteditable=""], [contenteditable="true"]';

/** Whether the focus is in something the on-screen keyboard opens for. */
function inTextField(): boolean {
  const el = document.activeElement;
  return el instanceof HTMLElement && el.matches(TEXT_FIELD);
}

/** True while the keyboard is up (`--kb` above zero) or a text field has focus: the bar steps aside. */
export function useTabBarHidden(): boolean {
  const [hidden, setHidden] = useState(false);
  useEffect(() => {
    const viewport = window.visualViewport;
    const update = () => {
      const kb = viewport === null || viewport === undefined ? 0 : keyboardInset(window.innerHeight, viewport);
      setHidden(kb > 0 || inTextField());
    };
    update();
    document.addEventListener("focusin", update);
    document.addEventListener("focusout", update);
    viewport?.addEventListener("resize", update);
    viewport?.addEventListener("scroll", update);
    return () => {
      document.removeEventListener("focusin", update);
      document.removeEventListener("focusout", update);
      viewport?.removeEventListener("resize", update);
      viewport?.removeEventListener("scroll", update);
    };
  }, []);
  return hidden;
}

/**
 * The phone's bottom bar: the four fixed tabs and Mais, which opens the sheet with everything else.
 * Counts and the alert dot are the Sidebar's, read the same way.
 */
export function TabBar({
  badges,
  urgentCapture,
  systemAlert = false,
  onOpenDecisions,
}: {
  badges?: Partial<Record<NavBadge, number>>;
  urgentCapture?: string;
  systemAlert?: boolean;
  onOpenDecisions?: () => void;
}) {
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const hidden = useTabBarHidden();
  const [moreOpen, setMoreOpen] = useState(false);
  const tabs = PHONE_TABS.map((id) => NAV_ITEMS.find((item) => item.id === id)).filter((item) => item !== undefined);
  const moreAlert = moreHasAlert(badges, systemAlert);

  return (
    <>
      <nav className="tabbar" aria-label="Sections" data-hidden={hidden ? "true" : undefined}>
        {tabs.map((entry) => {
          const active = isActive(pathname, entry.path);
          const count = entry.badge === undefined ? undefined : badges?.[entry.badge];
          const counted = count !== undefined && count > 0;
          const Icon = entry.icon;
          return (
            <Link
              key={entry.id}
              to={entry.path}
              {...prefetchHandlers(entry.path)}
              className={active ? "tab tab-active" : "tab"}
              aria-current={active ? "page" : undefined}
              aria-label={spokenName(
                entry.label,
                counted ? count : undefined,
                entry.badge === undefined ? "" : BADGE_NOUN[entry.badge],
                false,
              )}
            >
              <Icon className="tab-icon" strokeWidth={1.7} aria-hidden="true" />
              <span className="tab-label">{entry.label}</span>
              {counted ? (
                <span className="tab-badge" aria-hidden="true">
                  {count}
                </span>
              ) : null}
            </Link>
          );
        })}
        <button
          type="button"
          className="tab"
          aria-haspopup="dialog"
          aria-expanded={moreOpen}
          aria-label={moreAlert ? "Mais, needs attention" : undefined}
          onClick={() => setMoreOpen(true)}
        >
          <Ellipsis className="tab-icon" strokeWidth={1.7} aria-hidden="true" />
          <span className="tab-label">Mais</span>
          {moreAlert ? <span className="tab-dot" aria-hidden="true" /> : null}
        </button>
      </nav>
      <MoreSheet
        open={moreOpen}
        onOpenChange={setMoreOpen}
        badges={badges}
        urgentCapture={urgentCapture}
        systemAlert={systemAlert}
        onOpenDecisions={onOpenDecisions}
      />
    </>
  );
}
