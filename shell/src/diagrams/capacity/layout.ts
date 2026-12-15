import { roundedPath, type Pt } from "../common/encoding";

export const COLUMN_W = 340;
export const HEAD_H = 44;
export const ROW_H = 56;
export const QUEUE_X = 56;
export const SLOT_X = 260;
export const NODE_R = 9;
export const FREE_R = 6;
export const MAX_ROWS = 6;

export const rowY = (row: number): number => HEAD_H + 16 + row * ROW_H;

/** Queue -> slots, along the first row of a column. */
export function lanePoints(column: number): [Pt, Pt] {
  const x = column * COLUMN_W;
  return [
    { x: x + QUEUE_X + NODE_R + 6, y: rowY(0) },
    { x: x + SLOT_X - NODE_R - 6, y: rowY(0) },
  ];
}

/** Running -> back to the queued unit on `row`: a loop under the lane, 45 degrees only, no arrow. */
export function returnPoints(column: number, row: number): Pt[] {
  const x = column * COLUMN_W;
  const y = rowY(row);
  const left = x + QUEUE_X + NODE_R + 4;
  const right = x + SLOT_X - NODE_R - 4;
  // Shallow enough to stay above the node labels; the reason sits between the lane and the loop.
  const drop = 10;
  return [
    { x: right, y: y + 4 },
    { x: right - drop, y: y + 4 + drop },
    { x: left + drop, y: y + 4 + drop },
    { x: left, y: y + 4 },
  ];
}

export const returnPath = (column: number, row: number): string => roundedPath(returnPoints(column, row));
