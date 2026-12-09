import { Link, useNavigate, useParams, useRouterState, useSearch } from "@tanstack/react-router";
import { PageHeader } from "../ui";
import { isQueueKey, useWaitingQueues } from "./waiting/compact";
import { WaitingFilters, matchesFilters, validateWaitingQueueSearch, type WaitingQueueSearch } from "./waiting/filters";
import "./waiting.css";

export { validateWaitingQueueSearch } from "./waiting/filters";

/** The app's one back glyph (see `ui/Crumb`), a left arrow. */
const ARROW = String.fromCharCode(0x2190);

/**
 * One Waiting queue in full: `/waiting/$queue`, where `$queue` is the `QUEUES` key.
 *
 * `/waiting` shows each queue as a few lines; this is where they are decided. The cards are the
 * queue's own section, fed only the rows the filters keep, so a card here is the same card it
 * always was. The filters live in the location, so a filtered queue can be linked to.
 *
 * `queue` is a prop as well as a route param so a test can mount the page without the route.
 */
export function WaitingQueue({ queue: given }: { queue?: string } = {}) {
  const params = useParams({ strict: false }) as { queue?: string };
  const raw = given ?? params.queue;
  const filters = validateWaitingQueueSearch(useSearch({ strict: false }) as Record<string, unknown>);
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const navigate = useNavigate();
  const { queues } = useWaitingQueues(filters.project);
  const back = filters.project === undefined ? {} : { project: filters.project };
  const current = isQueueKey(raw) ? queues.find((entry) => entry.key === raw) : undefined;
  const backLink = (
    <p className="ui-crumb">
      <Link to="/waiting" search={back}>
        <span className="ui-crumb-mark" aria-hidden="true">
          {ARROW}
        </span>
        Waiting
      </Link>
    </p>
  );
  if (current === undefined) {
    return (
      <>
        {backLink}
        <PageHeader title="Unknown queue" />
      </>
    );
  }

  const rows = current.rows ?? [];
  const keep = matchesFilters(filters);
  const shown = rows.filter(keep).length;
  const filtering = filters.group !== undefined || filters.kind !== undefined || filters.age !== undefined;

  const onChange = (next: WaitingQueueSearch) =>
    void navigate({
      to: pathname,
      search: (prev: Record<string, unknown>) => ({ ...prev, ...next }),
      replace: true,
    });

  return (
    <>
      {backLink}
      <PageHeader
        title={current.queue.title}
        headline={current.rows === undefined ? undefined : filtering ? `${shown} of ${rows.length}` : String(rows.length)}
        reserveHeadline
      />
      {filters.project !== undefined ? (
        <p className="waiting-narrowed" role="status">
          Only {filters.project}.{" "}
          <Link to={pathname} search={{}}>
            Show everything
          </Link>
        </p>
      ) : null}
      <WaitingFilters rows={rows} filters={filters} onChange={onChange} />
      <div className="waiting-sections">{current.render(filtering ? keep : undefined)}</div>
    </>
  );
}
