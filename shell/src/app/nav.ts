// §spec novo-frontend
/**
 * The navigation, as data.
 *
 * No JSX in this file, on purpose: tests read this table without mounting a router.
 *
 * It is also the single list of routes: `router.tsx` builds one route per entry
 * here, so a page cannot be added without appearing in the sidebar, nor appear
 * there without being reachable.
 *
 * The icon (a `lucide-react` component reference, not a render) sits beside the
 * label so no page can reach the rail without a mark.
 */
import {
  Activity,
  Bot,
  Brain,
  Calendar,
  ChartColumnStacked,
  Contact,
  Files,
  FolderKanban,
  Gauge,
  Globe,
  Hourglass,
  LayoutDashboard,
  Mail,
  MessagesSquare,
  Mic,
  Rss,
  Scale,
  Settings,
  Users,
  Waypoints,
  type LucideIcon,
} from "lucide-react";

/**
 * The groups of the rail, in reading order. The rail is a fixed list of
 * destinations: the project roster (daemon-sized) lives in the top switcher, and
 * the rail keeps one `Projects` row under Operate.
 */
export type NavGroupId = "operate" | "work" | "pillars";

/**
 * Where an item's count comes from.
 *
 * A *name*, not a number: the sidebar cannot count, and the AppShell does not
 * know which item wants the count. This is the seam between them.
 */
export type NavBadge = "proposals" | "chats" | "captures";

export interface NavItem {
  /** Stable id — used for badge lookup and test selectors. */
  id: string;
  label: string;
  /** The route path. Exactly one route is built per item. */
  path: string;
  /**
   * The mark beside the label, and the whole row when the rail is collapsed.
   *
   * Lucide compiles to inline SVG (the CSP forbids remote assets such as an icon
   * font). Spelled out per row, never derived from the label. Required and typed
   * as the component, so a row with nothing to draw is a compile error.
   */
  icon: LucideIcon;
  badge?: NavBadge;
}

export interface NavGroup {
  id: NavGroupId;
  /** Shown in small caps above the group. */
  label: string;
  items: NavItem[];
}

/**
 * The sidebar, top to bottom.
 *
 * Operate is the state of the machine now, Work is what you and the agents do
 * together, Pillars are the outside world the núcleo reaches into.
 */
export const NAV: NavGroup[] = [
  {
    id: "operate",
    label: "Operate",
    items: [
      { id: "home", label: "Home", path: "/", icon: LayoutDashboard },
      /*
        One row, the roster page, and never the projects themselves: those are the
        switcher's. A project reached from here is one more click than a row of its
        own — the price of a rail whose length does not depend on the fleet.
      */
      { id: "projects", label: "Projects", path: "/projects", icon: FolderKanban },
      { id: "operation", label: "Operação", path: "/operation", icon: Waypoints },
      { id: "autopilot", label: "Autopilot", path: "/autopilot", icon: Gauge },
      { id: "waiting", label: "Waiting", path: "/waiting", icon: Hourglass, badge: "proposals" },
      { id: "runs", label: "Runs", path: "/runs", icon: Activity },
      /** Trends over the runs above: cost, tokens, gate, deliveries, quota — by UTC day. */
      { id: "analytics", label: "Analytics", path: "/analytics", icon: ChartColumnStacked },
      { id: "feed", label: "Feed", path: "/feed", icon: Rss },
      /**
       * The owner's own thinking and what the agent has been taught, in one list: notes typed or
       * sent here (never read by agents) beside the knowledge store. `/learned` redirects here.
       */
      { id: "brain", label: "Brain", path: "/brain", icon: Brain, badge: "captures" },
    ],
  },
  {
    id: "work",
    label: "Work",
    items: [
      { id: "chats", label: "Chats", path: "/chats", icon: MessagesSquare, badge: "chats" },
      { id: "teams", label: "Teams", path: "/teams", icon: Users },
      { id: "agents", label: "Agents", path: "/agents", icon: Bot },
      { id: "council", label: "Council", path: "/council", icon: Scale },
    ],
  },
  {
    id: "pillars",
    label: "Pillars",
    items: [
      /*
        No badge, decided 2026-09-22. It counted untriaged mail in the Awaiting You tone, and
        untriaged is the daemon's backlog rather than anything asked of the reader — amber that
        means "the machine has not got there yet" teaches a person to ignore amber everywhere
        else. What genuinely asks for the reader arrives where it can be cleared: an urgent
        message raises `email_urgent` on the feed and in Notifications, and triage falling behind
        raises `email_triage_stalled`. A queue row has no "answered" state, so any count taken
        from it would stand until retention pruned the message — a summons nobody can satisfy.
      */
      { id: "mail", label: "Mail", path: "/mail", icon: Mail },
      { id: "contacts", label: "Contacts", path: "/contacts", icon: Contact },
      { id: "calendar", label: "Calendar", path: "/calendar", icon: Calendar },
      { id: "voice", label: "Voice", path: "/voice", icon: Mic },
      { id: "web", label: "Web", path: "/web", icon: Globe },
      { id: "files", label: "Files", path: "/files", icon: Files },
    ],
  },
];

/**
 * System sits under the rule, with the connection line and the kill switch.
 *
 * Not a fourth group: grouping it with the pillars would put "the machine is
 * broken" in the same list as "read your mail".
 */
export const SYSTEM_ITEM: NavItem = {
  id: "system",
  label: "System",
  path: "/system",
  icon: Settings,
};

/** Every item in the sidebar, groups flattened, System last. */
export const NAV_ITEMS: NavItem[] = [...NAV.flatMap((group) => group.items), SYSTEM_ITEM];

/** The fixed tabs of the phone bar, by `NAV_ITEMS` id; everything else sits behind "More". */
export const PHONE_TABS = ["home", "waiting", "chats", "runs"] as const;

/** Every route the app has. `router.tsx` builds exactly this set. */
export const NAV_PATHS: string[] = NAV_ITEMS.map((item) => item.path);

/** The item a path belongs to, or `undefined` for a path the nav does not own. */
export function navItemForPath(path: string): NavItem | undefined {
  return NAV_ITEMS.find((item) => item.path === path);
}

