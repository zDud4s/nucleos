// The circle/ring grammar of the scene, as a section marker: an open ring is idle, a filled one is
// something waiting on the owner. Colour is currentColor only.
export function Ring({ filled = false }: { filled?: boolean }) {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true" className="shrink-0">
      <circle cx="6" cy="6" r="4.5" fill={filled ? "currentColor" : "none"} stroke="currentColor" strokeWidth="1.5" />
    </svg>
  );
}

/** A collapsible section: a ring, one word, a count when there is something to do. */
export function Section({
  title,
  count = 0,
  children,
}: {
  title: string;
  count?: number;
  children: React.ReactNode;
}) {
  return (
    <details open={count > 0} className="border-t border-current/20 pt-2">
      <summary className="flex cursor-pointer items-center gap-2">
        <Ring filled={count > 0} />
        <span>{title}</span>
        {count > 0 && <span aria-label={`${count} open`}>{count}</span>}
      </summary>
      <div className="mt-2 flex flex-col gap-2">{children}</div>
    </details>
  );
}
