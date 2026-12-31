# Frontend conventions (apps/desktop)

Operating rules for the React + TypeScript desktop UI. Derived from **ADR 0003**
(trust boundary), **ADR 0010** (window/capability isolation), and **ADR 0020**
(frontend state/data/forms). When this doc and an ADR disagree, the ADR wins —
fix this doc.

> **Transition note.** ADR 0020 adopts **TanStack Query** and **React Hook Form +
> Zod**, but the migration is tracked by `personal-cfo-o9cz` and has **not landed
> yet**. Sections marked **(target — o9cz)** describe where new and migrated code
> goes; until the QueryClient/RHF wiring lands, match the **existing** hand-rolled
> pattern for consistency and migrate as part of `o9cz`, not piecemeal.

## 1. The trust boundary is absolute (ADR 0003)

- The WebView is **presentation only**. It never holds the vault password, any
  key, DB handles, connector tokens, or filesystem paths.
- **All** backend interaction goes through the generated typed bindings:
  `import { commands } from "@/bindings"` — **never** a raw `invoke`.
- Validation in the frontend is for UX only; **Rust re-validates and is
  authoritative**. Never trust a client-side check as a security control.
- No remote origins, no CDNs, no `eval`. Assets are self-hosted (fonts via
  `@fontsource-variable`). This honors the no-network rule and ADR 0010's CSP.

## 2. Data fetching — TanStack Query (target — o9cz)

- One query hook per read, calling a typed `commands.*`; a stable typed query key
  per `(command, args)`.
- Mutations (create/update commands) **invalidate** the affected query keys —
  never a bespoke `refresh()` or a tab remount to force a refetch.
