import { useMemo, useState, type ReactNode } from "react";
import {
  gainLabel,
  useArea,
  useAreas,
  useCreateArea,
  useKeepAreaRow,
  useRemoveAreaRow,
  type AreaRowView,
  type AreaSummary,
} from "../../data/areas";
import { DecisionRefusal } from "./WaitingPanel";
import { Button, ErrorNote, Field, Quiet, Rows, Row, SectionHead, Segmented, Skeleton, Disclosure, Tip, relativeText } from "../../ui";
import "./knowledge.css";

export interface AreasViewProps {
  /** The area chosen in the address (`?area=`), or undefined for the first. */
  slug?: string;
  onSlug?(slug: string): void;
}

const TRIAL_TIP =
  "A trial principle is shown to the agent for a while; it is kept if the exam shows a gain, and retired if not.";
const STUDY_TIP = "A study of this area is running now.";

/** PURE: split an area's rows. Trial rows oldest first; permanent rows by shown_count desc, then id. */
export function splitRows(rows: AreaRowView[]): { trial: AreaRowView[]; permanent: AreaRowView[] } {
  const trial = rows
    .filter((row) => row.trial)
    .sort((a, b) => {
      const left = a.trial_started_at === null ? Infinity : Date.parse(a.trial_started_at);
      const right = b.trial_started_at === null ? Infinity : Date.parse(b.trial_started_at);
      return left - right || a.id - b.id;
    });
  const permanent = rows
    .filter((row) => !row.trial)
    .sort((a, b) => b.shown_count - a.shown_count || a.id - b.id);
  return { trial, permanent };
}

function countsTitle(area: AreaSummary): string {
  return `${area.trial} on trial, ${area.permanent} permanent`;
}

function lastStudyTitle(at: string | null): string {
  return at === null ? "Not studied yet" : `Last studied ${relativeText(Date.parse(at), Date.now())}`;
}

/** What a row's actions can do, and what happened to the last attempt on each row. */
interface RowControls {
  busy: boolean;
  refusals: ReadonlyMap<number, unknown>;
  remove(row: AreaRowView): void;
  keep(row: AreaRowView): void;
}

export function AreasView({ slug, onSlug }: AreasViewProps) {
  const removeRow = useRemoveAreaRow();
  const keepRow = useKeepAreaRow();
  // Rows hidden at once on Remove; a refusal puts them back. The mutations live here,
  // not in the row, because a hidden row unmounts and per-call callbacks die with it.
  const [removed, setRemoved] = useState<ReadonlySet<number>>(new Set());
  const [refusals, setRefusals] = useState<ReadonlyMap<number, unknown>>(new Map());
  const controls: RowControls = {
    busy: removeRow.isPending || keepRow.isPending,
    refusals,
    remove(row) {
      setRefusals((prev) => without(prev, row.id));
      setRemoved((prev) => new Set(prev).add(row.id));
      removeRow.mutate(row, {
        onError: (error) => {
          setRemoved((prev) => withoutId(prev, row.id));
          setRefusals((prev) => new Map(prev).set(row.id, error));
        },
      });
    },
    keep(row) {
      setRefusals((prev) => without(prev, row.id));
      keepRow.mutate(row.id, {
        onError: (error) => setRefusals((prev) => new Map(prev).set(row.id, error)),
      });
    },
  };
  const areas = useAreas();
  const chosen = slug ?? areas.data?.[0]?.slug ?? null;
  const area = useArea(chosen);
  const split = useMemo(
    () => splitRows((area.data?.rows ?? []).filter((row) => !removed.has(row.id))),
    [area.data, removed],
  );

  if (areas.isError) {
    return <ErrorNote onRetry={() => void areas.refetch()}>The areas could not be loaded</ErrorNote>;
  }
  if (areas.data === undefined) return <Skeleton label="Loading the areas" lines={3} />;
  if (areas.data.length === 0) {
    return (
      <div className="areas-view">
        <Quiet says="No areas yet" />
        <CreateArea />
      </div>
    );
  }

  let body: ReactNode;
  if (area.isError) {
    body = <ErrorNote onRetry={() => void area.refetch()}>This area could not be loaded</ErrorNote>;
  } else if (area.data === undefined) {
    body = <Skeleton label="Loading the areas" lines={3} />;
  } else {
    body = (
      <>
        <RowGroup label="On trial" tip={TRIAL_TIP} rows={split.trial} controls={controls} />
        <RowGroup label="Permanent" rows={split.permanent} controls={controls} />
      </>
    );
  }

  const lastStudy = area.data?.last_study_at ?? areas.data.find((candidate) => candidate.slug === chosen)?.last_study_at ?? null;
  return (
    <div className="areas-view">
      <div className="areas-bar">
        <Segmented
          label="Area"
          value={chosen ?? ""}
          options={areas.data.map((candidate) => ({
            value: candidate.slug,
            label: <span title={countsTitle(candidate)}>{candidate.display_name}</span>,
          }))}
          onChange={(next) => onSlug?.(next)}
        />
        {area.data?.study_in_flight === true && (
          <Tip tip={STUDY_TIP}>
            <span className="areas-studying" title={lastStudyTitle(area.data.last_study_at)}>
              Studying
            </span>
          </Tip>
        )}
        {area.data?.study_in_flight !== true && lastStudy !== null && (
          <span className="areas-last-study" title={lastStudyTitle(lastStudy)}>
            Studied
          </span>
        )}
      </div>
      <CreateArea onCreated={(created) => onSlug?.(created)} />
      {body}
    </div>
  );
}

