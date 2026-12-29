import type { ReactNode } from "react";
import { SettingsRow, Tip } from "../ui";

/**
 * A dense `SettingsRow` whose tip is given as its text: the â“˜ beside the label is built here, and named
 * after the label unless `tipName` says otherwise. It must sit inside a `Rows`.
 */
export function PrefRow({
  label,
  tip,
  tipName,
  ...row
}: {
  label: string;
  htmlFor?: string;
  tip?: ReactNode;
  tipName?: string;
  note?: ReactNode;
  stacked?: boolean;
  controlClassName?: string;
  children: ReactNode;
}) {
  return (
    <SettingsRow
      dense
      label={label}
      tip={tip === undefined ? null : <Tip tip={tip} name={tipName ?? `About ${label.toLowerCase()}`} />}
      {...row}
    />
  );
}