- The `QueryClient` cache is **cleared on vault lock** (ADR 0003: "the cache is
  cleared on lock").
- Reads and writes are local IPC, so the query client ignores the OS's connectivity:
  `onlineManager` means "the vault can take a command", and the key rotation in
  `VaultProvider` is its only writer (ADR 0083 §5). A future network-backed query
  (Sync, connectors) must set its own `networkMode` and must not rely on
  `onlineManager` reflecting the OS.
- **Until o9cz lands**, the existing pattern is a `useX` hook holding
  `data | null`, `error`, and a `refresh()` (see `useBills.ts`, `useDashboard.ts`).
  Match it for new screens, then migrate the whole set together.

Every IPC result is a `Result<T, IpcError>` (`{ status: "ok"|"error" }`). Map
errors for display with `describeIpcError` (`@/vault/useVault`).

## 3. Forms — React Hook Form + Zod (target — o9cz)

- One **Zod schema per form** (required fields, amount > 0, date format, currency
  match). RHF owns field state and submission.
- Rust still re-validates — Zod is fast, friendly client feedback, not authority.
- **Until o9cz lands**, forms are `useState` fields with explicit validity flags
  (see `BillsView.tsx` `AddBillForm`). Match it for consistency.

## 4. State + routing (ADR 0020)

- **Global state:** a small typed React **Context** (e.g. `useVault`) per concern.
  Do **not** add Zustand/Jotai yet — deferred with rationale in ADR 0020.
- **Routing:** vault lifecycle routes in `App.tsx`; in-shell sections are a
  `useState` tab in `UnlockedHome`. Do **not** add TanStack Router yet — deferred.
  Revisit both deferrals per ADR 0020's "revisit if".

## 5. Money + dates (ADR 0021)

- Money crosses the wire as `MoneyDto` (**integer minor units** + ISO currency) —
  never a float. Render with `lib/format`: `formatMoney`, `formatSignedMoney`,
  `signedAmountClass` (gain/loss colour).
- Parse user input with `dollarsToMinorUnits`.
- Render a bare `YYYY-MM-DD` calendar date with **`formatIsoDate`** (constructs a
  local `Date` to avoid the UTC-midnight off-by-one). Use `formatDate` only for
  RFC 3339 instants. (ADR 0021 §6.)

## 6. UI states — explicit, never ambiguous

- Every data surface handles **loading**, **error**, **empty**, and **success**
  explicitly. No widget shows an ambiguous null. (1vd7 AC; the gate cares.)
- Consolidate these into shared primitives rather than re-hand-rolling per screen:
  error (`personal-cfo-027s`), loading/skeleton (`-mm7a`), empty (`-tzds`),
  success (`-x3o0`).
- **For a collection surface, use `components/ui/data-table`** (ADR 0053): it owns the
  loading / empty / error treatments and the expander row's span, so a screen cannot
  invent a fourth. Do NOT hand-roll a spinner beside a table. For the list surfaces that
  stay lists (Categories, Accounts — see the surface audit), use `ui/empty-state` and
  `ui/skeleton` directly rather than a bespoke treatment.
- **A chart is not exempt** — it handles the same four states.

### 6.1 Charts

Read [`docs/design-system/dataviz.md`](../design-system/dataviz.md) **before** writing
chart code or picking a chart colour. The rules that bite most often:

- **Four categorical slots (`--chart-1..4`), assigned in order, NEVER cycled** (ADR 0054).
  `i % palette.length` paints two different series the same colour; past four, fold into
  "Other" / facet / cap-and-say-so. `styles/chart-palette.test.ts` enforces the palette
  itself and fails the suite if a token stops clearing its colour-vision gates.
- **One series → one colour.** Never shade nominal bars darker-where-bigger.
- **Never a dual axis.** Two scales on one plot invent a correlation.
- Text wears text tokens; only marks wear the series colour.
- Every chart is a `<figure>` with a real `aria-label`, and a tooltip never gates a value.

### 6.2 Remove with undo (owner decision `personal-cfo-915.14`, option A)

Income sources, recurring bills and recurring transfers are **tombstoned** when removed
(`deleted_at`, ADR 0073 Addendum A), and each has a `reinstate_*` command that clears the
tombstone. A removal of such a thing is therefore **reversible**, and the interface says so and
offers the reversal. (A "Recently removed" list was considered and is **not** chosen.)

**Applies to** a remove that is a tombstone with a matching reinstate command. **Does not apply
to** archive, which has its own Archive and Restore affordances and an Archived section, and is not
a delete.

1. **The inline confirm.** Asking to remove shows **"Remove `<name>`?"** with the secondary line
   **"After removal, you can bring it back only through the Undo notice."** The confirm button repeats the verb (**Remove**); the other is
   **Cancel**. The prompt names the thing being removed, so a screen reader hears what it is
   confirming. Do not use "Delete" here: it promises something the app does not do.
2. **The notice.** After the removal succeeds, a transient notice reads **"Removed `<name>`. Undo"**,
   where **Undo** is a button. It is announced to screen readers (`role="status"`, a polite live
   region, never `alert`). **Where it lives:** in ONE **notifications region owned by the shell**
   (`role="region"`, `aria-label="Notifications"`), not in the screen, so a pending Undo survives
   leaving the screen (item 3). The region is rendered **first inside `main`**, so the tab order
   reaches its Undo button before the page content, and landmark navigation finds it by name.
   **A notice appearing never moves focus** (that would take the user out of what they were
   doing). Focus is never lost to the page body either: when the removed row disappears, focus
   moves to the nearest surviving row, or to the section heading if there is none.
3. **Duration and dismissal.** The notice stays for **10 seconds**, long enough to reach with the
   keyboard or a screen reader. The timer **pauses while the pointer is over the notice or focus is
   inside it**. It closes on expiry, on a close button, when Undo succeeds, and on **Escape while
   focus is inside that notice** (Escape elsewhere is never taken). Notices **stack** (newest
   last, at most three at once), so removing a second thing does not take away the chance to undo
   the first; **a fourth notice evicts the oldest Undo notice early**, ahead of its timer (see "When the stack is full"). Leaving the
   screen does not cancel a pending Undo: the notifications region lives with the shell.
4. **What Undo does.** It calls the matching reinstate command
   (`reinstate_income_source`, `reinstate_recurring_bill`, `reinstate_recurring_transfer`) with a
   fresh idempotency key, then refreshes **the same queries the removal refreshed** (and the
   forecast ones), so the item reappears where it was. Reinstating something that is not removed is
   an accepted no-op, so a double click is harmless.
5. **When Undo fails** it is an error state (section 6): the notice does not vanish. It keeps its
   **Undo** button (the removal still stands, so the user can retry), stops its timer until the user
   retries or dismisses it, and shows **"Couldn't undo — try again."** as its **own `role="alert"`
   element** inside the notice. The notice's own `role="status"` is not changed, so the live regions
   announce the failure once rather than re-announcing the whole notice.
6. **Irreversible deletes keep explicit destructive wording.** A remove with **no** reinstate
   command (a real, permanent deletion) never uses the wording above. Its confirm says that it
   **cannot be undone**, names what is lost, and has no Undo notice. Do not borrow the reversible
   pattern for it.

**An error notice (no Undo).** The same region and primitive also carry the news that an action
**partly worked**: the thing the user asked for was done, but a step that follows it failed (for
example a bill that was added but could not be linked to its loan, `personal-cfo-6wk.22`). Such a
failure is never silent (section 6). It is a notice with **no Undo**, in the same Notifications
region and stack (it is never evicted; see "When the stack is full"), whose message is its own **`role="alert"`**
element, mounted empty and filled on the next frame like the status line. Unlike an Undo notice it
**does not close on a timer**: it stays until the user closes it with its close button or with
**Escape while focus is inside it**, so it cannot vanish before it is read. Hover and focus rules
are moot (nothing is timed); a notice appearing still never moves focus. The copy says what was
done, what was not, and what to do next.

**When the stack is full.** At most three notices show at once. A further notice evicts the
**oldest Undo notice** (its timer was running anyway). It **never evicts an error notice**: the user
has not closed it, and it must not vanish before it is read. If all three are errors, the new notice
**waits** and is shown as soon as one is closed, so nothing is lost; waiting notices keep their order.

**The shared primitive.** The notice is one component in `components/ui` (a `Notice` and a small
provider/hook that a screen calls with the message, the Undo handler and the name), added by the
follow-up that applies this pattern (`personal-cfo-egn67`, AC5). New removals do not hand-roll
toasts, timers or live regions. The same primitive carries the Undo of **marking an occurrence paid**
in Cash Flow (`personal-cfo-4d8.32`; a confirmation rather than a remove, but the same notice rules:
one stack, one Escape, one focus rule, and a failure as its own alert). Its tests assert the
live-region text and role, that Undo calls the reinstate command, the failure state, the paused
timer under fake timers, stacking, eviction and the three dismissals.

## 7. Components + styling

- Use the shadcn-style primitives in `@/components/ui`; compose classes with `cn()`; import via
  the `@/*` alias. The current set (and what is **not** shared yet, such as a Dialog or a
  disclosure) is the inventory in
  [`docs/design-system/design-system.md`](../design-system/design-system.md) section 5.
- Use the Tailwind theme tokens (`primary`, `secondary`, `loss`, `gain`,
  `warning`, `muted-foreground`, …) — never hard-coded hex. Money uses
  `tabular-nums`. Light + dark must both work.
- Accessibility: label every control, use semantic roles, keep sections
  keyboard-reachable, give meaningful `aria-label`s (e.g. the dashboard chart).

### 7.1 shadcn is copy-in, not a dependency

shadcn/ui is **not** an installed library — there is no `shadcn` package and no
`import ... from "shadcn"`. Components are **source you copy into this repo** (built
on Radix + Tailwind + `class-variance-authority`) and then **own and re-theme**.
Our `button.tsx`/`card.tsx`/`input.tsx`/`label.tsx` were authored this way; they
already carry our tokens. There is no `components.json` yet — it's created the first
time the CLI runs.

**Adding a new primitive** (e.g. `dialog`, `table`, `chart`, `form`):

- Preferred: `pnpm dlx shadcn@latest add <name>` from `apps/desktop` (creates
  `components.json` on first run), **then re-theme to our tokens** — replace any
  default colors with our token utilities (`bg-primary`, `text-muted-foreground`,
  `var(--chart-1)`, …) and verify light + dark.
- Or hand-author in the shadcn style (as the existing four were) when the CLI adds
  unwanted deps/config — keep the upstream structure, swap in our tokens.

**When to consult the official shadcn references** — for *discovering* what
components exist and confirming the canonical structure/API of one you're adding
(via WebFetch):

- Component catalog: `https://ui.shadcn.com/docs/components`
- Charts (Recharts wrapper): `https://ui.shadcn.com/docs/components/chart`
- Source registry: `https://github.com/shadcn-ui/ui`

**Authority rule:** upstream is the *seed*. Once a component lives in
`@/components/ui`, **our local copy is the source of truth** — don't re-derive its
behavior from the docs. Our token mapping and design conventions live in
[`docs/design-system/`](../design-system/) (`design-system.md`, `recipes.md`);
follow those over upstream defaults.

### 7.2 UI-quality discipline and the design workflow (ADR 0031 and its 2026-10-27 addendum)

How we decide *when to just build vs. design first* is [ADR 0031](../adr/0031-ui-quality-and-design-workflow.md)
and its addendum. The short version:

- **Two sources of truth.** **Paper** (the Desktop Studio's design file) is the source of truth
  for design **intent**; the repository is the source of truth for what **shipped**. Tokens still
  follow `globals.css`. [`docs/design-system/`](../design-system/) and this file describe the
  shipped implementation and map Paper to code (`design-system.md` section 10); they never claim
  something shipped because Paper draws it. A difference between the two is a **bead**, not a
  silent edit on either side.
- **Shared primitives are the quality lever.** Compose what is in `@/components/ui` (inventory in
  `design-system.md` section 5); don't hand-roll a new table, chart or confirm per view. That
  inconsistency is what made the app stop "feeling like shadcn." Tracked by `personal-cfo-4d8.6`.
  A new confirmation or modal goes on the shared `Dialog` (`components/ui/dialog.tsx`: contained
  focus, inert background, Escape, focus return, bounded scroll, a persistent error slot), never a
  new hand-rolled overlay; the older hand-rolled ones move over under `personal-cfo-4d8.6.2`.
- **Three routing lanes:** *mechanical/correctness* (layout bug, wrong value) → just fix;
  *compose-from-primitives* (cards + the shared table/chart/form) → build directly against
  `design-system.md`; *net-new/complex screen* → **designed in Paper by the Desktop Studio**.
- **A build that implements a Paper design cites the Paper version** (page and freeze) in the bead
  and in the `design-system.md` section 10 row. **Source drift that affects approved behavior,
  wording or tokens goes back to the Studio before coding.**
- **Claude is still fine for simple mockups and small in-app tweaks.** Those are not
  authoritative and do not replace the Paper design for a lane-3 screen. The agent does not drive
  a design tool itself. `/design-sync` is unchanged and not re-enabled by the addendum.
- **Hand back what you ship.** When a merged change is something the Studio compares against, the
  bead records the merged commit and the evidence (screenshots of **fake data only**) and carries
  the Studio's handoff labels.
- **Track UI-quality gaps as their own beads** under the UX epic (`personal-cfo-4d8`), same as
  functional gaps.

### 7.3 Theme (dark mode) — personal-cfo-17u1

The app follows the macOS appearance by default, with a Settings → Appearance
override (System / Light / Dark). The **entire** mechanism is a token swap: toggling
the `.dark` class on `<html>` (via Tailwind's `@custom-variant dark (&:is(.dark *))`
in `globals.css`) re-resolves every `var(--token)` reference at paint, with zero
per-component dark-mode code. This is why §7's "Light + dark must both work" rule
above is enforceable at all — write through the tokens and both modes are already
handled; hard-code a hex and you've silently opted out of dark mode for that one spot.

- **`apps/desktop/src/theme/themePreference.ts`** is the single source of truth for
  resolving a preference against the live system query — shared by
  `theme-boot.ts` (a separate `<script type="module">` in `index.html`, loaded
  *before* `main.tsx` so the class is set before first paint — the CSP is
  `script-src 'self'`, so this can't be an inline script) and
  `theme/ThemeProvider.tsx` (the runtime state). Never resolve a theme any other
  way — a second resolution path is how boot-time and runtime disagree.
- **`ThemeProvider` is mounted exactly once, at the true app root (`App.tsx`), outside
  `VaultProvider`** — not inside Settings, not inside the unlocked shell. A review
  finding (`personal-cfo-17u1`) caught the first version of this getting that wrong:
  the theme state lived inside `AppearanceCard`, which `SettingsView` unmounts on
  every other tab and which never mounts at all on the lock screen — so "follows the
  macOS appearance while running" only held while Settings happened to be open, and a
  second independent instance is exactly how an explicit override could be silently
  reverted by a stale `matchMedia` listener from an earlier mount. `useTheme()` reads
  the ONE provider via context and throws if called outside it — there is deliberately
  no fallback path that would let a second instance exist by accident.
- **The appearance control itself must be reachable from every screen, locked
  included** — `theme/ThemeToggle.tsx` is rendered unconditionally in `App.tsx`'s
  `VaultRouter` (not gated on vault state, unlike `BuildBadge`), so switching
  System/Light/Dark never requires being inside the vault. `AppearanceCard` in
  Settings is the detailed, labeled control for when you're already there; the
  floating toggle is the quick, always-present one.
- **Every `:root` custom property needs a `.dark` counterpart**, with a short,
  named allowlist for the handful that deliberately don't flip (currently
  `--radius`, `--on-brand-fill`, `--brand-white` — each has its own doc comment in
  `globals.css` explaining why). `styles/theme-contrast.test.ts` enforces this and
  also holds the WCAG contrast floors (4.5:1 for text pairs, 3:1 for the
  chart/semantic tokens against `--card`) in both modes — extend its allowlists
  there, not by skipping the test.
- **Badge text and control boundaries are guarded too** (`personal-cfo-4d8.35`): the same file
  pins that a semantic `Badge` label is neutral `--foreground` text with a 3:1 mark on its 10%
  tint (colored text on its own tint measured below 4.5:1 as rendered), and that `--input`, the
  boundary of every form control, and `--ring`, the focus ring, clear 3:1 against both `--background`
  and `--card` in both themes. The tests read the real `badge.tsx` and `globals.css`, but they are
  **source math**: the browser mixes the tint in oklab and the audit measured about 0.04 of
  difference, so give a new pair headroom and **measure it rendered** before relying on it.
- **Charts need no dark-mode code at all**: every chart color is a live
  `var(--chart-N)` (or `var(--gain)`/`var(--loss)`/etc.) string, never a value read
  once via `getComputedStyle` and cached — confirmed across every chart component as
  of 17u1. Keep it that way: caching a resolved color at render time would silently
  break on a live theme change.
- **A raw hex is not automatically a bug** — `design-tokens.test.ts`'s
  `DATA_DEFAULT` allowlist exists for exactly one legitimate case so far: an
  `<input type="color">`'s seed value (`categories/CategoriesView.tsx`,
  `AddCategoryForm.tsx`), which is user *data*, not theme styling, and can't take a
  CSS variable anyway. Any *other* raw hex is a styling decision that belongs in a
  token.
- **`color-scheme` follows the applied theme, not the system preference**:
  `:root` declares `color-scheme: light` and `.dark` overrides it to `dark`, so
  native controls/scrollbars match an explicit override even when it disagrees with
  macOS — declaring `light dark` on `:root` instead would let the browser pick by
  system preference alone and ignore the override.

### 7.4 Page layout: priority-ordered and container-aware

The convention every page follows when it arranges more than one block. It comes from the Settings
layout work (`personal-cfo-twpo.3`), whose reviewed specification is
[`docs/design-system/settings-layout-review.md`](../design-system/settings-layout-review.md) (merged
in #187), and from the Paper layout contract **LCR-1 v1** (page `p-8-0`, frozen 2026-10-27
15:21:48 UTC, hash `0afec932`; `design-system.md` section 10). Settings is the first page to apply
it (`personal-cfo-4d8.39`); the numbers below are Settings' and are examples of the method, not
constants for every page.

**The rules**

1. **Measure the container, not the window.** The width that matters is the **usable width of the
   main pane**: what is left after the sidebar and the page's horizontal insets. The sidebar can
   collapse, so one window gives two usable widths and a layout keyed to the window gets one of
   them wrong. Mark the page wrapper `@container` (it needs a definite width, such as `w-full`) and switch with
   container variants (`@min-[656px]:`), not viewport breakpoints (`md:`, `lg:`). Container
   queries and `subgrid` are supported by the WebKit that macOS 14 ships (14 is the minimum
   supported version today, ADR 0065).
2. **Decide the columns from the smallest tile that still reads.** A closed tile needs a minimum
   width (Settings: 320px) and gutters are fixed (16px), so the column count falls out of the
   usable width (Settings: three from 992px, two from 656px, otherwise one). State the thresholds
   for the page; do not guess per card.
3. **Spans are explicit, per section, per width.** Write the map (a table: group and state by
   three, two and one columns) and implement exactly that. A deliberate full-row item is allowed
   and is stated; **no orphan** cell and no auto-placement filling a gap.
4. **Priority order is source order.** The DOM order is the reading order and the focus order at
   **every** width. **No dense packing** (`grid-flow-dense`) and no visual reordering (`order-*`)
   to make a layout fit. The source order itself is chosen by priority: frequent and important
   work comes first; rarer or riskier work sits lower, or is collapsed behind a disclosure
   (section 7.5) where the page has them, with destructive actions last and behind their
   guards. Current errors, their remedies and their actions stay visible: they are never
   collapsed away.
5. **Collapsed siblings are as tall as the tallest in their actual row, at their natural height.**
   Equalize within the row the browser lays out, not across the page. **Never** a global height,
   a fixed height or a line clamp to force equality, and nothing is clipped. An **expanded**
   editor keeps its natural height.
6. **Parallel controls align at their top edges** on shared tracks (a grid with `subgrid` rows, so
   the tracks are the same across siblings), **preserving the source control sizes** (40, 36 and
   32px). **Help text sits below the control.** Labels, help and errors **wrap and grow their
   row**; when the lanes cannot fit, they **stack**.
7. **Errors grow naturally and keep their controls.** An error or a remedy is never cut off and
   its action never leaves the page. A narrow stress width (Settings' 368px example) is a stress
   fixture, **not** a promised minimum.

**Good and bad**

```tsx
// GOOD: the container decides; spans are explicit; DOM order is the reading order.
<div className="@container">
  <div className="grid gap-4 @min-[656px]:grid-cols-2 @min-[992px]:grid-cols-3">
    <Card>{/* backups */}</Card>
    <Card>{/* comfort */}</Card>
    {/* deliberate: the third item takes the full row at two columns, one cell at three */}
    <Card className="@min-[656px]:col-span-2 @min-[992px]:col-span-1">{/* categorization */}</Card>
  </div>
</div>

// GOOD: parallel controls share the parent's row tracks, so the controls' tops align whatever
// each label's height. DOM order stays lane by lane (label, then its control).
<div className="grid grid-cols-2 gap-x-4">
  <div className="row-span-2 grid grid-rows-subgrid gap-y-2">
    <Label>Household timezone</Label>
    <NativeSelect />
  </div>
  <div className="row-span-2 grid grid-rows-subgrid gap-y-2">
    <Label>Base currency</Label>
    <Input />
  </div>
</div>
```

```tsx
// BAD: viewport breakpoints. The sidebar changes the usable width, so "lg" lies.
<div className="grid lg:grid-cols-3">

// BAD: dense packing / visual reorder: the focus order no longer matches what the eye reads.
<div className="grid grid-flow-dense"> <Card className="order-last" />

// BAD: forcing equal height by clipping or capping it. Long text is lost.
<Card className="h-[148px] overflow-hidden"> <p className="line-clamp-2" />

// BAD: unequal collapsed siblings in one row (ragged edges) from self-start.
<div className="grid items-start">
```

**LCR-1 pre-owner visual check.** Before a layout is shown to the owner, each of these holds, with
evidence:

- [ ] Collapsed siblings are the tallest's natural height within each actual row; none clipped;
      no global height.
- [ ] Expanded editors are natural height.
- [ ] Parallel control tops align; control sizes are the source sizes; help is below.
- [ ] Long labels, help and errors grow rows; lanes stack when they cannot fit.
- [ ] Each section's span map is right at every width, with any full-row item deliberate, no
      orphan and no dense reorder.
- [ ] DOM and focus order is source order at every width.

**Evidence.** Capture it at **actual** usable widths and **on each side of every transition**
(Settings: 992/991px and 656/655px), with the sidebar **open and closed**, in **Light and Dark**,
with **long and absent** summaries, and in **open, closed, mixed, error and partial** states.
Screenshots use **fake data only**. A **Designer critique** and an **independent review at the
exact freeze, manifest and commit** come before the owner sees it. Layout evidence does **not**
establish contrast: the required form-control boundary gap (`personal-cfo-4d8.35`) stays a release
blocker and is not waived by a layout approval.

### 7.5 The shared disclosure (A2): contract and what exists

The Paper contract **A2** (page `p-7-0`, frozen 2026-10-26 05:24:16 UTC) is a heading button that
opens and closes a section. Its behavior is specified in
[`settings-layout-review.md`](../design-system/settings-layout-review.md). The shared component is
`@/components/ui/disclosure` (`Disclosure` and `usePinDisclosures`, `personal-cfo-4d8.38`),
hand-authored in the shadcn style (section 7.1) on React primitives with no new dependency. The
Settings page is the first screen to use it (every section open, cards unchanged); every other
screen keeps its own until it is migrated, and a migration reconciles that screen's differences
(the "today" column) rather than changing its behavior in passing.

How to use it:

- Put the heading text in `title` (it is the trigger's stable name). A `summary` shows only while
  collapsed and must come from real data.
- Put the error, its complete remedy and the one relevant action in `persistent`. It renders once,
  outside the hidden body, and is never collapsed away. Keep exactly one active retry.
  On the Settings page a card does this with `PersistentNotice` (`settings/PersistentSlot.tsx`): it
  portals the card's error, remedy and recovery action into its `SettingsSection`'s slot while the
  card's state and form stay mounted. While the error shows, that action is rendered only in the slot
  (never also in the body), keeps its accessible name while busy, and hands focus over when it moves
  (`useKeepFocusAcrossMove`). The hand-over never targets anything inside `[hidden]` or `[inert]`
  content: when the section is collapsed and the card's own targets are hidden, focus goes to the
  section's own heading trigger (reached through `SectionFocusContext`), without expanding the
  section and without taking focus from a control the person moved to; an open section keeps the
  card's own targets. The error and the slot's action are not cleared when a retry starts: they stay
  until it settles, so the control in use does not move into the hidden body mid-retry. jsdom does not
  enforce `inert`, so tests assert the chosen target (collapse, resolve, `activeElement` is the
  heading).
- The body stays mounted when collapsed (`hidden` and `inert`), so drafts survive; do not unmount
  it to collapse. Collapse never submits, resets or cancels work.
- A component that owns a destructive confirmation calls `usePinDisclosures(active)` with `active`
  true while the confirmation is open, armed, or busy past the point of no return. Every enclosing
  disclosure stays open and its trigger turns `aria-disabled` (still focusable). The component's
  own Cancel clears its state and returns focus to the control that opened it. That control must
  exist after the state change: when the confirmation replaces it, focus it from a layout effect
  that runs after the re-render, not from the Cancel handler (the ref is still null there).
- No expansion state is persisted by the component.

| A2 contract | On `main` today |
|-------------|-----------------|
| One native trigger button inside the heading, with a stable name, `aria-expanded` and `aria-controls`; Enter and Space activate; Tab follows source order | `Disclosure` is the shared component. The Settings page uses it through `settings/SettingsSection.tsx`, with every section open and the cards inside unchanged (`personal-cfo-4d8.39.1`). Other screens implement their own (`accounts/AccountsView.tsx`, `accounts/CreditCardsView.tsx`, `future-cash/NeedsConfirmation.tsx`, `future-cash/ProjectedActivityTable.tsx`, `transactions/TransactionFilterBar.tsx`), with varying semantics; reconcile them before reuse |
| Sections expand independently; the DOM is stable | In `Disclosure`; per screen elsewhere |
| Focus returns to the trigger **before** focused content is hidden; a hidden body leaves keyboard and accessibility navigation while ordinary drafts survive | In `Disclosure` (focus returns before the hide; the body is `hidden` and `inert` and stays mounted); not provided elsewhere |
| Errors, complete remedies and the one relevant action stay **outside** the hidden body; exactly one active retry; collapse never submits, discards drafts or cancels work | In `Disclosure` (`persistent` slot), which `SettingsSection` forwards once as its own `persistent` prop; no Settings section supplies one yet, so a card's error inside a collapsed section is still hidden (which is why every Settings section starts open) |
| Destructive confirmations that are open, armed or irreversibly busy pin every ancestor open (focusable `aria-disabled` triggers); explicit Cancel resets and returns focus without collapsing; a blocking key rotation makes the rest of the app inert and cannot be dismissed | The rotation card (`settings/RotateKeyCard.tsx`) and the other destructive cards now sit inside Settings sections (`personal-cfo-4d8.39.1`), but no card calls `usePinDisclosures` yet (slice `personal-cfo-4d8.39.3`), so collapsing a section can still hide an armed confirmation; that is a known intermediate limit, and it is why every Settings section starts open |
| Summaries reflect real data and never claim healthy or verified while loading or failed | `Disclosure` has a `summary` slot; the Settings sections supply one only where the page already holds the data (Backups, Comfort band, Auto-categorize, Connections, Vaults, About; the Vaults line also needs its list read to be current, so `useVault().vaultsError` omits it, `personal-cfo-4d8.39.2`), built in `settings/settingsSummaries.ts` and omitted otherwise. A summary is omitted while its read has no data yet and after a refresh failed, even when an earlier read left data in the cache (`isSuccess`, or the hook's error string, gates each one) |
| Respect reduced motion; announce a state change once; errors persist | `Disclosure`: the chevron respects reduced motion and the body does not animate; the state change is the native `aria-expanded` (no extra live region); the `persistent` slot keeps errors. Per screen elsewhere |

### 7.6 Compact layout (a narrow touch screen) (personal-cfo-i93n3.25)

The same React UI runs in a narrow, touch-driven WebView. This section is the convention for that; it is
generic (compact layout, touch input) and says nothing about any one device or shell. **Desktop
rendering must not change**: every rule below is either gated on a touch pointer or evaluates to zero
on a desktop window, and a test proves each.

- **One compact signal.** Compact is a narrow screen AND a touch pointer (`(max-width: 639px) and
  (pointer: coarse)`), never width alone: the desktop window has no minimum width, so a narrowed desktop
  window is narrow without being compact. The query is declared once in `src/lib/compact.ts`
  (`COMPACT_QUERY`); `globals.css` declares the Tailwind `compact:` variant with the same query and a
  test keeps the two equal. Style differences use `compact:`; structure that differs (which component
  renders) uses `useCompactLayout()`. Do not write another width query for this.
- **Safe areas.** `index.html` sets `viewport-fit=cover`, so the device chrome (notch, home indicator)
  is reported as `env(safe-area-inset-*)`. `globals.css` exposes the four insets as `--safe-area-top`,
  `-right`, `-bottom` and `-left`, each falling back to `0px`. A full-screen container clears them with
  `SAFE_AREA_PADDING` (`src/lib/safeArea.ts`), or adds the same variables to its own padding with
  `calc()`. The bottom edge takes `max(safe-area-bottom, keyboard-inset)`, never their sum.
- **Keyboard.** The on-screen keyboard covers the layout viewport without resizing it, so
  `useKeyboardInset()` (mounted once in `App`) publishes its height as `--keyboard-inset` from the visual
  viewport and keeps the focused field in view. It does nothing without a touch pointer. A bottom-pinned
  primary action stays visible because the shell's bottom padding already includes the inset; do not
  add a second mechanism.
- **Viewport units.** Use `dvh` (`h-dvh`, `min-h-dvh`), not `vh`: on a desktop window they are equal, and
  on a phone `dvh` follows the visible viewport. The shell is exactly one viewport tall and `main` is
  its only scroller, as before.
- **Type follows the system text size.** On iOS WebKit only (`@supports (-webkit-touch-callout: none)`,
  not the compact query, so it survives a rotation past the breakpoint), the root font size is the
  system body size and every `rem` scales with it. macOS WebKit does not match that query, so the desktop
  root stays 16px. Therefore **type is in `rem`**: never `text-[Npx]` (a test fails on it; `0.625rem` is
  `10px` at the desktop root). Chart axis labels are SVG units and are not covered; the date and event
  reading carries the meaning.
- **Fields never trigger the browser's focus zoom.** iOS WebKit zooms the page in when a field with text
  under 16px takes focus and leaves it zoomed (the page then pans sideways and the keyboard inset is
  wrong). The iOS-only block in `globals.css` floors `input`, `select` and `textarea` at
  `max(1rem, 16px)`; keep it (and never disable zoom to avoid it).
- **Spacing grows slower than type.** The iOS-only block also sets `--spacing` so padding and gaps
  grow about one eighth as fast as the text (4px at the default system size, about 8.5px at the
  largest), because Tailwind's rem spacing would otherwise triple with the type and leave a sliver of a
  column. Do not size anything that must stay a fixed physical size from spacing utilities.
  The gutters nest (the screen, the card, a callout) and each grows a little with the type, so together
  they can still leave a sliver of a column at the largest size. On the narrow card they shrink: `main`
  is the `@container`, the screen's padding sits on an element inside it and drops to
  `compact:@max-[15rem]:p-1`, and the card's header and content and any callout trim their horizontal
  padding with `compact:@max-[15rem]:px-2`. A container query styles only the container's descendants,
  never the container itself, so responsive padding never goes on the `@container` element. A
  normal-size card and the desktop keep their gutters, and type and copy are never reduced to make room.
- **Reflow, not clipping.** At the largest text size a row wraps and a control grows; meaning is never
  clipped, truncated to an ellipsis, or hidden. Prefer `min-h-*` and wrapping to a fixed `h-*` on
  anything that holds text (a form field that holds text takes `h-auto min-h-10` at its call site; the shared
  `Input` stays `h-10`, because `cn()` keeps a `min-h-10` next to a caller's own `h-8` and the minimum then
  wins, so changing the primitive would grow every compact input on a desktop window). A text child of a flex row takes `min-w-0`, and copy that can hold a word wider than the
  column (`unrecoverable`) takes `[overflow-wrap:anywhere]`, or the page grows sideways and the edge
  clips it. Where the column beside an icon gets too narrow to read at that size, the row stacks on a
  container query (`compact:@max-[15rem]:flex-col` inside an `@container`), and prose takes
  `compact:@max-[15rem]:hyphens-auto` (only on the narrow card, so a normal-size card keeps whole words)
  so words break at syllables instead of mid-syllable.
  A word breaks at a hyphen only with at least eight letters on each side
  (`compact:@max-[15rem]:[-webkit-hyphenate-limit-before:8]` and
  `compact:@max-[15rem]:[-webkit-hyphenate-limit-after:8]`; the iOS WebView honors this prefixed pair and
  ignored the standard `hyphenate-limit-chars`), so words the copy depends on, such as "password", are not
  hyphenated. `[overflow-wrap:anywhere]` stays the last resort, and it breaks only a word wider than the
  whole line.
  The shared `Button` is `h-10 whitespace-nowrap`, so a button whose label can outgrow the column at that
  size takes `h-auto min-h-10 whitespace-normal [overflow-wrap:anywhere]` at its call site (`cn()` drops the
  primitive's `h-10` and `whitespace-nowrap`), with `compact:@max-[15rem]:px-1` inside an `@container` so a
  short label like "Create" keeps its room instead of hyphenating (a button with an icon also takes `compact:@max-[15rem]:flex-col`,
  so the icon sits above the label and does not take its width). A native `<select>` cannot wrap, so its
  closed value is cut off sideways at that size ("US I"): on a narrow card show the selected label as
  plain text under it (`hidden compact:@max-[15rem]:block`, `aria-hidden`, because the select already
  announces its own value) and keep the native control for choosing; the primitive itself changes with the touch-target slice.
  On compact, a shared sheet whose title and footer would leave its body less than three lines of text (the largest text size with a long name) scrolls as a whole instead of pinning them (`data-cramped`, `COMPACT_SHEET_CRAMPED` in `src/lib/sheet.ts`), and a Dialog footer's buttons may wrap (`COMPACT_FOOTER_WRAPS`), so nothing in a sheet is clipped. A sheet that fits keeps its pinned title and footer and its scrolling body, and the desktop is unchanged.
  A shared-dialog consumer that sets `overflow-visible` on `DialogContent` or `DialogBody`, so a popover can open past its edge on a desktop window, must also take `COMPACT_SHEET_SCROLLS` (`compact:overflow-y-auto compact:overflow-x-hidden`) on `DialogContent`: on compact the sheet is the scroll container, and without it a sheet taller than the screen runs past the bottom edge and its actions cannot be reached, or the sheet can be panned sideways under a wide panel.
  One exception to the ellipsis rule, on compact at an accessibility text size only (`useLargeText()`, a root size of 28px or more): the Delete scenario sheet shows a scenario name that needs more than two lines as its beginning, an ellipsis and its ending (`middleTruncate` in `src/lib/middleTruncate.ts`: by measured width and whole words, never a character count, and the ending is always kept) under the title "Delete scenario?", with one disclosure button (`aria-expanded`, "Full name" and "Show less") that shows the whole name in place without moving focus or closing the sheet. The whole name is always in the dialog's and the button's accessible names. A name of two lines or fewer, every ordinary text size and the desktop keep the full title and render as before.
  A native `<input type="date">` is the same kind of control and the other way round: WebKit gives it an intrinsic minimum width (328 pt at the largest text size) that `min-width` and a smaller font size cannot lower, so on compact it takes `appearance-none`, keeps its column's width, and still opens the system date picker.
  The shared `Input` applies this to **every** `type="date"` field on compact (`compact:[&[type=date]]:appearance-none`, plus `max-w-full`), so a call site does not repeat it; the pagination control's page-size and page buttons wrap on compact for the same reason.
  A surface whose buttons can carry long labels (the Settings page, the transaction detail drawer) takes `COMPACT_WRAP_BUTTONS` (`lib/sheet.ts`) on its root: on compact every button inside it may wrap its label and grow taller (`h-auto`, `max-w-full`, `whitespace-normal`), one rule instead of a class at every call site; the 44 pt floor in `globals.css` is a `min-height` and still holds. Use it where a surface is mostly buttons with prose labels, not on a toolbar of icon buttons.
- **Input capability or layout?** A rule about what a device can do (a file picker's `accept`, the keyboard) keys to the touch pointer with `useCoarsePointer()`; a rule about the shape of the screen keys to `compact` (`useCompactLayout()` or the `compact:` variant). A phone turned to landscape is wider than the compact breakpoint but is still a touch device, so a capability rule keyed to `compact` would reach the unrestricted path there: the attachment pickers (`transactions/attachmentAccept.ts`) accept `image/*,application/*,text/*` on a touch pointer (no video or audio, so no microphone prompt) and nothing on a desktop pointer.
- **Touch targets: a fixed 44 pt floor.** On a compact screen every control a finger can press is at
  least 44 by 44 points. The floor lives in one place, `globals.css`, in the compact media query and
  OUTSIDE every cascade layer: `min-height: 44px` on `button`, `[role="button"]`, `[role="menuitem"]`,
  `summary`, `select`, `textarea` and every text-like `input`, and `min-width: 44px` on the same set
  (measured on a simulator: amount fields laid out 33pt wide, a color input 40pt). It is in **px, never spacing utilities** (the iOS `--spacing` is below 4px at the smaller system
  text sizes), and being unlayered it also wins over a call site's `h-8`, `min-h-0` or `min-h-10`, so a
  new control is compliant without its author remembering; the floor is the rule, not a default. WebKit's native `select` (appearance auto) keeps its own
  `min-height: 30px` and ignores ours, so on compact a `select` also takes an explicit
  `height: max(44px, calc(1lh + 20px))` (the floor, or one line plus padding, so a large text size grows it
  instead of clipping). A checkbox or radio is drawn as a 44px hit region holding a 20px box (`appearance: none`, the box is the
  padding box inside a transparent 12px border, the mark is a `::before`), in the same tokens. Do not
  shrink a control below the floor on compact, and do not give an icon-only control an extra wrapper to
  reach it. A control that must sit inside a field (an absolutely positioned clear or reveal button)
  takes the floor too, so the field pads that edge. The desktop window and any mouse are unchanged; a
  test compiles the stylesheet and proves every rule is inside the compact query. The 44 pt result on a
  real screen is checked by an automated accessibility-tree test in the native shell, at the default,
  the smallest and the largest system text size.
- **Sheets.** On a compact screen the shared `Dialog` is a **bottom sheet**: anchored to the bottom
  edge, full width, as tall as its content up to the visible height (so a tall form fills the screen
  and a short confirmation stays short), top corners rounded, its top clear of the device chrome
  (`max-h` is `100dvh` minus the top inset) and its bottom padding the larger of the home indicator and
  the keyboard (`COMPACT_SHEET` in `src/lib/sheet.ts`, all behind `compact:`). It is the same Radix
  dialog, so the focus trap, focus restore (`restoreFocusTo`, `fallbackFocusTo`), the destructive-guard
  pinning, `aria-hidden` outside and Escape are exactly the desktop contract, and a test pins that the
  desktop card classes are still there. The hand-rolled side drawers (transaction detail, bill detail,
  account editor) are already full height and full width on a phone; they add the chrome clearance
  (`COMPACT_DRAWER_PADDED_6`, `COMPACT_DRAWER_CLEARS_CHROME`). The remaining hand-rolled centered modals
  are migrated to the shared `Dialog` under `personal-cfo-4d8.6.2`, not here; until then they
  stay centered cards that still get the 44 pt floor.

- **Compact navigation.** On a compact screen the persistent sidebar is replaced (`UnlockedHome` reads
  `useCompactLayout()`; structure that differs uses the hook, never a second width query) by
  `CompactNavBar` (`src/vault/screens/CompactNav.tsx`): a bar above the page with **Sections**, **Search**
  and **Lock**, and a full-screen **Sections** dialog (the shared `Dialog` with `COMPACT_FULLSCREEN`, so
  the page behind it is inert and hidden from assistive technology). The dialog lists every destination
  in the sidebar's groups and order (`GROUPS`, `NAV`, exported from `Sidebar.tsx`: Overview, Planning,
  Review, then Settings); the current one carries a check mark, a selected surface and
  `aria-current="page"`; the Money Inbox row speaks its pending count. Focus starts at Close; Escape or
  Close dismiss WITHOUT navigating and return focus to the Sections button; choosing a destination
  dismisses, changes the destination and focuses that destination's heading (`focusDestinationHeading`,
  the first `h1` or `h2` in `main`, made programmatically focusable). At an ordinary text size the bar
  holds word buttons; at an accessibility text size (the root font size, `useLargeText()`, 28px and up: it
  cannot be a media query, because `rem` there is the browser's default, not the root size set for
  Dynamic Type) it holds icon buttons in at least 48-point targets (`min-h-12 min-w-12`) named Sections,
  Search and Lock. The page keeps its own scroll pane and a narrower padding. Desktop is unchanged: the
  sidebar, no bar. The Sections button carries `aria-expanded` but **never** `aria-haspopup="dialog"`: iOS
  exposes that as a pop-up (menu) button, which is announced as one and is not found as a button by assistive
  technology or a UI test (found on the simulator; a test pins it). The new copy is the word "Sections" and the generic Close; nothing else was added.
  Within-session state lifting (a destination keeping its filters across a visit elsewhere) is
  `personal-cfo-i93n3.27`, not this.

- **Vault access screens** (the pre-vault `Screen`: create, unlock, recovery, restore; and the vault picker, which is not a
  `Screen` and is wired the same way, with both of its dialogs; personal-cfo-i93n3.26).
  On a compact screen `Screen` (and the picker) marks itself `data-comfortable-targets`, which `globals.css` turns into
  **48-point** inputs and buttons (a checkbox or radio keeps its 44-point hit region; a native `select` takes an explicit 48px height, because iOS WebKit ignores `min-height` on it; the floating Appearance toggle is outside the screen and keeps the 44-point floor), and moves focus to the
  screen's heading when it appears (`useFocusHeadingOnArrival`) (a screen with its own focus rule, an incorrect password or a damaged
  vault, sets that after). A damaged-vault message takes focus, with the restore action next, and the
  password field is NOT focused on the way. A busy form is `aria-busy`. The shared busy indicator is
  `Spinner` (`components/ui/spinner.tsx`): it spins, and under Reduce Motion it is hidden so the static busy
  label ("Unlocking…", "Restoring…") is the whole indicator. The native backup picker's trigger is disabled
  while the picker is open, so when the picker closes without a file (cancelled or failed) focus is returned
  to it explicitly; a chosen file name wraps, never truncates.
- **Dashboard and Cash Flow on a phone** (personal-cfo-i93n3.27, slice A: layout). The rule, stated once: **rearranging the same
  elements** (stacking, wrapping, widths) uses the `compact:` variant (CSS); **a different element tree** (a swapped
  component, like the sidebar versus `CompactNavBar`) uses `useCompactLayout()`; neither adds a second width
  query. Here the Cash Flow chart card's header stacks (the
  controls under the title and description, not in a narrow column beside them), the scenario bar's label sits over a
  full-width select with full-width action buttons, the page title and horizon control wrap when they do not fit,
  the Forecast readiness card's next action takes its own line and **wraps instead of truncating**, and the
  Dashboard's stat labels wrap. Each is a compact-only utility (a test compiles them and checks that each lives
  only inside the compact query), so the desktop layout is unchanged. Do not truncate text a person needs to read
  on a phone: wrap it.
- **Future Cash pickers on a phone** (personal-cfo-i93n3.27, slice B). The Series picker and the table's account-columns
  picker are a different element tree on a compact screen (`useCompactLayout()`): the choice opens in the shared dialog
  (`PickerSheet`, `future-cash/PickerSheet.tsx`, a bottom sheet) instead of a popover hanging off its trigger. The sheet is
  named by the source copy (Series: "Choose which series to plot"; the table: "Account columns", the group keeping that
  name) and has a generic Close. Values keep their meaning and **apply as they change**: there is no Apply step and
  nothing to roll back, so Close, Escape and an outside tap all keep the choice, and focus returns to the trigger
  (`restoreFocusTo`). The Series trigger carries `aria-expanded` but, on a phone, never `aria-haspopup` (iOS exposes it
  as a pop-up button, the Compact navigation rule). Long account names wrap. Desktop keeps its popovers.
- **Session view state** (personal-cfo-i93n3.27, slice D). The view settings that should survive a visit to another
  destination live in `SessionViewStateProvider` (`src/lib/SessionViewStateProvider.tsx`; the hook and keys are in `sessionViewState.ts`), provided once inside `UnlockedHome`, and
  views read them with `useSessionState(key, initial)`, which is `useState` with a closed set of keys
  (`SessionViewStateKey`). Today: the Cash Flow horizon, lookback and scenario stack, and the projected-activity search
  text, type filter, page, account columns and open event. The store is a `Map` in a ref: **memory only**, no module-level
  state and no browser storage of any kind, so it lives exactly as long as the shell. The router unmounts the shell on every
  lock (explicit, host auto-lock, a password change or key rotation, which pass through a non-Unlocked state) and on a vault
  switch (which comes up locked), so the store is cleared at those moments **by construction**: add no code to clear it, and
  never keep one of these values anywhere that outlives the shell. A restored value is **validated on read** (a horizon or
  lookback that is no longer an option reverts to the default; the page is clamped; an account column whose account is gone
  is dropped; a type filter no row has is dropped; an open event that no longer resolves opens nothing), so a stale value
  can never hide data. The activity search text is never logged. Without a provider a view falls back to plain local state,
  and a test renders the real shell to pin that every lifted view runs under the provider. Page SIZE and the unresolved-bill
  collapse keep their own sticky localStorage preferences. **This also applies on desktop**: a tab switch now keeps these
  view settings for the session (accepted by planning and called out in the PR).

- **Read forecast by date** (personal-cfo-i93n3.27, slice C; `future-cash/DateReader.tsx`, under Projected activity on every
  window). The forecast read one date at a time from the SAME data the chart plots, reachable without a chart gesture: a
  labeled native `Forecast date` control plus Previous day and Next day walk the spine of dates the data has (nothing is
  interpolated; the ends disable). It shows the date, the opening balance per group (the previous date's closing; the first
  date has none and says "The forecast starts here."), each activity in source order with its signed amount and account,
  the explicit "No activity on this date." when there is none, and the closing balance per group and account with P10 and
  P90 only where the data has a range (never summed). The selected date is session view state (`forecast.selectedDate`); a
  restored date the data no longer offers becomes the nearest one and is announced (a polite live region). **Realized
  history** joins the spine: with a lookback on, each account's recorded dates before the forecast are dates too, and a
  recorded date reads as "Recorded balances." (the opening is the previous recorded closing, or "The history starts here."
  on the first; the closing per account; no forecast range, group or activity, because the history has only balances); a
  date the forecast also has reads as the forecast. **The
  missing-event rule**: when the open event in Projected activity no longer resolves (restored, deleted, or removed by a
  scenario or horizon change) the table closes it and `onMissingEvent` moves focus to the section heading. The event
  explanation stays the in-place disclosure with `aria-expanded` and `aria-controls` (it already restores the invoking
  row); a pushed full-screen detail layer with Back is NOT built here (open question on the bead).
- **Tables on a phone** (personal-cfo-i93n3.27, slice F; `components/ui/data-table.tsx`). `DataTable` has an opt-in
  `phoneLayout="stacked"`: on a compact screen it is a **different element tree** (`useCompactLayout()`), not a restyled table.
  Each row is a card in a list (`ul role="list"`, `aria-label` from the table's `label`): the first column is the row's title
  (its label is read by VoiceOver but not drawn) and every other column is a labeled pair in a real description list
  (`dt` then `dd`), **in column order**, so the reading order is label then value. Values wrap (`overflow-wrap: anywhere`, so a long token cannot widen a card) and money
  stays complete: nothing is clipped, truncated or scrolled sideways. `expandedContent` renders under its card, `rowProps`
  (`data-state`, classes) apply to the card, and the loading, error, empty and trailing states are kept. When a column is
  `sortable` the headers are gone, so a native "Sort by" control and a direction button above the list keep sorting reachable;
  a table with no sortable column (running balances must never be re-sorted) shows none. Filters stay the caller's: put them
  in a toolbar that stacks at full width on a phone (`compact:flex-col compact:items-stretch compact:px-4`). A table that
  does not opt in stays the horizontal table on every screen. **A table that pins raw cells in `leadingRow` must supply
  `leadingCards`** (the pinned content as `li` elements: cards or section labels) to stack on a phone; without it, it keeps
  the table layout, so a table with a pinned block must not opt in until it has both (no phone table may stay horizontal by
  accident). **An empty-header control column** (a select checkbox, an expander) sits in the card's heading row, before or after the title in its column order, and is never a labeled pair. **A pair whose value is absent is hidden** (a cell returns `null`, `undefined`, a boolean, an empty string or an empty list, for example a transaction with no tags), so a screen reader never reads a bare label; a present value is never hidden: `0`, `$0.00`, an explicit "None" or "Uncategorized", or a dash a column chose to render (a provisional default Studio may override). A column marked `phoneTitle` is the card's heading instead of the first column (a description reads better than
  a leading date); the others keep their order. Account detail's Activity is the second user (Upcoming and Posted labels,
  the projected rows as cards). Projected activity is the first user; `.28`'s Accounts and Activity are next.

- **Archive an account on a phone** (personal-cfo-i93n3.28; `accounts/ArchiveFlowViews.tsx`, AA-1 AA04). On a compact
  screen the forecast-impact question is a full-screen **alert dialog** (the shared `Dialog` with `COMPACT_FULLSCREEN`,
  `role="alertdialog"`, named "Archive <account>") instead of the inline notice, with the same words. The page behind it is
  inert and hidden from assistive technology. **Cancel comes first and takes focus**; Archive is the only other action.
  While the archive runs both are held ("Archiving…") and the sheet cannot be dismissed (Escape and a tap outside do
  nothing), because a begun write is never reversed by closing. A refusal or an unknown outcome stays in the sheet's own
  announced error (`DialogError`, so it is read once, not also under the row), the sheet stays open, and Archive can be
  tried again or Cancel leaves. It closes when the archive worked (`useArchiveFlow.confirmInSheet`). Closing returns focus
  to the exact control that opened it (`triggerRef`; a phone does not focus a tapped button), else, when the archive removed
  that row, to the nearest row that survives, else the section's own toggle. **A retry after an outcome nobody could confirm is safe**: the attempt whose call threw keeps its idempotency key and the next attempt for that account reuses it, so a first attempt that did commit is replayed by the host (one archive, no error, no second log entry); a confirmed result, archived or refused, drops the key. An account that moves no forecast (a card, a
  zero balance) still archives in one tap. The desktop keeps the inline notice.

