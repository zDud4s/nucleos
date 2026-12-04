import { useEffect, useMemo, useState } from "react";
import { AGENT_CAPABILITIES, proposedCapabilities, sameCapabilities, type AgentEngine, type AgentRequest } from "../../data/agents";
import type { Proposal } from "../../data/system";
import { useAreas } from "../../data/areas";
import { parseActionPayload, useHireRecruit } from "../../data/teams";
import { useRejectProposal } from "../../data/waiting";
import { Badge, Button, Callout, ConfirmButton, Field, RelativeTime, Row, Rows, Select, Tip, Checkbox } from "../../ui";
import type { Reading } from "./reading";
import { DecisionRefusal, QUEUES, Queue, Reasoning, dense, useOrderFreeze } from "./shared";
import { DepartmentContext, hasDepartmentContext } from "./TeamActions";

/* ---------------------------------------------------------- 4. recruitment -- */

/**
 * The specialists directors ask for, editable at the moment of decision.
 *
 * Unlike everything else in this queue, this is the one approval a person may
 * correct before granting it — `agent::validate` runs over what was approved,
 * not over what was proposed.
 */
export function RecruitmentSection({ view }: { view: Reading<Proposal> }) {
  const rows = view.rows ?? [];
  const { items, onArmedChange } = useOrderFreeze(
    rows,
    (proposal) => proposal.id,
  );

  return (
    <Queue
      id={QUEUES.recruits.id}
      title={QUEUES.recruits.title}
      view={view}
      what="the recruitment requests"
      count={items.length}
      says={QUEUES.recruits.says}
    >
      <Rows label={QUEUES.recruits.title} className={dense(items.length) ? "waiting-dense" : undefined}>
        {items.map((proposal) => (
          <RecruitmentCard
            key={proposal.id}
            proposal={proposal}
            count={items.length}
            onArmedChange={onArmedChange}
          />
        ))}
      </Rows>
    </Queue>
  );
}

/** What the catalogue accepts for `engine` — the same lists `Agents.tsx` offers. */
const RECRUIT_ENGINES: AgentEngine[] = ["claude", "codex", "local"];

/**
 * A select's options, keeping whatever the director proposed even when it is not one of them.
 *
 * A director can propose a value the daemon refuses (`read_only` is the usual one). Dropping it
 * would show the first option as if it had been proposed; keeping it, marked, shows what was
 * asked for and lets the hire's refusal say why.
 */
function OptionsWith({ current, known }: { current: string; known: string[] }) {
  return (
    <>
      {!known.includes(current) && (
        <option value={current}>
          {current === "" ? "none proposed" : `${current} (not accepted)`}
        </option>
      )}
      {known.map((value) => (
        <option key={value} value={value}>
          {value}
        </option>
      ))}
    </>
  );
}

/** Every editable field of a recruitment, seeded once from the proposed `AgentRequest`. */
function seedRecruitForm(raw: string | null): AgentRequest | null {
  if (raw === null) return null;
  const parsed = parseActionPayload(raw);
  if (parsed === null) return null;
  const text = (value: unknown): string =>
    typeof value === "string" ? value : "";
  return {
    name: text(parsed.name),
    speciality: text(parsed.speciality),
    prompt: text(parsed.prompt),
    engine: text(parsed.engine),
    model: typeof parsed.model === "string" ? parsed.model : null,
    capabilities: proposedCapabilities(parsed),
  };
}

/**
 * The area a recruit was proposed into, and whether approving it creates that area.
 *
 * The owner may pick another existing area; the approve body carries it only when it differs.
 */
function proposedArea(raw: string | null): { area: string; isNew: boolean } | null {
  if (raw === null) return null;
  const parsed = parseActionPayload(raw);
  if (parsed === null || typeof parsed.area !== "string" || parsed.area === "") return null;
  return { area: parsed.area, isNew: parsed.area_is_new === true };
}

