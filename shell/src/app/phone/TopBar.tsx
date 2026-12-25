import { useState, type ReactNode } from "react";
import { useRouter, useRouterState } from "@tanstack/react-router";
import { ArrowLeft, Search } from "lucide-react";
import { DETAIL_ROUTES } from "../../router";
import { IconButton, usePaletteOpen } from "../../ui";
import { NAV_ITEMS, navItemForPath } from "../nav";
import { ProjectSwitcher, type ProjectNavEntry } from "../ProjectSwitcher";
import { UpdateButton } from "../../remote/UpdateBar";
import { useRegisteredTitle } from "./page-title";
import "./phone.css";

interface DetailMatch {
  /** Where Back goes when there is no history, params already filled in. */
  parent: string;
  /** A tab of its section and not a detail: no Back. */
  tab: boolean;
}

/** The detail route a path belongs to, found by segments (`$name` matches any one). */
export function detailFor(pathname: string): DetailMatch | undefined {
  const parts = pathname.split("/").filter((part) => part !== "");
  let best: { match: DetailMatch; literals: number } | undefined;
  for (const detail of DETAIL_ROUTES) {
    const pattern = detail.path.split("/").filter((part) => part !== "");
    if (pattern.length !== parts.length) continue;
    const params: Record<string, string> = {};
    let literals = 0;
    const fits = pattern.every((part, index) => {
      if (part.startsWith("$")) {
        params[part.slice(1)] = parts[index];
        return true;
      }
      literals += 1;
      return part === parts[index];
    });
    if (!fits || (best !== undefined && best.literals >= literals)) continue;
    const parent = detail.parent.replace(/\$(\w+)/g, (_, name: string) => params[name] ?? "");
    best = { match: { parent, tab: detail.tab === true }, literals };
  }
  return best?.match;
}

/** The label of the nav item a path is under, for a detail page with no title of its own. */
function parentLabel(parent: string): string | undefined {
  return navItemForPath(parent)?.label ?? NAV_ITEMS.find((item) => parent.startsWith(`${item.path}/`))?.label;
}

/**
 * The phone's top bar: Back on a detail page, the project switcher elsewhere; the page's
 * title; Search, which opens the palette. Structure is decided here, looks by `phone.css`.
 */
export function TopBar({ projects, action }: { projects: ProjectNavEntry[] | undefined; action?: ReactNode }) {
  const router = useRouter();
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const registered = useRegisteredTitle();
  const openPalette = usePaletteOpen();
  const [switcherOpen, setSwitcherOpen] = useState(false);

  const item = navItemForPath(pathname);
  const detail = item === undefined ? detailFor(pathname) : undefined;
  const showBack = item === undefined && detail?.tab !== true;
  const parent = detail?.parent ?? "/";
  const title = item?.label ?? registered ?? parentLabel(parent) ?? "";

  function back() {
    if (router.history.canGoBack()) router.history.back();
    else void router.navigate({ to: parent });
  }

  return (
    <header className="topbar">
      {showBack ? (
        <IconButton label="Voltar" icon={ArrowLeft} onClick={back} />
      ) : (
        <ProjectSwitcher
          compact
          projects={projects}
          pathname={pathname}
          collapsed={false}
          open={switcherOpen}
          onOpenChange={setSwitcherOpen}
          onExpand={() => undefined}
        />
      )}
      <div className="topbar-title">{title}</div>
      <div className="topbar-actions">
        <UpdateButton />
        {action}
        <IconButton label="Search" icon={Search} onClick={openPalette} />
      </div>
    </header>
  );
}
