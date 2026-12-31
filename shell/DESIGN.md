# NucleOS shell design system (B2, "Instrument, with air")

Normative. A screen that disagrees with this file is the defect. Tokens live in `src/tokens.css`,
primitives in `src/ui/`, B2 chrome overrides in `src/b2.css`. Home (`src/pages/Home.tsx`) is the
reference screen.

## 1. Principles

1. **Air.** Space separates; lines do not. Cards sit `--section-gap` apart and pad `--card-pad`. If a screen feels dense, remove an element before shrinking a gap.
2. **Hierarchy.** One thing leads per screen (the figure that can need you). Quiet readings are quieter: smaller, lower contrast, no lift. A fault wears the danger tone on the one clause that is wrong, plus words; colour is never the only signal.
3. **Minimal text.** Labels, values and actions only. Explanation goes behind `Tip`, `Term`, `Disclosure` or a `title`. No paragraph under a heading. Button labels start with a capital.
4. **Instrument, not poster.** Figures are mono (`--font-mono`, tabular), labels are sentence case and muted (small caps with tracking only name a group), edges are hairlines. Depth appears only on what rises (hover lift, overlays).
5. **One list rule.** Lists show what is not well, plus a count of what is. Never ten identical "ok" rows.

## 2. Tokens

Dark is the base, light the override (`:root[data-theme="light"]`). The owner picks System, Light or Dark in System > Machine; System follows `prefers-color-scheme`. Only colour and shadow change per theme.

| Group | Tokens |
|---|---|
| Ground | `--bg` #0a0c0f, `--surface` #0f1217 (cards), `--surface-raised` #161a21 (hover, active row), `--surface-sunken` #07090c (notch, wells), `--surface-rail` #0d0f13 (sidebar) |
| Edges | `--border` #232933 (card), `--border-strong` #2a313d (hover, top edge of a stat), `--border-row` #1b2028 (rows inside a card), `--border-field` (form controls) |
| Text | `--text`, `--text-muted`, `--text-faint` (all AA on every ground) |
| Brand | `--accent` (cyan) is the theme's identity (owner, 2026-11-22). Allowed: links, the logo and wordmark, the current location (sidebar active row's icon, edge and quiet fill, plus the existing current-row exceptions), the contacts avatar, sidebar and footer counts. The one status it carries is "asks for you" (below); ok, warning and error never wear it, nor does loose decoration (shadows, borders, headings). `reserved-cyan.test.ts` enforces it: a new use needs an entry there with a reason |
| State | seven tones `--tone-{active,shadow,off,pending,paused,danger,info}-{fg,bg,border}` plus `awaiting`. `pending` and `awaiting` mean "asks for you" and are the accent's cyan (#4fd1e0 dark, the #0a7785 family light). `paused` (orange) is every warning: quota near its limit, spend near its cap, a stall. No yellow or amber |

**Asks for you is cyan** (owner, 2026-12-26; revokes the 2026-11-22 rule that cyan is never a status colour). Reason: what needs the owner should carry the product's own colour, and amber read as a warning about something that is only waiting. Cyan therefore means both "link / you are here" and "needs you", so pending is never told by colour alone: it wears a count pill, a ring, a mark or a word, and never the underline of a link or the row fill and edge of the current location. Warnings stay warm so they are not mistaken for a request. Text in either tone clears WCAG AA in both themes.
| Type | display `--font-display` (titles, empty-state headings), body `--font-body`, figures `--font-mono`. Scale `--text-xs` 11 / `sm` 13 / `base` 15 / `md` 16 / `lg` 18 / `xl` 22 / `2xl` 28 / `3xl` 36px; weights 400/500/600/700 |
| Spacing | 4px grid `--space-1..8`. B2 aliases: `--page-pad`, `--section-gap` (18px), `--card-pad` (18x20px) |
| Radius | `--radius-sm` 3, `--radius-md` 6, `--radius-lg` 8 (cards), `--radius-pill` |
| Elevation | `--shadow-sm` (resting, rarely used), `--shadow-lift` (hover), `--shadow-md/lg` (overlays), `--scrim` |

Elevation rule: a card at rest has **no shadow**. Shadow means "this rose" or "this floats".

## 3. Layout and density

