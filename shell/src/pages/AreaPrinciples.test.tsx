import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { AreaPrinciples } from "./AreaPrinciples";
import { renderWithQuery } from "../test/harness";
import { isSettingsPath, settingsDouble } from "../test/settings-double";

function seed(body: { study: boolean; exam: boolean } | null) {
  const settings = settingsDouble([
    {
      scope: "machine",
      name: "area",
      schema: {
        type: "object",
        properties: { study: { type: "boolean" }, exam: { type: "boolean" } },
      },
      ...(body === null ? {} : { body, version: 1 }),
    },
  ]);
  daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
    if (isSettingsPath(path)) return settings.handle(path, init);
    throw new Error(`unexpected ${path}`);
  });
  return settings;
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

describe("AreaPrinciples", () => {
  it("disables Exam while Study is off", async () => {
    seed(null);
    renderWithQuery(<AreaPrinciples />);
    const exam = (await screen.findByRole("switch", { name: "Exam" })) as HTMLInputElement;
    expect(exam.disabled).toBe(true);
    expect((screen.getByRole("switch", { name: "Study" }) as HTMLInputElement).disabled).toBe(false);
  });

  it("turning Study off while Exam is on saves both false in one write", async () => {
    const settings = seed({ study: true, exam: true });
    renderWithQuery(<AreaPrinciples />);
    const study = (await screen.findByRole("switch", { name: "Study" })) as HTMLInputElement;
    expect(study.checked).toBe(true);
    fireEvent.click(study);
    await waitFor(() => expect(settings.writes).toHaveLength(1));
    expect(settings.writes[0]).toMatchObject({ name: "area", body: { study: false, exam: false }, version: 1 });
  });
});
