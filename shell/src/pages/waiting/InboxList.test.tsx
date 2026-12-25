import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { WaitingItem } from "../../data/waiting-items";
import { InboxList } from "./InboxList";
import type { InboxGroup } from "./grouping";

function item(id: string, proposed: boolean): WaitingItem {
  return {
    id,
    type: "push",
    type_label: "Push",
    category: "approvals",
    queue: "approvals",
    group: { key: "a", label: "Alpha" },
    project: "a",
    source: "s",
    created_at: "2026-12-14T10:00:00Z",
    title: `T ${id}`,
    summary: "sum",
    question: "",
    cause: "",
    evidence: [],
    choices: [{ id: "yes", label: "Push", past: "Pushed", consequence: "", tone: "affirm" }],
    proposal: proposed ? { choice_id: "yes" } : undefined,
    answerable: false,
    reopenable: false,
    links: [],
  };
}

const group = (rows: WaitingItem[]): InboxGroup => ({ key: "a", label: "Alpha", rows });

describe("InboxList", () => {
  it("renders the header as the only toggle and reports clicks", () => {
    const onToggle = vi.fn();
    const { container } = render(
      <InboxList groups={[group([item("1", true)])]} shut={() => false} selectedId="1" onSelect={() => {}} onToggle={onToggle} onApprove={() => {}} onAccept={() => {}} />,
    );
    expect(container.querySelector("details")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Alpha/ }));
    expect(onToggle).toHaveBeenCalledWith("a");
  });
  it("hides the subtitle when it equals the title", () => {
    const same = { ...item("1", false), title: "Which store?", summary: "Which store?" };
    render(<InboxList groups={[group([same, item("2", false)])]} shut={() => false} selectedId="1" onSelect={() => {}} onToggle={() => {}} onApprove={() => {}} onAccept={() => {}} />);
    const sums = document.querySelectorAll(".wp-row-sum");
    expect(sums.length).toBe(1);
    expect(sums[0].textContent).toBe("sum");
  });
  it("hides rows and Accept when the group is shut", () => {
    render(
      <InboxList groups={[group([item("1", true), item("2", true)])]} shut={() => true} selectedId={undefined} onSelect={() => {}} onToggle={() => {}} onApprove={() => {}} onAccept={() => {}} />,
    );
    expect(screen.queryByText("T 1")).toBeNull();
    expect(screen.queryByText("Accept 2")).toBeNull();
  });
  it("offers Accept N from two proposals up", () => {
    const onAccept = vi.fn();
    const rows = [item("1", true), item("2", true), item("3", false)];
    render(<InboxList groups={[group(rows)]} shut={() => false} selectedId="1" onSelect={() => {}} onToggle={() => {}} onApprove={() => {}} onAccept={onAccept} />);
    fireEvent.click(screen.getByText("Accept 2"));
    expect(onAccept).toHaveBeenCalledWith(rows);
  });
  it("offers Approve N for two plain action approvals", () => {
    const onApprove = vi.fn();
    const approve = [{ id: "approve", label: "Approve", past: "Approved", consequence: "", tone: "affirm" as const }];
    const rows = [
      { ...item("prop:1", false), choices: approve },
      { ...item("prop:2", false), choices: approve },
      item("3", false),
    ];
    render(<InboxList groups={[group(rows)]} shut={() => false} selectedId="1" onSelect={() => {}} onToggle={() => {}} onAccept={() => {}} onApprove={onApprove} />);
    expect(screen.queryByText(/^Accept/)).toBeNull();
    fireEvent.click(screen.getByText("Approve 2"));
    expect(onApprove).toHaveBeenCalledWith(rows);
  });
  it("marks the selected row and selects on click", () => {
    const onSelect = vi.fn();
    render(<InboxList groups={[group([item("1", false), item("2", false)])]} shut={() => false} selectedId="1" onSelect={onSelect} onToggle={() => {}} onApprove={() => {}} onAccept={() => {}} />);
    const rows = document.querySelectorAll<HTMLElement>(".wp-row");
    expect(rows[0].getAttribute("aria-current")).toBe("true");
    fireEvent.click(rows[1]);
    expect(onSelect).toHaveBeenCalledWith("2");
  });
});