- Page: `.app-page`, max 78rem, `--page-pad`. Page header is title plus one derived headline sentence; no second line of help.
- Reading row: 4 cards in one row (`auto-fit`, min 13rem), each label over figure over one detail line. Below 62rem the body goes to one column.
- Body: main list left (about 1.8fr), standing readings right (1fr), as cards.
- A card holds one subject. Heading, aside link right ("Inspect", "All"), body. Rows inside use `--border-row`.
- Info icon: sits immediately after the label it explains, on the same line, vertically centred, one small gap away; never at the end of a value, on its own line or floating.
- Row height at least 2rem (`--hit-min`). Never put two columns of prose side by side.

## 4. The quota notch

Kept from `src/app/QuotaNotch.tsx`; B2 only restyles it.

- A rail on the right edge in a reserved gutter (`--gutter-notch`, 46px; `.app-main-notched` reserves exactly that, in every host). The rail is 46px wide with a 1px `--border-strong` hairline, 12px corners on the page side, no flares, a soft shadow cast toward the page. Ground `--surface-sunken`. A hairline separates two providers.
- One two-track ring per provider: 32px, 2.5px tracks 2px apart (`Ring` `stroke`/`gap`), outer 7d, inner 5h, a 10px provider mark in the hole. Under it the fullest live window's percent (mono 11px) over its name (9.5px).
- Hover or focus opens a bubble to the left, tail on the ring: a 262px card on `--surface`, 10px corners, a 9px tail. Both windows with reset text, bar (5px, 2px corners, quarter ticks), percent, fidelity, and the two controls (refresh, keep in front). Opens after a linger, closes on leave.
- Tone follows pacing: info below the pace line, paused (orange) near it, danger over. Unread is a dashed track and an em dash, never zero.
- Moving or floating the notch must not move the page.

## 5. State patterns

| Situation | Use |
|---|---|
| Waiting, content shape known (list, table, cards) | **M1 `Skeleton`** (rows, cards, table). Wrap the decision in `useDelayedLoading` so reads under 150ms draw nothing, and a drawn skeleton lasts at least 300ms |
| Waiting, shape unknown, or a full screen / boot / long task | **`LogoMark`** (section 7), not a spinner |
| Read finished, nothing there | **M4 `StateView kind="empty"`** with the action that fills it |
| Read failed | `StateView kind="error"` with Retry and the cause as `detail`; keep stale data with `StaleNote` when there is any |
| An action succeeded | `StateView kind="success"` for a full view, a toast for an inline action |

Spinners (M2) and the breathing-logo loader (M3) are retired. Skeletons reserve the real layout so nothing jumps when data lands.

## 6. Motion (T3 "Springy")

| Token | Value | Use |
|---|---|---|
| `--t3-fast` | 260ms | hover, press, lift, colour |
| `--t3-base` | 520ms | a page, a card or a list arriving |
| `--t3-ease` | `cubic-bezier(.34,1.56,.64,1)` | arrivals, lift, press (overshoots) |
| `--t3-ease-out` | `cubic-bezier(.22,1,.36,1)` | exits, page slide, toasts (no overshoot) |
| `--t3-stagger` | 60ms | per list item, `style={{"--i": n}}` with `.ui-enter` |
| `--t3-lift` | -6px | hovered card rises (`.ui-lift`) |
| `--t3-press` | 0.94 | pressed control scales |
| `--t3-slide` | 24px | page enters from the side |
| `--t3-shimmer` | 1400ms | skeleton |

Behaviours: hover lifts and gains `--shadow-lift`; press scales to `--t3-press`; a route change slides the new page in (`PageTransition`, keyed by first path segment, enter only, never an exit that makes navigation wait); lists stagger in; panels slide with `--t3-ease-out`; empty/error glyphs pop, an error shakes once.
Never use overshoot on anything that carries layout (widths, scroll). `prefers-reduced-motion` is clamped once, globally, in `base.css`: do not repeat the media query beside a transition. The old `--dur-*` / `--ease` tokens remain for screens not yet migrated and converge on these.

## 7. Logo animation (`LogoMark`)

`<LogoMark mode size label? className? />`, SVG in `src/assets/brand/logo.svg`, inlined with unique ids per instance (safe to render twice).

| Mode | Animation | Period | Use |
|---|---|---|---|
| `boot` | A1a | 11s | app start, long waits |
| `wait` | A1a-short | 5.5s | medium waits (a screen that loads for seconds) |
| `quick` | F2 | 1.6s | quick loads and small sizes, down to 24px |
| `static` | none | none | brand mark, reduced motion |

