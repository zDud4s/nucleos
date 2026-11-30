import { useMemo, type ReactNode } from "react";
import { gainLabel, useArea, useAreas, type AreaRowView, type AreaSummary } from "../../data/areas";
import { ErrorNote, Quiet, Rows, Row, SectionHead, Segmented, Skeleton, Disclosure, Tip, relativeText } from "../../ui";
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

export function AreasView({ slug, onSlug }: AreasViewProps) {
  const areas = useAreas();
  const chosen = slug ?? areas.data?.[0]?.slug ?? null;
  const area = useArea(chosen);
  const split = useMemo(() => splitRows(area.data?.rows ?? []), [area.data]);

  if (areas.isError) {
    return <ErrorNote onRetry={() => void areas.refetch()}>The areas could not be loaded</ErrorNote>;
  }
  if (areas.data === undefined) return <Skeleton label="Loading the areas" lines={3} />;
  if (areas.data.length === 0) return <Quiet says="No areas yet" />;

  let body: ReactNode;
  if (area.isError) {
    body = <ErrorNote onRetry={() => void area.refetch()}>This area could not be loaded</ErrorNote>;
  } else if (area.data === undefined) {
    body = <Skeleton label="Loading the areas" lines={3} />;
  } else {
    body = (
      <>
        <RowGroup label="On trial" tip={TRIAL_TIP} rows={split.trial} />
        <RowGroup label="Permanent" rows={split.permanent} />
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
      {body}
    </div>
  );
}

function RowGroup({ label, tip, rows }: { label: string; tip?: string; rows: AreaRowView[] }) {
  return (
    <section className="learned-group" aria-label={label}>
      <SectionHead title={label} tip={tip === undefined ? undefined : <Tip tip={tip} name={`About ${label}`} />} count={rows.length} />
      {rows.length === 0 ? null : (
        <Rows label={label}>
          {rows.map((row) => (
            <AreaRow key={row.id} row={row} />
          ))}
        </Rows>
      )}
    </section>
  );
}

export function AreaRow({ row }: { row: AreaRowView }) {
  return (
    <Row className="learned-row">
      <div className="learned-head">
        <span className="learned-title">{row.title}</span>
      </div>
      <dl className="areas-values">
        <Value name="shown" value={row.shown_count} />
        <Value name="green" value={row.green_count} />
        <Value name="outcome" value={row.outcome_count} />
        {row.trial && <Value name="Gain" value={gainLabel(row.exam)} />}
      </dl>
      <Disclosure label="Details">
        <p className="learned-body">{row.body}</p>
        <span className="learned-source">Source: {row.source}</span>
        {row.evidence !== null && <pre className="areas-evidence">{row.evidence}</pre>}
      </Disclosure>
    </Row>
  );
}

function Value({ name, value }: { name: string; value: string | number }) {
  return (
    <div className="areas-value">
      <dt>{name}</dt>
      <dd>{value}</dd>
    </div>
  );
}
