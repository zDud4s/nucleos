import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { WaitingItem } from "../../data/waiting-items";
import { ActionBar } from "./ActionBar";
import { AnswerBox } from "./AnswerBox";
import { Empty } from "./Empty";

function item(over: Partial<WaitingItem> = {}): WaitingItem {
  return {
    id: "i1",
    type: "question",
    type_label: "Question",
    category: "decisions",
    queue: "decisions",
    group: { key: "a", label: "Alpha" },
    project: "a",
    source: "s",
    created_at: "2026-12-14T10:00:00Z",
    title: "Title i1",
    summary: "sum",
    question: "Question?",
    cause: "",
    evidence: [],
    choices: [
      { id: "yes", label: "Approve the change", past: "Approved", consequence: "Merges it.", tone: "affirm", is_proposal: true },
      { id: "no", label: "Reject", past: "Rejected", consequence: "Drops it.", tone: "neutral", is_proposal: false },
    ],
    answerable: true,
    answer_consequence: "Sends your words.",
    reopenable: false,
    links: [],
    proposal: { choice_id: "yes" },
    ...over,
  } as WaitingItem;
}

const noop = () => undefined;

describe("ActionBar", () => {
  it("always renders three slots; a missing choice or answer is an aria-hidden placeholder", () => {
    const { container } = render(
      <ActionBar item={item({ choices: [item().choices[0]], answerable: false })} onChoose={noop} onAnswer={noop} onSkip={noop} />,
    );
    const slots = container.querySelectorAll(".wp-slot");
    expect(slots).toHaveLength(3);
    expect(container.querySelectorAll(".wp-slot[data-empty][aria-hidden='true']")).toHaveLength(2);
    expect(screen.getByRole("button", { name: /Skip/ })).toBeTruthy();
  });

  it("sets the geometry in CSS only: no inline size on a slot or a button", () => {
    const { container } = render(<ActionBar item={item()} onChoose={noop} onAnswer={noop} onSkip={noop} />);
    for (const el of container.querySelectorAll<HTMLElement>(".wp-slot, .wp-slot button")) {
      expect(el.style.width).toBe("");
      expect(el.style.height).toBe("");
    }
  });

  it("says a long label in title and ellipsizes it through the label class", () => {
    const long = "A very long choice label that cannot fit in a slot";
    const base = item();
    render(
      <ActionBar
        item={item({ choices: [{ ...base.choices[0], label: long }, base.choices[1]] })}
        onChoose={noop}
        onAnswer={noop}
        onSkip={noop}
      />,
    );
    const btn = screen.getByTitle(`${long} (A)`);
    expect(btn.querySelector(".wp-slot-label")?.textContent).toBe(long);
  });

  it("fills only the proposal; the other choice is not primary", () => {
    render(<ActionBar item={item()} onChoose={noop} onAnswer={noop} onSkip={noop} />);
    const proposed = screen.getByTitle("Approve the change (A)");
    const other = screen.getByTitle("Reject (D)");
    expect(proposed.className).toContain("ui-button-primary");
    expect(other.className).not.toContain("ui-button-primary");
    expect(screen.getAllByText("Proposed")).toHaveLength(1);
    expect(screen.getByText("Proposed").className).toBe("wp-prop");
  });

  it("with no proposal there is no pill and no primary button", () => {
    const base = item();
    const { container } = render(
      <ActionBar item={item({ proposal: undefined, choices: base.choices })} onChoose={noop} onAnswer={noop} onSkip={noop} />,
    );
    expect(screen.queryByText("Proposed")).toBeNull();
    expect(container.querySelector(".ui-button-primary")).toBeNull();
  });

  it("puts a third choice in the slot Answer would take, click only", () => {
    const onChoose = vi.fn();
    const choices = [
      ...item().choices,
      { id: "yes-window", label: "In a window", past: "Approved", consequence: "Real window.", tone: "neutral" as const, is_proposal: false },
    ];
    render(<ActionBar item={item({ choices, answerable: false })} onChoose={onChoose} onAnswer={() => {}} onSkip={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "In a window" }));
    expect(onChoose).toHaveBeenCalledWith(2);
    expect(screen.queryByRole("button", { name: /Answer/ })).toBeNull();
  });
  it("calls back for A-slot, D-slot, Answer and Skip", () => {
    const onChoose = vi.fn();
    const onAnswer = vi.fn();
    const onSkip = vi.fn();
    render(<ActionBar item={item()} onChoose={onChoose} onAnswer={onAnswer} onSkip={onSkip} />);
    fireEvent.click(screen.getByTitle("Approve the change (A)"));
    fireEvent.click(screen.getByTitle("Reject (D)"));
    fireEvent.click(screen.getByTitle("Answer (R)"));
    fireEvent.click(screen.getByTitle("Skip (S)"));
    expect(onChoose.mock.calls).toEqual([[0], [1]]);
    expect(onAnswer).toHaveBeenCalledTimes(1);
    expect(onSkip).toHaveBeenCalledTimes(1);
  });

  it("shows the consequence in the hint line on hover", () => {
    const { container } = render(<ActionBar item={item()} onChoose={noop} onAnswer={noop} onSkip={noop} />);
    fireEvent.mouseEnter(screen.getByTitle("Reject (D)").closest(".wp-slot") as Element);
    expect(container.querySelector(".wp-hint")?.textContent).toBe("Drops it.");
  });

  it("has no disclosure parts", () => {
    const { container } = render(<ActionBar item={item()} onChoose={noop} onAnswer={noop} onSkip={noop} />);
    expect(container.querySelector("details, [aria-expanded], .ui-disclosure")).toBeNull();
  });
});