Rules (owner, not negotiable):
- The core never moves.
- Swirls and shade are invisible while the hexagon builds. They appear only once it is complete, swirls first, then shade.
- They leave before the hexagon empties.
- `quick` (F2) never shows swirls or shade.
- `prefers-reduced-motion` renders the static full logo.
- At `size <= 64` the small variant is used automatically.
- Pass `label=""` when a neighbour already names it, so it is `aria-hidden`.

## 8. Migrating a screen to B2

Use the tokens and `ui-` primitives; delete the screen's own card shadows, radii and fixed pixel gaps; replace spinners and "Loading..." text with `Skeleton` or `LogoMark`; replace bespoke empty/error blocks with `StateView`; move explanations behind `Tip`/`Term`; add `.ui-lift` to cards that are links.

## 9. The sidebar

`src/app/Sidebar.tsx`, styled in the rail block of `src/b2.css`. Every route in `nav.ts` stays; the keyboard model (arrows, Home/End, Enter, Ctrl+P) and the a11y names are unchanged.

- **Width and ground.** 248px open, `--nav-shut` (56px) collapsed, `--surface-rail`, a hairline on the page side. Collapse is by icons only; the slide and the axis arithmetic are the old ones.
- **Brand row.** Static `LogoMark` (34px, no glow), the wordmark `NucleOS` in `--accent` (the one text spend of it) over the daemon's name in faint text, the collapse arrow at the end. Collapsed, the mark alone is the button that expands.
- **Project switcher.** A card under the brand: a 10px small-caps "Project" over the name, a dot for the mode (its word is the `title`), a chevron. The panel and Ctrl+P are unchanged. Not drawn when collapsed (Ctrl+P expands first).
- **Brand band (the top row, the switcher itself).** A faint cyan-tinted gradient ground with a hairline under it; the logo (or the project's initial and mode dot, on the mode's own tone) in a 34px tile with a soft cyan halo, the wordmark `NucleOS` in the text colour with only its `OS` in `--accent` (the project's name in white), a boxed chevron at the end. Second line, muted: "N projects" outside a project, "<mode> · N projects" inside. Collapsed: the logo tile alone. The owner's choice M2, 2026-11-22.
- **Groups.** Operate, Work, Pillars; label 11px uppercase, tracking .08em, faint. Groups sit `--space-3` apart.
- **Rows.** 28px, 13px label, 17px lucide icon at stroke 1.7, 11px gap, 1px between rows. Hover `--surface-raised`. Active: `--surface-raised` ground, the icon and the 2px left edge in `--accent`, label at full ink.
- **Counts.** A solid accent pill (`--accent` / `--accent-ink`), mono 11px: a count asks for you. A dot for an alert (System).
- **Footer.** Pinned, never inside the scroller. System, Notifications and Decisions are one row of three boxed 34px tiles (marks only, word in the name and title; Notifications and Decisions carry a count only when above zero, pinned to the tile's top-right corner clear of the mark, drawn as "99+" past 99 with the exact number in the name and title), then the kill switch. Collapsed, the three stack as icons and a count is a corner mark.
- **Beside the notch.** The sidebar and the notch never touch: the notch lives in the 46px gutter at the right edge of the page area, the sidebar on the left.

## 10. Project page (`/projects/$projectId/*`)

Normative for `src/project/Workspace.tsx` (the frame) and the six tabs. The page was an iOS-style
"grouped list" (inset sentence-case titles, fused reading strip, unframed rows) and matched nothing:
Home, Fleet and Projects use `Panel` cards with a head and a hairline, separate stat cards with a hard
top edge, and mono figures. The project page now uses those same parts. Stylesheets: the frame and
shared primitives are `src/pages/workspace.css` (frame owner only); each tab owns one sheet.

### Frame (do not edit from a tab)
- Inside `.app-page` (max 78rem, `--page-pad`). Order: `PageHeader` (title, headline, three actions) then `nav.ws-tabs` then the tab.
- Header: 28px display title, one headline line (mode badge, id, folder), actions boxed on `--surface` (`Open in VS Code`, `Browse files`, the `More actions` icon button). No rule: the strip draws the page's one.
- Strip: sticky, `--bg`, hairline under it, 40px tabs in the body face semibold. The current tab is full ink with the 2px `--text` mark on its bottom border (never `--accent`; drawn by `.ws-tabs .ui-tab[data-state="active"]`, the strip has no `SlideMark`). Tabs carry no side padding (section 12): the first label's text sits on the title's left edge and the mark is as wide as its word. Counts are mono pills (`.ui-count`), the current one in full ink, a zero on an unvisited tab sinks to `--text-faint` with no ground.
- The tab starts `--section-gap` (18px) under the strip. Never add top margin or a title of your own: the tab name is already in the strip.

### Tab root and grid
- Each tab's root element is `<div className="ws-page ws-<tab>">`: `ws-state`, `ws-map`, `ws-code`, `ws-flows`, `ws-authority`. Analytics keeps `.an-view`. `.ws-page` is a flex column, `gap: var(--section-gap)`, animates its children in.
- Order inside a tab: the leading line or readings first (`.ws-lead`, then `.ws-cards`), then the body. The body is `.ws-split` (main `.ws-split-main` 1.8fr, side `.ws-split-side` 1fr, one column below 62rem) or `.ws-card-grid` (equal-height panels, `minmax(20rem,1fr)`) or a single full-width `Panel`. `.ws-split-even` makes the split 1:1.
- Never two columns of prose. A card holds one subject.

### Sections and cards
- The section is `<Panel title aside tip>` from `../ui`: title is `.ui-panel-title` (16px semibold), the aside (count, link, filter) is the corner, the info mark is `tip`, never a paragraph. Heading rule is `--border-row`. No section title outside a `Panel`, except `.ws-title` / `.ws-section-head` for a group that is not a card (flush left, same type). Uppercase small-caps names a group (`.ws-eyebrow`), never a heading, a field or a figure.
- No shadow at rest. Card = `--surface`, `--border`, `--radius-lg`. No card inside a card: a nested block is a hairline-separated region (`border-top: 1px solid var(--border-row)`) or a `ui-panel-inset` at most once.
- A card that is a link or door adds `.ws-lift` (rise, `--shadow-lift`, press `--t3-press`).
- Readings: `<div className="ws-cards">` of `StatCard`s. Label (sentence case, muted) over mono figure over one detail line, 2px `--border-strong` top edge. The one wrong figure adds `ws-wrong`; its detail clause wears `.ui-wrong`. Never red numerals.

### Rows and lists
- A list in a panel is `<ul className="ws-list">` of `<li className="ws-li">` (or `a.ws-li` / `button.ws-li` when the row goes somewhere; whole row clickable, raised ground on hover). It bleeds to the card edge. Row: min 2rem (`--hit-min`), `--space-2` by `--space-5`, 13px, `--border-row` between.
- Row parts: optional `.ws-dot[data-tone]`, `.ws-li-name` (grows, truncates), optional `.ws-li-meta`, trailing `.ws-li-val[data-tone]` (mono 11px, quiet). Tone attributes use `active|pending|danger|info` only; colour is never the only signal.
- For rows that need the app's shared stacked list use `Rows` from `../ui`. Do not hand-roll a second row style.
- One list rule (principle 5): show what is not well plus a count of what is.
- Tables: header cells sentence case and muted, body 13px, figures `.ws-figure`, `--border-row` between rows, no zebra.

### Type, density, spacing
- Spacing is the 4px scale only: inside a card `--space-5` inline and `--space-4`/`--space-3` block; between cards `--section-gap`; between a label and its value `--space-1`/`--space-2`. No pixel literals for gaps.
- Type: title 16px semibold (`--text-md`), body 13px (`--text-sm`), meta 11px (`--text-xs`), figures `--font-mono` (`.ws-figure`), display face only for the page title and a lead sentence. Identifiers (branch, path, id) are mono 12/13px via `.ws-mono`.
- Colour: surfaces and text tokens only; chroma only for state through `--tone-*`. `--accent` itself only on links (asks-you goes through `--tone-pending-*`); `reserved-cyan.test.ts` enforces it.

### Empty, loading, error
- Loading with known shape: `Skeleton` (rows/cards) inside the panel or card row it will fill, via `useDelayedLoading`; unknown shape: `LogoMark`. No "Loading..." paragraph.
- Empty: `StateView kind="empty" size="inline"` or `Quiet` inside the `Panel`, with the action that fills it. Error: `StateView kind="error"` with Retry and `StaleNote` when stale data is kept.
- Whole-tab empty (nothing exists): one `Panel` holding `Teach`/`StateView`, never a bare paragraph.

### Text and affordances
- Labels, values, actions only. Explanations go to `Tip`/`Term`/`Disclosure`/`title` (the workspace already wraps tabs in `QuietTips`, so every `tip` renders as a popover). Button labels start with a capital. Code comments in English.
- Buttons: `Button` (`ui-button`, ghost for secondary), one primary action per card at most. Controls sit in the panel's aside or at the row's trailing edge, or in `.ws-toolbar` above the panels.

### Who owns what
- `workspace.css` and `Workspace.tsx`: frame owner only. A tab never edits them, `ui.css`, `b2.css`, `tokens.css` or `src/ui/`.
- Tab sheets (each imported by its component, after `workspace.css`): `Overview` `project/mode-state.css` (`ModeState.tsx`; also its `Branches`, `Occupancy`), `Map` `project/mode-map.css` (`ModeMap.tsx`; also `Atlas`, `AtlasLayers`, `DecisionsWaiting`, `ExtractSpec`, `JunctionPanel`), `Review` `project/mode-code.css` (`ModeCode.tsx`), `Workflows` `project/mode-workflows.css` (`ModeWorkflows.tsx`, `Workflows.tsx`), `Permissions` `project/mode-github.css` (`ModeGithub.tsx`; also `Settings`), `Analytics` `analytics/analytics.css`.
- Every tab rule is scoped under its root class (`.ws-state .x`), so sheets cannot bleed. Sub-components shared across tabs keep their classes in `workspace.css`: `ws-group`, `ws-lead*`, `ws-foot`, `ws-chevron`, `ws-metrics`, `ws-disclosure`, `ws-unit`, `ws-dialog-*`, `ws-switch` overrides. If a tab needs a different look for one, override it under its root class.
- Behaviour, routes, aria names and keyboard shortcuts (Ctrl/Cmd 1-6) do not change in a restyle.

## 11. The settings pattern (`src/ui/Settings.tsx`)

For any screen that is mostly labels and controls. System (`/system/*`) is the reference screen. The primitives are exported from `../ui`; a page does not redraw them.

| Primitive | Use |
|---|---|
| `SettingsSection` | One titled group: a 16px semibold h2 on the page ground, its info mark right after it, one action at the end of the heading, then one card. In this pattern the title stands outside the card, so no `Panel` |
| `SettingsCard` | The group's card when it holds parts of different kinds (facts, rows, a table), with a `--border-row` hairline between them. A group that is only a list is a bare `Rows` |
| `SettingsRow` | Label left, control or value right. At least 3.25rem high; fields share one width (17rem, numbers 6rem) and `--hit-min` height |
| `Facts` | Read-only figures in one line, a small label over each value. Only the wrong figure takes a tone |

- Sections sit `--space-6` apart, a heading `--space-3` above its card. Figures here are tabular in the body face, not mono.
- One left list navigates (`SettingsNav`, 12rem): groups under a faint title, rarely opened entries folded under Advanced, a mark only on an entry that needs the owner. Below 60rem one `Select` replaces it. Never tabs over a second menu.
- A choice between siblings inside one view (the channels) is the shared tab strip (`.ui-tab-list`, `.ui-tab`), not a second list.
- A comparable set (accounts, tokens, backups) is rows in shared columns, stacked with their labels on a phone. Not one card per item.
- A state is written only when it is not the normal one, with the action that fixes it beside it.
- An edited group ends in `SaveActions` (section 12).

## 12. Controls

One treatment each, in `src/ui.css`. A page sets a control's width and never redraws it.

- **Fields and selects.** Same height (`--hit-min`), `--space-3` inline padding, `--border-field` edge, `--radius-md`. `Select` draws its own chevron (`--icon-chevron`); a rule that sets its padding leaves 2.25rem on the right. `density="sm"` is for a dense row.
- **Labels.** Field labels, column heads, figure labels: sentence case, muted, no tracking. Small caps only name a group.
- **Badges.** Sentence case, whatever the daemon's casing. An identifier (`literal`) is drawn as written.
- **Quiet button.** A muted word with its own box and a raised ground on hover, no underline. Inline in a sentence it is `.ui-quiet-ask`, underlined.
- **Destructive action in a row, card or table.** Muted at rest, the danger tone on hover, focus and press. On its own (a dialog, a page action) it wears the tone at rest.
- **Save.** Nothing while the form is clean. Edited: "Unsaved changes", a quiet Discard, a primary Save (`SaveActions`; `foot` inside a card, `action` for a save that is confirmed).
- **Info mark.** Recedes until its line is hovered or focused.
- **Meters.** A 4px track on `--border`, no ring. Full adds the paused edge; no ceiling is a dashed line.
- **Tabs.** No inline padding, `--space-5` between words, a 2px `--text` mark the width of the word.
