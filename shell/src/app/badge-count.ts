/** A footer count as drawn: a tile has room for two digits. The exact number goes in the name and title. */
export function badgeCount(count: number): string {
  return count > 99 ? "99+" : String(count);
}