describe("AnswerBox", () => {
  it("sends the trimmed text on Ctrl+Enter and on Cmd+Enter, and nothing when empty", () => {
    const onSend = vi.fn();
    render(<AnswerBox onSend={onSend} onCancel={noop} />);
    const box = screen.getByLabelText("Your answer");
    fireEvent.keyDown(box, { key: "Enter", ctrlKey: true });
    expect(onSend).not.toHaveBeenCalled();
    fireEvent.change(box, { target: { value: "  yes please  " } });
    fireEvent.keyDown(box, { key: "Enter", ctrlKey: true });
    fireEvent.keyDown(box, { key: "Enter", metaKey: true });
    expect(onSend.mock.calls).toEqual([["yes please"], ["yes please"]]);
  });

  it("cancels on Escape", () => {
    const onCancel = vi.fn();
    render(<AnswerBox onSend={noop} onCancel={onCancel} />);
    fireEvent.keyDown(screen.getByLabelText("Your answer"), { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });
});

describe("Empty", () => {
  const handled = [
    { id: "h1", type: "push", title: "Push one", past: "Approved", answered_at: "2026-12-14T09:00:00Z", group: null, reopenable: true },
    { id: "h2", type: "push", title: "Push two", past: "Rejected", answered_at: "2026-12-14T09:30:00Z", group: null, reopenable: false },
  ] as never[];

  it("lists Handled today and offers Reopen only where reopenable", () => {
    const onReopen = vi.fn();
    render(<Empty handled={handled} onReopen={onReopen} />);
    expect(screen.getByText("Nothing waiting")).toBeTruthy();
    expect(screen.getByText(/Handled today/)).toBeTruthy();
    const reopen = screen.getAllByRole("button", { name: "Reopen" });
    expect(reopen).toHaveLength(1);
    fireEvent.click(reopen[0]);
    expect(onReopen).toHaveBeenCalledWith(expect.objectContaining({ id: "h1" }));
  });

  it("shows no Handled today block when nothing was handled", () => {
    render(<Empty handled={[]} onReopen={noop} />);
    expect(screen.queryByText(/Handled today/)).toBeNull();
  });

  it("shows Editâ€¦ in the third slot of a recruit item and calls onEdit", () => {
    const onEdit = vi.fn();
    const recruit = item({ id: "recruit:5", answerable: false, choices: [item().choices[0], item().choices[1]] });
    render(<ActionBar item={recruit} onChoose={noop} onAnswer={noop} onEdit={onEdit} onSkip={noop} />);
    fireEvent.click(screen.getByRole("button", { name: /Edit/ }));
    expect(onEdit).toHaveBeenCalledTimes(1);
  });

  it("has no Editâ€¦ for an item that is not a recruit", () => {
    render(<ActionBar item={item({ answerable: false })} onChoose={noop} onAnswer={noop} onEdit={noop} onSkip={noop} />);
    expect(screen.queryByRole("button", { name: /Edit/ })).toBeNull();
  });
});