/** PURE: the slug the daemon will settle on, for choosing the new area once it is listed. */
function slugOf(name: string): string {
  return name
    .trim()
    .toLowerCase()
    .replace(/[ _]+/g, "-")
    .replace(/[^a-z0-9-]/g, "")
    .replace(/-+/g, "-")
    .replace(/^-|-$/g, "");
}

/** The owner's way to make an area: a name and a Create action. A refusal says why beneath. */
function CreateArea({ onCreated }: { onCreated?(slug: string): void }) {
  const create = useCreateArea();
  const [name, setName] = useState("");
  const trimmed = name.trim();
  return (
    <div className="areas-create">
      <Field label="New area" labelHidden>
        <input
          value={name}
          placeholder="New area"
          onChange={(event) => setName(event.target.value)}
        />
      </Field>
      <Button
        variant="quiet"
        disabled={trimmed === "" || create.isPending}
        onClick={() =>
          create.mutate(trimmed, {
            onSuccess: () => {
              setName("");
              onCreated?.(slugOf(trimmed));
            },
          })
        }
      >
        Create
      </Button>
      {create.isError && <DecisionRefusal error={create.error} />}
    </div>
  );
}

/** The cited source of a study row: the first evidence entry's `source`, or null when there is none. */
export function citedSource(evidence: string | null): string | null {
  if (evidence === null) return null;
  try {
    const parsed: unknown = JSON.parse(evidence);
    const entries = Array.isArray(parsed) ? parsed : [parsed];
    for (const entry of entries) {
      if (typeof entry === "object" && entry !== null) {
        const source = (entry as { source?: unknown }).source;
        if (typeof source === "string" && source.trim() !== "") return source.trim();
      }
    }
  } catch {
    // Not JSON: the row has no cited source to show.
  }
  return null;
}

function SourceValue({ row }: { row: AreaRowView }) {
  const cited = citedSource(row.evidence);
  if (cited === null) return <>{row.source}</>;
  return /^https?:\/\//i.test(cited) ? (
    <a href={cited} target="_blank" rel="noreferrer noopener">
      {cited}
    </a>
  ) : (
    <>{cited}</>
  );
}

function RowGroup({
  label,
  tip,
  rows,
  controls,
}: {
  label: string;
  tip?: string;
  rows: AreaRowView[];
  controls: RowControls;
}) {
  return (
    <section className="learned-group" aria-label={label}>
      <SectionHead title={label} tip={tip === undefined ? undefined : <Tip tip={tip} name={`About ${label}`} />} count={rows.length} />
      {rows.length === 0 ? null : (
        <Rows label={label}>
          {rows.map((row) => (
            <AreaRow key={row.id} row={row} controls={controls} />
          ))}
        </Rows>
      )}
    </section>
  );
}

export function AreaRow({ row, controls }: { row: AreaRowView; controls?: RowControls }) {
  return (
    <Row className="learned-row">
      <div className="learned-head">
        <span className="learned-title">{row.title}</span>
      </div>
      <dl className="areas-values">
        <Value name="Shown" value={row.shown_count} />
        {!row.trial && <Value name="Green" value={row.green_count} />}
        <Value name="Outcome" value={row.outcome_count} />
        {row.trial && <Value name="Gain" value={gainLabel(row.exam)} />}
      </dl>
      {controls !== undefined && <RowActions row={row} controls={controls} />}
      <Disclosure label="Details">
        <p className="learned-body">{row.body}</p>
        <dl className="areas-values">
          <Value name="Source" value={<SourceValue row={row} />} />
        </dl>
        {row.evidence !== null && (
          <Disclosure label="Evidence">
            <pre className="areas-evidence">{row.evidence}</pre>
          </Disclosure>
        )}
      </Disclosure>
    </Row>
  );
}

/** "Remove" always; "Keep" only on a trial row. A refused attempt says why under the buttons. */
function RowActions({ row, controls }: { row: AreaRowView; controls: RowControls }) {
  const refusal = controls.refusals.get(row.id);
  return (
    <>
      <div className="areas-actions">
        <Button
          variant="quiet"
          aria-label={`Remove ${row.title}`}
          disabled={controls.busy}
          onClick={() => controls.remove(row)}
        >
          Remove
        </Button>
        {row.trial && (
          <Button
            variant="quiet"
            aria-label={`Keep ${row.title}`}
            disabled={controls.busy}
            onClick={() => controls.keep(row)}
          >
            Keep
          </Button>
        )}
      </div>
      {refusal !== undefined && <DecisionRefusal error={refusal} />}
    </>
  );
}

function without<V>(map: ReadonlyMap<number, V>, id: number): ReadonlyMap<number, V> {
  const next = new Map(map);
  next.delete(id);
  return next;
}

function withoutId(set: ReadonlySet<number>, id: number): ReadonlySet<number> {
  const next = new Set(set);
  next.delete(id);
  return next;
}

function Value({ name, value }: { name: string; value: ReactNode }) {
  return (
    <div className="areas-value">
      <dt>{name}</dt>
      <dd>{value}</dd>
    </div>
  );
}
