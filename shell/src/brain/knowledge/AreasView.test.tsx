import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { AreasView, citedSource, splitRows } from "./AreasView";
import { renderWithRouter } from "../../test/harness";
import type { AreaRowView, AreaSummary } from "../../data/areas";
import { ApiRefusal } from "../../data/client";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

function areaSummary(over: Partial<AreaSummary> = {}): AreaSummary {
  return {
    slug: "coding",
    display_name: "Coding",
    permanent: 2,
    trial: 1,
    agents: 1,
    study_in_flight: false,
    last_study_at: null,
    ...over,
  };
}

function areaRow(over: Partial<AreaRowView> = {}): AreaRowView {
  return {
    id: 1,
    title: "Prefer small commits",
    body: "Commit in small steps.",
    trial: false,
    source: "author/work",
    evidence: null,
    trial_started_at: null,
    shown_count: 4,
    outcome_count: 3,
    green_count: 2,
    exam: null,
    ...over,
  };
}

const ROWS: AreaRowView[] = [
  areaRow({
    id: 1,
    title: "Trial principle",
    trial: true,
    trial_started_at: "2026-11-01T00:00:00Z",
    exam: { rounds: 2, gain: 0.35 },
  }),
  areaRow({ id: 2, title: "Permanent one", shown_count: 9 }),
  areaRow({ id: 3, title: "Permanent two", shown_count: 3, evidence: "seen in run 12" }),
];

function serve(areas: AreaSummary[], rows: AreaRowView[] = ROWS) {
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/areas") return areas;
    const slug = decodeURIComponent(path.replace("/areas/", ""));
    const found = areas.find((a) => a.slug === slug);
    return {
      slug,
      display_name: found?.display_name ?? slug,
      study_in_flight: found?.study_in_flight ?? false,
      last_study_at: found?.last_study_at ?? null,
      rows,
    };
  });
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

