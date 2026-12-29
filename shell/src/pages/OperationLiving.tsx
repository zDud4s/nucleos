// The operation page's home: the living logo, filling the page. Its zoom is in the address.
import { useNavigate } from "@tanstack/react-router";
import { useLivingFeed } from "../diagrams/living/data";
import type { LivingRoute } from "../diagrams/living/types";
import { LivingView } from "../diagrams/living/view";
import { livingSearch, type OperationSearch } from "./operationSearch";
import "./OperationLiving.css";

export function LivingHome({ search }: { search: OperationSearch }) {
  const feed = useLivingFeed();
  const navigate = useNavigate();
  const route: LivingRoute = {
    project: search.focus,
    tree: search.ring,
    branch: search.lane,
    range: search.span,
    page: search.fold,
  };
  const onRoute = (next: LivingRoute, options?: { replace?: boolean }) =>
    void navigate({ to: "/operation", search: livingSearch(next) as never, replace: options?.replace === true });

  return (
    <div className="living-page">
      <h1 className="sr-only">Operação</h1>
      <LivingView feed={feed} route={route} onRoute={onRoute} />
    </div>
  );
}
