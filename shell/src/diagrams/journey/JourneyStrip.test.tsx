// §spec diagramas-vivos D1: the strip as the owner reads and clicks it.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ReactNode } from "react";
import type { NodeTypes, Node } from "@xyflow/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createOpsStore } from "../common/opsStore";
import type { OpsSnapshot } from "../common/opsTypes";
import { JourneyStrip, MAX_TOKENS } from "./JourneyStrip";

// The canvas measures and pans; none of that exists in jsdom. Each node is drawn as it would be.
vi.mock("@xyflow/react", () => ({
  ReactFlowProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
  ReactFlow: ({ nodes, nodeTypes }: { nodes: Node[]; nodeTypes: NodeTypes }) => (
    <div>
      {nodes.map((node) => {
        const Type = nodeTypes[node.type!] as unknown as (props: { id: string; data: unknown }) => ReactNode;
        return <Type key={node.id} id={node.id} data={node.data} />;
      })}
    </div>
  ),
}));

const navigate = vi.fn();
vi.mock("@tanstack/react-router", () => ({ useRouter: () => ({ navigate }) }));

afterEach(cleanup);

const items = Array.from({ length: MAX_TOKENS + 2 }, (_, i) => ({ id: `r${i}`, kind: "run", state: "running", age_s: 60 }));
const snapshot: OpsSnapshot = {
  seq: 1,
  stages: [
    { stage: "work", count: items.length, oldest_age_s: 3600, items },
    { stage: "merge", count: 1, items: [{ id: "v1", kind: "vcs", state: "awaiting_owner", age_s: 120 }] },
  ],
};

const noop = () => undefined;

describe("JourneyStrip", () => {
  it("shows each stage's count, oldest age and tokens, folding the excess into +k", () => {
    const { container } = render(<JourneyStrip snapshot={snapshot} onOpenStage={noop} onOpenAwaiting={noop} />);
    const work = container.querySelector('[data-stage="work"]')!;
    expect(screen.getByRole("button", { name: `work, ${items.length}` }).title).toContain("oldest 1h");
    expect(work.querySelectorAll("[data-token]")).toHaveLength(MAX_TOKENS);
    expect(work.textContent).toContain("+2");
    expect(screen.getByRole("button", { name: "spec, never observed" })).toBeTruthy();
    expect(container.querySelector('[data-stage="merge"]')!.textContent).toContain("decision");
  });

  it("makes each token its own target: a waiting one opens the queue, another its stage", () => {
    const onOpenStage = vi.fn();
    const onOpenAwaiting = vi.fn();
    render(<JourneyStrip snapshot={snapshot} onOpenStage={onOpenStage} onOpenAwaiting={onOpenAwaiting} />);
    fireEvent.click(screen.getByRole("button", { name: "v1, decision" }));
    expect(onOpenAwaiting).toHaveBeenCalledOnce();
    expect(onOpenStage).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "r0" }));
    expect(onOpenStage).toHaveBeenCalledWith(expect.objectContaining({ id: "work" }));
  });

  it("opens the stage's entity, and all that awaits the owner", () => {
    const onOpenStage = vi.fn();
    const onOpenAwaiting = vi.fn();
    render(<JourneyStrip snapshot={snapshot} onOpenStage={onOpenStage} onOpenAwaiting={onOpenAwaiting} />);
    fireEvent.click(screen.getByRole("button", { name: "merge, 1" }));
    expect(onOpenStage).toHaveBeenCalledWith(expect.objectContaining({ id: "merge", entity: "vcs_requests" }));
    fireEvent.click(screen.getByRole("button", { name: "awaiting you, 1" }));
    expect(onOpenAwaiting).toHaveBeenCalledOnce();
  });

  it("opens a run's own page from its token", () => {
    const run: OpsSnapshot = { seq: 1, stages: [{ stage: "work", count: 1, items: [{ id: "42", kind: "run", state: "running" }] }] };
    const onOpenStage = vi.fn();
    render(<JourneyStrip snapshot={run} onOpenStage={onOpenStage} onOpenAwaiting={noop} />);
    fireEvent.click(screen.getByRole("button", { name: "42" }));
    expect(navigate).toHaveBeenCalledWith({ to: "/runs/$runId", params: { runId: "42" } });
    expect(onOpenStage).not.toHaveBeenCalled();
  });

  it("moves a comet only for a real event, and none while paused", () => {
    const store = createOpsStore();
    store.apply({ t: "snapshot", snapshot });
    const { container } = render(<JourneyStrip snapshot={snapshot} store={store} onOpenStage={noop} onOpenAwaiting={noop} />);
    expect(container.querySelector("[data-comet]")).toBeNull();
    const move = (seq: number) =>
      act(() => {
        store.apply({
          t: "transition",
          transition: { seq, entity_kind: "run", id: "r0", from: "work", to: "gate", cause: null, run_id: null, at: new Date().toISOString() },
        });
      });
    fireEvent.click(screen.getByRole("button", { name: "pause" }));
    move(2);
    expect(container.querySelector("[data-comet]")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "play" }));
    move(3);
    expect(container.querySelectorAll("[data-comet]")).toHaveLength(1);
  });

  it("marks a stale skeleton", () => {
    render(<JourneyStrip snapshot={{ ...snapshot, skeleton_stale: true }} onOpenStage={noop} onOpenAwaiting={noop} />);
    expect(screen.getByRole("status").textContent).toBe("stale");
  });
});
