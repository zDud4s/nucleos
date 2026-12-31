// §spec mapa-do-projeto
import { useState } from "react";
import { isApiRefusal } from "../data/client";
import { useGiveStamp, type Anchored } from "../data/project-map";
import { Button, ErrorNote } from "../ui";
import { DAEMON_NAME } from "../copy";

/**
 * The owner's verdict on one decision, as three buttons and a note.
 *
 * **Shared by two piles (stamps going stale, decisions the triager flagged), with only three
 * verdicts**; a copy per panel would let the note's rule drift apart.
 *
 * **The mutation is per row**: a refusal belongs to the row it was refused about, and one shared
 * mutation would put the last failure's sentence under whichever row happened to be looking.
 *
 * **The note field is above the buttons and is always there.** The table refuses an empty amber and
 * the daemon answers `400`, so a middle button with nowhere to type can only fail. It is
 * *disabled* until something is written rather than hidden: hiding it would decide which verdicts
 * the owner may give. **Why it waits is said once by whoever draws the pile**, never here.
 *
 * The names carry the document and the section, so a screen of buttons is not a screen of
 * identical announcements ("part-way") to a screen reader.
 */

export interface GiveStampProps {
  projectId: string;
  row: Anchored;
}

export function GiveStamp({ projectId, row }: GiveStampProps) {
  const [note, setNote] = useState("");
  const giveStamp = useGiveStamp(projectId);

  const name = `${row.spec_slug} ${row.section}`;
  // Trimmed here against a daemon that trims before it checks, so the button is disabled for
  // exactly the notes the núcleo would refuse and for no others.
  const written = note.trim();
  const send = (verdict: "settled" | "partial" | "withdrawn") =>
    giveStamp.mutate({
      decisionId: row.decision_id,
      verdict,
      // `null` and never `""`: *said nothing* and *said the empty string* are different, and the
      // núcleo stores the first as NULL.
      note: written === "" ? null : written,
    });

  return (
    <div className="flex flex-col gap-2">
      <input
        type="text"
        aria-label={`note for ${name}`}
        value={note}
        onChange={(event) => setNote(event.target.value)}
        placeholder="What is missing"
        className="rounded-md border border-border bg-surface-sunken px-2 py-1 text-xs text-text placeholder:text-text-faint"
      />
      <div className="flex flex-wrap items-center gap-2">
        <Button
          aria-label={`stamp ${name} as what you want`}
          disabled={giveStamp.isPending}
          onClick={() => send("settled")}
        >
          As I want it
        </Button>
        <Button
          aria-label={`stamp ${name} as part-way`}
          disabled={giveStamp.isPending || written === ""}
          onClick={() => send("partial")}
        >
          Part-way, and I know
        </Button>
        <Button
          aria-label={`stamp ${name} as changed your mind`}
          disabled={giveStamp.isPending}
          onClick={() => send("withdrawn")}
        >
          Changed my mind
        </Button>
      </div>
      {giveStamp.isError ? <Refused error={giveStamp.error} /> : null}
    </div>
  );
}

/**
 * Why a verdict did not land, with the row still on screen.
 *
 * The `503` means git is there and would not say what this decision is anchored to; *está como
 * quero* is the only verdict the code moving can falsify, so it may not be recorded without
 * knowing what it is watching. It is transient, a second attempt works, and the owner did nothing
 * wrong, so the copy must not blame them.
 */
function Refused({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return <ErrorNote>The {DAEMON_NAME} gave no reply, so nothing was recorded.</ErrorNote>;
  }

  if (error.status === 503) {
    return (
      <ErrorNote>
        Git would not say what this decision is anchored to just now, so the green was not
        recorded. Nothing you asked for was wrong. Try again in a moment.
      </ErrorNote>
    );
  }
  if (error.status === 404) {
    return (
      <ErrorNote>
        That decision is not yours to stamp now: it belongs to another project, or nobody approved
        it.
      </ErrorNote>
    );
  }
  if (error.status === 400) {
    return <ErrorNote>A part-way stamp needs a note, and this one arrived empty.</ErrorNote>;
  }
  return <ErrorNote>{error.detail}</ErrorNote>;
}