function RecruitmentCard({
  proposal,
  count,
  onArmedChange,
}: {
  proposal: Proposal;
  /** How many rows the list has, which is what decides how tight this one is. */
  count: number;
  onArmedChange: (armed: boolean) => void;
}) {
  const hire = useHireRecruit();
  const reject = useRejectProposal();
  // Seed once: a poll tick landing mid-edit must not overwrite what the person
  // has already typed, so the effect only ever sets the form while it is null.
  const [form, setForm] = useState<AgentRequest | null>(null);
  // The proposal text the form was seeded from. A later poll can bring a different one (the
  // director revised the request); the form stays as typed, and this is what says it is behind.
  const [seededFrom, setSeededFrom] = useState<string | null>(null);
  useEffect(() => {
    if (form !== null) return;
    setForm(seedRecruitForm(proposal.tool_input));
    setSeededFrom(proposal.tool_input);
  }, [form, proposal.tool_input]);
  const proposalChanged = form !== null && proposal.tool_input !== seededFrom;
  const proposed = useMemo(() => seedRecruitForm(seededFrom), [seededFrom]);
  const area = useMemo(() => proposedArea(proposal.tool_input), [proposal.tool_input]);
  // The owner may file the hire under another existing area; null means "as proposed".
  const areas = useAreas();
  const [pickedArea, setPickedArea] = useState<string | null>(null);
  const chosenArea = pickedArea ?? area?.area ?? "";
  const areaOptions = useMemo(() => {
    const slugs = (areas.data ?? []).map((row) => row.slug);
    return area === null || slugs.includes(area.area) ? slugs : [area.area, ...slugs];
  }, [areas.data, area]);

  function loadChangedProposal() {
    setForm(seedRecruitForm(proposal.tool_input));
    setSeededFrom(proposal.tool_input);
    // The reader asked for the new values: put them where the edit starts.
    window.requestAnimationFrame(() =>
      document.getElementById(`recruit-${proposal.id}-name`)?.focus(),
    );
  }

  function field<K extends keyof AgentRequest>(key: K, value: AgentRequest[K]) {
    setForm((current) =>
      current === null ? current : { ...current, [key]: value },
    );
  }

  const idFor = (name: string) => `recruit-${proposal.id}-${name}`;
  // The caution about engine and tool policy used to be a paragraph between the fields, on
  // every card, all the time. It is help for two fields, so it belongs to those two fields:
  // read out when either takes focus, and on hover for anybody with a pointer.
  const carefulId = idFor("careful");
  const carefulChanged =
    form !== null &&
    proposed !== null &&
    (form.engine !== proposed.engine || !sameCapabilities(form.capabilities, proposed.capabilities));
  const careful =
    "Engine and capabilities are the two fields a director gets wrong most often. They are also what costs money per turn and what widens what this agent can reach.";

  const context = hasDepartmentContext(proposal);

  return (
    <Row
      className={context ? "waiting-card waiting-item waiting-item-split" : "waiting-card waiting-item"}
      dense={dense(count)}
    >
      <div className="waiting-item-main">
        <div className="waiting-card-head">
          <span className="waiting-card-id" tabIndex={-1} data-waiting-heading>recruit #{proposal.id}</span>
          <RelativeTime at={proposal.created_at} />
          {form !== null && <Tip tip={careful} name="About engine and capabilities" persist />}
        </div>
        <Reasoning>
          {proposal.reasoning.trim() === ""
            ? "nothing was recorded about why"
            : proposal.reasoning}
        </Reasoning>
        {form === null ? (
          <p className="waiting-payload-raw">
            {proposal.tool_input ?? "nothing was proposed"}
          </p>
        ) : (
          // The one card in this queue that is a form. The fields are the only boxes in it:
          // wrapping them in a second one would put a frame round a frame.
          <>
            {proposalChanged && (
              <Callout tone="pending" role="status">
                The director changed this proposal after you opened it. The fields below still hold
                the earlier values.{" "}
                <Button variant="quiet" onClick={loadChangedProposal}>
                  Load the new proposal
                </Button>
              </Callout>
            )}
            {area !== null && (
              <div data-testid="recruit-area">
                <Field label="Area">
                  <Select
                    block
                    id={idFor("area")}
                    title="Approving files the agent under this area. The proposed area is created if it is new."
                    value={chosenArea}
                    onChange={(event) => setPickedArea(event.target.value)}
                  >
                    {areaOptions.map((slug) => (
                      <option key={slug} value={slug}>
                        {slug}
                      </option>
                    ))}
                  </Select>
                </Field>
                {area.isNew && chosenArea === area.area && (
                  <Badge
                    tone="pending"
                    title="No existing area fits, so approving this creates it and starts a study."
                  >
                    New
                  </Badge>
                )}
              </div>
            )}
            <div className="waiting-recruit">
              <div className="waiting-recruit-form">
                <Field label="Name">
                  <input
                    id={idFor("name")}
                    value={form.name}
                    onChange={(event) => field("name", event.target.value)}
                  />
                </Field>
                {/* `Field` renders its own wrapper and takes no class, so the grid span rides on
                    a wrapper of ours. */}
                <div className="waiting-recruit-span-2">
                  <Field label="Speciality">
                    <input
                      id={idFor("speciality")}
                      value={form.speciality}
                      onChange={(event) => field("speciality", event.target.value)}
                    />
                  </Field>
                </div>
                <div className="waiting-recruit-span-all">
                  <Field label="Prompt">
                    <textarea
                      id={idFor("prompt")}
                      rows={4}
                      value={form.prompt}
                      onChange={(event) => field("prompt", event.target.value)}
                    />
                  </Field>
                </div>
                <Field label="Engine">
                  <Select
                    block
                    id={idFor("engine")}
                    aria-describedby={carefulId}
                    value={form.engine}
                    onChange={(event) => field("engine", event.target.value)}
                  >
                    <OptionsWith current={form.engine} known={RECRUIT_ENGINES} />
                  </Select>
                </Field>
                <Field label="Model">
                  <input
                    id={idFor("model")}
                    placeholder="engine default"
                    value={form.model ?? ""}
                    onChange={(event) =>
                      field(
                        "model",
                        event.target.value === "" ? null : event.target.value,
                      )
                    }
                  />
                </Field>
                <div className="ui-field">
  <span className="ui-field-label" id={idFor("capabilities-label")}>
    Capabilities
  </span>
  <div
    className="waiting-recruit-input-careful"
    id={idFor("capabilities")}
    role="group"
    aria-labelledby={idFor("capabilities-label")}
    aria-describedby={carefulId}
  >
    {[...AGENT_CAPABILITIES, ...form.capabilities.filter((held) => !(AGENT_CAPABILITIES as readonly string[]).includes(held))].map((capability) => (
      <label key={capability} style={{ display: "inline-flex", gap: 4, marginRight: 12 }}>
        <Checkbox
          checked={form.capabilities.includes(capability)}
          onChange={(event) =>
            field(
              "capabilities",
              event.target.checked
                ? [...form.capabilities, capability]
                : form.capabilities.filter((held) => held !== capability),
            )
          }
        />
        <span>{capability}</span>
      </label>
    ))}
  </div>
</div>
                {/* The caution is the two fields' description for assistive tech only; sighted
                    readers get it from the Tip beside the card id. */}
                <p className="sr-only" id={carefulId}>
                  {careful}
                  {carefulChanged && " Changed from what the director proposed."}
                </p>
                {carefulChanged && (
                  <p className="waiting-recruit-careful waiting-recruit-careful-changed waiting-recruit-span-all">
                    Changed from proposal
                  </p>
                )}
              </div>
            </div>
          </>
        )}
        <div className="waiting-cluster">
          <ConfirmButton
            label="Hire"
            confirmLabel="Hire and add them to the roster"
            variant="approve"
            disabled={hire.isPending || form === null}
            onArmedChange={onArmedChange}
            onConfirm={() => {
              if (form !== null)
                hire.mutate({
                  proposalId: proposal.id,
                  hire: form,
                  // Sent only when it differs from the proposal, so an unchanged hire is as before.
                  ...(area !== null && chosenArea !== area.area ? { area: chosenArea } : {}),
                });
            }}
          />
          <ConfirmButton
            label="Decline"
            confirmLabel="Decline: the team may ask again"
            variant="ghost"
            disabled={reject.isPending}
            onArmedChange={onArmedChange}
            onConfirm={() => reject.mutate(proposal.id)}
          />
        </div>
        {hire.isSuccess && hire.data !== undefined && (
          <p className="waiting-outcome" role="status">
            agent {hire.data.agent_id} is hired and on the roster
          </p>
        )}
        {hire.isError && <DecisionRefusal error={hire.error} trustProse />}
        {reject.isError && (
          <DecisionRefusal error={reject.error} trustProse={false} />
        )}
      </div>
      {context && (
        <div className="waiting-item-context">
          <DepartmentContext proposal={proposal} />
        </div>
      )}
    </Row>
  );
}
