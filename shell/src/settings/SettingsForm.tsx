import { useCallback, useEffect, useState, type KeyboardEvent, type ReactNode } from "react";
import { DAEMON_NAME } from "../copy";
import { ApiRefusal } from "../data/client";
import {
  classifyWriteFailure,
  useRollbackSetting,
  useSettingDoc,
  useWriteSetting,
  type SettingDoc,
  type WriteFailure,
} from "../data/settings";
import { Button, ErrorNote, Field, RefusalNote, SaveActions, Skeleton, Tip } from "../ui";
import { FieldNode, type FieldLayout, type SettingsGroup } from "./FieldNode";
import { SettingHistory } from "./SettingHistory";
import { hasField, type SchemaNode } from "./schema";

export interface SettingsFormProps {
  scope: string;
  name: string;
  /** The index row's `takes_effect`. */
  takesEffect?: string;
  /** Whether there is an unsaved draft, for a page that shows several documents. */
  onDirty?: (dirty: boolean) => void;
  /** JSON pointers (`"/gate_targets"`) of fields another editor owns; not drawn, but kept in the body. */
  hide?: readonly string[];
  /**
   * `"stack"` (default) draws each field as a label over a full-width input. `"list"` is one column of
   * titled groups (see `SettingsGroup`) of label-left, control-right rows, under a header of its own
   * (see `heading`).
   */
  layout?: FieldLayout;
  /** List layout only: the titled groups the fields split into. */
  groups?: readonly SettingsGroup[];
  /** List layout only: the document's title, drawn in one header with its buttons. */
  heading?: string;
  /** List layout only: what stands beside the title, e.g. a state badge. */
  state?: ReactNode;
  /** List layout only: a notice between the header and the fields. */
  note?: ReactNode;
}

type Mode = "form" | "raw";

/** The last thing a save or a restore said. It outlives the editor's remount, which is why the outer part holds it. */
type Notice =
  | { kind: "saved" }
  | { kind: "restored"; target: number }
  | { kind: "failed"; failure: WriteFailure };

/** Completes "Takes effect ___." The núcleo writes a phrase; the two tokens are tolerated beside it. */
export function takesEffectPhrase(raw: string): string {
  if (raw === "restart") return "when the daemon restarts";
  if (raw === "live") return "straight away";
  return raw;
}

function pretty(value: unknown): string {
  return JSON.stringify(value, null, 2);
}

function parseJson(text: string): { ok: true; value: unknown } | { ok: false } {
  try {
    return { ok: true, value: JSON.parse(text) as unknown };
  } catch {
    return { ok: false };
  }
}

function fieldErrors(
  failure: WriteFailure | null,
  mode: Mode,
  schema: SchemaNode,
  value: unknown,
): Record<string, string> {
  if (failure?.kind !== "invalid" || failure.field === null || mode !== "form") return {};
  return hasField(schema, value, failure.field) ? { [failure.field]: failure.message } : {};
}

function failureWords(failure: WriteFailure): string {
  switch (failure.kind) {
    case "stale":
      return "Someone changed this while you were editing. This is what is stored now; your edit was not saved.";
    case "kill_switch":
      return "the emergency stop is engaged, so nothing writes, including this.";
    case "not_ours":
      return `the ${DAEMON_NAME} does not consider this app the author of this document.`;
    case "invalid":
    case "refused":
      return failure.message;
    case "unreachable":
      return `the ${DAEMON_NAME} is not responding: nothing was written`;
  }
}

/**
 * A restore's refusal, in words that fit a restore. Both rewrites turn the answer into a plain note: there
 * was no edit to lose, and a 422's field belongs to the OLD body, which the form is not drawing.
 */
function restoreFailure(error: unknown): WriteFailure {
  const failure = classifyWriteFailure(error);
  if (failure.kind === "stale") {
    return { kind: "refused", message: "Someone changed this first. This is what is stored now; nothing was restored." };
  }
  if (failure.kind === "invalid") return { kind: "refused", message: failure.message };
  return failure;
}

function noticeWords(notice: Notice | null, phrase: string | null): string | null {
  if (notice === null || notice.kind === "failed") return null;
  const done = notice.kind === "saved" ? "saved" : `restored version ${notice.target}`;
  return phrase === null ? done : `${done} and takes effect ${phrase}`;
}

/**
 * One settings document, drawn from the schema the núcleo served beside it.
 *
 * The outer part owns the query, the mutation, the notice and the mode. The editor below it is keyed on
 * the version it shows, so a save or a 409 remounts it with the server's body, while a 422 answers the
 * same version and leaves the draft where it is.
 *
 * `held` is what makes that safe to rely on. A refetch can bring a new version at any moment, and a key
 * that followed it would swap the editor out from under somebody typing. So a dirty editor keeps the
 * document its draft started from, and the newer version waits until the save that would have clobbered
 * it answers 409.
 */