## 8. Testing

- Each view gets a **Vitest + Testing Library** behavioral test that mocks
  `@/bindings` `commands.*` (see `BillsView.test.tsx`, `DashboardView.test.tsx`).
- **Async-rendered content uses `findBy*`, not `getBy*`** — query-backed UI only
  appears after the promise resolves (this caused a CI-only flake in `App.test`).
- Cover loading / populated / empty / error paths.
- **A per-draft idempotency key is tested with `expectDraftKeyIdentity`**
  (`apps/desktop/src/test/idempotencyIdentity.ts`), which lists **every** field of the draft's
  identity: an unchanged retry reuses the key, changing each listed field gives a new key, a confirmed
  success gives the same draft a new key on its next submit, and the spec pins what the component does
  after a typed refusal: usually a new draft (the send after it gets a new key), or, where it keeps the
  key, the same draft (an unchanged send reuses it, an edited field still gets a new one;
  `refusal.mode: "same-draft"`). A
  field left out of the key's identity still sends the right payload, so nothing else notices it; the
  helper does. Add a field to the draft, add it to the list. Every send in the test must leave the
  form open (mock the call as a lost connection), as it does for the unknown outcome a retry follows.
- Visual-regression testing is deferred to `personal-cfo-nbqd` (no infra yet).

## 9. IPC bindings are generated — keep them in sync

- `apps/desktop/src/bindings.ts` is **generated**, never hand-edited.
- When Rust IPC changes: `pnpm -C apps/desktop build` (needs `dist`), then from
  `apps/desktop/src-tauri` run `cargo run --bin export_bindings --features
  export-bindings` (the feature gate keeps this dev-only tool out of `tauri
  build --target universal-apple-darwin`'s bundle, ADR 0072), and update the
  command list in `bindings.test.ts`. CI's `ipc-codegen` job fails if it drifts.
- A **pure-frontend** change leaves `bindings.ts` untouched.

## 10. Gates before a frontend PR

`pnpm typecheck`, `pnpm lint`, `pnpm test`, `pnpm -r build` — all green. The
standalone desktop crate (`apps/desktop/src-tauri`) is tested separately only when
Rust IPC changed.
