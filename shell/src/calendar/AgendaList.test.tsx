import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { AgendaList } from "./AgendaList";
import type { EventOccurrence } from "../data/calendar";

beforeAll(() => {
  vi.stubEnv("TZ", "Europe/Lisbon");
});
afterAll(() => {
  vi.unstubAllEnvs();
});

function occurrence(overrides: Partial<EventOccurrence> = {}): EventOccurrence {
  return {
    event_id: 1,
    title: "Standup",
    source: "human",
    occurrence_local: "2026-08-20T09:00:00",
    starts_at: "2026-08-20T08:00:00Z",
    ends_at: "2026-08-20T08:30:00Z",
    ...overrides,
  };
}

const DAYS = [19, 20, 21].map((d) => new Date(2026, 7, d));

describe("AgendaList", () => {
  it("lists only the days that have occurrences, grouped by day", () => {
    render(
      <AgendaList
        days={DAYS}
        occurrences={[
          occurrence(),
          occurrence({
            event_id: 2,
            title: "Dentist",
            occurrence_local: "2026-08-21T10:00:00",
            starts_at: "2026-08-21T09:00:00Z",
            ends_at: "2026-08-21T10:00:00Z",
          }),
        ]}
        selected={{ day: DAYS[1], hour: null }}
        onSelect={() => {}}
        onNew={() => {}}
      />,
    );
    expect(screen.getAllByRole("heading", { level: 3 })).toHaveLength(2);
    expect(screen.getByText("Standup")).toBeDefined();
    expect(screen.getByText("Dentist")).toBeDefined();
  });

  it("says so when nothing falls in the period", () => {
    render(
      <AgendaList days={DAYS} occurrences={[]} selected={{ day: DAYS[0], hour: null }} onSelect={() => {}} onNew={() => {}} />,
    );
    expect(screen.getByText("Nothing in this period")).toBeDefined();
  });

  it("the mini month only jumps to a day, and New event opens the sheet", () => {
    const onSelect = vi.fn();
    const onNew = vi.fn();
    render(
      <AgendaList
        days={DAYS}
        occurrences={[occurrence()]}
        selected={{ day: DAYS[0], hour: null }}
        onSelect={onSelect}
        onNew={onNew}
        miniMonth={new Date(2026, 7, 1)}
      />,
    );
    const mini = screen.getByRole("group", { name: "Jump to a day" });
    const buttons = within(mini).getAllByRole("button");
    expect(buttons.length).toBeGreaterThanOrEqual(28);
    fireEvent.click(buttons.find((b) => b.textContent?.startsWith("20")) as HTMLElement);
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(onSelect.mock.calls[0][0].hour).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /New event/ }));
    expect(onNew).toHaveBeenCalledTimes(1);
  });
});
