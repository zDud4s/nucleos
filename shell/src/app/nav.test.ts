// @vitest-environment node
// §spec novo-frontend
import { describe, expect, it } from "vitest";
import { NAV, NAV_ITEMS, NAV_PATHS, PHONE_TABS, SYSTEM_ITEM, navItemForPath } from "./nav";

/**
 * The sidebar, checked as a table.
 *
 * Meant to be annoying: an item that quietly disappears is the failure this file
 * catches, and a rendering test that only looks for what it expects would miss it.
 */
describe("the nav table", () => {
  it("has the three groups of §3.1, in reading order", () => {
    expect(NAV.map((group) => group.id)).toEqual(["operate", "work", "pillars"]);
    expect(NAV.map((group) => group.label)).toEqual(["Operate", "Work", "Pillars"]);
  });

  /**
   * Projects is one plain row in Operate, right after Home, and nothing more.
   *
   * The rail is a fixed list of destinations; the switcher is the one list of
   * projects. A project row creeping back into this table is the regression.
   */
  it("keeps Projects a plain Operate item, with no project rows in the table", () => {
    const projects = navItemForPath("/projects");
    expect(projects?.label).toBe("Projects");
    expect(NAV.find((group) => group.items.includes(projects!))?.label).toBe("Operate");
    expect(NAV[0].items.map((item) => item.id).slice(0, 3)).toEqual(["home", "projects", "operation"]);
  });

  /**
   * A project path is a parameterised detail route, never a static entry:
   * `router.tsx` builds one route per entry in `NAV_PATHS`.
   */
  it("keeps every path in the route list static", () => {
    expect(NAV_PATHS.some((path) => path.startsWith("/projects/"))).toBe(false);
  });

  it("lists Operate exactly as the design draws it", () => {
    expect(NAV[0].items.map((item) => item.label)).toEqual([
      "Home",
      // One row; the switcher owns the project list.
      "Projects",
      "Operação",
      "Autopilot",
      "Waiting",
      "Runs",
      // Trends over the runs above it, after the list it summarises.
      "Analytics",
      "Feed",
      // The owner's notes and the knowledge store in one place; `/learned` redirects here.
      "Brain",
    ]);
  });

  it("lists Work exactly as the design draws it", () => {
    expect(NAV[1].items.map((item) => item.label)).toEqual([
      "Chats",
      "Teams",
      "Agents",
      "Council",
    ]);
  });

  it("lists Pillars exactly as the design draws it", () => {
    expect(NAV[2].items.map((item) => item.label)).toEqual([
      "Mail",
      "Contacts",
      "Calendar",
      "Voice",
      "Web",
      "Files",
    ]);
  });

  it("keeps System out of the groups and last in the flat list", () => {
    // Not a fourth group: grouping it with the pillars would file "the machine is broken" next to "read your mail".
    expect(NAV.flatMap((group) => group.items).map((item) => item.id)).not.toContain("system");
    expect(NAV_ITEMS[NAV_ITEMS.length - 1]).toBe(SYSTEM_ITEM);
  });

  it("carries a badge on the items whose count somebody can clear", () => {
    const badged = NAV_ITEMS.filter((item) => item.badge !== undefined);
    expect(badged.map((item) => [item.id, item.badge])).toEqual([
      ["waiting", "proposals"],
      ["brain", "captures"],
      ["chats", "chats"],
    ]);
    // Mail has no badge (reason on its row in `nav.ts`): its count could never be cleared.
    expect(NAV_ITEMS.find((item) => item.id === "mail")?.badge).toBeUndefined();
  });


  it("gives every item a unique, rooted path", () => {
    for (const path of NAV_PATHS) expect(path.startsWith("/")).toBe(true);
    expect(new Set(NAV_PATHS).size).toBe(NAV_PATHS.length);
    expect(NAV_PATHS).toContain("/");
  });

  it("gives every item a distinct icon, so the collapsed rail is readable", () => {
    // The collapsed rail is the icon alone, so a *reused* mark makes two rows indistinguishable at
    // 56px, which a diff review of one-line entries misses.
    const icons = NAV_ITEMS.map((item) => item.icon);
    expect(new Set(icons).size).toBe(icons.length);
  });


  it("answers with nothing for a path it does not own", () => {
    expect(navItemForPath("/runs/412")).toBeUndefined();
  });

  it("keeps the phone tabs real, unique and including waiting", () => {
    const ids = NAV_ITEMS.map((item) => item.id);
    for (const tab of PHONE_TABS) expect(ids).toContain(tab);
    expect(new Set(PHONE_TABS).size).toBe(PHONE_TABS.length);
    expect(PHONE_TABS).toContain("waiting");
  });

  it("no nav entry points at /errands", () => {
    const paths = [...NAV.flatMap((group) => group.items), ...NAV_ITEMS].map((item) => item.path);
    expect(paths.filter((path) => path.startsWith("/errands"))).toEqual([]);
  });
});
