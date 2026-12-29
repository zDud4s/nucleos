import type { CSSProperties, ReactNode } from "react";
import { Row, Rows, Table, Td, Th } from "../ui";

/*
  Loading shapes for the System tab's lists, drawn on the loaded rows' own
  classes (`sy-backup-row`, `sy-token-row`), so a row has the same grid, pitch
  and insets whether it is a bar or a snapshot. Everything here is `aria-hidden` under a
  `role="status"` wrapper with a visually hidden label, like `ui/Skeleton`.
*/

const bar = (width: string, style?: CSSProperties) => (
  <span className="ui-skeleton-bar" style={{ width, ...style }} />
);

function Shell({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div role="status" aria-busy="true">
      <span className="sr-only">{label}</span>
      <div aria-hidden="true">{children}</div>
    </div>
  );
}

/** The backups list: when over its file name | size | restore, `count` rows. */
export function BackupRowsSkeleton({ label, count = 5 }: { label: string; count?: number }) {
  return (
    <Shell label={label}>
      <Rows label={label}>
        {Array.from({ length: count }, (_, i) => (
          <Row key={i} className="sy-backup-row">
            <div className="sy-backup-what">
              <span className="sy-backup-when">{bar("3.25rem")}</span>
              <span className="sy-backup-name">{bar("60%")}</span>
            </div>
            <span className="sy-backup-meta">{bar("3rem")}</span>
            <div className="sy-backup-action">{bar("6.5rem", { height: "1rem" })}</div>
          </Row>
        ))}
      </Rows>
    </Shell>
  );
}

/** The API tokens and paired devices lists: name | level | when | revoke, `count` rows. */
export function TokenRowsSkeleton({ label, count = 3 }: { label: string; count?: number }) {
  return (
    <Shell label={label}>
      <div className="sy-list-scroll">
        <Rows label={label}>
          {Array.from({ length: count }, (_, i) => (
            <Row key={i} className="sy-token-row">
              <span className="sy-token-name">{bar("40%")}</span>
              <span className="sy-token-meta">{bar("4rem")}</span>
              <span className="sy-token-meta">{bar("6rem")}</span>
              <div className="sy-token-action">{bar("3.5rem", { height: "1rem" })}</div>
            </Row>
          ))}
        </Rows>
      </div>
    </Shell>
  );
}

/** The PII tally: its real column heads over `count` rows of three bars. */
export function PiiTableSkeleton({ label, count = 5 }: { label: string; count?: number }) {
  return (
    <Shell label={label}>
      <Table label={label}>
        <thead>
          <tr>
            <Th>Column</Th>
            <Th>Class</Th>
            <Th num>Count</Th>
          </tr>
        </thead>
        <tbody>
          {Array.from({ length: count }, (_, i) => (
            <tr key={i}>
              <Td>{bar("70%")}</Td>
              <Td>{bar("50%")}</Td>
              <Td num>{bar("2rem", { marginLeft: "auto" })}</Td>
            </tr>
          ))}
        </tbody>
      </Table>
    </Shell>
  );
}
