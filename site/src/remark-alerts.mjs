// GitHub alert blockquotes (`> [!NOTE]`) become Starlight aside markup. The sources are repo
// files that must stay GitHub-compatible, so the syntax is rewritten here and never in the file.
const KINDS = {
  NOTE: { variant: "note", title: "Note" },
  IMPORTANT: { variant: "note", title: "Important" },
  TIP: { variant: "tip", title: "Tip" },
  WARNING: { variant: "caution", title: "Warning" },
  CAUTION: { variant: "danger", title: "Caution" },
};
const MARKER = /^\[!(NOTE|IMPORTANT|TIP|WARNING|CAUTION)\][ \t]*(?:\r?\n)?/i;

// Same shape Starlight's own aside plugin emits: a paragraph node carrying hName/hProperties.
const el = (tag, props, children) => ({
  type: "paragraph",
  data: { hName: tag, hProperties: props },
  children,
});

function toAside(quote) {
  const first = quote.children?.[0];
  const lead = first?.type === "paragraph" ? first.children?.[0] : undefined;
  const m = lead?.type === "text" ? MARKER.exec(lead.value) : null;
  if (!m) return null;
  const { variant, title } = KINDS[m[1].toUpperCase()];

  lead.value = lead.value.slice(m[0].length);
  const body = [...quote.children];
  if (lead.value === "") first.children.shift();
  if (first.children.length === 0) body.shift();

  return el(
    "aside",
    { className: ["starlight-aside", `starlight-aside--${variant}`], "aria-label": title },
    [
      el("p", { className: ["starlight-aside__title"], "aria-hidden": "true" }, [
        { type: "text", value: title },
      ]),
      el("div", { className: ["starlight-aside__content"] }, body),
    ],
  );
}

function walk(node) {
  if (!node.children) return;
  node.children = node.children.map((child) => {
    if (child.type === "blockquote") {
      const aside = toAside(child);
      if (aside) {
        walk(aside.children[1]);
        return aside;
      }
    }
    walk(child);
    return child;
  });
}

export default function remarkAlerts() {
  return (tree) => walk(tree);
}
