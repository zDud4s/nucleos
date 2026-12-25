import { Link } from "@tanstack/react-router";
import { useQuota, type QuotaProvider } from "../../data/quota";
import { prefetchHandlers } from "../../lib/prefetch";
import { Sheet, readState } from "../../ui";
import { KillSwitchControl } from "../KillSwitchControl";
import { NotificationsDrawer } from "../NotificationsDrawer";
import { OwnerDecisionsInbox } from "../OwnerDecisionsInbox";
import { ShellBriefing } from "../BriefingPanel";
import { UpdateButton } from "../../remote/UpdateBar";
import { UpdateNotice } from "../UpdateNotice";
import { NAV_ITEMS, PHONE_TABS, type NavBadge } from "../nav";
import { BADGE_NOUN, spokenName } from "../Sidebar";
import "./phone.css";

type Badges = Partial<Record<NavBadge, number>>;

/** Whether the Mais button carries a dot: a capture waiting, or the machine asking for a look. */
export function moreHasAlert(badges: Badges | undefined, systemAlert: boolean): boolean {
  return systemAlert || (badges?.captures ?? 0) > 0;
}

/** Everything the four tabs do not reach, in the rail's own order. */
const MORE_ITEMS = NAV_ITEMS.filter((item) => !(PHONE_TABS as readonly string[]).includes(item.id));

const percent = (fraction: number) => `${Math.round(Math.min(Math.max(fraction, 0), 1) * 100)}%`;

function QuotaRow({ provider }: { provider: QuotaProvider }) {
  return (
    <li className="more-quota-row">
      <span className="more-quota-name">{provider.provider}</span>
      {provider.windows.length === 0 ? (
        <span className="more-quota-window" title={provider.detail || undefined}>
          Not measured
        </span>
      ) : (
        provider.windows.map((window) => (
          <span
            key={window.window}
            className="more-quota-window"
            data-tone={readState("quota", window.state)?.tone ?? "off"}
            data-stale={window.stale ? "true" : undefined}
          >
            {window.window} {percent(window.used_fraction)}
          </span>
        ))
      )}
    </li>
  );
}

/** The quota reading, compact: one row per provider. Drawn only once the report has answered. */
function QuotaReading() {
  const quota = useQuota();
  const providers = quota.data?.providers ?? [];
  if (providers.length === 0) return null;
  return (
    <ul className="more-quota" aria-label="Quota">
      {providers.map((provider) => (
        <QuotaRow key={provider.provider} provider={provider} />
      ))}
    </ul>
  );
}

/**
 * The phone's "More" sheet: the rows the tab bar has no room for, the drawers the rail keeps beside
 * System, the quota reading the notch is not drawn for on a phone, and the stop — last, full width.
 */
export function MoreSheet({
  open,
  onOpenChange,
  badges,
  urgentCapture,
  systemAlert = false,
  onOpenDecisions,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  badges?: Badges;
  urgentCapture?: string;
  systemAlert?: boolean;
  onOpenDecisions?: () => void;
}) {
  return (
    <Sheet open={open} onOpenChange={onOpenChange} title="Mais">
      <nav className="more-grid" aria-label="More sections">
        {MORE_ITEMS.map((entry) => {
          const count = entry.badge === undefined ? undefined : badges?.[entry.badge];
          const counted = count !== undefined && count > 0;
          const alert = entry.id === "system" && systemAlert;
          const Icon = entry.icon;
          return (
            <Link
              key={entry.id}
              to={entry.path}
              {...prefetchHandlers(entry.path)}
              className="more-item"
              data-urgent={entry.badge === "captures" && urgentCapture !== undefined ? "true" : undefined}
              aria-label={spokenName(
                entry.label,
                counted ? count : undefined,
                entry.badge === undefined ? "" : BADGE_NOUN[entry.badge],
                alert,
              )}
              onClick={() => onOpenChange(false)}
            >
              <Icon className="more-icon" strokeWidth={1.7} aria-hidden="true" />
              <span className="more-label">{entry.label}</span>
              {counted ? (
                <span className="tab-badge" aria-hidden="true">
                  {count}
                </span>
              ) : null}
              {alert ? <span className="tab-dot" aria-hidden="true" /> : null}
            </Link>
          );
        })}
      </nav>
      <div className="more-tools">
        <NotificationsDrawer />
        <OwnerDecisionsInbox
          onOpen={() => {
            onOpenChange(false);
            onOpenDecisions?.();
          }}
        />
        <ShellBriefing />
      </div>
      <QuotaReading />
      <UpdateNotice />
      <UpdateButton />
      <div className="more-stop">
        <KillSwitchControl />
      </div>
    </Sheet>
  );
}