describe("AreasView", () => {
  it("lists the areas and opens the first one", async () => {
    serve([areaSummary(), areaSummary({ slug: "review", display_name: "Review" })]);
    await renderWithRouter(<AreasView />);

    const coding = await screen.findByRole("button", { name: "Coding" });
    expect(coding.getAttribute("aria-pressed")).toBe("true");
    await screen.findByText("Trial principle");
    const paths = daemon.apiFetch.mock.calls.map((call) => call[0]);
    expect(paths).toContain("/areas/coding");
    expect(paths).not.toContain("/areas/review");
  });

  it("splits rows into On trial and Permanent", async () => {
    serve([areaSummary()]);
    await renderWithRouter(<AreasView />);

    await screen.findByText("Trial principle");
    const trial = screen.getByRole("region", { name: "On trial" });
    const permanent = screen.getByRole("region", { name: "Permanent" });
    expect(within(trial).getByText("Trial principle")).toBeDefined();
    expect(within(trial).queryByText("Permanent one")).toBeNull();
    expect(within(permanent).getByText("Permanent one")).toBeDefined();
    expect(within(permanent).getByText("Permanent two")).toBeDefined();
    expect(within(permanent).queryByText("Trial principle")).toBeNull();
  });

  it("shows the exam gain instead of green on a trial row, green on a permanent one", async () => {
    serve([areaSummary()]);
    await renderWithRouter(<AreasView />);

    await screen.findByText("Trial principle");
    const trial = screen.getByRole("region", { name: "On trial" });
    const permanent = screen.getByRole("region", { name: "Permanent" });
    expect(trial.textContent).toContain("+0.35");
    expect(trial.textContent).toContain("Gain");
    expect(trial.textContent).toContain("Shown");
    expect(trial.textContent).not.toContain("Green");
    expect(trial.textContent).toContain("Outcome");
    expect(permanent.textContent).not.toContain("Gain");
    expect(permanent.textContent).toContain("Green");
  });

  it("hides source and evidence until Details is opened", async () => {
    serve([areaSummary()], [areaRow({ id: 5, title: "Only row", evidence: "seen in run 12" })]);
    await renderWithRouter(<AreasView />);

    await screen.findByText("Only row");
    const details = screen.getByRole("button", { name: "Details" });
    expect(details.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(details);
    expect(details.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("author/work")).toBeDefined();
    // The raw evidence sits behind its own Disclosure.
    const evidence = screen.getByRole("button", { name: "Evidence" });
    expect(evidence.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(evidence);
    expect(screen.getByText("seen in run 12")).toBeDefined();
  });

  it("shows the cited source, not the provenance kind, as the Source value", async () => {
    const evidence = JSON.stringify([
      { kind: "study_source", source: "https://example.com/craft", claim: "Small commits help" },
    ]);
    serve([areaSummary()], [areaRow({ id: 6, title: "Studied", source: "study", evidence })]);
    await renderWithRouter(<AreasView />);

    await screen.findByText("Studied");
    fireEvent.click(screen.getByRole("button", { name: "Details" }));
    const link = screen.getByRole("link", { name: "https://example.com/craft" });
    expect(link.getAttribute("href")).toBe("https://example.com/craft");
    expect(screen.queryByText("study")).toBeNull();
    expect(citedSource(evidence)).toBe("https://example.com/craft");
    expect(citedSource("seen in run 12")).toBeNull();
    expect(citedSource(null)).toBeNull();
  });

  it("Create posts the name and refreshes the list", async () => {
    serve([areaSummary()]);
    await renderWithRouter(<AreasView />);
    await screen.findByText("Trial principle");

    const create = screen.getByRole("button", { name: "Create" });
    expect(create.hasAttribute("disabled")).toBe(true);
    const base = daemon.apiFetch.getMockImplementation()!;
    daemon.apiFetch.mockImplementation(async (path: string, init?: { method?: string }) => {
      if (init?.method === "POST") return { slug: "data-science" };
      return base(path);
    });
    fireEvent.change(screen.getByLabelText("New area"), { target: { value: "Data Science" } });
    fireEvent.click(screen.getByRole("button", { name: "Create" }));

    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/areas", {
        method: "POST",
        body: '{"name":"Data Science"}',
      }),
    );
    await waitFor(() => {
      const lists = daemon.apiFetch.mock.calls.filter((call) => call[0] === "/areas" && call[1] === undefined);
      expect(lists.length).toBeGreaterThan(1);
    });
  });

  it("offers Create when there are no areas yet", async () => {
    serve([]);
    await renderWithRouter(<AreasView />);

    expect(await screen.findByRole("button", { name: "Create" })).toBeDefined();
  });

  it("has no paragraph under a heading", async () => {
    serve([areaSummary({ study_in_flight: true, last_study_at: "2026-11-20T00:00:00Z" })]);
    const { container } = await renderWithRouter(<AreasView />);

    await screen.findByText("Trial principle");
    expect(screen.getByText("Studying")).toBeDefined();
    expect(container.querySelectorAll("h3 + p, h4 + p, section > p").length).toBe(0);
  });

  it("splitRows orders trial rows oldest first", () => {
    const { trial, permanent } = splitRows([
      areaRow({ id: 10, trial: true, trial_started_at: "2026-11-05T00:00:00Z" }),
      areaRow({ id: 11, trial: true, trial_started_at: "2026-11-01T00:00:00Z" }),
      areaRow({ id: 12, shown_count: 1 }),
      areaRow({ id: 14, shown_count: 7 }),
      areaRow({ id: 13, shown_count: 7 }),
    ]);
    expect(trial.map((r) => r.id)).toEqual([11, 10]);
    expect(permanent.map((r) => r.id)).toEqual([13, 14, 12]);
  });

  it("says so quietly when there are no areas", async () => {
    serve([]);
    await renderWithRouter(<AreasView />);

    expect(await screen.findByText("No areas yet")).toBeDefined();
  });

  describe("row actions", () => {
    const TRIAL = areaRow({ id: 7, title: "Trial seven", trial: true, trial_started_at: "2026-11-01T00:00:00Z" });
    const PERM = areaRow({ id: 8, title: "Permanent eight" });

    function writes() {
      return daemon.apiFetch.mock.calls.filter((call) => call[1]?.method === "POST");
    }

    it("Remove on a trial row retires the trial", async () => {
      serve([areaSummary()], [TRIAL, PERM]);
      await renderWithRouter(<AreasView />);
      await screen.findByText("Trial seven");
      const base = daemon.apiFetch.getMockImplementation()!;
      // Hold the refetch back so only the optimistic hide can remove the row.
      daemon.apiFetch.mockImplementation(async (path: string, init?: { method?: string }) => {
        if (init?.method === "POST") return undefined;
        if (writes().length > 0) return new Promise(() => {});
        return base(path);
      });

      fireEvent.click(screen.getByRole("button", { name: "Remove Trial seven" }));

      expect(screen.queryByText("Trial seven")).toBeNull();
      await waitFor(() =>
        expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/7/retire-trial", { method: "POST" }),
      );
    });

    it("Remove on a permanent row reverts with the owner note", async () => {
      serve([areaSummary()], [TRIAL, PERM]);
      await renderWithRouter(<AreasView />);
      await screen.findByText("Permanent eight");

      fireEvent.click(screen.getByRole("button", { name: "Remove Permanent eight" }));

      await waitFor(() =>
        expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/8/revert", {
          method: "POST",
          body: '{"note":"removed by the owner"}',
        }),
      );
    });

    it("Keep appears on trial rows only and confirms the trial", async () => {
      serve([areaSummary()], [TRIAL, PERM]);
      await renderWithRouter(<AreasView />);
      await screen.findByText("Trial seven");

      expect(screen.queryByRole("button", { name: "Keep Permanent eight" })).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "Keep Trial seven" }));

      await waitFor(() =>
        expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/7/confirm-trial", { method: "POST" }),
      );
    });

    it("a refused removal brings the row back and says why", async () => {
      serve([areaSummary()], [TRIAL, PERM]);
      await renderWithRouter(<AreasView />);
      await screen.findByText("Trial seven");
      const base = daemon.apiFetch.getMockImplementation()!;
      daemon.apiFetch.mockImplementation(async (path: string, init?: { method?: string }) => {
        if (init?.method === "POST") throw new ApiRefusal(409, "conflict", "");
        return base(path);
      });

      fireEvent.click(screen.getByRole("button", { name: "Remove Trial seven" }));

      expect(await screen.findByText("Trial seven")).toBeDefined();
      expect(await screen.findByRole("status")).toBeDefined();
    });

    it("button labels start with a capital", async () => {
      serve([areaSummary()], [TRIAL, PERM]);
      const { container } = await renderWithRouter(<AreasView />);
      await screen.findByText("Trial seven");

      const buttons = Array.from(container.querySelectorAll("button"));
      expect(buttons.length).toBeGreaterThan(0);
      // An icon-only button (the Tip trigger) has no visible text: its accessible name counts.
      for (const button of buttons) {
        expect(button.textContent || button.getAttribute("aria-label") || "").toMatch(/^[A-Z]/);
      }
    });
  });
});
