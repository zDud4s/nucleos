// §spec agente-nas-abas-do-dono
import { useOwnerTabActions, type OwnerTabRow } from "../data/browser-owner-agent";
import { Button, toastManager } from "../ui";

/**
 * The strip above a bound owner tab while the agent drives it (Retomar) or the person has paused
 * it (Devolver). The state shown is always the daemon's row: a press only asks, and the bar changes
 * once the daemon has answered and the rows were refetched.
 */
export function OwnerAgentBar({ row }: { row: OwnerTabRow }) {
  const { pause, resume } = useOwnerTabActions();
  const fail = () => toastManager.add({ type: "error", title: "Could not change who drives the tab" });
  if (row.state === "human") {
    return (
      <div className="browser-agent-bar" data-mode="human">
        <span>Em pausa</span>
        <Button type="button" disabled={resume.isPending} onClick={() => resume.mutate(row.tab, { onError: fail })}>
          Devolver
        </Button>
      </div>
    );
  }
  return (
    <div className="browser-agent-bar" data-mode="agent">
      <span>Agente a conduzir</span>
      <Button type="button" disabled={pause.isPending} onClick={() => pause.mutate(row.tab, { onError: fail })}>
        Retomar
      </Button>
    </div>
  );
}
