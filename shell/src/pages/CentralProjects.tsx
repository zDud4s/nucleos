import { useCentralMachines, useCentralProjects } from "../data/central";
import { refusalLabel, useTakeProject } from "../data/holder";
import { UI_LOCALE } from "../lib/locale";
import { SectionTitle } from "../ui/SectionTitle";
import { Button, Tip } from "../ui";

function syncedAt(at: string | null): string {
  if (at === null) return "never";
  const date = new Date(at);
  return Number.isNaN(date.getTime())
    ? at
    : date.toLocaleString(UI_LOCALE, { hour12: false });
}

/**
 * Every project of every node, once each, with the machines that hold it. Labels only: the sync
 * time and the number of rows still waiting to be sent are behind a tip, and an outdated verdict is
 * a short label whose reason is in a tip. Nothing at all for a node that never joined a central.
 */
export function CentralProjects() {
  const { data } = useCentralProjects();
  const machines = useCentralMachines().data?.machines;
  const take = useTakeProject();
  // The first machine of `/central/machines` is this one.
  const hereId = Array.isArray(machines) ? machines[0]?.machine_id : undefined;
  if (
    data === undefined ||
    data === null ||
    (data.synced_at === null && data.projects.length === 0)
  ) {
    return null;
  }

  return (
    <section aria-label="All projects" className="mt-10 flex flex-col gap-2">
      <div className="flex items-baseline gap-3 px-3">
        <SectionTitle level={2}>All projects</SectionTitle>
        <Tip
          name="Sync state"
          tip={`Synced ${syncedAt(data.synced_at)} · ${data.pending} pending`}
        />
        {data.outdated && (
          <Tip name="Outdated" tip={data.outdated_reason ?? "Outdated"}>
            <span data-tone="danger" className="text-xs text-tone-danger-fg">
              Outdated
            </span>
          </Tip>
        )}
      </div>
      <ul className="m-0 list-none p-0">
        {data.projects.map((project) => {
          const holder = project.holder ?? null;
          return (
            <li
              key={project.project_uid}
              className="flex flex-wrap items-baseline gap-x-3 gap-y-1 border-t border-border px-3 py-2"
            >
              <span className="font-display text-base font-medium">
                {project.slug}
              </span>
              {project.machines.map((machine) => {
                const held = holder?.machine_id === machine.machine_id;
                return (
                  <span
                    key={machine.machine_id}
                    title={held ? "Holder" : undefined}
                    className={`font-mono text-xs ${held ? "font-semibold text-text" : "text-text-muted"}`}
                  >
                    {machine.name}
                  </span>
                );
              })}
              {holder !== null &&
                !project.machines.some(
                  (m) => m.machine_id === holder.machine_id,
                ) && (
                  <span
                    title="Holder"
                    className="font-mono text-xs font-semibold"
                  >
                    {(Array.isArray(machines) ? machines : []).find(
                      (m) => m.machine_id === holder?.machine_id,
                    )?.name ?? holder?.machine_id}
                  </span>
                )}
              {holder !== null &&
                hereId !== undefined &&
                holder.machine_id !== hereId && (
                  <Button
                    variant="ghost"
                    disabled={take.isPending}
                    onClick={() =>
                      take.mutate({ uid: project.project_uid, machine: "here" })
                    }
                  >
                    Take
                  </Button>
                )}
              {take.isError && take.variables?.uid === project.project_uid && (
                <span
                  data-tone="danger"
                  className="text-xs text-tone-danger-fg"
                  title={refusalLabel(take.error).detail}
                >
                  {refusalLabel(take.error).label}
                </span>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
