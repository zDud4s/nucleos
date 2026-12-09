import { isApiRefusal } from "../data/client";
import { useCapacity, useSetCapacityMode, type CapacityMode, type CapacityNumber } from "../data/capacity";
import { Button, ErrorNote, RefusalNote, Row, Skeleton } from "../ui";
import { PrefRow } from "./PrefRow";
import { DAEMON_NAME } from "../copy";

const NAMES: Record<string, string> = {
  slots: "Slots per project",
  total: "Slots in total",
  wave_workers: "Wave workers",
};

/** The row label of a number: a project's override is `slots:<project>`. */
export function capacityLabel(key: string): string {
  if (key.startsWith("slots:")) return `Slots for ${key.slice("slots:".length)}`;
  return NAMES[key] ?? key;
}

/**
 * Each concurrency number with a `Fixed | Auto` selector and its effective value, read from the
 * daemon (`GET /concurrency/capacity`). Little text on the line: the ceiling, the reason and the
 * last change sit behind the row's tip.
 */
export function CapacityNumbers() {
  const readout = useCapacity();
  const set = useSetCapacityMode();
  const refusal = [set.error, readout.error].find(isApiRefusal);

  // Inside a `Rows`, so even the waiting and the failure are rows.
  if (readout.isPending) {
    return (
      <Row dense>
        <Skeleton label="Reading the capacity numbers" lines={3} />
      </Row>
    );
  }
  if (readout.error != null && !isApiRefusal(readout.error)) {
    return (
      <Row dense>
        <ErrorNote>the {DAEMON_NAME} is not responding: the capacity numbers are unknown</ErrorNote>
      </Row>
    );
  }
  const numbers = readout.data?.numbers ?? [];

  return (
    <>
      {numbers.map((number) => (
        <CapacityRow
          key={number.key}
          number={number}
          busy={set.isPending}
          onChoose={(mode) => set.mutate({ key: number.key, mode })}
        />
      ))}
      {refusal ? (
        <Row dense>
          <RefusalNote refusal={refusal} />
        </Row>
      ) : set.error ? (
        <Row dense>
          <ErrorNote>the {DAEMON_NAME} is not responding: the mode was not changed</ErrorNote>
        </Row>
      ) : null}
    </>
  );
}

function CapacityRow({
  number,
  busy,
  onChoose,
}: {
  number: CapacityNumber;
  busy: boolean;
  onChoose: (mode: CapacityMode) => void;
}) {
  const label = capacityLabel(number.key);
  // Phrasing content only: the tip is drawn inside a span.
  const why = (
    <>
      Ceiling {number.H}, floor {number.fixed}.
      {number.reason === "" ? null : <><br />{number.reason}</>}
      <br />
      Last change: {number.last_change === null ? "none" : new Date(number.last_change * 1000).toLocaleString()}
    </>
  );

  return (
    <PrefRow label={label} tip={why} tipName={`About ${label.toLowerCase()}`}>
      <div role="group" aria-label={`${label} mode`} className="sy-setting-controls">
        {(["fixed", "auto"] as const).map((mode) => (
          <Button
            key={mode}
            variant={number.mode === mode ? "primary" : "ghost"}
            aria-pressed={number.mode === mode}
            disabled={busy}
            onClick={() => {
              if (number.mode !== mode) onChoose(mode);
            }}
          >
            {mode === "fixed" ? "Fixed" : "Auto"}
          </Button>
        ))}
        <span
          className="tabular-nums"
          aria-label={`${label}: effective value ${number.value}`}
          data-testid={`capacity-value-${number.key}`}
        >
          {number.value}
        </span>
      </div>
    </PrefRow>
  );
}
