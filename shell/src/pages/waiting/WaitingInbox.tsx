import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { apiFetch } from "../../data/client";
import { keys } from "../../data/keys";
import { registerPrefetcher } from "../../lib/prefetch";
import { Button, Kbd, PageHeader, Segmented, useUndoToast, usePaletteGroup, type PaletteGroup } from "../../ui";
import {
  approvalChoices,
  proposedChoices,
  useAcceptProposals,
  useAnswerItem,
  useChooseItem,
  useLocallyHandled,
  useReopenItem,
} from "../../data/waiting-actions";
import { useWaitingHandled, useWaitingItems } from "../../data/useWaitingItems";
import type { WaitingItem } from "../../data/waiting-items";
import { ActionBar } from "./ActionBar";
import { AnswerBox } from "./AnswerBox";
import { Detail } from "./Detail";
import { AutoClosed } from "./AutoClosed";
import { Empty } from "./Empty";
import { useWaitingKeys } from "./useWaitingKeys";
import { InboxList } from "./InboxList";
import { Review, useReview } from "./Review";
import { WaitingProto } from "./WaitingProto";
import {
  FILTERS,
  asFilter,
  countFor,
  scopeForQueue,
  groupItems,
  groupMatchesProject,
  readCollapsed,
  writeCollapsed,
  type InboxFilter,
} from "./grouping";
import { QUEUES, isQueueKey } from "./shared";
import "./waiting-list.css";

// Hovering the rail link warms the unified queue the inbox starts from.
registerPrefetcher("/waiting", (qc) =>
  qc.prefetchQuery({ queryKey: keys.waiting.items, queryFn: () => apiFetch("/waiting/items"), staleTime: 5_000 }),
);

/** The one filter the inbox's location carries. Empty and absent are the same claim. */
export function validateWaitingSearch(search: Record<string, unknown>) {
  const raw = search.project;
  return { project: typeof raw === "string" && raw !== "" ? raw : undefined };
}

export interface WaitingInboxProps {
  /** The `$queue` route param; a prop as well so a test can mount the page without the route. */
  queue?: string;
  /** The `?project=` pre-filter. */
  project?: string;
}

/**
 * The Waiting inbox, on `/waiting` and `/waiting/$queue`. A queue's address shows that queue's items
 * alone, with "Show all" back to the whole inbox. `?project=` opens that project's group and folds
 * the others without remembering it; `?filter=` is the filter the inbox starts on.
 */
