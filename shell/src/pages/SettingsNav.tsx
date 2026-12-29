import { useState, type ReactNode } from "react";
import { ChevronRight } from "lucide-react";
import { Link, useNavigate } from "@tanstack/react-router";
import { useMachineSecrets, type MachineSecret } from "../data/secrets";
import type { SettingIndexRow } from "../data/settings";
import { documentLabel, isConnection } from "../settings/documents";
import { Select, Skeleton } from "../ui";
import { plural } from "../lib/plural";
import { MACHINE_SECTIONS, type MachineSectionState } from "./machineSections";
import "./settings.css";

/** One place on the System page: a view of its own, or a section of the Machine view. */
export interface SettingsPlace {
  view: string;
  section?: string;
}

const searchOf = (place: SettingsPlace) =>
  (place.section === undefined || place.section === "general" ? {} : { section: place.section }) as never;

/** The place as one string, for the narrow picker's `<option>`. */
const placeKey = (place: SettingsPlace) =>
  place.section === undefined ? place.view : `${place.view}/${place.section}`;

/**
 * The System page's one navigation: its views, then this machine's settings, all as links.
 *
 * A row carries a mark only when it needs the owner (an unsaved draft, a written document whose key is
 * missing). The daemon's own documents are folded under Advanced: they are most of the list and the least
 * opened. Below 60rem one `Select` takes the list's place (settings.css).
 */
export function SettingsNav({
  views,
  view,
  machine,
  unsaved,
}: {
  views: readonly { id: string; label: string }[];
  view: string;
  machine: MachineSectionState;
  /** The documents with an unsaved draft. */
  unsaved: ReadonlySet<string>;
}) {
  const navigate = useNavigate();
  const secrets = useMachineSecrets();
  const [folded, setFolded] = useState<boolean | undefined>(undefined);

  const section = view === "settings" ? machine.current : undefined;
  const ownSecrets = (name: string) => (secrets.data?.secrets ?? []).filter((secret) => secret.area === name);
  const connections = machine.rows.filter((row) => isConnection(row.name));
  const advanced = machine.rows.filter((row) => !isConnection(row.name));
  const advancedOpen = folded === undefined ? advanced.some((row) => row.name === section) : !folded;
  const mark = (row: SettingIndexRow) => documentMark(row, ownSecrets(row.name), unsaved.has(row.name));

  const documentItem = (row: SettingIndexRow) => (
    <NavItem
      key={row.name}
      place={{ view: "settings", section: row.name }}
      label={documentLabel(row.name)}
      current={row.name === section}
      summary={{ id: `marks-${row.name}`, text: markSummary(row, ownSecrets(row.name), unsaved.has(row.name)) }}
    >
      {mark(row)}
    </NavItem>
  );
  const documentOption = (row: SettingIndexRow) => (
    <option key={row.name} value={placeKey({ view: "settings", section: row.name })}>
      {unsaved.has(row.name) ? `${documentLabel(row.name)} (unsaved)` : documentLabel(row.name)}
    </option>
  );
  const here = placeKey({ view, section });

  return (
    <nav className="st-nav" aria-label="System views">
      <div className="st-nav-select">
        <Select
          aria-label="Section"
          value={here}
          onChange={(event) => {
            const [nextView = "health", ...rest] = event.target.value.split("/");
            const place = { view: nextView, section: rest.length > 0 ? rest.join("/") : undefined };
            void navigate({ to: "/system/$view", params: { view: place.view }, search: searchOf(place) });
          }}
        >
          {views.map((item) => (
            <option key={item.id} value={item.id}>{item.label}</option>
          ))}
          <optgroup label="Machine">
            {MACHINE_SECTIONS.map((item) => (
              <option key={item.id} value={placeKey({ view: "settings", section: item.id })}>{item.label}</option>
            ))}
            {machine.waiting && section !== undefined ? <option value={here}>{documentLabel(section)}</option> : null}
          </optgroup>
          {connections.length > 0 && <optgroup label="Connections">{connections.map(documentOption)}</optgroup>}
          {advanced.length > 0 && <optgroup label="Advanced">{advanced.map(documentOption)}</optgroup>}
        </Select>
      </div>

      <ul className="st-nav-list">
        {views.map((item) => (
          <NavItem key={item.id} place={{ view: item.id }} label={item.label} current={item.id === view} />
        ))}
      </ul>
      <NavGroup title="Machine">
        {MACHINE_SECTIONS.map((item) => (
          <NavItem
            key={item.id}
            place={{ view: "settings", section: item.id }}
            label={item.label}
            current={item.id === section}
          />
        ))}
      </NavGroup>
      {machine.pending ? <Skeleton label="Reading this machine's settings" lines={5} /> : null}
      {connections.length > 0 && <NavGroup title="Connections">{connections.map(documentItem)}</NavGroup>}
      {advanced.length > 0 && (
        <div className="st-nav-group">
          <button
            type="button"
            className="st-nav-fold"
            aria-expanded={advancedOpen}
            onClick={() => setFolded(advancedOpen)}
          >
            <span className="st-nav-label">Advanced</span>
            <ChevronRight className="st-nav-chevron" size={14} strokeWidth={1.5} aria-hidden="true" />
            {/* A folded list still says that something in it is waiting. */}
            {advancedOpen ? null : advanced.map(mark).find((found) => found !== null)}
          </button>
          {advancedOpen ? (
            <ul className="st-nav-list" aria-label="Advanced">{advanced.map(documentItem)}</ul>
          ) : null}
        </div>
      )}
    </nav>
  );
}

function NavGroup({ title, children }: { title: string; children: ReactNode }) {
  return (
    <div className="st-nav-group">
      <span className="st-nav-title" aria-hidden="true">{title}</span>
      <ul className="st-nav-list" aria-label={title}>{children}</ul>
    </div>
  );
}

function NavItem({
  place,
  label,
  current,
  summary,
  children,
}: {
  place: SettingsPlace;
  label: string;
  current: boolean;
  /** The row's marks as words, for its accessible description. */
  summary?: { id: string; text: string };
  children?: ReactNode;
}) {
  return (
    <li>
      <Link
        to="/system/$view"
        params={{ view: place.view }}
        search={searchOf(place)}
        // The router marks its own active links; exact, so General is not current under every section.
        activeOptions={{ exact: true, includeSearch: true }}
        className="st-nav-item"
        aria-current={current ? "page" : undefined}
        aria-describedby={summary?.id}
      >
        <span className="st-nav-label">{label}</span>
        {children}
      </Link>
      {summary === undefined ? null : <span className="sr-only" id={summary.id}>{summary.text}</span>}
    </li>
  );
}

/** Only what needs the owner is drawn: a draft, or a written document whose key is missing. */
function documentMark(row: SettingIndexRow, own: MachineSecret[], unsaved: boolean): ReactNode {
  if (unsaved) return <span key={row.name} className="st-nav-mark" aria-hidden="true">Unsaved</span>;
  if (row.present && own.some((secret) => secret.present === false)) {
    return <span key={row.name} className="st-nav-mark st-nav-mark-missing" aria-hidden="true">No key</span>;
  }
  return null;
}

/** The document and credential marks as words. */
function markSummary(row: SettingIndexRow, own: MachineSecret[], unsaved: boolean): string {
  const missing = own.filter((secret) => secret.present !== true).length;
  const parts = [row.present ? "written" : "never written"];
  if (own.length > 0) {
    parts.push(missing === 0 ? "credentials set" : `${plural(missing, "credential")} not set`);
  }
  if (unsaved) parts.push("unsaved changes");
  return parts.join(", ");
}