export function SettingsForm({ scope, name, takesEffect, onDirty, hide, layout = "stack", groups, heading, state, note }: SettingsFormProps) {
  const doc = useSettingDoc(scope, name);
  const write = useWriteSetting(scope, name);
  const rollback = useRollbackSetting(scope, name);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [held, setHeld] = useState<SettingDoc | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [mode, setMode] = useState<Mode>("form");

  const onDirtyChange = useCallback(
    (dirty: boolean, showing: SettingDoc) => {
      setHeld(dirty ? showing : null);
      onDirty?.(dirty);
    },
    [onDirty],
  );

  const fail = (error: unknown) => {
    const failure = classifyWriteFailure(error);
    if (failure.kind === "stale") setHeld(null);
    setNotice({ kind: "failed", failure });
  };

  const shown = held ?? doc.data;
  const title = heading ?? name;

  if (shown === undefined) {
    // The title is drawn whatever the read did, so a failed document still says which one it is.
    const framed = (body: ReactNode) =>
      layout === "list" ? (
        <div className="set-doc">
          <DocumentHeader title={title} about={state} />
          {note}
          {body}
        </div>
      ) : (
        <>{body}</>
      );
    if (doc.isPending) return framed(<Skeleton label={`Reading ${name}`} lines={layout === "list" ? 6 : 3} />);
    if (doc.error instanceof ApiRefusal) {
      if (doc.error.status === 422) {
        return framed(<ErrorNote>This document does not read: {doc.error.detail}</ErrorNote>);
      }
      return framed(<RefusalNote refusal={doc.error} />);
    }
    return framed(
      <ErrorNote onRetry={() => void doc.refetch()}>
        the {DAEMON_NAME} is not responding: nothing is known about this document
      </ErrorNote>,
    );
  }

  const blockedBecause =
    held !== null ? "Save or discard your edit first" : write.isPending || rollback.isPending ? "Writing…" : null;

  const historyPanel = historyOpen && (
    <SettingHistory
      scope={scope}
      name={name}
      current={shown.version}
      blockedBecause={blockedBecause}
      onRestore={(target) => {
        setNotice(null);
        rollback.mutate(
          { target, current: shown.version },
          {
            onSuccess: () => setNotice({ kind: "restored", target }),
            onError: (error) => setNotice({ kind: "failed", failure: restoreFailure(error) }),
          },
        );
      }}
    />
  );

  return (
    <div className={layout === "list" ? "set-doc" : "flex flex-col gap-3"}>
      <Editor
        key={shown.version}
        doc={shown}
        mode={mode}
        onMode={setMode}
        notice={notice}
        takesEffect={takesEffect}
        hide={hide}
        layout={layout}
        groups={groups}
        title={title}
        state={state}
        /* The list layout opens the history under the header, beside the button that opened it. */
        lead={
          layout === "list" ? (
            <>
              {note}
              {historyPanel}
            </>
          ) : null
        }
        history={
          <Button variant="ghost" aria-expanded={historyOpen} onClick={() => setHistoryOpen((open) => !open)}>
            History
          </Button>
        }
        saving={write.isPending}
        busy={write.isPending || rollback.isPending || doc.isFetching}
        onEdit={() => setNotice(null)}
        onDirtyChange={onDirtyChange}
        onSave={(body, version) => {
          setNotice(null);
          write.mutate(
            { body, version },
            {
              onSuccess: () => {
                setHeld(null);
                setNotice({ kind: "saved" });
              },
              onError: fail,
            },
          );
        }}
      />
      {layout === "list" ? null : historyPanel}
    </div>
  );
}

/** The list layout's header: the document's name on the left, whatever acts on it on the right. */
function DocumentHeader({ title, about, children }: { title: string; about?: ReactNode; children?: ReactNode }) {
  return (
    <div className="set-doc-head">
      <div className="set-doc-name">
        <h2>{title}</h2>
        {about}
      </div>
      {children}
    </div>
  );
}

interface EditorProps {
  doc: SettingDoc;
  mode: Mode;
  onMode: (mode: Mode) => void;
  notice: Notice | null;
  takesEffect?: string;
  hide?: readonly string[];
  layout: FieldLayout;
  groups?: readonly SettingsGroup[];
  title: string;
  /** What stands beside the title. */
  state: ReactNode;
  /** Drawn between the header and the fields; list layout only. */
  lead: ReactNode;
  /** The History toggle, drawn among the form's buttons. */
  history: ReactNode;
  saving: boolean;
  busy: boolean;
  onEdit: () => void;
  onDirtyChange: (dirty: boolean, showing: SettingDoc) => void;
  onSave: (body: unknown, version: number) => void;
}

