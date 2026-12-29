import { isApiRefusal } from "../data/client";
import { useSettingDoc, useWriteSetting } from "../data/settings";
import { ErrorNote, RefusalNote, Skeleton, Switch } from "../ui";
import { DAEMON_NAME } from "../copy";
import { PrefRow } from "./PrefRow";

/** The machine document `area`: two switches, saved as they are flipped. */
interface AreaBody {
  study: boolean;
  exam: boolean;
}

function readBody(body: unknown): AreaBody {
  const raw = (body ?? {}) as Partial<AreaBody>;
  return { study: raw.study === true, exam: raw.exam === true };
}

/**
 * The Study and Exam principles of the `area` document. Exam needs Study, so its switch is disabled
 * while Study is off, and turning Study off writes both false in one PUT: the núcleo refuses
 * exam=true with study=false, and this way it never has to.
 */
export function AreaPrinciples() {
  const doc = useSettingDoc("machine", "area");
  const write = useWriteSetting("machine", "area");

  if (doc.data === undefined) {
    if (doc.isPending) return <Skeleton label="Reading area principles" lines={2} />;
    if (isApiRefusal(doc.error)) return <RefusalNote refusal={doc.error} />;
    return <ErrorNote>the {DAEMON_NAME} is not responding: nothing is known about the area principles</ErrorNote>;
  }

  const current = readBody(doc.data.body);
  const save = (next: AreaBody) => write.mutate({ body: next, version: doc.data.version });
  const refusal = isApiRefusal(write.error) ? write.error : null;

  return (
    <>
      <PrefRow label="Study">
        <Switch
          label="Study"
          labelHidden
          checked={current.study}
          disabled={write.isPending}
          onChange={(next) => save(next ? { ...current, study: true } : { study: false, exam: false })}
        />
      </PrefRow>
      <PrefRow label="Exam">
        <span className="inline-flex" title={current.study ? undefined : "Turn on Study first"}>
          <Switch
            label="Exam"
            labelHidden
            checked={current.exam}
            disabled={!current.study || write.isPending}
            onChange={(next) => save({ ...current, exam: next })}
          />
        </span>
      </PrefRow>
      {refusal !== null ? (
        <RefusalNote refusal={refusal} />
      ) : write.error ? (
        <ErrorNote>the {DAEMON_NAME} gave no reply to that change: the switches show the stored setting</ErrorNote>
      ) : null}
    </>
  );
}
