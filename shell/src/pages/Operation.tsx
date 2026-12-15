// §spec diagramas-vivos D1 + D5: the operation page. The Journey strip, and the place capacity plugs into.
import { useNavigate } from "@tanstack/react-router";
import type { ReactNode } from "react";
import { useProjects } from "../data/system";
import { Capacity } from "../diagrams/capacity/Capacity";
import { useOpsLive, useOpsSnapshot } from "../diagrams/common/useOps";
import { JourneyStrip } from "../diagrams/journey/JourneyStrip";
import type { StageDef } from "../diagrams/journey/model";
import { PageHeader } from "../ui/PageHeader";

/** Where D5 (capacity) mounts; its own branch passes the content. */
export function CapacitySlot({ children }: { children?: ReactNode }) {
  return (
    <section aria-label="capacity" data-slot="capacity">
      {children}
    </section>
  );
}

export function Operation() {
  const live = useOpsLive();
  // The fetched snapshot covers the moment before the stream's first frame.
  const fetched = useOpsSnapshot();
  const snapshot = live.snapshot ?? fetched.snapshot;
  const projects = useProjects().data ?? [];
  const project = projects.find((p) => p.project_id === "nucleos") ?? projects[0];
  const navigate = useNavigate();

  const openStage = (stage: StageDef) => {
    if (project === undefined) {
      void navigate({ to: "/projects" });
      return;
    }
    void navigate({
      to: "/projects/$projectId/$view",
      params: { projectId: project.project_id, view: "map" },
      // The route's own validator keeps `view` and `entity` (router.tsx).
      search: { view: "states", entity: stage.entity } as never,
    });
  };

  return (
    <>
      <PageHeader title="Operation" />
      <JourneyStrip
        snapshot={snapshot}
        recent={live.recent}
        store={live.store}
        onOpenStage={openStage}
        onOpenAwaiting={() => void navigate({ to: "/waiting" })}
      />
      <CapacitySlot>
        <Capacity snapshot={snapshot} recent={live.recent} store={live.store} />
      </CapacitySlot>
    </>
  );
}
