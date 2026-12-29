import { useSettingsIndex, type SettingIndexRow } from "../data/settings";

/** The Machine sections drawn by the page itself rather than from a document's schema, in list order. */
export const MACHINE_SECTIONS = [
  { id: "general", label: "General" },
  { id: "brain", label: "Brain" },
  { id: "agents", label: "Agents" },
] as const;

function isSection(id: string): boolean {
  return MACHINE_SECTIONS.some((section) => section.id === id);
}

export interface MachineSectionState {
  /** The machine documents that have an entry of their own. */
  rows: SettingIndexRow[];
  /** The open section or document. */
  current: string;
  /** The open document is named in the address and the index has not arrived yet. */
  waiting: boolean;
  pending: boolean;
  error: unknown;
}

/** Which machine sections exist and which one the address asks for: one answer for the list and the pane. */
export function useMachineSections(asked = "general"): MachineSectionState {
  const index = useSettingsIndex();
  // agy's own row in Agents shows the daemon's warning before anything is turned on; the generic form would
  // enable it without that. The daemon's acknowledgement check stays as the guard for scripted writes. `area`
  // has its own rows too: its Exam switch depends on Study, which the generic form cannot express.
  const rows = (index.data ?? []).filter((row) => row.scope === "machine" && row.name !== "agy" && row.name !== "area");
  // A document named in the address waits for the index; one the index does not have falls back to General.
  const waiting = !isSection(asked) && index.isPending;
  const current = isSection(asked) || waiting || rows.some((row) => row.name === asked) ? asked : "general";
  return { rows, current, waiting, pending: index.isPending, error: index.error };
}
