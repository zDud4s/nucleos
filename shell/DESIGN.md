# NucleOS shell design system (B2, "Instrument, with air")

Normative. A screen that disagrees with this file is the defect. Tokens live in `src/tokens.css`,
primitives in `src/ui/`, B2 chrome overrides in `src/b2.css`. Home (`src/pages/Home.tsx`) is the
reference screen.

## 1. Principles

1. **Air.** Space separates; lines do not. Cards sit `--section-gap` apart and pad `--card-pad`. If a screen feels dense, remove an element before shrinking a gap.
2. **Hierarchy.** One thing leads per screen (the figure that can need you). Quiet readings are quieter: smaller, lower contrast, no lift. A fault wears the danger tone on the one clause that is wrong, plus words; colour is never the only signal.
3. **Minimal text.** Labels, values and actions only. Explanation goes behind `Tip`, `Term`, `Disclosure` or a `title`. No paragraph under a heading. Button labels start with a capital.
4. **Instrument, not poster.** Figures are mono (`--font-mono`, tabular), labels are small caps with tracking, edges are hairlines. Depth appears only on what rises (hover lift, overlays).
5. **One list rule.** Lists show what is not well, plus a count of what is. Never ten identical "ok" rows.

## 2. Tokens

Dark is the base, light the override (`prefers-color-scheme`). Only colour and shadow change per theme.

| Group | Tokens |
|---|---|
| Ground | `--bg` #0a0c0f, `--surface` #0f1217 (cards), `--surface-raised` #161a21 (hover, active row), `--surface-sunken` #07090c (notch, wells), `--surface-rail` #0d0f13 (sidebar) |
| Edges | `--border` #232933 (card), `--border-strong` #2a313d (hover, top edge of a stat), `--border-row` #1b2028 (rows inside a card), `--border-field` (form controls) |
| Text | `--text`, `--text-muted`, `--text-faint` (all AA on every ground) |
| Brand | `--accent` only for links, focus ring, the active-nav edge. Never a state |
| State | seven tones `--tone-{active,shadow,off,pending,paused,danger,info}-{fg,bg,border}` plus `awaiting` |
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
- Row height at least 2rem (`--hit-min`). Never put two columns of prose side by side.

## 4. The quota notch

Kept from `src/app/QuotaNotch.tsx`; B2 only restyles it.

- A rail on the right edge in a reserved gutter (`--gutter-notch`, 46px in the design board; the app still reserves `app-main-notched` 4.5rem until the geometry migrates). Ground `--surface-sunken`, hairline `--border`, rounded on the page side.
- One two-track ring per provider: outer 7d, inner 5h. Under it the fullest live window's percent and its name.
- Hover or focus opens a bubble to the left, tail on the ring: both windows with reset text, bar, percent, fidelity, and the two controls (refresh, keep in front). Opens after a linger, closes on leave.
- Tone follows pacing: info below the pace line, pending near it, danger over. Unread is a dashed track and an em dash, never zero.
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
