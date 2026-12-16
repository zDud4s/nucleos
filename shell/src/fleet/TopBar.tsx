import { useMemo } from "react";
import { useConcurrency } from "../data/fleet";
import { Button, Field, Select, SlotPips, Switch, Tip } from "../ui";
import { useConnection, useFleetStore, useLayoutVersion } from "./hooks";
import { NO_PROJECT } from "./layout";
import type { ConnectionState } from "./types";

export interface TopBarProps {
  /** The project filter; `null` is all projects. */
  project: string | null;
  onProject(project: string | null): void;
  onlyActive: boolean;
  onOnlyActive(value: boolean): void;
  /** Follow and Fit move a canvas; a view without one leaves these three out. */
  follow?: boolean;
  onFollow?(value: boolean): void;
  onFit?(): void;
}

const CONNECTION_TEXT: Record<ConnectionState, string> = {
  connecting: "◌ connecting…",
  live: "● live",
  reconnecting: "◌ reconnecting…",
};

/** Project filter, Active only, Follow, Fit, the house's slots, and whether the stream is up. */
export function TopBar({ project, onProject, onlyActive, onOnlyActive, follow, onFollow, onFit }: TopBarProps) {
  "use no memo"; // same reason as `FleetScreen`: `version` is only a dependency of the roots memo
  const store = useFleetStore();
  const version = useLayoutVersion();
  const connection = useConnection();
  const house = useConcurrency().data?.house;

  const projects = useMemo(() => {
    const names = new Set(store.nodes().filter((n) => n.parent_id === null).map((n) => n.project ?? NO_PROJECT));
    if (project !== null) names.add(project); // a filter on a project that just left stays selectable
    return [...names].sort();
    // The store is mutable; `version` is what says its roots may have changed.
  }, [store, version, project]);

  return (
    <div className="fleet-bar" role="toolbar" aria-label="Fleet view">
      {/* `Field` writes the select's id; its label is spoken, not drawn. */}
      <Field label="Project" labelHidden>
        <Select
          value={project ?? ""}
          onChange={(event) => onProject(event.target.value === "" ? null : event.target.value)}
        >
          <option value="">All projects</option>
          {projects.map((name) => (
            <option key={name} value={name}>
              {name}
            </option>
          ))}
        </Select>
      </Field>
      <Switch label="Active only" checked={onlyActive} onChange={onOnlyActive} />
      <span className="fleet-grow" />
      {onFollow !== undefined && (
        <Tip tip="Keep the newest activity in view" shortcut="L">
          {({ tipId }) => (
            <Button aria-pressed={follow} aria-describedby={tipId} onClick={() => onFollow(!follow)}>
              Follow
            </Button>
          )}
        </Tip>
      )}
      {onFit !== undefined && (
        <Tip tip="Fit every node on screen" shortcut="F">
          {({ tipId }) => (
            <Button aria-describedby={tipId} onClick={onFit}>
              Fit
            </Button>
          )}
        </Tip>
      )}
      {house !== undefined && (
        <span className="fleet-slots">
          slots
          {/* The house count says how many are held, not what each is doing, so each pip is unread. */}
          <SlotPips held={Array.from({ length: house.held }, () => ({ domain: "slot" as const, state: null }))} limit={house.limit} />
        </span>
      )}
      <span className={`fleet-conn fleet-conn-${connection}`} role="status" aria-label="Connection">
        {CONNECTION_TEXT[connection]}
      </span>
    </div>
  );
}
