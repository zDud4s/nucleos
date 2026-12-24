import { useState } from "react";
import { useTreeContextFit, type FitNode, type TreeContextFit } from "../data/context-fit";
import { ErrorNote, Field, Select, Skeleton, StaleNote, StatCard, Table, Td, Th } from "../ui";
import { unreachable } from "./sections";

/**
 * One tree's context fit: the aggregate of its cards and the card of each node, from
 * `GET /trees/{id}/context-fit`. The trees offered are those of the window's recent nodes,
 * newest first, and the newest is shown until another is picked.
 */
export function TreeContextFitPanel({ trees }: { trees: string[] }) {
  const [picked, setPicked] = useState<string | null>(null);
  const tree = picked !== null && trees.includes(picked) ? picked : trees[0];
  return (
    <>
      <Field label="Tree">
        <Select value={tree} onChange={(event) => setPicked(event.target.value)}>
          {trees.map((id) => (
            <option key={id} value={id}>
              {id}
            </option>
          ))}
        </Select>
      </Field>
      <TreeFit treeId={tree} />
    </>
  );
}

function TreeFit({ treeId }: { treeId: string }) {
  const report = useTreeContextFit(treeId);
  const data = report.data;
  if (data === undefined) {
    return report.isError ? (
      <ErrorNote onRetry={() => void report.refetch()} retryLabel="Try again">
        {unreachable("this tree's context fit")}
      </ErrorNote>
    ) : (
      <Skeleton label="Loading tree context fit" lines={4} />
    );
  }
  return (
    <>
      {report.isError ? <StaleNote dataUpdatedAt={report.dataUpdatedAt} /> : null}
      <TreeBody data={data} />
    </>
  );
}

function TreeBody({ data }: { data: TreeContextFit }) {
  const { aggregate, nodes } = data;
  const worst = aggregate.worst_node;
  return (
    <>
      <div className="an-metrics">
        <StatCard
          label="Fit share of this tree"
          value={`${Math.round(aggregate.fit_fraction * 100)}%`}
          detail={`under ${aggregate.under} · over ${aggregate.over} · split ${aggregate.split}, of ${aggregate.nodes} nodes`}
        />
        <StatCard
          label="Tokens per node"
          value={String(Math.round(aggregate.tokens_per_node))}
          detail={`${aggregate.tokens} tokens in the tree`}
        />
        <StatCard
          label="Worst node"
          value={worst === null ? undefined : worst.node_id}
          detail={worst === null ? "every node fit" : worst.signals.join(", ")}
        />
      </div>
      <Table label="Node cards of this tree">
        <thead>
          <tr>
            <Th>Node</Th>
            <Th>Verdict</Th>
            <Th>Given</Th>
            <Th>Used</Th>
            <Th>Evidence</Th>
          </tr>
        </thead>
        <tbody>
          {nodes.map((node) => (
            <CardRow key={node.node_id} node={node} />
          ))}
        </tbody>
      </Table>
    </>
  );
}

function CardRow({ node }: { node: FitNode }) {
  return (
    <tr>
      <Td>{node.node_id}</Td>
      <Td>{node.verdicts.join(", ")}</Td>
      <Td>{summary(node.given)}</Td>
      <Td>{summary(node.used)}</Td>
      <Td>{node.evidence.map((item) => `${item.signal} ${item.value} vs ${item.threshold}`).join(" · ")}</Td>
    </tr>
  );
}

function summary(record: Record<string, unknown>): string {
  return Object.entries(record)
    .filter(([, value]) => value !== null)
    .map(([key, value]) => `${key} ${typeof value === "object" ? JSON.stringify(value) : String(value)}`)
    .join(" · ");
}
