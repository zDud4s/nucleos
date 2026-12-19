// §spec diagramas-vivos §7 piece D: the action that fixes a marked item, wired to the ones piece C offers.
import { useCancelVcsRequest } from "../actions/api";
import { Button } from "../../ui";
import type { PendingItem } from "../root/model";
import { fixFor } from "./model";

export function StaleAction({ item, onOpen }: { item: PendingItem; onOpen: (item: PendingItem) => void }) {
  const cancel = useCancelVcsRequest();
  if (item.stale === null) return null;
  const { kind, id } = item.token;
  if (fixFor(kind, id) === "cancel_request") {
    return (
      <Button variant="ghost" disabled={cancel.isPending} onClick={() => cancel.mutate(Number(id))}>
        Cancel request
      </Button>
    );
  }
  return (
    <Button variant="ghost" onClick={() => onOpen(item)}>
      Open controls
    </Button>
  );
}