export function WaitingInbox({ queue: givenQueue, project: givenProject }: WaitingInboxProps = {}) {
  const params = useParams({ strict: false }) as { queue?: string };
  const search = useSearch({ strict: false }) as { project?: unknown; filter?: unknown };
  const queue = givenQueue ?? params.queue;
  const project = givenProject ?? (typeof search.project === "string" && search.project !== "" ? search.project : undefined);

  const { data } = useWaitingItems();
  const handled = useLocallyHandled();
  const undoToast = useUndoToast();
  const handledToday = useWaitingHandled();
  const handledList = useMemo(
    () => (handledToday.data?.items ?? []).filter((h) => !handled.has(h.id)),
    [handledToday.data, handled],
  );

  const scope = scopeForQueue(queue);
  const kind = scope?.kind;
  const waiting = useMemo(() => (data?.items ?? []).filter((i) => !handled.has(i.id)), [data, handled]);
  /** What this address shows: every item, or one queue's. */
  const items = useMemo(() => (kind === undefined ? waiting : waiting.filter((i) => i.queue === kind)), [waiting, kind]);
  const review = useReview(items, undoToast.show);
  const accept = useAcceptProposals(review.show);
  const choose = useChooseItem(review.show);
  const answer = useAnswerItem(review.show);
  const reopen = useReopenItem(review.show);

  const [picked, setPicked] = useState<{ queue: string | undefined; filter: InboxFilter } | null>(null);
  const start = queue === undefined ? (asFilter(search.filter) ?? "all") : (scope?.filter ?? "all");
  const filter: InboxFilter = picked !== null && picked.queue === queue ? picked.filter : start;

  // Palette: jump to each filter of the whole inbox. A category is not a queue, so it is `?filter=`.
  const navigate = useNavigate();
  const jumps = useMemo<PaletteGroup | null>(
    () => ({
      id: "waiting",
      heading: "Waiting",
      items: FILTERS.map((f) => ({
        id: `waiting.jump.${f.value}`,
        label: `Open ${f.label}`,
        match: `waiting open go to ${f.label}`,
        hint: String(countFor(waiting, f.value)),
        run: () => {
          setPicked(null);
          setAuto(false);
          void navigate({
            to: "/waiting",
            search: { ...(project === undefined ? {} : { project }), ...(f.value === "all" ? {} : { filter: f.value }) },
          });
        },
      })),
    }),
    [waiting, project, navigate],
  );
  usePaletteGroup(jumps);

  /** The "Fechadas automaticamente" filter, outside the inbox's own filters: it lists closed decisions, not items. */
  const [auto, setAuto] = useState(false);

  const groups = useMemo(() => groupItems(items, filter), [items, filter]);

  // This session's toggles win; then `?project=`; then what was remembered. Only a toggle with no
  // `?project=` is written down, so a link never changes what the person chose to fold.
  const [store, setStore] = useState<Record<string, boolean>>({});
  const shutOf = useCallback(
    (key: string): boolean => {
      if (key in store) return store[key];
      if (project !== undefined) {
        const group = groups.find((g) => g.key === key);
        return group === undefined ? false : !groupMatchesProject(group, project);
      }
      return readCollapsed(key);
    },
    [store, project, groups],
  );

  const visible = useMemo(() => groups.filter((g) => !shutOf(g.key)).flatMap((g) => g.rows), [groups, shutOf]);
  const [sel, setSel] = useState("");
  /** The item on screen: Review's while it is open, else the selected row. */
  const current: WaitingItem | undefined = review.active ? review.current : (visible.find((i) => i.id === sel) ?? visible[0]);
  const currentId = current?.id;

  const toggle = useCallback(
    (key: string) => {
      const on = !shutOf(key);
      if (project === undefined) writeCollapsed(key, on);
      setStore((s) => ({ ...s, [key]: on }));
      if (!on || current === undefined) return;
      const hidden = new Set(groups.find((g) => g.key === key)?.rows.map((r) => r.id));
      if (!hidden.has(current.id)) return;
      const rest = visible.filter((i) => !hidden.has(i.id));
      const at = visible.findIndex((i) => hidden.has(i.id));
      setSel((rest.find((i) => visible.indexOf(i) > at) ?? rest[rest.length - 1])?.id ?? "");
    },
    [shutOf, project, current, groups, visible],
  );

  /** K forward, J back; the ends hold. */
  const move = useCallback(
    (by: 1 | -1) => {
      if (visible.length === 0) return;
      const at = visible.findIndex((i) => i.id === currentId);
      const next = visible[Math.min(Math.max(at + by, 0), visible.length - 1)];
      setSel(next.id);
    },
    [visible, currentId],
  );

  // Review walks the whole filter, folded groups included.
  const filtered = useMemo(() => groups.flatMap((g) => g.rows), [groups]);

  const listRef = useRef<HTMLDivElement | null>(null);
  const paneRef = useRef<HTMLElement | null>(null);

  /** True while keyboard focus last sat on a list row (a handled row drops focus to <body>). */
  const focusInList = useRef(false);
  useEffect(() => {
    const onFocusIn = (e: FocusEvent) => {
      focusInList.current = e.target instanceof Element && !!e.target.closest(".wp-list .wp-row");
    };
    window.addEventListener("focusin", onFocusIn);
    return () => window.removeEventListener("focusin", onFocusIn);
  }, []);

  /** Keep the selected row in view, and its focus ring with it, while K/J walk a long list. */
  useEffect(() => {
    if (!currentId) return;
    const row = Array.from(listRef.current?.querySelectorAll<HTMLElement>("[data-id]") ?? []).find(
      (el) => el.dataset.id === currentId,
    );
    row?.scrollIntoView?.({ block: "nearest" });
    const at = document.activeElement;
    const onRow = at instanceof Element && !!at.closest(".wp-list .wp-row");
    if (row && at !== row && (onRow || (at === document.body && focusInList.current))) {
      row.focus({ preventScroll: true });
    }
  }, [currentId, review.active]);

  // The item whose answer box is open. It is the item's id, so moving to another row closes it.
  const [answeringId, setAnsweringId] = useState<string | null>(null);
  const answering = current !== undefined && answeringId === current.id;

  /** Select the row after `id` (the one before, at the end) so the pane never goes blank as `id` leaves. */
  const advance = useCallback(
    (id: string) => {
      const at = visible.findIndex((i) => i.id === id);
      setSel((visible[at + 1] ?? visible[at - 1])?.id ?? "");
    },
    [visible],
  );

  const startReview = useCallback(() => {
    const all = filtered.length > 0 ? filtered : items;
    if (review.active || all.length === 0) return;
    setAnsweringId(null);
    review.start(all.map((i) => i.id));
  }, [filtered, items, review]);

  /** Back to the inbox on the item that was on screen, unfolding its group if it is shut. */
  const exitReview = useCallback(() => {
    if (current !== undefined) {
      setSel(current.id);
      const group = groups.find((g) => g.rows.some((r) => r.id === current.id));
      if (group !== undefined && shutOf(group.key)) setStore((s) => ({ ...s, [group.key]: false }));
    }
    setAnsweringId(null);
    review.stop();
  }, [current, groups, shutOf, review]);

  /** `id` is about to be handled: move off it, or note it for Review's summary. */
  const leave = useCallback(
    (id: string, verb: string) => {
      if (!review.active) advance(id);
      review.record(id, verb);
    },
    [advance, review],
  );

  const pick = useCallback(
    (index: number) => {
      const choice = current?.choices[index];
      if (current === undefined || choice === undefined) return;
      leave(current.id, choice.past);
      setAnsweringId(null);
      // The toast says "<verb>: <title>"; `past` is all the hook puts in it.
      choose.commit({ id: current.id, choiceId: choice.id, past: `${choice.past}: ${current.title}` });
    },
    [current, leave, choose],
  );

  const edit = useCallback(() => {
    if (current?.id.startsWith("recruit:")) void navigate({ to: "/waiting/recruit/$id", params: { id: current.id.slice("recruit:".length) } });
  }, [current, navigate]);

  const openAnswer = useCallback(() => {
    if (current?.answerable) setAnsweringId(current.id);
  }, [current]);

  const send = useCallback(
    (text: string) => {
      if (current === undefined) return;
      leave(current.id, "replied");
      setAnsweringId(null);
      answer.commit({ id: current.id, text, title: current.title });
    },
    [current, leave, answer],
  );

  const skip = useCallback(() => {
    setAnsweringId(null);
    if (review.active) review.move(1);
    else move(1);
  }, [move, review]);

  useWaitingKeys(
    {
      forward: skip,
      back: () => {
        setAnsweringId(null);
        if (review.active) review.move(-1);
        else move(-1);
      },
      review: startReview,
      choose: pick,
      answer: openAnswer,
      skip,
      escape: () => {
        if (review.active && !answering) exitReview();
        else setAnsweringId(null);
      },
      arrows: !review.active,
    },
    paneRef,
  );

  if (scope === undefined) return <PageHeader title="Unknown queue" />;

  /** The closed-decisions list belongs to the whole inbox, never to one queue. */
  const showAuto = auto && kind === undefined;
  const says = kind === undefined ? undefined : QUEUES[kind].says;

  const filterOptions: { value: InboxFilter | "auto"; label: string }[] = [
    ...FILTERS.map((f) => ({ value: f.value, label: `${f.label} ${countFor(items, f.value)}` })),
    { value: "auto", label: "Fechadas automaticamente" },
  ];
  const total = items.length;

  const detail = current ? (
    <Detail item={current}>
      {answering ? <AnswerBox key={current.id} onSend={send} onCancel={() => setAnsweringId(null)} /> : null}
    </Detail>
  ) : null;
  const actions = current ? (
    <ActionBar key={current.id} item={current} onChoose={pick} onAnswer={openAnswer} onEdit={edit} onSkip={skip} />
  ) : null;
  const notices = (
    <>
      {[accept.error, choose.error, answer.error, reopen.error].map((e, n) =>
        e ? (
          <p key={n} className="wp-none" role="alert">
            {e.message}
          </p>
        ) : null,
      )}
      {undoToast.toast}
    </>
  );

  if (review.active) {
    return (
      <div className="wp-root">
        <Review review={review} onExit={exitReview} detail={detail} actions={actions} />
        {notices}
      </div>
    );
  }

  return (
    <div className="wp-root">
      <PageHeader
        title={queue !== undefined && isQueueKey(queue) ? QUEUES[queue].title : "Waiting"}
        reserveHeadline
        headline={total === 0 ? undefined : `${total} waiting`}
        actions={
          <div className="wp-head-tools">
            {kind === undefined ? (
              <Segmented<InboxFilter | "auto">
                label="Filter"
                value={showAuto ? "auto" : filter}
                options={filterOptions}
                onChange={(f) => {
                  if (f === "auto") {
                    setAuto(true);
                    return;
                  }
                  setAuto(false);
                  setPicked({ queue, filter: f });
                }}
              />
            ) : (
              <Button
                variant="ghost"
                onClick={() => void navigate({ to: "/waiting", search: project === undefined ? {} : { project } })}
              >
                Show all
              </Button>
            )}
            {total > 0 && !showAuto && (
              <Button variant="ghost" onClick={startReview}>
                {filter === "all" || filtered.length === 0 ? "Review all" : `Review ${filtered.length}`} <Kbd>V</Kbd>
              </Button>
            )}
          </div>
        }
      />
      {kind === undefined && <WaitingProto project={project} />}
      {showAuto ? (
        <AutoClosed />
      ) : total === 0 ? (
        // "Handled today" names no queue, so a queue's page leaves it out rather than list other kinds.
        <Empty
          message={says === undefined ? undefined : says.charAt(0).toUpperCase() + says.slice(1)}
          handled={kind === undefined ? handledList : []}
          onReopen={(h) => reopen.commit({ id: h.id, title: h.title })}
        />
      ) : (
        <div className="wp-inbox">
          {groups.length === 0 ? (
            <div className="wp-list">
              <p className="wp-none">Nothing in this filter</p>
            </div>
          ) : (
            <InboxList
              groups={groups}
              shut={shutOf}
              selectedId={currentId}
              onSelect={setSel}
              onToggle={toggle}
              onAccept={(rows) => accept.commit(proposedChoices(rows))}
              onApprove={(rows) => accept.commit(approvalChoices(rows))}
              listRef={listRef}
            />
          )}
          <section className="wp-pane" tabIndex={-1} ref={paneRef} data-slot="detail" aria-label="Detail">
            <div className="wp-pane-body">
              {detail}
            </div>
            {actions}
          </section>
        </div>
      )}
      {notices}
    </div>
  );
}
