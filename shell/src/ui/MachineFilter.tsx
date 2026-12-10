import { useCentralMachines } from "../data/central";
import { Select } from "./Select";

export interface MachineFilterProps {
  /** The chosen machine id; `undefined` is every machine. */
  value: string | undefined;
  onChange: (machine: string | undefined) => void;
}

/** One machine or all of them. Drawn only when there is more than one machine to choose between. */
export function MachineFilter({ value, onChange }: MachineFilterProps) {
  const machines = useCentralMachines().data?.machines ?? [];
  if (machines.length < 2) return null;
  return (
    <Select
      density="sm"
      aria-label="Machine"
      value={value ?? ""}
      onChange={(event) => onChange(event.target.value === "" ? undefined : event.target.value)}
    >
      <option value="">All machines</option>
      {machines.map((machine) => (
        <option key={machine.machine_id} value={machine.machine_id}>
          {machine.name}
        </option>
      ))}
    </Select>
  );
}
