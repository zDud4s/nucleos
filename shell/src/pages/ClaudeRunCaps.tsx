import { useEffect, useState } from "react";
import { isApiRefusal } from "../data/client";
import {
  classifyWriteFailure,
  useSettingDoc,
  useWriteSetting,
  type SettingDoc,
  type WriteFailure,
} from "../data/settings";
import { DAEMON_NAME } from "../copy";
import { ErrorNote, Field, RefusalNote, Row, Rows, SaveActions, SettingsCard, SettingsSection, Skeleton, Tip, toastManager } from "../ui";

const CAPS = [
  { key: "max_claude_runs_per_hour", label: "Claude runs per hour" },
  { key: "max_claude_runs_per_day", label: "Claude runs per day" },
] as const;

type CapKey = (typeof CAPS)[number]["key"];
type CapText = Record<CapKey, string>;

const U32_MAX = 4_294_967_295;

function textOf(doc: SettingDoc): CapText {
  const body = (doc.body ?? {}) as Record<string, unknown>;
  const read = (key: CapKey) => (typeof body[key] === "number" ? String(body[key]) : "");
  return {
    max_claude_runs_per_hour: read("max_claude_runs_per_hour"),
    max_claude_runs_per_day: read("max_claude_runs_per_day"),
  };
}

/** A u32 written in plain digits, or null for anything else. */
function parseCap(raw: string): number | null {
  const text = raw.trim();
  if (!/^\d+$/.test(text)) return null;
  const value = Number(text);
  return value <= U32_MAX ? value : null;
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
 * The two Claude run ceilings of the `account_pool` machine document. A save sends the document as it was
 * read with only these two fields changed.
 *
 * `draft` holds the document the edit started from, so a refetch neither replaces what is being typed nor
 * lends it a newer version: a write over somebody else's change is refused as stale.
 */
export function ClaudeRunCaps() {
  const doc = useSettingDoc("machine", "account_pool");
  const write = useWriteSetting("machine", "account_pool");
  const [draft, setDraft] = useState<{ base: SettingDoc; text: CapText } | null>(null);
  const [bad, setBad] = useState<CapKey[]>([]);
  const [failure, setFailure] = useState<WriteFailure | null>(null);

  const unsaved = draft !== null;
  useEffect(() => {
    if (!unsaved) return;
    const warn = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = "";
    };
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [unsaved]);

  const shown = draft?.base ?? doc.data;
  const text = draft?.text ?? (shown === undefined ? null : textOf(shown));

  const edit = (key: CapKey, value: string) => {
    if (shown === undefined || text === null) return;
    const next = { ...text, [key]: value };
    const clean = JSON.stringify(next) === JSON.stringify(textOf(shown));
    setDraft(clean ? null : { base: shown, text: next });
    setBad([]);
    setFailure(null);
  };

  const save = () => {
    if (draft === null) return;
    const hourly = parseCap(draft.text.max_claude_runs_per_hour);
    const daily = parseCap(draft.text.max_claude_runs_per_day);
    if (hourly === null || daily === null) {
      setBad(CAPS.filter(({ key }) => parseCap(draft.text[key]) === null).map(({ key }) => key));
      return;
    }
    setFailure(null);
    write.mutate(
      {
        body: {
          ...(draft.base.body as Record<string, unknown> | null),
          max_claude_runs_per_hour: hourly,
          max_claude_runs_per_day: daily,
        },
        version: draft.base.version,
      },
      {
        onSuccess: () => {
          setDraft(null);
          toastManager.add({ type: "success", title: "Run caps saved" });
        },
        onError: (error) => {
          const next = classifyWriteFailure(error);
          // The draft belongs to a version that is gone: show what is stored now.
          if (next.kind === "stale") setDraft(null);
          setFailure(next);
        },
      },
    );
  };

  return (
    <SettingsSection
      title="Claude run caps"
      tip={
        <Tip
          name="About the Claude run caps"
          tip="The most Claude runs that may start in any one hour and in any one day. 0 turns a cap off."
        />
      }
    >
      {text === null ? (
        doc.isPending ? (
          <Skeleton label="Reading the run caps" lines={2} />
        ) : isApiRefusal(doc.error) ? (
          <RefusalNote refusal={doc.error} />
        ) : (
          <ErrorNote onRetry={() => void doc.refetch()}>
            the {DAEMON_NAME} is not responding: nothing is known about the run caps
          </ErrorNote>
        )
      ) : (
        <SettingsCard>
        <Rows label="Claude run caps">
          {CAPS.map(({ key, label }) => (
            <Row key={key} className="sy-limit-row">
              <Field label={label}>
                <input
                  type="text"
                  inputMode="numeric"
                  value={text[key]}
                  disabled={write.isPending}
                  aria-invalid={bad.includes(key) ? true : undefined}
                  aria-describedby={bad.length > 0 ? "sy-run-caps-error" : undefined}
                  onChange={(event) => edit(key, event.target.value)}
                />
              </Field>
              {parseCap(text[key]) === 0 && (
                <span className="sy-limit-info">
                  <span className="sy-limit-none">Off</span>
                </span>
              )}
            </Row>
          ))}
        </Rows>
        <SaveActions
          foot
          dirty={draft !== null}
          saving={write.isPending}
          blocked={doc.isFetching}
          label="Save run caps"
          onSave={save}
          onDiscard={() => {
            setDraft(null);
            setBad([]);
            setFailure(null);
          }}
        />
        </SettingsCard>
      )}
      {bad.length > 0 && (
        <div id="sy-run-caps-error">
          <ErrorNote>the run caps were not sent: each must be a whole number from 0 to {U32_MAX}</ErrorNote>
        </div>
      )}
      {failure !== null && <ErrorNote>{failureWords(failure)}</ErrorNote>}
    </SettingsSection>
  );
}
