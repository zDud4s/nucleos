// §spec editor-visual-de-workflows
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { EdgeForm, NodeForm, typeChangePatch } from "./WorkflowEditorInspector";

const agent = { id: "a", type: "agent" as const, body: "nodes/a.md", model: "opus" };

function nodeForm(over: Partial<Parameters<typeof NodeForm>[0]> = {}) {
  const props = {
    node: agent,
    body: "say hi",
    onChange: vi.fn(),
    onRename: vi.fn((_next: string): string | null => null),
    onBody: vi.fn(),
    onRemove: vi.fn(),
    ...over,
  };
  render(<NodeForm {...props} />);
  return props;
}

describe("typeChangePatch", () => {
  it("keeps the keys of the new type and clears the rest", () => {
    const patch = typeChangePatch("command");
    expect(patch).toMatchObject({ type: "command", body: undefined, model: undefined, source: undefined });
    expect(Object.keys(patch)).not.toContain("command");
  });
});

describe("NodeForm", () => {
  it("edits the instructions and a field", () => {
    const props = nodeForm();
    fireEvent.change(screen.getByLabelText("Instructions"), { target: { value: "new" } });
    expect(props.onBody).toHaveBeenCalledWith("new");
    fireEvent.change(screen.getByLabelText("Model"), { target: { value: "sonnet" } });
    expect(props.onChange).toHaveBeenCalledWith({ model: "sonnet" });
  });

  it("shows the fields of the node's type only", () => {
    nodeForm({ node: { id: "c", type: "command", command: "ls" }, body: undefined });
    expect(screen.getByLabelText("Command")).toBeTruthy();
    expect(screen.queryByLabelText("Model")).toBeNull();
  });

  it("restores the name when a rename is refused", () => {
    const props = nodeForm({ onRename: vi.fn((_next: string): string | null => "That name is taken") });
    const name = screen.getByLabelText("Name") as HTMLInputElement;
    fireEvent.change(name, { target: { value: "b" } });
    fireEvent.blur(name);
    expect(props.onRename).toHaveBeenCalledWith("b");
    expect(screen.getByText("That name is taken")).toBeTruthy();
    expect(name.value).toBe("a");
  });

  it("lists problems and removes the node", () => {
    const props = nodeForm({ problems: ["needs a body"] });
    expect(screen.getByText("needs a body")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Remove node" }));
    expect(props.onRemove).toHaveBeenCalled();
  });
});

describe("EdgeForm", () => {
  it("switches between none, when, pass and fail", () => {
    const onChange = vi.fn();
    render(<EdgeForm edge={{ from: "a", to: "b" }} onChange={onChange} onRemove={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "Fail" }));
    expect(onChange).toHaveBeenLastCalledWith({ when: undefined, verdict: "fail" });
    fireEvent.click(screen.getByRole("button", { name: "When" }));
    expect(onChange).toHaveBeenLastCalledWith({ when: "", verdict: undefined });
    expect(screen.getByLabelText("When")).toBeTruthy();
  });

  it("types a condition", () => {
    const onChange = vi.fn();
    render(<EdgeForm edge={{ from: "a", to: "b", when: "x" }} onChange={onChange} onRemove={() => {}} />);
    fireEvent.change(screen.getByLabelText("When"), { target: { value: "xy" } });
    expect(onChange).toHaveBeenCalledWith({ when: "xy", verdict: undefined });
  });
});
