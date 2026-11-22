import { useCentralProjects } from "../data/central";
import { UI_LOCALE } from "../lib/locale";
import { SectionTitle } from "../ui/SectionTitle";
import { Tip } from "../ui";

function syncedAt(at: string | null): string {
  if (at === null) return "never";
  const date = new Date(at);
  return Number.isNaN(date.getTime()) ? at : date.toLocaleString(UI_LOCALE, { hour12: false });
}

/**
 * Every project of every node, once each, with the machines that hold it. Labels only: the sync
 * time and the number of rows still waiting to be sent are behind a tip, and an outdated verdict is
 * a short label whose reason is in a tip. Nothing at all for a node that never joined a central.
 */
export function CentralProjects() {
  const { data } = useCentralProjects();
  if (data === undefined || data === null || (data.synced_at === null && data.projects.length === 0)) {
    return null;
  }

  return (
    <section aria-label="All projects" className="mt-10 flex flex-col gap-2">
      <div className="flex items-baseline gap-3 px-3">
        <SectionTitle level={2}>All projects</SectionTitle>
        <Tip name="Sync state" tip={`Synced ${syncedAt(data.synced_at)} · ${data.pending} pending`} />
        {data.outdated && (
          <Tip name="Outdated" tip={data.outdated_reason ?? "Outdated"}>
            <span data-tone="danger" className="text-xs text-tone-danger-fg">
              Outdated
            </span>
          </Tip>
        )}
      </div>
      <ul className="m-0 list-none p-0">
        {data.projects.map((project) => (
          <li
            key={project.project_uid}
            className="flex flex-wrap items-baseline gap-x-3 gap-y-1 border-t border-border px-3 py-2"
          >
            <span className="font-display text-base font-medium">{project.slug}</span>
            {project.machines.map((machine) => (
              <span key={machine.machine_id} className="font-mono text-xs text-text-muted">
                {machine.name}
              </span>
            ))}
          </li>
        ))}
      </ul>
    </section>
  );
}
