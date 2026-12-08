// §spec editor-visual-de-workflows
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

// The same environment stub the read-only canvas tests carry: jsdom has no DOMMatrixReadOnly.
vi.stubGlobal(
  "DOMMatrixReadOnly",
  class {
    m22 = 1;
    constructor(_transform?: string) {}
  },
);

import { graphNode } from "../test/harness";
import { WorkflowCanvas } from "./WorkflowCanvas";
import { WorkflowPalette } from "./WorkflowPalette";
import { buildWorkflow, problemMaps } from "./workflow-model";

const nodes = [graphNode({ id: "a", label: "a" }), graphNode({ id: "b", label: "b", type: "command" })];
const edges = [{ from: "a", to: "b" }];

describe("buildWorkflow in editor mode", () => {
  it("is unchanged by default", () => {
    const model = buildWorkflow(nodes, edges, null);
    expect(model.nodes[0]?.data).toEqual({ node: nodes[0], running: false });
    expect(model.edges[0]?.data).toEqual({ edge: edges[0], dimmed: false });
  });

  it("carries editable, index, selection and problems", () => {
    const problems = problemMaps([
      { node: "a", message: "node bad" },
      { edge: 0, message: "edge bad" },
    ]);
    const model = buildWorkflow(nodes, edges, null, { editable: true, problems, selectedEdge: 0 });
    expect(model.nodes[0]?.data).toMatchObject({ editable: true, problem: "node bad" });
    expect(model.nodes[1]?.data.problem).toBeUndefined();
    expect(model.edges[0]?.data).toMatchObject({ index: 0, selected: true, problem: "edge bad" });
  });
});

describe("the editable canvas", () => {
  it("marks a node validation objected to", async () => {
    render(
      <WorkflowCanvas
        nodes={nodes}
        edges={edges}
        selected={null}
        onSelect={() => {}}
        editable
        problems={problemMaps([{ node: "a", message: "needs a body" }])}
      />,
    );
    const mark = await screen.findByTitle("needs a body");
    expect(mark.getAttribute("aria-invalid")).toBe("true");
  });

  it("leaves the read-only canvas without a problem mark", async () => {
    render(<WorkflowCanvas nodes={nodes} edges={edges} selected={null} onSelect={() => {}} />);
    await screen.findAllByText("a");
    expect(document.querySelector("[aria-invalid]")).toBeNull();
  });
});

describe("the palette", () => {
  it("adds the kind that was pressed", () => {
    const onAdd = vi.fn();
    render(<WorkflowPalette onAdd={onAdd} />);
    fireEvent.click(screen.getByRole("button", { name: "Fan" }));
    fireEvent.click(screen.getByRole("button", { name: "Agent" }));
    expect(onAdd.mock.calls).toEqual([["fan"], ["agent"]]);
    expect(screen.getByRole("group", { name: "Add node" })).toBeTruthy();
  });
});
