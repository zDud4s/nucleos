// §spec diagramas-vivos D1: where the operation page's clicks lead, and the slot D5 plugs into.
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { JourneyStripProps } from "../diagrams/journey/JourneyStrip";
import { STAGES } from "../diagrams/journey/model";
import { CapacitySlot, Operation } from "./Operation";

const navigate = vi.fn();
vi.mock("@tanstack/react-router", () => ({ useNavigate: () => navigate }));
vi.mock("../data/system", () => ({ useProjects: () => ({ data: [{ project_id: "other" }, { project_id: "nucleos" }] }) }));
vi.mock("../diagrams/common/useOps", () => ({
  useOpsLive: () => ({ snapshot: null, recent: [], store: undefined }),
  useOpsSnapshot: () => ({ snapshot: null }),
}));
// The strip has its own tests; here only what the page does with its two clicks.
vi.mock("../diagrams/journey/JourneyStrip", () => ({
  JourneyStrip: ({ onOpenStage, onOpenAwaiting }: JourneyStripProps) => (
    <>
      <button type="button" onClick={() => onOpenStage(STAGES[3])}>stage</button>
      <button type="button" onClick={onOpenAwaiting}>awaiting</button>
    </>
  ),
}));
vi.mock("../diagrams/capacity/Capacity", () => ({ Capacity: () => <span>queues</span> }));

afterEach(cleanup);

describe("Operation page", () => {
  it("opens the entity's states from a stage, and Waiting from the awaiting circle", () => {
    render(<Operation />);
    fireEvent.click(screen.getByRole("button", { name: "stage" }));
    expect(navigate).toHaveBeenLastCalledWith({
      to: "/projects/$projectId/$view",
      params: { projectId: "nucleos", view: "map" },
      search: { view: "states", entity: "verify" },
    });
    fireEvent.click(screen.getByRole("button", { name: "awaiting" }));
    expect(navigate).toHaveBeenLastCalledWith({ to: "/waiting" });
  });

  it("mounts the queues in the capacity slot", () => {
    render(<Operation />);
    expect(screen.getByRole("region", { name: "capacity" }).textContent).toBe("queues");
  });

  it("holds a capacity slot another view can fill", () => {
    render(
      <CapacitySlot>
        <span>here</span>
      </CapacitySlot>,
    );
    expect(screen.getByRole("region", { name: "capacity" }).textContent).toBe("here");
  });
});
