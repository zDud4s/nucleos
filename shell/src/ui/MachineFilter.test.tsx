import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

const hook = vi.hoisted(() => ({ machines: [] as { machine_id: string; name: string }[] }));
vi.mock("../data/central", () => ({
  useCentralMachines: () => ({ data: { machines: hook.machines } }),
}));

import { MachineFilter } from "./MachineFilter";

const TWO = [
  { machine_id: "m-here", name: "workstation" },
  { machine_id: "m-tower", name: "tower" },
];

describe("MachineFilter", () => {
  beforeEach(() => {
    hook.machines = TWO;
  });

  it("renders_nothing_for_a_single_machine", () => {
    hook.machines = [TWO[0]];
    const { container } = render(<MachineFilter value={undefined} onChange={() => {}} />);
    expect(container.childElementCount).toBe(0);
  });

  it("lists_machines_by_their_own_names_with_an_all_option", () => {
    render(<MachineFilter value={undefined} onChange={() => {}} />);
    const options = screen.getAllByRole("option").map((option) => option.textContent);
    expect(options).toEqual(["All machines", "workstation", "tower"]);
  });

  it("choosing_one_writes_machine_to_the_search", () => {
    const onChange = vi.fn();
    render(<MachineFilter value={undefined} onChange={onChange} />);
    fireEvent.change(screen.getByRole("combobox", { name: "Machine" }), { target: { value: "m-tower" } });
    expect(onChange).toHaveBeenLastCalledWith("m-tower");
    fireEvent.change(screen.getByRole("combobox", { name: "Machine" }), { target: { value: "" } });
    expect(onChange).toHaveBeenLastCalledWith(undefined);
  });
});