function Editor({
  doc,
  mode,
  onMode,
  notice,
  takesEffect,
  hide,
  layout,
  groups,
  title,
  state,
  lead,
  history,
  saving,
  busy,
  onEdit,
  onDirtyChange,
  onSave,
}: EditorProps) {
  const initial: unknown = doc.body ?? {};
  const [value, setValue] = useState<unknown>(initial);
  const [rawText, setRawText] = useState(() => pretty(initial));
  const [rawProblem, setRawProblem] = useState(false);

  const stored = JSON.stringify(initial);
  const parsedRaw = mode === "raw" ? parseJson(rawText) : null;
  const dirty =
    parsedRaw === null
      ? JSON.stringify(value) !== stored
      : !parsedRaw.ok || JSON.stringify(parsedRaw.value) !== stored;

  useEffect(() => {
    onDirtyChange(dirty, doc);
  }, [onDirtyChange, dirty, doc]);

  const failure = notice?.kind === "failed" ? notice.failure : null;
  const errors = fieldErrors(failure, mode, doc.schema, value);
  const onField = Object.keys(errors).length > 0;
  const phrase = takesEffect === undefined ? null : takesEffectPhrase(takesEffect);

  const save = () => {
    if (!dirty || busy) return;
    if (parsedRaw === null) {
      onSave(value, doc.version);
    } else if (parsedRaw.ok) {
      onSave(parsedRaw.value, doc.version);
    } else {
      setRawProblem(true);
    }
  };

  const toggleMode = () => {
    if (mode === "form") {
      setRawText(pretty(value));
      setRawProblem(false);
      onMode("raw");
    } else if (parsedRaw?.ok === true) {
      setValue(parsedRaw.value);
      onMode("form");
    } else {
      setRawProblem(true);
    }
  };

  const discard = () => {
    setValue(initial);
    setRawText(pretty(initial));
    setRawProblem(false);
    onEdit();
  };

  const onKeyDown = (event: KeyboardEvent) => {
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
      event.preventDefault();
      save();
    }
  };

  const saveActions = <SaveActions dirty={dirty} saving={saving} blocked={busy} onSave={save} onDiscard={discard} />;

  const controls = (
    <div className="sy-setting-controls">
      <Button variant="ghost" aria-pressed={mode === "raw"} onClick={toggleMode}>
        {mode === "raw" ? "Form" : "Raw JSON"}
      </Button>
      {history}
      <span className="sy-meta" role="status">
        {noticeWords(notice, phrase)}
      </span>
      {saveActions}
    </div>
  );

  const failed = failure !== null && !onField ? <ErrorNote>{failureWords(failure)}</ErrorNote> : null;

  const header = (
    <DocumentHeader
      title={title}
      about={
        <>
          {doc.schema.description === undefined && phrase === null ? null : (
            <Tip
              name="About this document"
              persist
              tip={[doc.schema.description, phrase === null ? null : `Takes effect ${phrase}.`].filter(Boolean).join(" ")}
            />
          )}
          {doc.version === 0 && (
            <span className="set-doc-state" title="Never written: these are the defaults">
              Defaults
            </span>
          )}
          {state}
        </>
      }
    >
      <div className="set-doc-actions">
        <span className="sy-meta" role="status">
          {noticeWords(notice, phrase)}
        </span>
        {history}
        <Button variant="ghost" aria-pressed={mode === "raw"} onClick={toggleMode}>
          {mode === "raw" ? "Form" : "Raw JSON"}
        </Button>
        {saveActions}
      </div>
    </DocumentHeader>
  );

  return (
    <div className={layout === "list" ? "set-doc" : "flex flex-col gap-3"} onKeyDown={onKeyDown}>
      {layout === "list" ? <>{header}{failed}{lead}</> : null}
      {doc.schema.description !== undefined && layout === "stack" && <p className="sy-note">{doc.schema.description}</p>}
      {layout !== "list" && doc.version === 0 && <p className="sy-meta">Never written: these are the defaults.</p>}
      {layout !== "list" && phrase !== null && <p className="sy-meta">Takes effect {phrase}.</p>}

      {mode === "form" ? (
        <FieldNode
          node={doc.schema}
          root={doc.schema}
          value={value}
          onChange={(next) => {
            setValue(next ?? {});
            onEdit();
          }}
          path=""
          label="Settings"
          errors={errors}
          bare
          hide={hide}
          layout={layout}
          groups={groups}
        />
      ) : (
        <Field label="Raw JSON">
          <textarea
            aria-invalid={rawProblem ? true : undefined}
            /* Inline, because `.ui-field textarea` sets `font-family: inherit` unlayered and a utility cannot win. */
            style={{ fontFamily: "var(--font-mono)" }}
            spellCheck={false}
            rows={14}
            value={rawText}
            onChange={(event) => {
              setRawText(event.target.value);
              setRawProblem(false);
              onEdit();
            }}
          />
        </Field>
      )}
      {rawProblem && (
        <p className="sy-note" role="alert">
          Not valid JSON
        </p>
      )}

      {layout === "list" ? null : (
        <>
          {controls}
          {failed}
        </>
      )}
    </div>
  );
}
