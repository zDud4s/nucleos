import { isApiRefusal } from "../data/client";
import type { Agent } from "../data/agents";
import { useAreas, useSetAgentArea } from "../data/areas";
import { RefusalNote, Select, Tip } from "../ui";

/** The area an agent works in: its principles are injected into the agent's prompt. */
export function AgentArea({ agent }: { agent: Agent }) {
  const areas = useAreas();
  const setArea = useSetAgentArea();
  const rows = areas.data ?? [];
  const current = agent.area ?? "";
  const unknown = current !== "" && !rows.some((row) => row.slug === current);

  return (
    <>
      <Select
        aria-label="Area"
        density="sm"
        value={current}
        disabled={setArea.isPending}
        onChange={(event) => setArea.mutate({ agentId: agent.id, area: event.target.value || null })}
      >
        <option value="">None</option>
        {unknown && <option value={current}>{current}</option>}
        {rows.map((row) => (
          <option key={row.slug} value={row.slug}>
            {row.display_name}
          </option>
        ))}
      </Select>
      <Tip name="Area" tip="The principles of this area are injected into this agent's prompt." />
      {setArea.isError && isApiRefusal(setArea.error) && <RefusalNote refusal={setArea.error} />}
    </>
  );
}
