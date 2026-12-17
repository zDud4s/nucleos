import { useMemo, useState, type ReactNode } from "react";
import { useNavigate, useParams } from "@tanstack/react-router";
import { useQueryClient } from "@tanstack/react-query";
import { AGENT_CAPABILITIES, proposedCapabilities, type AgentEngine, type AgentRequest } from "../../data/agents";
import { useAreas } from "../../data/areas";
import { keys } from "../../data/keys";
import type { Proposal } from "../../data/system";
import { parseActionPayload, useHireRecruit, useRecruitProposals } from "../../data/teams";
import { Button, Checkbox, Field, PageHeader, Select } from "../../ui";
import "./waiting-recruit.css";

/** What the catalogue accepts for `engine`. */
const ENGINES: AgentEngine[] = ["claude", "codex", "local"];

/** Every editable field of a recruitment, seeded from the proposed `AgentRequest`. */
function seed(raw: string | null): { form: AgentRequest; area: string } | null {
  if (raw === null) return null;
  const parsed = parseActionPayload(raw);
  if (parsed === null) return null;
  const text = (value: unknown): string => (typeof value === "string" ? value : "");
  return {
    form: {
      name: text(parsed.name),
      speciality: text(parsed.speciality),
      prompt: text(parsed.prompt),
      engine: text(parsed.engine),
      model: typeof parsed.model === "string" ? parsed.model : null,
      capabilities: proposedCapabilities(parsed),
    },
    area: text(parsed.area),
  };
}

/** Keeps a proposed value the daemon may refuse, marked, so the refusal can say why. */
function OptionsWith({ current, known }: { current: string; known: string[] }): ReactNode {
  return (
    <>
      {!known.includes(current) && <option value={current}>{current === "" ? "none proposed" : `${current} (not accepted)`}</option>}
      {known.map((value) => (
        <option key={value} value={value}>
          {value}
        </option>
      ))}
    </>
  );
}

/** `/waiting/recruit/$id`: the proposed recruit's fields, editable, and Hire with what is there. */
export function RecruitEdit(): ReactNode {
  const params = useParams({ strict: false }) as { id?: string };
  const id = Number(params.id);
  const recruits = useRecruitProposals();
  const proposal = (recruits.data ?? []).find((p) => p.id === id);
  if (proposal === undefined) {
    return (
      <>
        <PageHeader title="Recruit" />
        <p className="wp-none">{recruits.isLoading ? "Loading" : "No longer waiting."}</p>
        <BackButton />
      </>
    );
  }
  return <RecruitForm key={proposal.id} proposal={proposal} />;
}

function BackButton(): ReactNode {
  const navigate = useNavigate();
  return (
    <Button variant="ghost" onClick={() => void navigate({ to: "/waiting" })}>
      Back
    </Button>
  );
}

function RecruitForm({ proposal }: { proposal: Proposal }): ReactNode {
  const navigate = useNavigate();
  const client = useQueryClient();
  const hire = useHireRecruit();
  const seeded = useMemo(() => seed(proposal.tool_input), [proposal.tool_input]);
  const [form, setForm] = useState<AgentRequest | null>(seeded?.form ?? null);
  const [pickedArea, setPickedArea] = useState<string | null>(null);
  const proposedArea = seeded?.area ?? "";
  const area = pickedArea ?? proposedArea;
  const areas = useAreas();
  const areaOptions = useMemo(() => {
    const slugs = (areas.data ?? []).map((row) => row.slug);
    return proposedArea === "" || slugs.includes(proposedArea) ? slugs : [proposedArea, ...slugs];
  }, [areas.data, proposedArea]);

  const idFor = (name: string) => `recruit-${proposal.id}-${name}`;
  const set = <K extends keyof AgentRequest>(key: K, value: AgentRequest[K]) =>
    setForm((current) => (current === null ? current : { ...current, [key]: value }));

  const doHire = () => {
    if (form === null) return;
    hire.mutate(
      { proposalId: proposal.id, hire: form, ...(proposedArea !== "" && area !== proposedArea ? { area } : {}) },
      {
        onSuccess: () => {
          void client.invalidateQueries({ queryKey: keys.waiting.all });
          void navigate({ to: "/waiting" });
        },
      },
    );
  };

  return (
    <>
      <PageHeader title={proposal.team_name ? `Recruit for ${proposal.team_name}` : "Recruit"} />
      {form === null ? (
        <p className="waiting-payload-raw">{proposal.tool_input ?? "Nothing was proposed."}</p>
      ) : (
        <div className="waiting-recruit-form">
          {proposedArea !== "" && (
            <Field label="Area">
              <Select block id={idFor("area")} value={area} onChange={(e) => setPickedArea(e.target.value)}>
                {areaOptions.map((slug) => (
                  <option key={slug} value={slug}>
                    {slug}
                  </option>
                ))}
              </Select>
            </Field>
          )}
          <Field label="Name">
            <input id={idFor("name")} value={form.name} onChange={(e) => set("name", e.target.value)} />
          </Field>
          <Field label="Speciality">
            <input id={idFor("speciality")} value={form.speciality} onChange={(e) => set("speciality", e.target.value)} />
          </Field>
          <Field label="Prompt">
            <textarea id={idFor("prompt")} rows={6} value={form.prompt} onChange={(e) => set("prompt", e.target.value)} />
          </Field>
          <Field label="Engine">
            <Select block id={idFor("engine")} value={form.engine} onChange={(e) => set("engine", e.target.value)}>
              <OptionsWith current={form.engine} known={ENGINES} />
            </Select>
          </Field>
          <Field label="Model">
            <input
              id={idFor("model")}
              placeholder="engine default"
              value={form.model ?? ""}
              onChange={(e) => set("model", e.target.value === "" ? null : e.target.value)}
            />
          </Field>
          <div className="waiting-recruit-group">
            <span className="ui-field-label" id={idFor("capabilities-label")}>
              Capabilities
            </span>
            <div className="waiting-recruit-caps" role="group" aria-labelledby={idFor("capabilities-label")}>
              {[...AGENT_CAPABILITIES, ...form.capabilities.filter((c) => !(AGENT_CAPABILITIES as readonly string[]).includes(c))].map((capability) => (
                <Checkbox
                  key={capability}
                  label={capability}
                  checked={form.capabilities.includes(capability)}
                  onChange={(e) =>
                    set("capabilities", e.target.checked ? [...form.capabilities, capability] : form.capabilities.filter((c) => c !== capability))
                  }
                />
              ))}
            </div>
          </div>
        </div>
      )}
      <div className="waiting-recruit-actions">
        <Button variant="approve" disabled={hire.isPending || form === null} onClick={doHire}>
          Hire
        </Button>
        <BackButton />
      </div>
      {hire.isError && (
        <p className="wp-none" role="alert">
          {hire.error.message}
        </p>
      )}
    </>
  );
}
