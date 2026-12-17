import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { createElement, Fragment, type ReactNode } from "react";
import { QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("./client", async (original) => ({
  ...(await original<typeof import("./client")>()),
  apiFetch: daemon.apiFetch,
}));

import { createAppQueryClient } from "../app/queryClient";
import { UNDO_MS, useUndoToast } from "../ui/useUndoToast";
import { keys } from "./keys";
import type { WaitingItem } from "./waiting-items";
import {
  approvalChoices,
  proposedChoices,
  resetLocallyHandled,
  useAcceptProposals,
  useAnswerItem,
  useChooseItem,
  useLocallyHandled,
  useReopenItem,
} from "./waiting-actions";

function setup() {
  const client = createAppQueryClient();
  const wrapper = ({ children }: { children: ReactNode }) =>
    createElement(QueryClientProvider, { client }, children);
  return { client, wrapper };
}

/** One toast, as the page has it, with the hook under test beside it. */
function harness() {
  const { client, wrapper } = setup();
  const invalidate = vi.spyOn(client, "invalidateQueries");
  const view = renderHook(
    () => {
      const toast = useUndoToast();
      return {
        toast,
        choose: useChooseItem(toast.show),
        answer: useAnswerItem(toast.show),
        reopen: useReopenItem(toast.show),
        accept: useAcceptProposals(toast.show),
        handled: useLocallyHandled(),
      };
    },
    { wrapper },
  );
  return { ...view, invalidate };
}

beforeEach(() => {
  vi.useFakeTimers();
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockResolvedValue(undefined);
  resetLocallyHandled();
});
afterEach(() => vi.useRealTimers());

const CHOOSE = { id: "dec:d-1a2b", choiceId: "reopen", past: "Re-opened" };

describe("deferred commit", () => {
  it("hides the row at once and sends nothing until the undo window closes", async () => {
    const { result } = harness();
    act(() => result.current.choose.commit(CHOOSE));

    expect(result.current.handled.has("dec:d-1a2b")).toBe(true);
    expect(daemon.apiFetch).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS - 1);
    });
    expect(daemon.apiFetch).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });
    expect(daemon.apiFetch).toHaveBeenCalledTimes(1);
    expect(daemon.apiFetch).toHaveBeenCalledWith("/waiting/items/dec%3Ad-1a2b/choose", {
      method: "POST",
      body: JSON.stringify({ choice_id: "reopen" }),
    });
  });

  it("Undo brings the row back and never posts", async () => {
    const { result } = harness();
    act(() => result.current.choose.commit(CHOOSE));
    expect(result.current.toast.toast).not.toBeNull();

    // Render the toast the hook hands the page, and press its own Undo.
    render(createElement(Fragment, null, result.current.toast.toast));
    act(() => {
      fireEvent.click(screen.getByRole("button", { name: "Undo" }));
    });
    expect(result.current.handled.has("dec:d-1a2b")).toBe(false);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS * 2);
    });
    expect(daemon.apiFetch).not.toHaveBeenCalled();
  });

  it("a second action settles the first as expired", async () => {
    const { result } = harness();
    act(() => result.current.choose.commit(CHOOSE));
    await act(async () => {
      result.current.choose.commit({ id: "prop:318", choiceId: "push", past: "Pushed" });
    });

    expect(daemon.apiFetch).toHaveBeenCalledTimes(1);
    expect(daemon.apiFetch.mock.calls[0]?.[0]).toBe("/waiting/items/dec%3Ad-1a2b/choose");
  });

  it("unmounting settles the pending action as expired", async () => {
    const { result, unmount } = harness();
    act(() => result.current.choose.commit(CHOOSE));
    expect(daemon.apiFetch).not.toHaveBeenCalled();
    await act(async () => {
      unmount();
    });
    expect(daemon.apiFetch).toHaveBeenCalledTimes(1);
  });

  it("invalidates the queue's keys once the POST settles, then lets the row go", async () => {
    const { result, invalidate } = harness();
    act(() => result.current.choose.commit(CHOOSE));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS);
    });

    for (const queryKey of [keys.waiting.all, keys.ownerDecisions.all, keys.proposals.all, keys.fleet.all, keys.runs.all]) {
      expect(invalidate).toHaveBeenCalledWith({ queryKey });
    }
    expect(result.current.handled.has("dec:d-1a2b")).toBe(false);
  });

  it("a refused POST gives the row back", async () => {
    daemon.apiFetch.mockRejectedValue(new Error("409"));
    const { result } = harness();
    act(() => result.current.choose.commit(CHOOSE));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(result.current.handled.has("dec:d-1a2b")).toBe(false);
    expect(result.current.choose.error).toBeInstanceOf(Error);
  });
});

describe("the other actions", () => {
  it("answer posts the text", async () => {
    const { result } = harness();
    act(() => result.current.answer.commit({ id: "dec:sq-1", text: "per provider", title: "Quota" }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS);
    });
    expect(daemon.apiFetch).toHaveBeenCalledWith("/waiting/items/dec%3Asq-1/answer", {
      method: "POST",
      body: JSON.stringify({ text: "per provider" }),
    });
  });

  it("reopen posts with no body", async () => {
    const { result } = harness();
    act(() => result.current.reopen.commit({ id: "dec:d-1", title: "Gate red" }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS);
    });
    expect(daemon.apiFetch).toHaveBeenCalledWith("/waiting/items/dec%3Ad-1/reopen", { method: "POST" });
  });

  it("accept proposals hides every row, with one toast, and posts one choose each", async () => {
    const { result } = harness();
    act(() =>
      result.current.accept.commit([
        { id: "dec:a", choiceId: "reopen", past: "Re-opened" },
        { id: "dec:b", choiceId: "widen", past: "Widened" },
      ]),
    );
    expect([...result.current.handled].sort()).toEqual(["dec:a", "dec:b"]);
    expect(daemon.apiFetch).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UNDO_MS);
    });
    expect(daemon.apiFetch.mock.calls.map((c) => c[0])).toEqual([
      "/waiting/items/dec%3Aa/choose",
      "/waiting/items/dec%3Ab/choose",
    ]);
  });
});

describe("proposedChoices", () => {
  const choice = (id: string, past: string) => ({ id, label: id, past, consequence: "", tone: "neutral" as const });
  const item = (id: string, proposal: string | undefined): WaitingItem =>
    ({
      id,
      choices: [choice("a", "Did a"), choice("b", "Did b")],
      ...(proposal === undefined ? {} : { proposal: { choice_id: proposal } }),
    }) as unknown as WaitingItem;

  it("lists the items that carry a proposal, with the proposed choice", () => {
    expect(proposedChoices([item("x", "b"), item("y", undefined), item("z", "gone")])).toEqual([
      { id: "x", choiceId: "b", past: "Did b" },
    ]);
  });
});

describe("approvalChoices", () => {
  it("takes the approve choice of plain prop: items only", () => {
    const approve = { id: "approve", label: "Approve", past: "Approved", consequence: "", tone: "affirm" as const };
    const base = { id: "prop:1", choices: [], proposal: undefined } as unknown as WaitingItem;
    const rows = [
      { ...base, choices: [approve] },
      { ...base, id: "wheel:2", choices: [approve] },
      { ...base, id: "prop:3", choices: [] },
      { ...base, id: "prop:4", choices: [approve], proposal: { choice_id: "approve" } },
    ];
    expect(approvalChoices(rows)).toEqual([{ id: "prop:1", choiceId: "approve", past: "Approved" }]);
  });
});
