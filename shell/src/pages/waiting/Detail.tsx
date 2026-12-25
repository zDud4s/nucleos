import { useMemo, type ComponentType, type ReactNode } from "react";
import { Link, useRouter } from "@tanstack/react-router";
import { Ban, CircleHelp, CircleX, FolderTree, GitMerge, Hourglass, LogIn, Mail, Upload, Users, type LucideIcon } from "lucide-react";
import { RelativeTime } from "../../ui";
import type { WaitingItem, WaitingItemType, WaitingLink, WaitingLinkTarget } from "../../data/waiting-items";
import { Evidence, fmt } from "./Evidence";
import { SupersededMark } from "./SupersededMark";
import "./waiting-detail.css";

const ICON: Partial<Record<WaitingItemType, LucideIcon>> = {
  gate_red: CircleX,
  paths: FolderTree,
  push: Upload,
  question: CircleHelp,
  email: Mail,
  login: LogIn,
  merge: GitMerge,
  contacts: Users,
  exclusion: Ban,
};

/** Same tint rule as the list tile, so the masthead tile matches the row it came from. */
function toneOf(item: WaitingItem): "danger" | "accent" | "info" | "neutral" {
  if (item.type === "gate_red") return "danger";
  if (item.category === "approvals") return "accent";
  if (item.category === "decisions") return "info";
  return "neutral";
}

function MastheadTile({ item }: { item: WaitingItem }) {
  const Icon = ICON[item.type] ?? CircleHelp;
  return (
    <span className="wp-tile wp-tile-lg" data-tone={toneOf(item)}>
      <Icon size={16} strokeWidth={1.75} aria-hidden="true" />
    </span>
  );
}

/** `/runs/$runId` becomes a matcher for `/runs/12`; a route with no params is matched whole. */
function matcherFor(fullPath: string): RegExp {
  const body = fullPath
    .replace(/\/+$/, "")
    .split("/")
    .map((seg) => (seg.startsWith("$") ? "[^/]+" : seg.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")))
    .join("/");
  return new RegExp(`^${body}/?$`);
}

/**
 * Does the router know this path? Without a router (or one that does not list its routes) every
 * link is kept: hiding is for a link the daemon sent that this build cannot open.
 */
function useRouteExists(): (route: string) => boolean {
  const router = useRouter({ warn: false }) as { routesByPath?: Record<string, unknown> } | undefined;
  const matchers = useMemo(() => {
    const paths = router?.routesByPath ? Object.keys(router.routesByPath) : [];
    if (paths.length === 0) return undefined;
    return paths.map(matcherFor);
  }, [router]);
  return (route) => {
    if (matchers === undefined) return true;
    const path = route.split(/[?#]/)[0];
    return matchers.some((m) => m.test(path));
  };
}

function RelLink({ label, target, className }: { label: string; target: WaitingLinkTarget; className: string }) {
  // The route is a runtime string from the daemon, not one of the router's typed paths.
  const Untyped = Link as unknown as ComponentType<{ className: string; to: string; search?: unknown; children: ReactNode }>;
  return (
    <Untyped className={className} to={target.route} search={target.search}>
      {fmt(label)}
    </Untyped>
  );
}

export interface DetailProps {
  item: WaitingItem;
  /** Lines added and removed by the item's run. The Diff link shows the numbers only when given. */
  diffSums?: { add: number; del: number };
  now?: number;
  /** Rendered in the well after the evidence: the answer box. */
  children?: ReactNode;
}

/** Masthead, question, cause, impact; then one well: evidence, the proposal and a row of links. */
export function Detail({ item, diffSums, now, children }: DetailProps) {
  const exists = useRouteExists();

  const links: WaitingLink[] = item.links.filter((l) => exists(l.target.route));
  // The daemon may already send a "Diff +n −n" link for the run's diff tab; then there is no second one.
  if (item.run !== undefined && !links.some((l) => l.label.startsWith("Diff"))) {
    const route = `/runs/${item.run.id}`;
    if (exists(route)) {
      const label = diffSums ? `Diff +${diffSums.add} −${diffSums.del}` : "Diff";
      links.push({ label, target: { route } });
    }
  }
  const source = item.proposal?.source;
  const showSource = source !== undefined && exists(source.target.route);
  const proposed = item.proposal ? item.choices.find((c) => c.id === item.proposal?.choice_id) : undefined;
  const titleId = `wp-t-${item.id}`;

  return (
    <article className="wp-detail" aria-labelledby={titleId} data-tone={toneOf(item)}>
      <p className="wp-meta">
        <MastheadTile item={item} />
        <span className="wp-meta-type">{item.type_label}</span>
        {item.project !== "" && (
          <>
            <span className="wp-sep" aria-hidden="true">&middot;</span>
            <span>{item.project}</span>
          </>
        )}
        {item.source !== "" && (
          <>
            <span className="wp-sep" aria-hidden="true">&middot;</span>
            <span>{fmt(item.source)}</span>
          </>
        )}
        <span className="wp-meta-age">
          <RelativeTime at={item.created_at} now={now} bare />
        </span>
      </p>
      <h2 className="wp-title" id={titleId}>
        <span>{fmt(item.question)}</span>
        <SupersededMark item={item} />
      </h2>
      {item.cause !== "" && <p className="wp-cause">{fmt(item.cause)}</p>}
      {item.impact && (
        <p className="wp-impact">
          <Hourglass size={16} strokeWidth={1.75} aria-hidden="true" />
          <span>{fmt(item.impact.text)}</span>
        </p>
      )}

      <div className={item.evidence.length > 0 ? "wp-well" : undefined}>
        <Evidence evidence={item.evidence} />
        {children}
        <div className="wp-foot">
          {item.proposal && (
            <p className="wp-proposal">
              <b>Proposed:</b> {proposed?.label ?? item.proposal.choice_id}.
              {item.proposal.quote ? <> &ldquo;{item.proposal.quote}&rdquo;</> : null}
              {showSource && source ? (
                <>
                  {" "}
                  <RelLink className="wp-link" label={source.label} target={source.target} />
                </>
              ) : null}
            </p>
          )}
          {links.length > 0 && (
            <nav className="wp-links" aria-label="Related">
              {links.map((l, i) => (
                <span key={`${l.target.route}|${l.label}`}>
                  {i > 0 && <span className="wp-dot" aria-hidden="true"> &middot; </span>}
                  <RelLink className="wp-rel" label={l.label} target={l.target} />
                </span>
              ))}
            </nav>
          )}
        </div>
      </div>
    </article>
  );
}
