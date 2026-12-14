# Invoke DB design system

Invoke DB uses the Invoke Git design language: the same palettes, type,
spacing, radii and fixed sizes, so the two apps read as one suite.
`tokens.json` here is the source of truth. The `tokens` crate
(`crates/tokens`) reads it at build time and turns it into plain Rust
`const`s, and `crates/ui-kit` converts those to GPUI values. The colour
values are copied unchanged from Invoke Git's `docs/design/tokens.json`;
change them there first and copy them across, so the suite stays aligned.

## Principles

1. **State first.** The connection, the active database and schema, running
   queries and pending edits are always on screen. Colour is spent on state,
   not decoration.
2. **One hue.** Surfaces are neutral; `accent` is the only brand colour.
   Edit colours (`add-*`, `remove-*`, `warning`) and lane colours carry
   meaning and appear only where it applies.
3. **Lines, not shadows.** Panels sit flush and are separated by `line`.
   Only things that float above the window (menus, popovers, dialogs) get
   `shadow-overlay`.
4. **Dense but readable.** 13px text on 28px rows. Nothing smaller than
   11px, and 11px only for uppercase section labels.
5. **Dark first.** Dark is the default theme; light mirrors every token.

## Surfaces and text

| Use | Token |
| --- | --- |
| Window background, ER canvas | `bg-app` |
| Panels (sidebar, editor, grid cells, ER cards) | `bg-panel` |
| Menus, selected row, grid header, buttons at rest | `bg-raised` |
| Hover | `bg-hover` |
| Dividers, grid lines, tree guides | `line` |
| Input and checkbox borders, scrollbar thumb | `line-control` |
| Text / secondary / line numbers, NULL | `ink` / `ink-muted` / `ink-faint` |

## Accent and actions

- **Primary button:** `accent` fill, `on-accent` label, `radius-md`, 28px
  (`row-list`) tall. One per view at most (Run, Save, Connect).
- **Secondary button:** `bg-raised` fill, `ink` label, `line` border;
  `bg-hover` with a `line-control` border on hover.
- **Ghost button:** no fill, `ink-muted` label; `bg-hover` + `ink` on hover.
- **Danger button:** `danger` fill, `on-danger` label, only for destructive
  actions (drop, delete rows, discard edits).
- **Focus:** a 2px `focus` ring outside the control.

## Grid edit states

| Pending change | Background | Marker |
| --- | --- | --- |
| Inserted row | `add-bg` | `add-ink` |
| Deleted row | `remove-bg` | `remove-ink` |
| Edited cell | `warning-soft` | `warning` |

Cell text stays `ink` on every edit background; the row-number marker
carries the change, so it never relies on colour alone.

## Object badges

Schema-tree kinds take lane colours (`lane-1`..`lane-8`), which meet 3:1 on
`bg-panel` and `bg-raised` in both themes.

## Typography

- **Inter** for the interface, **JetBrains Mono** for SQL and data, both
  bundled in `crates/ui-kit/assets/fonts/` and registered at start-up.
  Windows fallbacks: Segoe UI Variable and Cascadia Mono.
- Styles: `display`, `title`, `body`, `body-medium`, `small`, `label`
  (interface); `code`, `code-small` (code).

## Spacing, radii, sizes

- A 4px grid: `space-1` to `space-8`.
- Radii: `radius-sm` for pills and checkboxes, `radius-md` for buttons,
  inputs and row hover, `radius-lg` for dialogs and menus.
- Fixed sizes (`row-list`, `toolbar`, `sidebar`, `dialog`) are layout
  constants the Rust code reads.

## Iconography

A single outline set at 16px with a 1.5px stroke, monochrome: `ink-muted`
at rest, `ink` on hover, `accent` when active. No emoji, no filled or
multicolour icons. An icon alone needs a tooltip.
