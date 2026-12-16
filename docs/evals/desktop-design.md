# Desktop design: tabbed OpenCode-inspired Rune UI on base16 (evaluation)

Date: December 2026. Scope: research only — no production code changed.

References:

- **OpenCode Dev (primary):** `~/Projects/opencode-ref` (`anomalyco/opencode`, `dev` at `9c41660`), specifically
  `packages/desktop` (≈107k LOC of Rust). Its Rune pin is `0519b5b` (`packages/desktop/Cargo.toml:99-104`), only
  14 commits behind our `f993510`. Used for visuals, tabs, layout, widgets, and current Rune idioms. All
  `packages/desktop/...` paths below are relative to that tree.
- **Archived opencode-rune:** `~/Projects/opencode-rune-ref` (`015fd91`, whose last commit added the sunset modal
  pointing to OpenCode Dev). Read-only historical reference only; it is **not** a dependency or a living target.
  Its `apps/desktop/assets/theme.json` is byte-identical to Dev's, so the visual token values below did not change
  in the rename; Dev line numbers are cited.
- **Rune:** `~/Projects/rune-ref` at `f993510da` (exactly what `Cargo.lock:2940` pins). Every API recommended in
  this document was checked in this tree. The 14 commits between Dev's pin (`0519b5b`) and ours are mostly
  Wayland drag/drop work, `rune-theme-opencode`, the `hello-400k` example, and tests; every API below was
  verified against `f993510` itself. Between Dev's pin and ours `docs/api-index.md` is unchanged and the only
  `rune-kit-core` changes are internal drag/rebuild fixes; between archived opencode-rune's `d1bc809` and
  `f993510` the only removed El/Cx/Tx/App/AppSpec entry is the old non-generic `El::shape_between`.
- **viz:** `slim/v5` at `fba4cf6` (the branch this doc is written on). At this commit `viz-client` already has the
  new v5 `theme` module, `WorkspaceClient`/`ThreadView`, `Drafts`, `brand`, `completion`, `commands`, and `turns`;
  old `viz-tui`/`viz-desktop` are pre-v5 and still reference removed APIs (`viz_config::theme`,
  `viz_client::SessionHandle`, etc.) and are not a design source except for retained assets and the prefs path.

## Recommendation

- **Keep the workspace single-screen and thin.** One `viz-desktop` crate of roughly 13–15 files and ~7.4k
  production LOC, built directly on `rune` (`f993510`) + `rune-kit-core` (`TabStrip`, `WindowTitlebar`,
  `SplitView`, `Sidebar`, `Tree`, `DiffView`, `Markdown`, `CodeView`, `Combobox`) + `viz-client` (client state,
  themes, drafts, brand marks, shared presentation, highlighting). No kernel, plugin host, storage engine, or
  shadow transcript model.
- **Tabs are open threads.** `+` opens a draft tab for the selected environment/repo; the first send calls
  `thread.launch` and turns it into a thread tab. Open tabs and the active tab persist in the existing
  `$XDG_STATE_HOME/viz/client/desktop.json` client prefs (never SQLite/server state).
- **Visuals: OpenCode Dev's proportions and restraint, viz's base16 colours.** Adopt its flat layers, hairline
  borders, 28 pt controls, 10 pt composer radius, 13/20 UI typography, 14/22.4 prose, `S/M/L` 16/20/32 timeline
  rhythm, 696 pt reading lane, quiet pills, and split/unified diff with folded ranges. Do **not** import its
  4-layer elevation shadows, 45-theme catalog, or `rune-theme-opencode` palette; paint exclusively from
  `viz-client::theme::Roles::derive(&Scheme)`.
- **One colour mapping.** `Roles::derive` in `crates/viz-client/src/theme/roles.rs` is already the single
  base16 → semantic-role mapping. Finish the API around it so the desktop maps `Roles<Rgba>` to `rune::Color`
  once and the TUI maps the same `Roles<Rgba>` to terminal colours by flattening over `canvas` and reducing
  depth. Base16 `base00` carries canvas, `base01` surface, `base02` wash, `base03–06` text tiers, `base08–0E`
  status/accent inks, `base0B`/`base08` diff add/remove, `base0F` project monogram ink; `added`/`removed` are
  `canvas.over(success/danger, 0.12–0.14)` and word tints `0.24–0.28`.
- **Headless testing uses Rune's built-in tooling.** Debug builds already accept `--list-scenes`, `--snap`,
  `--tree`, `--script`, `--at`, `--settle`, etc. Desktop tests drive `App::headless_runtime` +
  `Runtime::accessibility_json()` / `Runtime::elements()` and snapshot a small JSON summary with `insta`; PNGs
  from `--snap` are inspected in light and dark (`VIZ_SCENE_THEME`) as review artifacts.

---

## 1. Visual language

### 1.1 OpenCode Dev tokens (concrete values, light and dark)

OpenCode Dev's theme is `apps/desktop/assets/theme.json`: a primitive palette (`grey-50`…`grey-1200`, hue ramps,
`alpha-dark-*`/`alpha-light-*`) plus semantic maps for `light` and `dark`. `crates/opencode-ui/src/palette.rs`
resolves those through `Theme` into `Pal` (`palette.rs:13-130`, `build` at `palette.rs:459`), then a
small `kit_from` maps `Pal` into `rune_kit_core::Kit` for the kit widgets (`palette.rs:773-795`). The default
`oc-2` theme is the source of the values below. Alpha colours are shown as `#rrggbbAA`. Within §1.1, bare
`style.rs`, `focus.rs`, `dialog.rs`, `panel_chrome.rs` paths are under `crates/opencode-ui/src/`;
`session-view/src/...` and `apps/desktop/src/...` are under `packages/desktop/`.

#### Background layers, surface/card, hairline

| Semantic token (`theme.json` key) | Light | Dark | Role in Dev |
|---|---|---|---|
| `background-bg-base` | `#ffffff` | `#161616` | window/page canvas; composer fill in light |
| `background-bg-deep` | `#fafafa` | `#080808` | sidebar, titlebar strip, footer wells |
| `background-bg-layer-01` | `#fafafa` | `#242424` | cards, composer fill in dark, diff header |
| `background-bg-layer-02` | `#f2f2f2` | `#2e2e2e` | recessed controls, side-tree hover fill |
| `background-bg-layer-03` | `#eeeeee` | `#3a3a3a` | chips, nested cards |
| `background-bg-layer-04` | `#dbdbdb` | `#5c5c5c` | question card, highest flat layer |
| `background-bg-accent` | `#3b5cf6` | `#3b5cf6` | accent fill (`blue-600` in both) |
| `background-bg-contrast` | `#242424` | `#5c5c5c` | contrast/primary button fill |
| `background-bg-button-neutral` | `#ffffff` | `#ffffff0f` | neutral button fill |
| `background-bg-inverse` | `#161616` | `#ffffff` | inverse surface |
| `background-bg-code-path` | `#e2f7fb` | `#00353f` | inline code/file path chips |
| `text-text-base` | `#161616` | `#fafafa` | primary ink |
| `text-text-muted` | `#5c5c5c` | `#aeaeae` | secondary ink |
| `text-text-faint` | `#808080` | `#808080` | tertiary/placeholder ink |
| `text-text-accent` | `#3b5cf6` | `#a2bcff` | links, active accent text |
| `text-text-accent-hover` | `#0b34f4` | `#c3d4fd` | link hover |
| `text-text-contrast` | `#ffffff` | `#ffffff` | ink on contrast/accent fills |
| `text-text-inverse` | `#ffffff` | `#161616` | ink on inverse surface |
| `border-border-base` | `#0000001a` | `#ffffff1a` | standard hairline/control border (10% ink) |
| `border-border-muted` | `#00000014` | `#ffffff14` | 8% ink hairline, tree guides, separators |
| `border-border-strong` | `#00000033` | `#ffffff33` | 20% ink, hover/selected edges |
| `border-border-focus` | `#7698fd` | `#a2bcff` | 2 pt focus ring (`blue-500` / `blue-400`) |
| `border-border-inverse` | `#242424` | `#fafafa` | border on inverse |
| `overlay-simple-overlay-hover` | `#0000000a` | `#ffffff0f` | 4% dark / 6% light hover wash |
| `overlay-simple-overlay-pressed` | `#00000014` | `#ffffff1a` | 8% dark / 10% light pressed wash |
| `overlay-simple-overlay-scrim` | `#00000066` | `#00000099` | modal/dialog scrim |
| `overlay-simple-overlay-contrast-hover` | `#ffffff1f` | `#0000003d` | hover on contrast fills |

Sources: `apps/desktop/assets/theme.json:181-238` (light) and `:265-322` (dark); primitives at
`theme.json:7-155` (`grey-50` `#ffffff`, `grey-100` `#fafafa`, `grey-1100` `#161616`, `grey-1200` `#080808`,
`alpha-dark-8` = 8% black, `alpha-light-10` = 10% white, etc.). The `icon-*` mirrors are
`icon-icon-base` `#3a3a3a`/`#dbdbdb`, `icon-icon-muted` `#808080` in both, `icon-icon-faint` `#aeaeae`/`#5c5c5c`
(`theme.json:200-204,284-288`). Surfaces are flat; depth is a 0.5 pt outer ring plus soft shadows
(`palette.rs:50-57`, `elevation` at `palette.rs:589-611`). Viz keeps the layers and hairlines, drops shadows.

#### Diff add/remove

Dev models diff ink as `DiffInk` (`palette.rs:169-206`), built in `diff_ink` (`palette.rs:616-645`):

| Token | Light | Dark | Formula/source |
|---|---|---|---|
| `add_text` / `del_text` | `#198b43` / `#b82d35` | `#6bd586` / `#f17471` | `state-fg-success` / `state-fg-danger` (`diff_add`/`del`, `palette.rs:468-469`) |
| `add_line` fill | `green-600` @ 5% alpha | `green-800` @ 10% alpha | `fill = 0.05` light / `0.1` dark (`palette.rs:622-631`) |
| `del_line` fill | `red-600` @ 5% alpha | `red-600` @ 10% alpha | same |
| `add_row` / `del_row` | opaque `add_fill` over `bg_base` at 5% | at 10% | `over(bg, add_fill, fill)` (`palette.rs:633-634`) |
| `add_word` / `del_word` | `green-600`/`red-600` @ 20% | @ 40% | `word = 0.2` light / `0.4` dark (`palette.rs:623,635-636`) |
| `add_word_text` / `del_word_text` | `text-base` light (`green-1200`/`red-1200`) | `text-base` dark | `palette.rs:637-638` |
| `add_bar` / `del_bar` | `green-900` / `red-800` | `green-400` / `red-500` | 2 pt line bar (`palette.rs:639-640`) |
| `add_icon` / `del_icon` | `#167517` / `#fa3012` | `#c4ffc0` / `#ec2f14` | file header/create icons (`palette.rs:625-626`) |
| `separator` | `mix(bg, black, 0.02)` | `mix(bg, white, 0.05)` | folded range row (`palette.rs:641`) |
| `hover` | `mix(bg, black, 0.03)` | `mix(bg, white, 0.09)` | line hover (`palette.rs:642`) |
| `selected` | `bg_accent` @ 20% over bg | same | selected line (`palette.rs:643`) |
| `empty` | `mix(bg, black, 0.015*0.9)` | `mix(bg, white, 0.075*0.45)` | split empty side (`palette.rs:645`) |

`rune-kit-core`'s `DiffLook::from_kit` uses similar but not identical ratios (`kind::change_tint`: line
13%/10%, word 32%/27%, gutter 20%/17%, dark/light; `crates/rune-kit-core/src/diff/view/look.rs:93-136`). Viz maps
its own `Roles::added` / `added_word` / `removed` / `removed_word` into `DiffLook` explicitly (see §1.3).

#### Status

| Semantic token | Light | Dark | Source |
|---|---|---|---|
| `state-fg-success` | `#198b43` | `#6bd586` | `theme.json:228,312` |
| `state-fg-warning` | `#cb9f34` | `#f2cf76` | `theme.json:229,313` |
| `state-fg-danger` | `#b82d35` | `#f17471` | `theme.json:226,310` |
| `state-fg-info` | `#3250df` | `#7698fd` | `theme.json:227,311` |
| `state-bg-*` | `green-100`/`yellow-100`/`red-100`/`blue-200` (`#e7f9ea`, `#fefaec`, `#fceceb`, `#ecf1fe`) | `green-1200`/`yellow-1200`/`red-1200`/`blue-1200` (`#14361d`, `#4b4025`, `#461516`, `#021945`) | `theme.json:220-223,304-307` |
| `state-border-*` | `#b8e9c1`, `#f7e5b5`, `#f2bbb7`, `#c3d4fd` | `#1d783c`, `#ac8833`, `#97252b`, `#2c47c8` | `theme.json:224-227,308-311` |

Status marks: `TabItemStatus::{Busy, Attention, Unread, Failed, Saved}` (`crates/rune-kit-core/src/shell/tab_strip/types.rs:100-111`):
busy is a 14 pt spinner, attention a warning dot, unread an accent dot, failed a danger dot. Dev maps session
status at `apps/desktop/src/shell/view/tab_strip.rs:755-778`: busy while the family runs, nothing over the
active tab's non-busy state, then attention, then unread, failed in danger. Sidebar rows use
`RowStatus::{Busy, Attention, Unread, Other}` (`rune-kit-core` `shell/sidebar.rs:327-336`); Dev paints dots with
`Dot::Attention`, `Dot::Failed`, `Dot::Unread` (`apps/desktop/src/shell/view/sidebar/rows.rs:74-79`).

**What the shipped screenshots show** (`packages/desktop/docs/assets/`):

- `app-hero-dark.png` and `app-hero-light.png` are the same top-tab layout in both appearances: the full-width
  top bar carries an app-menu/grid/search cluster, project-avatar tabs (16 pt rounded mark + title + optional
  blue status dot), `+`, and the window controls; no sidebar is open in this state. Below it sit two rounded,
  hairline-outlined panels separated by a narrow gap: the thread pane (breadcrumb header with project badge,
  title, `…`, context ring, pane toggle; a prompt card with a code snippet; a diagram card; a "Checks" tool card
  with green/blue status dots; assistant prose with a copy icon; and a docked composer card with
  `+`, `Build`, `anthropic / Claude Opus 5.5`, `High`, mic, and a disabled send button) and the right inspector
  (its own tab `Files Changed 4 ×` + `+`; inside, a split view of a "Git changes" tree — filter field, TS file
  icons, green `A`, `+68 −6` — next to a split diff with a sticky `M stream.ts src/net/ +13 −1` header, green/red
  line and word washes, and a `2 unmodified lines` fold row with up/down chevrons). Dark uses near-black layers
  (`#161616` canvas, `#080808` chrome, `#242424` cards) with light text; light uses white panels on a near-white
  page (`#fafafa`) with visible 8–12% ink hairlines and the same density. Syntax is coloured; diffs keep a 2 pt
  coloured gutter bar and a word-level tint on top of the line wash.
- `showcase-appearance.png` (light) is an older Settings capture showing UI Font **Inter**, Code Font **IBM Plex
  Mono**, Theme **OpenCode**, Color scheme **System**, plus Zoom/Reduce motion/Text rendering rows; current
  source has since switched the code font default to **OpenMono** and migrated old font names away
  (`features/settings/src/lib.rs:377-400`). Treat the screenshots as layout/colour evidence, not current font
  defaults. `showcase-diagram.png`, `showcase-egg.png`, and `showcase-terminal.png` are promotional states for
  features viz does not need (Mermaid diagrams, new-session egg, terminal); their surfaces match the same tokens.

#### Typography, spacing, radii, icon sizes

| Concern | OpenCode Dev value | Source |
|---|---|---|
| Sans font | Inter variable, real weights 440/530/670 | `crates/opencode-ui/src/style.rs:16` |
| Mono font | **OpenMono** (Anomaly's Iosevka-derived font); `style.rs:16` still says IBM Plex Mono but that comment is stale — actual fonts are `InterVariable.ttf` + `OpenMono-{Regular,Bold,Italic}.ttf` (`apps/desktop/src/lib.rs:307-360`) | `apps/desktop/src/lib.rs:307-360`; `apps/desktop/assets/fonts/` |
| UI text | 13/16, weight 440, tracking −0.04 | `style.rs:17` |
| UI medium | 13/16, weight 530, tracking −0.04 | `style.rs:18` |
| UI small | 12/16, weight 440 | `style.rs:19` |
| Prose (`MD`) | 14/22.4, weight 440 | `style.rs:20` |
| Prompt bubble (`BUBBLE`) | 14/21, max width 570.5 (`BUBBLE_MAX`) | `style.rs:21,329` |
| Headings H1/H2/H3 | 17/24, 15/24, 13/20 weight 600 | `style.rs:22-24` |
| Reply Markdown headings | 17/25.5, 15/22.5, 14/21 weight 670, 14/21 weight 530 | `style.rs:26-31` |
| Code (`CODE`) | 13/20 mono, weight 440 | `style.rs:85` |
| Tool code (`TOOL_CODE`) | 13/20 mono, weight 440, tracking −0.04 | `style.rs:88` |
| Composer prompt | non-shell **14/440/21** (`bubble_font`; High-readability 14.5/22.5); shell mode 13/440/20 mono; editor min height 45, dock min 89, max 180, toolbar 44 | `style.rs:65-70`; `session-view/src/composer/view.rs:17-20,400-406,492-498`; `composer/mod.rs:28-31` |
| Permission title / hint / code | 13/20 530, 13/20 440, 13/20 mono | `session-view/src/dock/permission.rs:23-28` |
| Breadcrumb | 13/16 530 tracking −0.04; slash 13/16 440 | `apps/desktop/src/shell/view/header.rs:13-17` |
| Reading lane | `CONTENT_W = 696` (`--container-session` 744 minus 24 px sides) | `style.rs:137-139` |
| Composer dock | side/bottom inset 12 (`DOCK_SIDE`), max height 180 | `style.rs:141-143`; `session-view/src/composer/mod.rs:27-28` |
| Radii | row 6, panel 10, composer 10 (`rounded-xl`), buttons/icon buttons 6, tab pill kit default, dialog presets Normal 480×368 / Tall 480×600 / Large 680×600 / XLarge 880×680 | `theme.json` `numbers.radius-row/radius-panel/inset-shell`; `session-view/src/composer/mod.rs:99-101`; `crates/opencode-ui/src/dialog.rs:1-18` |
| Control heights | 28 pt toolbar/icon/button/tree rows (composer toolbar 44 high, min dock 88), 36×28 tree toggle, 44 pt titlebar on Windows/Linux / 48 pt on macOS when a caption row shows, 36 pt top-tab row off Windows with 8 pt top pad | `session-view/src/composer/mod.rs:169-184,398-408`; `session-view/src/composer/view.rs:107-111`; `panel_chrome.rs:15-21,102-114`; `apps/desktop/src/shell/view/chrome.rs:20-35` |
| Sidebar | default 240, min 136, max 640; insets 11/3; action rows 28 (`px 8`, gap 8, radius 6) | `apps/desktop/src/shell/view/sidebar.rs:40-45,56-80` |
| Inspector/tree chrome | header 48, rows 28, indent 21.5, filter field single line, toggle 36×28 | `crates/opencode-ui/src/panel_chrome.rs:15-21,102-180` |
| Timeline rhythm | `S=16` same-kind rows, `M=20` agent prose↔activity, `L=32` around prompts/blocks | `crates/session-view/src/timeline/rhythm.rs:28-35` |
| Icons | 16 pt standard; 14 pt small/status/filter; 7 pt status dots (6 pt over avatar corners); 20 pt trailing status slot; 28 pt controls; 16 pt tab avatar and draft pencil | `apps/desktop/src/shell/view/tab_strip.rs:755-778`; `style.rs:641-727`; `tab_strip/slot.rs:434-469`; `rune-kit-core` `shell/sidebar.rs:327-336` |
| Focus/hover | 2 pt focus ring at `border-focus`, 2 pt outside or 2 pt inset for full-width rows; selection is never drawn in the focus colour; hover 4%/6% ink wash; pressed 8%/10%; row active `alpha-light-10` dark / hover light | `crates/opencode-ui/src/focus.rs:1-26`; `theme.json:212-214,296-298`; `palette.rs:538` |
| Elevation (to drop) | `--v2-elevation-raised` = 0.5 pt ring + 2 shadows, floating = 8, overlay = 16; dark adds a 0.5 pt lit top edge | `palette.rs:55-57,589-611` |

### 1.2 Base16 mapping — single source in `viz-client::theme`

The mapping is already implemented in `crates/viz-client/src/theme/roles.rs` (`Roles::derive`, line 173) and
must stay the only place it lives. Every field is a pure function of `Scheme::base()` (`base00`–`base0F`,
`scheme.rs:52-72`). Contrast floors are constants in `roles.rs:12-18` / tests `crates/viz-client/tests/theme.rs`:
`TEXT = 5.5`, `SECONDARY = 5.2`, `LEGIBLE = 4.5`, `GRAPHIC = 3.0`. `ground`/`legible` may nudge a slot toward
`Toward::White` (dark scheme) or `Toward::Black` (light) until the floor is met; `dark` is
`base05.luminance() > base00.luminance()` (`scheme.rs:170-176`).

| `Roles` field | opencode token(s) it stands in for | Base16 source | Derivation (`roles.rs`) |
|---|---|---|---|
| `canvas` | `background-bg-base` | `base00` | `ground(base00)` (`:178`; `ground = legible(TEXT)` at `:177`) |
| `sidebar` | `background-bg-deep` | `base01`/`base02` | dark: `background.shift_lightness(-0.015)` when `surface` is lighter else `surface`; light: `background.over(wash, reach .024)` when `surface` lighter else `surface` (`:181-191`) |
| `surface` | `background-bg-layer-01`, cards/composer/code frames | `base01` | `ground(base01)` (`:178`) |
| `surface_recessed` | `background-bg-layer-02`, filter wells/rails | `base00`/`base01`/`base02` | dark: `background.over(surface, .60)`; light: `background.over(wash, reach .032)` (`:192-196`) |
| `surface_drawer` | tucked composer drawer | `base00`/`base01` | `ground(background.over(surface, .85))` (`:197`) |
| `mine` | user message wash | `base00`/`base02` | `ground(background.over(wash, reach .038 dark / .032 light))` (`:198-201`) |
| `chip_fill` | `background-bg-layer-02/03`, inline chips/keycaps | `base01`/`base02` | dark: `surface.over(wash, .35)`; light: `background.over(wash, reach .028)` (`:202-206`) |
| `surface_raised` | `surface-raised-stronger-non-alpha`, popovers/dialogs/cards | `base01`/`base02`/`lightest` | dark: `surface.over(wash, reach .045)`; light: `scheme.lightest()` (`:207-211`) |
| `surface_nested` | nested popover layer | `base01`/`base02`/`lightest` | dark: `surface_raised.shift_lightness(.045)`; light: `lightest` (`:212-216`) |
| `hover_wash` | `overlay-simple-overlay-hover` | `base02` mixed with `base05` | interactive = `wash.mix(base05, .35)`; overlay alpha solved to Oklab lightness step `.030`, capped so `TEXT` stays 5.5 on all tinted surfaces (`:217-235`) |
| `selected_subtle` | quiet selected row | same | step `.040` (`:236`) |
| `selected` | active row / tab wash | same | step `.055` (`:237`) |
| `pressed_wash` | `overlay-simple-overlay-pressed` | same | step `.065` (`:238`) |
| `scrim` | `overlay-simple-overlay-scrim` | `darkest` of ramp | `darkest.alpha(.50 dark / .32 light)` (`:239`) |
| `hairline` | `border-border-muted`/`border-base` | `text` | `text.alpha(.11 dark / .12 light)` (`:318`) |
| `border_control` | `border-border-base` | `text` | `text.alpha(.15 dark / .17 light)` (`:319`) |
| `border_strong` | `border-border-strong` | `text` | `text.alpha(.24)` (`:320`) |
| `border_dashed` | dashed empty slots | `muted` | `muted.alpha(.45)` (`:321`) |
| `text` | `text-text-base` | `base05` | `legible(base05, 5.5)` over every surface (`:258`) |
| `text_strong` | headings/active titles | `base06` (fallback `base05`) | `base06` if not overly chromatic and stronger than `text`, else `text.shift_lightness(±.08)` (`:259-266`) |
| `text_secondary` | labels/subtitles | `base05` + `base04` | `legible(mix(base05, base04, .35), 5.2)` (`:267`) |
| `muted` | `text-text-muted` | `base04` | `legible(base04, 5.2)` (`:268`) |
| `faint` | `text-text-faint` | `base03` | `legible(base03, 4.5)` (`:269`) |
| `accent` | `background-bg-accent`/focus fill | `base0D` | `legible(base0D, 3.0)` (`:271`) |
| `accent_text` | `text-text-accent` | `base0D` | `legible(base0D, 4.5)` (`:272`) |
| `on_accent` | `text-text-contrast` on accent | contrast pick | max contrast among `canvas`, `base07`, `lightest`, `darkest`, fallback black/white (`:274-286,329`) |
| `steer` | steer/effort emphasis | `base09` | `legible(base09, 4.5)` (`:273,330`) |
| `info` | `state-fg-info` | `base0C` | `legible(base0C, 4.5)` (`:332`) |
| `delegated` | delegated/subagent purple | `base0E` | `legible(base0E, 4.5)` (`:333`) |
| `danger` | `state-fg-danger` | `base08` | `legible(base08, 4.5)` (`:287`) |
| `success` | `state-fg-success` | `base0B` | `legible(base0B, 4.5)` (`:288`) |
| `warning` | `state-fg-warning` | `base0A` | `legible(base0A, 4.5)` (`:337`) |
| `added` | diff added line background | `base00` + `base0B` | `ground(background.over(success, .14 dark / .12 light))` (`:290-291`) |
| `added_word` | diff added word background | `base00` + `base0B` | `ground(background.over(success, .28 dark / .24 light))` (`:290,292`) |
| `removed` | diff removed line background | `base00` + `base08` | `ground(background.over(danger, .14 dark / .12 light))` (`:293`) |
| `removed_word` | diff removed word background | `base00` + `base08` | `ground(background.over(danger, .28 dark / .24 light))` (`:294`) |
| `project[0..8]` | project monograms | `base0D, 0B, 0E, 09, 0C, 08, 0A, 0F, 04` | each `legible(LEGIBLE)` (`:342-346`) |
| `syntax.keyword` | syntax keyword | `base0E` | `code(...)` = `legible` on `[canvas, surface, added_word, removed_word]` at 4.5 (`:348,:295-301`) |
| `syntax.string` | strings | `base0B` | `code(base0B)` (`:349`) |
| `syntax.constant` | numbers/attributes | `base09` | `code(base09)` (`:350`) |
| `syntax.comment` | comments | `faint` (`base03`) | `code(faint)` (`:351`) |
| `syntax.type_name` | types | `base0A` | `code(base0A)` (`:352`) |
| `syntax.function` | functions/headings/links | `base0D` | `code(base0D)` (`:353`) |
| `syntax.property` | properties | `base08` | `code(base08)` (`:354`) |
| `syntax.punctuation` | punctuation/operators | `muted` (`base04`) | `code(muted)` (`:355`) |
| `syntax.inserted` | inserted diff ink | `success` (`base0B`) | `code(success)` (`:356`) |
| `syntax.deleted` | deleted diff ink | `danger` (`base08`) | `code(danger)` (`:357`) |
| `syntax.plain` | base code ink | `text` (`base05`) | `code(text)` (`:358`) |
| `syntax.regex` | regex | `base0C` | `code(base0C)` (`:359`) |

Consequences of the mapping:

- `base07` is not the text tier (that is `base05`, with `base06` for strong text); it is an `on_*` fill candidate
  and part of the grayscale ramp whose lightest member feeds light-theme `surface_raised`/`surface_nested`
  (`scheme.lightest()`; for the default GitHub light scheme that is `base00`). `base02` is the wash source, not a
  text tier. `base0F` currently only differentiates project monogram ink (`project[7]`), matching base16's
  "last accent" slot; it could feed a future warning-adjacent role but is not needed by the UI.
- Diff backgrounds are **derived tints**, exactly:
  `added = ground(canvas.over(success, 0.14))` dark / `0.12` light;
  `added_word = ground(canvas.over(success, 0.28))` dark / `0.24` light; `removed`/`removed_word` use `danger`
  (`base08`) at the same opacities. `success`/`danger` are already contrast-grounded `base0B`/`base08`. So the
  diff wash is a blend of the *grounded* base00 canvas with base0B/base08, then re-grounded to preserve 5.5:1 body
  text on top.
- Hover/selection washes are `base02` mixed 35% toward `base05`, with alpha solved per scheme so they read at the
  same Oklab lightness step and never break `TEXT` contrast.
- `Roles` is generic over colour type: `Roles<Rgba>` is the domain type; `.map(|c| ...)` converts once per client.

### 1.3 Proposed `viz-client::theme` API

Most of the shape already exists (`crates/viz-client/src/theme/mod.rs:17-21`); the evaluation recommends keeping
it and adding only the thin conversion seam:

```rust
// crates/viz-client/src/theme/mod.rs (existing, plus doc-level guarantees)
pub enum Appearance { Dark, Light }
pub struct ThemeConfig { pub dark: Option<SchemeSource>, pub light: Option<SchemeSource> }
impl ThemeConfig {
    /// Reads [client.theme]; a malformed file/table returns Err naming the side,
    /// and callers fall back to Scheme::default_for(appearance).
    pub fn scheme(&self, appearance: Appearance) -> Result<Scheme, String>;
}

impl Scheme {
    pub fn builtin(name: &str) -> Result<Self, String>; // 24 vendored base16 schemes
    pub fn default_for(appearance: Appearance) -> Self; // github-dark / github
    pub fn from_file(path: &Path) -> Result<Self, String>;
    pub fn from_colors(colors: &BTreeMap<String, String>) -> Result<Self, String>;
    pub fn appearance(&self) -> Appearance;
}

impl Roles<Rgba> { pub fn derive(scheme: &Scheme) -> Self; }
impl<C> Roles<C> {
    pub fn map<D>(self, convert: &impl Fn(C) -> D) -> Roles<D>;
}

// Proposed in viz-client::highlight (docs/evals/highlighter.md): the syntax-kind lookup
// shared with the TUI; callers pass roles.syntax.
impl SyntaxKind {
    pub fn color<C>(self, syntax: &Syntax<C>) -> &C;
}
```

- **Desktop adapter (`viz-desktop/src/theme.rs`, ~60 LOC):** `Roles<Rgba>::map` with
  `fn paint(role: Rgba) -> rune::Color { Color { r: role.red, g: role.green, b: role.blue, a: role.alpha } }`
  (both `Rgba` and `rune::Color` are linear-light sRGB with straight alpha; this is the same conversion the old
  `crates/viz-desktop/src/theme/mod.rs:132-139` used). Then build one `rune_kit_core::Kit`:
  - start from `Kit::from_palette_focus(PaletteSeed { bg: canvas, fg: text, accent }, PaletteFocus::Accent)`
    (`crates/rune-kit-core/src/tokens/palette.rs:111`), or construct `Kit::neutral(dark)` and overwrite all
    `Palette` fields as the old desktop did (`crates/viz-desktop/src/theme/mod.rs:140-260`; delete that file but
    reuse the field mapping);
  - `Palette`: `bg_base/page = canvas`, `bg_deep = sidebar`, `layer_01 = surface`,
    `layer_02 = mine`, `layer_03 = chip_fill`, `layer_04 = surface_raised`, `text_*= text/muted/faint/strong`,
    `border_base/muted/strong = border_control/hairline/border_strong`, `hover/pressed/scrim` from roles,
    `success/warning/danger/info = StateColors { bg: surface.mix(fg, 0.12), fg, border: surface.mix(fg, 0.35),
    icon: fg }` (same construction as old theme.rs `state_colors`). Keep `border_focus = accent`.
  - `SyntaxTheme::from_kit(&kit).with(Syntax::Keyword, colors.syntax.keyword)` etc. mapping the 17 kit
    `syntax::Syntax` kinds to the 12 `Roles::syntax` fields (the old `Typography::highlight` at
    `crates/viz-desktop/src/theme/typography.rs:30-55` is the exact 17-entry table).
  - `DiffLook::from_kit(&kit)` then override `.bg(colors.canvas).text(colors.text).header(colors.surface)
    .gap(colors.surface_recessed).added(colors.added, colors.added, colors.added_word)
    .removed(colors.removed, colors.removed, colors.removed_word).added_bar(colors.success)
    .removed_bar(colors.danger).syntax_theme(syntax)` (builder methods at
    `crates/rune-kit-core/src/diff/view/look.rs:161-198,283-320`). The gutter uses the line tint because
    `Roles` has no separate gutter tier yet; add one derived field `added_gutter = canvas.over(success, 0.20 dark /
    0.17 light)` if the split reads flat.
  - Typography: use Rune's default `AppSpec::fonts = &[]` + `families = ("Inter", "ui-monospace")`
    (bundled Inter; system mono; `crates/rune/src/tooling.rs:40`), or vendor Inter + OpenMono via
    `AppSpec::fonts` to match Dev exactly. Use the scale from §1.1: UI 13/16 440, UI medium 13/16 530, small
    12/16, body 14/22.4, code 13/20 mono, micro 11/15.
- **TUI adapter (`viz-tui/src/theme.rs`, existing pattern):** flatten translucent roles over `roles.canvas`, then
  reduce each colour to 24-bit/256/ANSI by Oklab distance (`viz-tui/src/theme.rs:122-137`). It currently imports
  `viz_config::theme` (`crates/viz-tui/src/theme.rs:9`), which no longer exists after the theme move to
  `viz-client`; W3 must change that import to `viz_client::theme` and delete any duplicate role math. This is the
  concrete proof the mapping must be shared, not copied.
- **Highlight bridge (`viz-client::highlight`, proposed in `docs/evals/highlighter.md`):** `Span { range, kind:
  SyntaxKind }` and `highlight(lang, code)` map `rune-highlights`' 73 Zed captures to the 12 syntax roles; the
  desktop mostly does not call it for built-in widgets (kit `Markdown`/`CodeView`/`DiffView` use `SyntaxTheme`
  from §1.3), but uses it for any custom `El::spans` text and shares it with the TUI code blocks. Do not add a
  `rune` dependency to `viz-client`; the colour conversion stays in each frontend.

Colour picker / command palette / plugin themes are out of scope: one scheme per appearance from
`[client.theme]`, with `VIZ_SCENE_THEME` overriding it for headless snapshots.

### 1.4 What to borrow and drop visually

**Borrow:** flat layer stack + 1 px hairlines; 13/16 UI type and 14/22.4 prose; 28 pt controls and 6 pt control
radius; 10 pt composer radius; 696 pt reading lane; 16/20/32 rhythm; quiet pills/chips using `chip_fill`; focus
ring in `accent` (2 pt); 2 pt selection rules; split/unified diff with 2 pt change bars, word tint, and folded
unchanged ranges; 14/16/20 pt icons; status dots/spinner; 48 pt panel header + 28 pt tree rows + 21.5 indent;
composer dock inset 12; sidebar 240/136/640.

**Drop:** 4-layer elevation shadows and lit top edges (viz is explicitly flat — PLAN/AGENTS say no shadows, blur,
or glow; use `scrim` in dialogs and hairlines elsewhere); `rune-theme-opencode`'s fixed palette and the 45-theme
`themes.json` catalog; 570.5 pt bubble width (viz uses the 696 lane with the same ~570 pt bubble cap); Chromium-precise
sRGB rounding tricks (`palette::over`); readability/dyslexia font modes; custom `opencode-ui` token duplication
(`Pal` has 200+ fields) — viz needs only its `Roles`; hero/egg/branding artwork; i18n strings.

---

## 2. Layout

### 2.1 Thread tab strip

OpenCode Dev's model: a tab is an open session (`TabKind::Session`) or an unsent draft (`TabKind::Draft`); a
draft becomes a session tab on its first prompt (`apps/desktop/src/shell/tabs/mod.rs:35-195`). Each tab
carries its server key, id, title, directory; the uid is unique per window (`Tab::uid`, `tabs/mod.rs:166-195`).
Tabs persist per window in the window store under `tabs`, `tabs.info`, `tabs.closed` (`shell/tabs/actions.rs:48-101`),
*not* on the server, so saved titles survive a launch without the server. The list is rendered with
`rune_kit_core::shell::TabStrip` inside `WindowTitlebar` (`titlebar.rs:87-107,172`; `tab_strip.rs:542-625`):
28 pt rows, 6 pt gap, 16 pt avatar, status mark, close button, drag reorder, middle-click close, `+` as
`trailing_action` (`titlebar.rs:243-261`). The top bar is 44 pt on Windows/Linux and 36 pt off Windows for top
tabs (`chrome.rs:20-35,87-107`), filled `bg_deep`; it also carries search/automations/settings buttons and, on
macOS, the traffic-light inset. Status mapping (`tab_strip.rs:755-778`): busy spinner while working, no mark on
the active tab otherwise, warning dot for attention/permission, accent dot for unread, danger dot for failed.

**Viz design:**
- Dev's default top-tab layout hides the sidebar and switches to side/inbox layouts when the user prefers; viz
  keeps the tab strip **and** sidebar visible as one fixed workspace screen and drops that layout switcher.
- A tab is `{ env: EnvKey, thread: Option<ThreadId> }`; `None` is a new-thread draft tab (pencil icon, title
  from first non-empty line of its draft or "New thread"). Opened by clicking a sidebar thread, by `+`, or by
  launching a new thread from a repo. Closing removes it from the tab list and calls `WorkspaceClient::close_thread`
  if no other tab uses that thread; it never deletes the thread.
- Leading element: **harness brand badge**, not Dev's project avatar (viz threads belong to a harness and the
  repo is in the sidebar). Use `viz_client::brand::Brand::for_harness(summary.harness)` →
  `Brand::svg(theme)` rendered via `rune::Icon::svg` at 16 pt; fall back to a generic chat glyph for unknown
  harnesses. `Brand::svg` currently returns `&'static [u8]` (`crates/viz-client/src/brand.rs:77-88`) while
  `Icon::svg` takes `&'static str` (`crates/rune-text/src/icon.rs:56`); change `Brand::svg` to return
  `&'static str` (assets are UTF-8; use `include_str!`) or add `Brand::svg_str` — a one-line W3/W4 fix.
- Title: thread title (auto-title or "New thread"), truncated; tooltip with full title + repo/env.
- Status dot: map `ThreadSummary.status` + `unread` to `TabItemStatus`:
  `Working → Busy` (kit spinner at 14 pt), `WaitingQuestion → Attention`, `Error → Failed`,
  `unread → Unread` (hidden on active), `Idle → None`. This is exactly `viz-protocol` `ThreadStatus`
  (`crates/viz-protocol/src/types.rs:222-231`).
- Close: kit close button; middle-click close comes with `TabStrip`. Keyboard: Cmd/Ctrl+T new, Cmd/Ctrl+W close,
  Cmd/Ctrl+Shift+[ / ] or Ctrl+Tab / Ctrl+Shift+Tab cycle, 1..9 jump (optional).
- `+`: opens a draft tab in the active tab's environment/repo (or last selected repo); reuses an already-active
  empty draft; first send does `Request::ThreadLaunch { cwd, harness, model, options, permissions, prompt,
  attachments }` (`crates/viz-protocol/src/rpc.rs:160-181`), then `open_thread` and replaces the draft tab with
  the real thread id. Drafts are not persisted as tabs across relaunch (only open thread refs are; simpler and
  matches "a tab is an open thread").
- Build with `TabStrip::new("thread-tabs", TabOrientation::Horizontal).tabs(...)`:
  `TabItem::new(uid, title).avatar(brand_el).status(mark).closable(true)`, `.active(Some(active_uid))`,
  `.on_select`, `.on_close`, `.on_reorder` (persist order), `.trailing_action(new_button)`,
  `.close_icon(...)`, `.fill(colors.sidebar)`, `.label("Open threads")`; mount in `WindowTitlebar` with
  `WindowTitlebar::from_insets(cx.chrome_insets()).height(44.0 or 36+pad).fill(colors.sidebar).tabs(strip)`
  (`rune-kit-core` `shell/tab_strip.rs:480-490,542-625,155-160`, `shell/titlebar.rs:19-138`). If a fixed row is
  preferred, a plain `row()` of custom pills is acceptable, but the kit widget already provides overflow,
  drag-reorder, middle-click, a11y tablist semantics, and hover groups.
- Persistence in existing client prefs: `$XDG_STATE_HOME/viz/client/desktop.json` (existing path/pattern in
  `crates/viz-desktop/src/prefs.rs:1-2`, `src/app.rs:410-471`, `src/lib.rs:349-356`; old
  `state/prefs.rs` comment `$XDG_STATE_HOME/viz/desktop.json` is stale). Extend the tolerant, versioned schema
  with `open_tabs: Vec<PersistedTab { env, thread_id, title, harness }>` (title/harness cached for offline
  first paint), `active_tab: Option<PersistedTabRef>`, and keep existing pane geometry fields. Use the same
  debounced off-UI-thread atomic writer; never persist open tabs to SQLite or server. On startup show saved tabs
  immediately from cached title/harness, then reconcile against `Workspace` snapshots; drop tabs whose thread
  no longer exists once its environment is connected; offline environments show cached tabs disabled/with a
  connection dot.

**Borrow:** tab content = brand/avatar + title + status mark + close; `+` as trailing action; draft tab becomes
session tab; persistence outside the server; middle-click close/reorder; status mapping.

**Drop:** multi-server tab keys and per-server layouts (viz has env keys but one simple tab list);
side-tabs/inbox/customize/narrow layouts and matched flights between them; tab groups, pins, auto-groups,
snooze, hibernate, undo-close stack, cross-window tear-out, hover preview cards, `tabs.info`/`tabs.closed`
machinery, and 1..9 shortcut badges (unless trivial).

### 2.2 Sidebar

Dev's sidebar (`apps/desktop/src/shell/view/sidebar.rs`) is a 240 pt (min 136, max 640) flush `bg_deep` pane
with 11/3 pt insets: titlebar traffic-light row, action rows (New, Search, Automations, Settings; 28 pt rows,
radius 6, 8 pt padding/gap — `action_row` at `:56-80`), then the session list (28 pt rows, 45 pt two-line rows
with subtitles, 16 pt project avatar, status dot/spinner, title in `text`/`faint`), section headers at 24 pt,
pinned area, and a footer area for plugin slots (`contents` at `sidebar.rs:343-425`). Dev's usage meter (`opencode_ui::go_meter`) lives in Settings › Providers and the model-picker workspace row
(`crates/session-view/src/pickers/go_meter.rs:13-40`, `workspace.rs:294-385`); its Usage dialog is a JS plugin
(`plugins/usage`). There is **no sidebar footer usage popover** in Dev. Bots in Dev are automations (a full page); viz's bot is a thread
with a home directory, so no admin page.

**Viz design:**
- Use `rune_kit_core::shell::SplitView::new(main).sidebar(&sidebar_pane, |s| &mut s.panes.sidebar, sidebar)`
  (`crates/rune-kit-core/src/shell/split.rs:203,242`) with `PaneState::new(240.).range(200., 420.)`
  (`shell/pane.rs:19,91,106`); `SplitView` handles traffic-light insets, resize grip, collapse, persistence hooks
  (`on_sidebar_width_change_tx`). Content is `Sidebar::new().label("Workspace").header(filter + new-thread
  button).virtual_rows(count, key, build)` (`shell/sidebar.rs:53,112`), or `Sidebar::body` holding a flattened
  custom list; use `SidebarRow` (`shell/sidebar.rs:354-576`) with `depth()` for indentation, `selected(true)`,
  `status(RowStatus::Busy|Attention|Unread)`, `detail` for age, `trailing` for per-row action buttons, and
  `on_select`. Row height 28 pt; two-line 40 pt only if a repo path subtitle is useful. Header also gets a
  filter field (reuse the inspector's filter field look) and an env connection summary if multiple envs exist.
- Hierarchy: **Environments → Repos → Threads**, plus **Bots**. Flatten into rows:
  - env row: disclosure chevron + environment name + connection status (`ConnectionStatus::Connecting/Connected/
    Reconnecting` from `viz-client/src/client.rs:50-61`) + thread count; collapsed state in local prefs.
  - repo row (depth 1): disclosure + monogram (`Roles::project` ink tile, or folder icon) + repo label from
    `Workspace::repo_groups()` (`crates/viz-client/src/workspace.rs:297-304,354-408`) + count; `+` trailing
    button launches a draft tab for that repo/env; pinned repos have a small pin/badge; archived threads hidden
    behind a filter/menu.
  - thread row (depth 2, subagent threads depth 3 with a child glyph): status spinner/dot, title, age; click
    opens/focuses the thread tab; unread/attention state comes from `ThreadSummary` (`unread`, `status`); a
    right-click menu offers rename/archive/unread/delete (wire to `Request::ThreadUpdate`/`ThreadDelete` later;
    first slice can omit destructive actions).
  - bots section (separate collapsible header): `Workspace::bots()` (`crates/viz-client/src/workspace.rs:336-341`),
    each `BotInfo { handle, name, home_thread, avatar, discord_connected }` (`crates/viz-protocol/src/types.rs:206-217`);
    row avatar or first initial, name, Discord connected dot; click opens `home_thread` as an ordinary thread
    tab. Inside a bot thread's header, show a bot badge and an "Open folder" action that calls
    `Tx::reveal_path`/`Tx::open_path` (`crates/rune/src/open_path.rs:138,158`) on the thread's `cwd`. No
    separate multi-tab bot admin dashboard.
- **Multiple environments:** `viz-client` currently stores one `WorkspaceClient` per endpoint
  (`WorkspaceClient::connect(endpoint, options)`, `crates/viz-client/src/client.rs:127`). Desktop should own a
  `BTreeMap<EnvKey, WorkspaceClient>`/state entry per env: `"local"` (`Endpoint::resolve(None, config)`) plus
  every named `[environments.<name>]` from `Component::Environments` (`crates/viz-config/src/file.rs:190-203`),
  resolving each with `Endpoint::resolve(Some(name), config)` (`crates/viz-config/src/endpoint.rs:83-105`).
  Propose a `ClientConfig::endpoints(&self, config) -> Result<(EnvKey, Endpoint) list>` helper in viz-client so
  desktop does not re-read config/duplicate resolution. Thread identity everywhere is `(EnvKey, ThreadId)`;
  protocol `ThreadRef { env, thread_id }` (`types.rs:315-320`) carries the server's name for parent/child
  links; map between them on reply. First slice can open `"local"` plus any configured envs, showing per-env
  groups even when one is reconnecting.
- **Usage popover:** a quiet footer row (provider brand marks + "Usage" + chevron) in the sidebar footer that
  opens an anchored popover (`rune_kit_core::overlays::popover::anchored`, `crates/rune-kit-core/src/overlays/popover.rs:28`;
  or Rune `El::anchored`) listing each provider's windows as a 6 pt bar with used % and reset countdown, plus a
  Refresh button. Data is **not yet in `viz-protocol`**: `WorkspaceSnapshot` has no `subscriptions` field
  (`types.rs:63-72`); the proposed wire shape is in `docs/evals/usage-limits-and-icons.md:380-431`
  (`WorkspaceSnapshot.subscriptions`, `Event::SubscriptionsChanged`, `Request::SubscriptionsRefresh`). Design
  the popover component now against a small `UsageWindows` presentation type; hide the footer row when the
  snapshot has no subscriptions, and show a single muted "Usage unavailable" row until W2/server lands.
  Provider marks come from `viz_client::brand::Brand::for_provider` (`brand.rs:62-73`).

**Borrow:** width range/insets, 28 pt rows, status dots/spinner, project avatars/glyphs, collapsible sections,
quiet action rows, footer popover pattern.

**Drop:** Dev's Inbox/Consolidated/Organize/Customize sidebar modes and section editor, pins/snooze/archive
actions in the sidebar, drag-to-reorder tabs in the sidebar, plugins' sidebar header/footer slots, remote
server picker/home page, and the Automations page.

### 2.3 Thread pane

Dev's session page: a 48 pt header with breadcrumb (project / worktree / parent / title), working status, a
context-usage ring/popover, Find and menu (`apps/desktop/src/shell/view/header.rs:13-17,322-390`); a virtualized
timeline of rows with 16/20/32 pt gaps (`rhythm.rs:28-35`), prose in a 696 pt lane, user bubbles, tool trigger
lines and expandable bodies (rail inset 12), thought disclosures, Markdown streaming with `Markdown::streaming`
/ reveal, and a docked composer below (`session-view/src/timeline/mod.rs:405-535`,
`session-view/src/tools/mod.rs:555-720`). Timeline rows are virtualized with `virtual_rows_key_with`,
`virtual_rows_version`, `virtual_rows_append_only`, visible-row callbacks and estimated/measured heights
(`session-view/src/timeline/mod.rs:425-535`).

**Viz design:**
- Header: use `Toolbar` or a 44/48 pt `row()` inside the main pane. Breadcrumb: environment / repo / thread
  title (13/16 530, slash faint), truncated with tooltip; trailing: thread status label (Idle/Working/Waiting/
  Failed), compact context usage from the latest `TurnSummary.usage` (`crates/viz-protocol/src/types.rs:402-415`)
  as a tiny ring/pill opening a popover (tokens/context/cost), inspector toggle (28 pt button), overflow menu
  (rename, archive, fork, delete, copy id). A bot thread shows its bot badge and "Open folder".
- Data source: `Workspace::thread(&ThreadId) -> Option<&ThreadView>` (`crates/viz-client/src/workspace.rs:411`);
  `ThreadView::turn_groups()` already groups entries by turn and includes running/queued turns without entries
  (`workspace.rs:158-178`, `turns.rs:9-31`). `ThreadView::overlay()` exposes live streaming deltas per entry id
  (`workspace.rs:18-89,150-156`) for `DeltaKind::{Text, Thought, ToolOutput}` (`types.rs:601-608`).
- Row model: flatten each `TurnGroup` into virtual rows: turn header (status, origin, timestamp), prompt row,
  assistant prose row(s), thought disclosure row, tool rows, error/compaction/task-result rows, turn footer
  (usage/duration/actions). Keep a stable key per row (`entry.id` / `turn-{id}` / `stream-{entry_id}`) and an
  estimated height; use `El::virtual_rows_key_with` (`crates/rune/src/el/virtual_rows/builders.rs:118`) inside a
  `.scroll(ScrollSpec { stick_bottom: true })` with `.growth(GrowthSpec::default())`
  (`crates/rune/src/el/growth.rs:16`), `.virtual_rows_version(...)`, `.virtual_rows_append_only()`, and
  `.on_visible_rows(...)` (`builders.rs:565`) to trigger `load_older` near the top. When `has_more_older()`, call
  `WorkspaceClient::load_older(id)` (`client.rs:244`) — keyed rows preserve the reader's anchor across prepends
  (`builders.rs` virtual_rows doc). Pin to bottom only while at bottom; upward scroll disables auto-follow.
- Prompt: padded card/bubble (Dev: 14/21, padding 12/8, radius 10, max `min(82%, 570.5)`, fill `layer_02`; viz uses
  `mine` + hairline, radius 12, max 570.5), attachment chips with
  vendored filetype icons (`icons/files/*.svg` via `Icon::svg`; old `ui/file_icons.rs` pattern retained) and image
  thumbnails when available; origin badge for Discord/timer/agent prompts; timestamp.
- Assistant prose: `Markdown::new(text).key(format!("md-{}", entry.id)).streaming(streaming)
  .reveal_lines(...)` / `.reveal(0.18)` while streaming, `.selectable(true)`, `.scroll_wide(true)`,
  `.wrap_anywhere(true)`, `.code_frame(...)` (copy button), `.on_link(|s, url| ...)`, built with `&kit`
  (`crates/rune-kit-core/src/markdown.rs:222,285-291`, `builder.rs:176-238,270`, `links.rs:52`,
  `stream.rs:528`). Append the `StreamOverlay` text to the matching `EntryData::Text`/`Thought` while running; on
  final `EntryUpserted`, the committed entry replaces it (`OverlayEntry` clears in `ThreadView::upsert_entry`).
  `Markdown` caches parse per source and streams unclosed fences/tables without flashing (`markdown.rs` module
  docs); settled rows are memoized only if profiling shows re-rendering cost.
- Thinking: `EntryData::Thought` in a `Collapsible`/disclosure (11 pt muted/italic header "Thinking", body
  Markdown or plain wrapped text, default collapsed unless streaming/running); local open/closed state keyed by
  entry id in `Desktop` (or `Tracked` set).
- Tool cards (`EntryData::Tool(ToolCall)` at `types.rs:532-596`): a quiet trigger row — status glyph/spinner
  (running/completed/failed), kind icon (`ToolKind::{Read, Edit, Write, Bash, Search, Fetch, Plan, Other}`),
  title, short arg preview (command in mono, path with filetype icon, pattern), expand chevron, hover-only
  actions (open file/reveal, copy). Expanded body: `ToolCall.diff` → compact `DiffView` (or `DiffView` with the
  one `FileDiff::from_texts(path, &old_text, &new_text)`, `rune-kit-core` `diff`), `ToolCall.output` →
  `AnsiLogView`/`LogView` (ANSI-aware, virtualized; `crates/rune-kit-core/src/ansi_log/mod.rs:311`,
  `ansi_log/view.rs:354`) or `CodeView` when plain, with a "truncated" badge if `truncated`; long bodies scroll
  inside a bounded max height. Running output appends from `DeltaKind::ToolOutput`.
- Error/Compaction/TaskResult rows: quiet callout (`Error` danger border/bg; `Compaction` divider/accordion;
  `TaskResult` card with child link that opens the child thread as a tab).
- Streaming/scroll: `AppSpec::poll` applies deltas and requests an animated frame only when new text arrived;
  keep `tx.instant()` for snapshot/poll catches; `ScrollSpec { stick_bottom: true }` plus
  `tx.keep_on_screen`/`scroll_into_view` when the user sends a prompt; stop auto-follow on user scroll-up.
- Empty/offline/error states: "Start a thread" CTA on a draft tab, skeleton/spinner while opening, retry panel
  when a connection is reconnecting, inline error for failed `open_thread`/`send`.

**Borrow:** 48 pt header + breadcrumb, 696 lane, 16/20/32 rhythm, quiet tool trigger + hover-group actions +
disclosure body with 12 pt rail, Markdown streaming/code frames, context ring popover, docked composer, virtual
timeline. **Drop:** session Find bar, message navigation/rewind/fork UI, prompt queue/outbox strip, subagent
activity capsule, inline `ui` generative UI, Mermaid/video/audio/PDF renderers, comment/annotation toolbar,
tool-specific renderers for OCR/office/browser, scroll-anchoring heuristics beyond keyed virtual rows, and
per-token motion experiments.

### 2.4 Composer

Dev's composer is a docked card 12 pt from the sides and bottom, max width `CONTENT_W + 2*12` (720), radius 10,
filled `layer_01` in dark / `bg_base` in light (`style.rs:139-151`; `session-view/src/composer/mod.rs:105-115`);
an auto-growing prompt editor (`TextEdit`, 14/21 non-shell / 13/20 mono shell, padding 16/12/16/8, min 45 pt,
dock min 89 pt, max 180 pt with internal edge fade; `composer/mod.rs:27-31`, `composer/view.rs:17-20,100-186`);
an attachment chip strip above; a 44 pt toolbar with 28 pt controls starting with `+`
attach (`composer/mod.rs:169-184`), model/agent/effort picker pills and ghost buttons, and a 28×28 submit button
(radius 6, contrast fill; send arrow ↔ stop square with a 0.2 s scale swap; `composer/mod.rs:398-408`,
`composer/view.rs:58-80`). Enter sends, Shift+Enter newlines; `@`, `/` popovers open above; attachments paste and
drag-drop; drafts/history are per session.

**Viz design:**
- Dock at the bottom of the thread pane: `col().px(12.0).pb(12.0).child(card)` with `max_w(720.0)`, inner
  lane max 696; card `fill(colors.surface)` + 1 px `colors.hairline` + `radius(10.0)`; focus-within border
  `colors.border_strong` (flat, no shadow). In dark, `surface` (`base01`) reads as layer-01; in light `surface`
  is slightly below `canvas` (base01) — add a `hairline` so the card stays distinct without shadows.
- Editor: Rune `text_input(&slot.edit, styles::prompt())` multi-line (14/21, matching Dev's `bubble_font`; 13/20
  mono for shell mode) with `.key("composer-prompt")`,
  `.return_inserts_newline(false)` (default: plain Return submits through `.on_submit`, Shift+Return inserts a
  newline; `crates/rune/src/el/input.rs:227` and `el/text/selection/field.rs:162,188`), `.on_edit` bound to the
  active tab's `DraftSlot` (or local `TextEdit` updated from it), `.wrap_anywhere(true)`, padding 16/12/16/8,
  min height 45, dock min height 89 (editor + 44 toolbar), scroll max height 180, placeholder "Ask anything, @
  files, / commands". Auto-grow by natural height capped at
  180; preserve focus on tab switch.
- Attachments: row of chips above editor (filetype icon via `icons/files`, truncated name, size, remove ×);
  image paste/drop produces `AttachmentInput { name, mime, data_base64 }` (`types.rs:440-448`); `+` opens
  Rune's native multi-file dialog: `tx.open_files(FileDialogOptions { .. }, |s, result, tx| ...)`
  (`crates/rune/src/file_dialog/tx.rs:104`) — no `rfd` dependency needed. Enforce `MAX_ATTACHMENT_BYTES`
  (`viz_protocol`) and respect harness options/permission if image attachments unsupported (show a toast).
- Pills/toolbar: Dev's 28 pt pill row holds `+`, Agent, Model, Effort, Speed, mic and Send/Stop; it has **no
  harness selector and no permission pill** (auto-accept is a settings/shortcut). Viz adds those two required
  selectors to the same row: left `+` attach (28×28); then `Combobox` pickers (`crates/rune-kit-core/src/overlays/combobox.rs:465-505`)
  for harness selection (`Workspace::harnesses()`) and model/thinking options (`ThreadDetail.available_options`,
  grouped by `OptionCategory::{Model, ThoughtLevel, Mode, Other}` at `types.rs:107-116`; use
  `.trigger(ghost_with(...))` custom 28 pt trigger, `.label("Model")`, `.on_search_change` / state in `Desktop`);
  a permission pill ("Ask" / "Allow") reflecting `ThreadDetail.permissions` (`PermissionPolicy::{Ask, Allow}`)
  that sends `Request::ThreadUpdate { permissions: Some(...) }`; a thinking pill only when the active model
  exposes a `ThoughtLevel` option. Right: 28×28 send/stop button: send accent fill (`colors.accent`) with
  `on_accent` arrow when draft has text; while running and draft empty, stop square (danger or neutral fill) calling
  `WorkspaceClient::stop` (`client.rs:293`); steady-state button icons from `lucide-static-svg`; tooltips with
  shortcuts. Keep pills quiet: 28 pt tall, 6 pt radius, `text_secondary`, hover `hover_wash`.
- Send path: if active tab is a thread, call `client.send_draft(&drafts, thread_id, attachments)` (clears the
  draft file only after `thread.send` succeeds, `client.rs:276-291`) and clear `DraftSlot` on `Ok`; if draft tab,
  call `Request::ThreadLaunch` with the draft text/attachments, then `open_thread`; errors keep text and show an
  inline/toast error (never retry automatically). `send_draft` currently reads from disk and sends via
  `Client::send`; with `DraftSlot` holding unsaved text, either flush debounce first or call `client.send(id,
  slot.text(), attachments)` then `drafts.remove(id)` on success — the shared `DraftSlot::submit` should own this
  so TUI and desktop behave identically.
- Completion: unified `@` (`viz_client::completion::{mention_token, rank_mentions, MentionItem, MentionKind}`,
  `crates/viz-client/src/completion.rs:16-95`) using `WorkspaceClient::complete_mention(root, query, limit)`
  (`client.rs:323`), and `/` commands from `viz_client::commands::on(Surface::DesktopSlash)` plus harness
  `ThreadDetail.commands` (`commands.rs:306-330`; `commands::shadows` hides shadowed harness commands). Render
  the suggestion popover anchored above the editor (`popover::anchored` or `Combobox` in `external_filter` mode);
  keyboard Up/Down/Enter/Tab/Esc handled by a small local completion state machine (no global kernel). Keep it
  simple in W4: filtering + selection in `Desktop`, one popup; slash/mention insertion replaces the token range.
- Drafts: one `DraftSlot` per open tab (thread or draft tab). Load/restore drafts via `Drafts::get/set/remove`
  (`crates/viz-client/src/draft.rs:68-160`); debounce saves ~300 ms in a background task; textual autosave never
  blocks the UI; offline sends fail fast and keep the draft. Draft tab has no `ThreadId`; store its draft under a
  client-local draft id or only in memory until launch (simplest: in-memory `String` + attachments; no file).
- Keyboard: Enter send, Shift+Enter newline, Esc stop when running, Cmd/Ctrl+U or plus to attach, Up/Down recall
  history optional; avoid `.return_inserts_newline(true)` for the composer.

**Borrow:** dock geometry/radius/fill, editor metrics and 180 cap, `+`/pills/send-stop layout, ghost picker
triggers, attachment chips, Enter/Shift+Enter, quiet 28 pt toolbar. **Drop:** queue/steer dropzone UI, prompt
history combo, dictation/mic, secret bar, shell mode toggle, per-model budget badges, remote upload cards,
in-place morphing dock to questions/permissions, quoted comment cards, and rich inline pill editing beyond
plain text + `@` tokens.

### 2.5 Right inspector (Git changes + diff)

Dev's review is a full code-view surface (its panel chrome/commands are a JS plugin in Dev,
`plugins/review`, while the diff engine is Rust; viz implements the panel directly in Rust): a shared file-panel frame with a 48 pt header, 28 pt tree rows with a
21.5 pt indent, a borderless filter field with search/clear, a 36×28 tree toggle, file rows with status/counts,
and `DiffViewer` backed by `rune_kit::diff` (`crates/opencode-ui/src/panel_chrome.rs:1-21,102-180`;
`crates/opencode-code-view/src/diff/view.rs:52-85`; `features/review/src/engine.rs`; the mode toggle in
`apps/desktop/src/surfaces/review/mod.rs:191`). Split/unified mode is persisted (Dev keeps it per app; viz keeps it in client prefs); file headers are
sticky; unchanged ranges fold and expand; word changes and syntax colours come from the kit `DiffView`
(`crates/rune-kit-core/src/diff/view.rs`). Dev also has a Find bar and inline line comments; viz does not need
them.

**Viz design:**
- Mount the inspector in the main `SplitView::inspector(&inspector_pane, access, content)`
  (`shell/split.rs:247`), default 320 pt, range 240–480 (`PaneState::new(320.).range(240., 480.)`), open/width
  persisted in client prefs. Toggle in the thread header and keyboard shortcut.
- Data: `Request::GitStatus { target: GitTarget::Thread { thread_id } }` and
  `Request::GitDiff { target, path }` (`crates/viz-protocol/src/rpc.rs:385-399`); replies `GitStatus { root,
  branch, files: Vec<GitFileStatus { path, previous_path, status: GitChangeKind, staged }> }` and `GitDiff {
  root, patch, truncated }` (`types.rs:885-938`). Fetch on thread open and when its `running_turn` transitions
  to finished/idle (or on a manual refresh button and a debounced timer while the pane is visible); parse
  `patch` into `Vec<FileDiff>` with `rune_kit_core::diff::parse(&patch)` (`crates/rune-headless/src/diff/parse.rs:69`;
  re-exported `rune-kit-core/src/diff/mod.rs:15-17`) in a background task if large (parse is pure/Send) and store
  `DiffState` on the UI thread. GitStatus gives every changed file even if the diff is truncated.
- Header (48 pt): "Changes" title, branch name (`GitStatus.branch`), refresh button, inspector close; a
  split/unified segmented toggle (two small icon buttons or `SegmentedControl`) persisted in prefs.
- Changes tree: `Tree::new(|s| &s.inspector.files, |s| &mut s.inspector.files, FileNode::label)` over
  `TreeModel<ChangeFile>` built from `FileTree::new().build(...)` (`crates/rune-kit-core/src/tree.rs:76,255`,
  `tree/view.rs:360-390`, `tree/file_tree.rs:64`); rows 28 pt, filetype icons via vendored SVGs, status letter
  (`GitChangeKind`: Added/Untracked success, Modified/Renamed/Copied/TypeChanged warning, Deleted/Conflicted
  danger) and optional `+N −M` stats computed from parsed diff; staged files get a small dot/badge. Filter field
  above the tree: `TextEdit` single-line with search glyph and clear button; on change call
  `TreeModel::filter(|f| path contains query)` / `clear_filter` (`tree.rs:255-259`) or rebuild from filtered
  list; show a "No changes" empty state when clean, "Diff truncated" notice when `GitDiff.truncated`.
- Diff: a single `DiffView` below (or beside in wide windows) the tree, with file selection calling
  `DiffState::show_only(Some(index))` (`diff/state/display.rs:33`) or `None` for all files; filter can also
  narrow the `DiffState` to matching files. Build with
  `DiffView::new(|s| &s.inspector.diff, |s| &mut s.inspector.diff).key("inspector-diff").look(theme.diff_look())
  .syntax_theme(theme.syntax).code_font(styles::mono_code())` (`diff/view.rs:290-367`, `look.rs:283-320`).
  Split/unified toggle calls `DiffState::set_mode(DiffMode::Split | Unified)`
  (`diff/state/display.rs:78-90`; `DiffMode` in `rune-headless/src/diff/rows.rs:10-19`). Dev defaults to split
  and forces unified below 680 pt without changing the saved preference; viz can do the same or simply show the
  toggle disabled in a narrow pane. Dev's diff rows are 24 pt with a 33 pt file header; kit `DiffView` defaults
  to 20 pt code rows (`diff/state.rs:111-116`), so pass `.code_font(TextStyle { size: 13.0, line_height: 24.0,
  .. })` to match Dev's review density. Collapsed unchanged
  lines and expansion are built into `DiffView` (`FoldRow::Summary` default or `FoldRow::LineInfo` like OpenCode;
  `Expand::Up/Down/All`, `EXPAND_STEP = 20`, `diff/state.rs:102-120` and `display.rs:174-192`; gutter `+` expands). Word diff,
  sticky file headers, selectable code, copy, and syntax highlighting are built in. Keep the `DiffState` in
  `Desktop` (not view-local) so mode/scroll/selection survive tab switches; clear/replace on thread switch.
- No file preview, comments, open-in editor, or find bar in the first rewrite; add `Tx::open_path` for "open file"
  only if a row context menu is trivial. If the thread is not in a Git repo, show a quiet "Not a repository"
  state from the RPC error.

**Borrow:** panel header/tree/filter geometry, file rows with filetype icon + status + counts, split/unified
toggle persisted, `DiffView` (sticky headers, folded gaps, word diff, 2 pt bars, selectable code), narrow
empty/truncated states. **Drop:** Dev's full Review tab + plugin `ui.diffView` contract, inline annotations and
line comments, file tree editor/rename, untracked folder loaders with deferred live edits, in-diff edit mode,
Find bar, and the huge incremental highlight pool (use `kit`'s built-in session pool; only add a pool if
profiling on 50k-line diffs demands it).

### 2.6 Permission and question dialog

Dev does **not** use a modal for permissions: the composer surface morphs into a docked permission card
(`crates/session-view/src/dock/mod.rs:122-143`; `dock/permission.rs:1-15`). Its anatomy: warning icon 20×20 in a
column with 8 pt gap (title/content indented 28), title "Permission required" 13/20 530, optional origin label
for a subagent, FIFO queue counter "1 of N" when several wait, tool description/name + request message, tool
argument lines (`CODE`, scroll max 160 pt), requested patterns/resources list (scroll max 240 pt), and a footer
button row (right-aligned, 8 pt padding/gap): Deny (ghost), Allow always (neutral, only if `can_save`), Allow
once (submit). Buttons are 28 pt tall, radius 6, 12 pt horizontal padding; they disable while a reply is in
flight (`dock_busy`), and one request stays pinned until resolved/cancelled/switched away (`QueueState`,
`step` at `permission.rs:46-101`; card frame `permission.rs:435-563`; `face` at `:580-680`). A question uses the
same dock with a radio/checkbox option list, custom text input, progress dashes/counter, Back/Next or Submit
(`dock/question/classic.rs:210-270`).

**Viz design:** implement this as a **modal dialog** (the PLAN explicitly calls for a "permission dialog" and a
"question dialog"; a modal keeps the composer draft visible and works for subagent/permission requests even
when the active tab is different, while reusing the card's anatomy):
- Mount in the root `El` when `active_thread.pending_question` is `Some`, plus full-window `scrim` fill of
  `roles.scrim`, centered card on `surface_raised` with 12 pt radius (Dev's dialog radius), `border_strong` hairline, width 520–600,
  padding 16 pt, gap 12 pt. Use `role("dialog")`, `labelled_by("permission-title")`, `.modal_tx(true, ...)`,
  `.on_escape(...)`, `.focus_return(...)` as in `examples/react-port/src/lib.rs:614-672`; or the kit `Dialog`
  component (`crates/rune-kit-core/src/overlays/dialog.rs:171-204`) with its size presets
  (`crates/opencode-ui/src/dialog.rs:1-18`). Keep card flat (no shadows; scrim + hairline).
- Permission (`Question::Permission { id, tool, title, options }`, `crates/viz-protocol/src/types.rs:613-625`):
  header warning glyph (`roles.warning`) + title + optional `1 of N` count; body shows `title` and the linked
  tool call from the transcript (`Entry` whose `id == tool`: command with `CodeView`, path with filetype icon,
  or compact `DiffView` of `ToolCall.diff`), plus harness-provided option labels; footer maps `PermissionChoice`
  by `PermissionKind` (`types.rs:671-680`) — AllowOnce primary accent button, AllowAlways neutral,
  RejectOnce/RejectAlways ghost (danger ink); unknown kinds fall back to neutral in provider order. Do not
  hardcode labels; use `choice.label` (Dev has no deny/allow keyboard shortcuts; viz may add optional `y`/`a`/`n`/
  `Esc` accelerators bound by kind, plus an 0.8 s arrival guard so a newly-shown question cannot be submitted by a
  key already in flight). Pressing an option
  sets `pending_reply = Some(request_id)` (buttons disabled/opacity 0.4), calls
  `Request::QuestionAnswer { thread_id, request_id, answer: QuestionAnswer::Permission { option_id } }`
  (`rpc.rs:306-314`), and clears on reply/next `ThreadLive`. Queue FIFO of pending questions pinned by id (Dev's
  `QueueState` behavior) so a second request does not replace the first mid-read; display one at a time.
- Form (`Question::Form { id, message, fields }`, `types.rs:627-634`): same dialog, message heading, fields by
  `QuestionFieldKind` (`Text` → multi-line `TextInput`/`TextEdit`, `Select` → `Combobox`, `Boolean` → `Checkbox`
  or `Switch`; defaults applied), required validation, Submit (`QuestionAnswer::Accept { fields }` as JSON
  values), Decline, Cancel. `QuestionField`/`QuestionOption` are at `types.rs:684-727`.
- While waiting, the tab strip status is `Attention` and the sidebar row shows warning dot; the dialog can be
  dismissed with Escape (Cancel) which sends `QuestionAnswer::Cancel` or keeps the thread waiting? Specify:
  Escape closes/minimizes the dialog without answering, leaving the tab Attention dot and a clickable "1 waiting
  question" banner above composer to reopen; reject/allow buttons send answers. This avoids accidental denial.
- Subagent questions: if a child thread raises a question, its `ThreadRef` is routed via `agent.answer`; first
  slice can surface only the active thread's `pending_question` (`ThreadDetail.pending_question`) and clearly
  document that subagent pending questions are a follow-up once sidebar shows child threads. Note `ThreadLive`
  events only update open threads; `WorkspaceClient` keeps `pending_question` in `ThreadDetail` (`rpc.rs:595-604`,
  `client.rs` apply_live).

**Borrow:** warning title, tool/argument/pattern layout and scroll caps, button variants/order, FIFO pinned queue
+ counter, disabled-while-replying, tool-call preview, Enter/Escape handling. **Drop:** composer-morphing dock
(viz uses modal dialog), auto-accept settings UI (server policy handles `permissions=allow`; show policy pill in
composer), secrets forms, question composer variant, and the "morph" spring choreography; use a short opacity
transition or instant.

### 2.7 Borrow vs drop summary

| Area | Borrow from OpenCode Dev | Drop / change for viz |
|---|---|---|
| Tokens | layers, hairlines, text tiers, status/diff formulas, typography, 28 pt controls, radii | accent palette replaced by base16 `Roles`; no shadows/blur; no multi-theme catalog |
| Tabs | model (session + draft), title/status/close/`+`, persistence outside server, reorder, middle-click | harness brand badge instead of project avatar; no tear-out/groups/pins/snooze/hibernate/side layouts |
| Sidebar | width/insets, 28 pt rows, status dots, section headers, footer popover | env→repo→threads + bots hierarchy; no inbox/customize/organize modes; usage popover from future `subscriptions` |
| Thread pane | header/breadcrumb, 696 lane, 16/20/32 rhythm, tool trigger + rail body, Markdown streaming, context ring | no find/rewind/fork/annotations/genui/media/tool-specific renderers; no plugin slots |
| Composer | dock geometry, editor metrics/cap, attachment chips, `+`, picker pills, send/stop | no queue/steer dropzone/dictation/secrets/shell mode/morphing dock; plain text + `@`/`/` completion |
| Inspector | file panel geometry/filter, tree rows/counts, split/unified, `DiffView` folded gaps/word diff | no Review tab, comments, in-diff edit, find, untracked-folder loader |
| Permission | warning card anatomy, options by kind, FIFO pin, footer buttons, busy state | modal dialog instead of composer dock; no secret/auto-accept forms |
| Architecture | direct Rune + `rune-kit-core` widgets, explicit state machines, small data boundaries | no kernel/plugins/storage/browser/office/terminal/sidecar/tab-hibernation/perf machinery |

---

## 3. Rune idioms at `f993510`

### 3.1 Conventional Rune usage to copy

These are verified against `~/Projects/rune-ref` at `f993510`; `examples/react-port/src/lib.rs` is the closest
small app template (plain state + `Latest` + `poll` + modal + headless tests), and OpenCode Dev shows the same
idioms at large scale (with extra machinery we do not copy).

**View composition — plain functions returning `El`.** Views are `fn view(s: &S, cx: &mut Cx<S>) -> El`, built
with `row()`, `col()`, `el()`, `text()`, `.child/.children`, stable `.key(..)` strings, and conditional
`.children(iter)` construction. No component framework or hooks:

```rust
// examples/react-port/src/lib.rs:676-700
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let mut root = el().key("root").w_full().h_full().fill(t.bg).child(
        row().key("shell").w_full().h_full().min_h(0.0)
            .child(sidebar(s, t, dark))
            .child(detail_pane(s, t, dark)),
    );
    if s.modal_open { root = root.child(new_item_modal(s, t, dark)); }
    root
}
```

Rune README `crates/rune/README.md:88-107` summarizes the model: explicit keys preserve retained identity;
handlers queue mutations between frames with `&mut S`; `.on_press(|s, tx| ...)` does not run inside layout.
Layout rules to remember: every element is `display:flex; position:relative; flex-shrink:0; box-sizing:border-box`;
text stays single-line until `.wrap()`; borders take 0 layout width unless `.border_layout()`; `.grow(..)` inside
an auto-height ancestor collapses to 0 unless the ancestor is bounded with `.h(..)`/`.min_h(0.0)`
(`crates/rune/README.md:161-180`). That last rule is important for the thread scroll viewport and inspector.

**Local state — one owned struct, no store framework.** Put UI state in plain fields on `Desktop`
(`state: TextEdit` for inputs, `Option<...>`/enums for modes, selected ids, open sets). Handlers mutate `&mut S`
directly; `TextEdit` is the controlled text model bound with `.on_edit(|s| &mut s.field)`
(`examples/react-port/src/lib.rs:399-412,576-614`). For hot derived data, `rune::Selector<T>` caches a pure
computation and `rune::region`/`region_with` cache subtrees (`crates/rune/README.md:120-160`,
`crates/rune/src/memo/region.rs:30-39`); OpenCode Dev additionally wraps individual fields in `rune::Tracked<T>`
and uses `region_with` to isolate sidebar/composer rebuilds (`packages/desktop/apps/desktop/src/shell/app_state.rs:3-65`,
`apps/desktop/src/shell/view/sidebar.rs:330-355`). Viz should start with plain fields + `memo`/`region` where
profiled; do not add `Tracked` everywhere or a custom kernel. Never put a shadow domain model in view state:
render directly from `Workspace`/`ThreadView`, or extract only pure display strings via shared presentation.

**Async task → UI event flow.** Rune runs the UI on one thread. Three standard bridges:

1. `rune::Latest<T>` for debounced latest-wins work (search/mentions/model catalogs): `.debounce(Duration)`,
   `.request(input, |input| blocking_work)`, waker set once in `AppSpec::setup`, drained by `.take()` in
   `AppSpec::poll` (`crates/rune-core/src/latest.rs:581-608,739`; full example at
   `examples/react-port/src/lib.rs:101-120,254-270,730-742` and `crates/rune-core/src/latest.rs:44-135`).
2. `rune::task::spawn` / `spawn_after` / `serve` for one-off or long-lived off-UI-thread work, delivering
   results via an `AppHandle::update`/`update_if` or a channel + `Waker` (`crates/rune-core/src/task.rs:166-235`,
   `crates/rune/src/runtime/cx.rs:20-28` for `Env`, `Waker` is `Arc<dyn Fn() + Send + Sync>`,
   `crates/rune-core/src/lib.rs:159`). `AppSpec::poll: Option<fn(&mut S, f64, &mut Tx) -> bool>` runs at the
   start of every frame; return `true` only when visible state changed and use `tx.instant()`/`tx.wake_after`
   judiciously (`crates/rune/src/tooling.rs:45,55`).
3. For viz specifically, `WorkspaceClient` already owns Tokio tasks (`WorkspaceClient::connect` must run in a
   Tokio runtime; `crates/viz-client/src/client.rs:121-128`). Keep one Tokio runtime handle in `Desktop`; on
   startup spawn each env client and a small Tokio watcher:

```rust
// viz-desktop/connections.rs (sketch)
let client = WorkspaceClient::connect(endpoint, ClientOptions::default());
let state = client.state();                 // watch::Receiver<Arc<ClientState>>
let wake = waker.clone();                   // AppSpec::setup
tokio::spawn(async move {
    while state.changed().await.is_ok() { wake(); }
});
// poll(): read client.snapshot() (Arc clone) per env; if pointer/epoch changed, rebuild rows; return true.
// actions: runtime.spawn(async move { let r = client.open_thread(id).await; tx_ui.send(UiEvent::Opened(r)); });
```

Play to Rune's `AppSpec::poll` budget: no blocking calls in `view`/`poll`/`init`, no `wake_after(<=33ms)`
busy loops, no unbounded static maps without eviction — `scripts/app-audit` checks these heuristics
(`~/Projects/rune-ref/scripts/app-audit:1-89`; README `:315`). For `WorkspaceClient` state, use the watch
receiver's `Arc` identity or a cheap version instead of hashing the whole workspace per frame (Dev's
`Tracked`/narrow-stamp discipline is the large-scale version, `apps/desktop/src/shell/tick.rs:1-120`).
Rune's `../rune-ref` headless tests can run `App::headless_runtime_with_on_ready` for work kicked off in
`on_ready` (`crates/rune/src/app/headless.rs:62`).

**Virtual rows.** Use `.growth(GrowthSpec::default()).virtual_rows(count, estimated_height, key, build)` inside
a bounded `.scroll(..)` viewport (`crates/rune/src/el/virtual_rows/builders.rs:80-126`); only visible rows plus
overscan are built and laid out; rows keep measured heights by key across inserts/prepends. Extra builders:
`.virtual_rows_key_with` (zero-alloc stack keys), `.virtual_rows_version(version)`,
`.virtual_rows_append_only()`, `.on_visible_rows(...)`, `.virtual_overscan(...)`
(`builders.rs:112-136,223,254,565`). The lazy row builder receives `&S`, so capture stable keys/ids, never a
`Vec` index in handlers (`builders.rs:56-78`). Use it for the thread timeline (estimated 80–120 pt), the diff
(`DiffView` does this internally via `virtual_rows_key_with`, `diff/view.rs:191`), the inspector tree
(`Tree` does this too), and long sidebar lists if needed.

```rust
// crates/rune/README.md:143-150 / builders.rs:86-100
region("rows", || col().growth(GrowthSpec::default()).virtual_rows(
    count, 72.0,
    |s: &S, i| s.rows[i].id.clone().into(),
    |s: &S, i| row_el(&s.rows[i]),
))
```

**Memo.** `rune::memo(id, version, || El)` and `memo_with_hash` (`crates/rune/src/memo.rs:685-694`) reuse the
built subtree, flattened nodes and retained layout when `version` (a hashable tuple of every visual/semantic
dependency) is unchanged. `region`/`region_with` cache a whole subtree by reads/inputs
(`crates/rune/src/memo/region.rs:30-39`); `RetainedRegion` is for isolated high-frequency islands and must not
wrap scroll/sticky/input containers (see Dev guardrails). Use `memo` only for settled expensive rows/panes
(completed tool cards, settled Markdown blocks, sidebar rows, diff/markdown frames) and hash the exact data the
row draws; `rune::Runtime::verify_memos(MemoVerifyMode::STRICT)` in tests catches missing dependencies
(`crates/rune/tests` / `examples/react-port/tests/port.rs:62`). Dev's `memo` usage examples:
`apps/desktop/src/shell/view/tab_strip/slot.rs:434-482` (tab slots keyed by id + status/title/palette) and
`sidebar.rs:330-355` (`region_with` around sidebar contents).

**Hover groups.** Visual hover is paint-only and should not be state: `.hover(Color)` paints an overlay,
`.hover_fill(Color)` replaces fill, `.press(Color)`/`.press_fill`, `.focus_border`, `.cursor`, etc.
(`crates/rune/src/el/visuals/interaction.rs:8-60`). `.hover_group()` marks a subtree whose descendants style
themselves with `.group_fill/.group_color/.group_opacity/.group_radius` while hovered or focused within;
`.hover_group_shared(key)` links non-nested elements (e.g. virtualized rows), `.hover_group_pointer()` excludes
keyboard focus (`interaction.rs:223-290`). Use hover groups for:
tab close buttons (show under the tab group), sidebar row trailing actions, tool card hover actions, composer
pill chevrons, diff line `+` buttons (kit `DiffView` does its own). Dev uses `.hover_group_focus()` (a hidden compatibility alias of `.hover_group()` at f993510;
new code should call `.hover_group()`) + `.hover(...).group_color(...)` for sidebar rows and tab slots (`apps/desktop/src/shell/view/sidebar.rs:56-80`;
`tab_strip/slot.rs`), and `scripts/app-audit` flags `.on_hover(...)` handlers that keep hover in state without
`tx.live_only()` (`scripts/app-audit`: hover kept in state check).

```rust
// crates/rune/src/el/visuals/interaction.rs:269-289
row().hover_group().child(
    el().fill(Color::TRANSPARENT).group_fill(colors.hover_wash)
)
```

**Theming.** Rune's `Kit` (`rune-kit-core/src/tokens/kit.rs:25,516`) is the single theme object every kit widget
reads; `Kit::from_palette_focus(PaletteSeed { bg, fg, accent }, PaletteFocus::Accent)`
(`tokens/palette.rs:111`) derives a neutral base, and you overwrite `kit.c` (`Palette`) / `kit.ty` / `kit.radius`
/ `kit.motion` with viz roles as in §1.3. `SyntaxTheme::from_kit(&kit)` then `.with(Syntax::Keyword, color)`
(`crates/rune-kit-core/src/syntax/theme.rs:18-83`) and `DiffLook::from_kit(&kit)` (`diff/view/look.rs:93-136`).
`Cx::system_dark()` (`crates/rune/src/runtime/cx.rs:635`) chooses the appearance; `AppSpec::fonts = &[]` uses
Rune's default `("Inter", "ui-monospace")` families (`crates/rune/src/tooling.rs:40`). Do not call
`rune::theme::with_blend`/custom blend pipelines; viz's `Rgba` and Rune both use linear sRGB + straight alpha;
flatten alpha only for the terminal TUI. For `VIZ_SCENE_THEME`, resolve the named scheme and force the scene's
appearance rather than relying on headless `Env::system_dark`.

**rune-kit-core widgets to use (verified at `f993510`)**

| Widget | Verified API (f993510) | Viz use |
|---|---|---|
| `shell::TabStrip` / `TabItem` | `TabStrip::new(key, TabOrientation)`, `.tabs(...)`/`.lazy_tabs(...)`, `.active(Option<&str>)`, `.trailing_action(El)`, `.on_select/.on_close/.on_reorder/.drag_state`, `.close_icon`, `.fill`, `.build(&kit)` (`shell/tab_strip.rs:474-625`); `TabItem::new(id, title).avatar(El).icon(&Icon).status(Option<TabItemStatus>).closable(bool)` (`:123-160`); `TabItemStatus` 5 variants (`shell/tab_strip/types.rs:100-111`) | thread tab strip |
| `shell::WindowTitlebar` | `WindowTitlebar::from_insets(cx.chrome_insets()).height(..).top_padding(..).leading(..).tabs(strip).trailing(..).fill(..).build(&kit)` (`shell/titlebar.rs:19-138`) | top strip + empty/placeholder windows |
| `shell::SplitView` / `shell::Sidebar` / `SidebarRow` / `PaneState` | `SplitView::new(main).sidebar(&pane, access, content).inspector(&pane, access, content).toolbar(Toolbar::new()).titlebar_inset(cx.titlebar_inset()).build(&kit)` (`shell/split.rs:203-266,466`); `PaneState::new(width).range(min,max)` (`shell/pane.rs:19-106`); `Sidebar::new().header(...).footer(...).virtual_rows(...)` (`shell/sidebar.rs:53-150`); `SidebarRow::new(label).icon/avatar/subtitle/detail/badge/trailing/status(RowStatus)/selected/depth/on_select/on_close` (`:354-576`) | 3-pane shell, sidebar |
| `diff::DiffView` | `DiffState::new(Vec<FileDiff>)` (`diff/state.rs:303`), `set_mode/set_collapsed/show_only/expand` (`state/display.rs:33,85,149,174`), `DiffView::new(get,get_mut).key(..).look(DiffLook).syntax_theme(SyntaxTheme).code_font(TextStyle).build(&kit)` (`diff/view.rs:290-367`, `look.rs:283-320`) | inspector diff + tool diffs |
| `diff::parse` / `FileDiff` | `parse(&patch) -> Vec<FileDiff>` (`rune-headless/src/diff/parse.rs:69`); `FileDiff::from_texts(path, old, new)` (`rune-headless/src/diff/model.rs:416`); `DiffMode::{Unified, Split}` (`rune-headless/src/diff/rows.rs:10-19`) | Git patch and tool diffs |
| `Tree` / `TreeModel` / `FileTree` | `Tree::new(get,get_mut,label).row(..).on_select(..).on_open(..).build(&kit)` (`tree/view.rs:360-520`); `TreeModel::filter/clear_filter/reveal` (`tree.rs:230,255`); `FileTree::new().build(paths)` (`tree/file_tree.rs:64`); `FileNode` data | inspector changes tree |
| `Markdown` | `Markdown::new(src).key(k).streaming(bool).reveal(f32).selectable(true).scroll_wide(true).wrap_anywhere(true).code_frame(..).on_link(..).build(&kit)` (`markdown.rs:222,285-291`; `builder.rs:30,116,176-238,270`; `stream.rs:528`; `links.rs:52`); caches parse per source and streams open fences | assistant prose/thoughts |
| `CodeView` | `CodeView::new(&str).language("rust").first_line(..).gutter_digits(..).wrap_anywhere(true).line_numbers(true).build(&kit)` (`code_editor/source.rs:72-164`, builders `code_editor/surface.rs:267-372`); read-only selectable code | tool command/output, file preview |
| `Combobox` | `Combobox::new(key, &ComboboxState, &[ComboboxOption], access).label(..).current(Some(id)).on_choose(handler).on_search_change(..).trigger(el).build(&kit, &mut layer)` (`overlays/combobox.rs:465-673`) | model/harness/thinking/permission selectors, form selects |
| `AnsiLog` / `AnsiLogView` / `LogView` | `AnsiLog::new()` (`ansi_log/mod.rs:311,318`), `AnsiLogView::new(&log).build(&kit)` (`ansi_log/view.rs:354-365`), virtualized `LogView::new(get)` (`ansi_log/virtual_view.rs:53`) | tool shell output |
| `rune::Keymap` (in `rune`, not kit-core) | `Keymap::new().bind(seq, action)/.bind_alternatives(...)/.bind_action::<A>(...)` (`crates/rune/src/input/keymap.rs:188-252`); `App::keymap(keymap)` (`crates/rune/src/app/keymap.rs:15`); `El::key_context(tag)` / `El::on_action_id(id, handler)` (`el/handlers/keymap.rs:144,196-219`); `Tx::set_keymap` (`el/tx/keymap.rs:63`) | global shortcuts routed by focus context (`"Composer"`, `"Inspector"`, `"Modal"`), conflict detection from Rune |
| `rune::prefs::Prefs` (in `rune`, not kit-core) | `Prefs::open(app_id)` / `Prefs::at(path)`, `get::<T>(key)`, `set(key, &value)`, `remove(key)` (`crates/rune-core/src/prefs.rs:107,131,164,203-223`); atomic per-key JSON | available, but viz should keep its existing typed `client/desktop.json` schema for compatibility; do not create a second prefs file |

`ComboboxState`/`ComboboxOption` and `Preview`/`ToastStack` are re-exported from `rune_kit_core` (`lib.rs:266-306,326`);
`Keymap` and `prefs` are re-exported from `rune` (`rune/src/lib.rs:360,516-530`). Note the naming in the task:
`Keymap` and `Prefs` are Rune core APIs, not `rune-kit-core` widgets.

**`rune-highlights`.** `rune_highlights::Highlighter::highlight(lang, src) -> Vec<(Range<usize>, Token)>`
(`crates/rune-highlights/src/lib.rs:176-210`; `Lang::from_name`/`from_name_or_auto` `:75-115`), and
`HighlightSession::new(lang, src)` + `flush`/`line_tokens_into`/`line_highlights_into` for incremental streaming
(`crates/rune-highlights/src/session.rs:128-162,295`; docs in `lib.rs:1-35`). `rune-kit-core` already embeds
this behind `syntax::Highlighter::builtin()` (`crates/rune-kit-core/src/syntax/highlighter.rs:19-105`) and
`SyntaxSession`/`SyntaxSessionPool` (`syntax/session.rs:39,384`) which `CodeView`/`DiffView`/`Markdown` use with
`SyntaxTheme`. `viz-client::highlight` should wrap the capture→role table (see `docs/evals/highlighter.md`) for
TUI shared spans, not duplicate kit-core's highlighter on desktop. Only reach for `HighlightSession` directly if
a custom non-kit code surface streams very long blocks.

### 3.2 OpenCode Dev architecture NOT to copy

These are real, well-engineered choices for a 107k-LOC multi-server desktop app; they are wrong for viz's
single-user, ~8k-LOC frontend and are explicitly excluded by PLAN/AGENTS:

- **Plugin host / Psychoscript JS runtime.** `plugins/`, `crates/opencode-plugin-runtime`,
  `crates/opencode-plugin-spec`, `apps/desktop/src/plugin_host/` (hundreds of files, `contract.json` codegen,
  hot-reload, sandboxed JS). Viz is static direct Rune; no JS runtime, no UI-node contract, no plugin themes
  or sidebar/titlebar slots. (Dev `ARCHITECTURE.md` §1-2; `AGENTS.md` `plugins/` and `features/` tiers.)
- **Kernel, state slots, feature registry, scheduler.** `crates/opencode-kernel` (`StateSlots`/`Slot`,
  `OverlayStack`, `LifecycleScheduler`, `CommandRegistry`, `Feature<S>`), `apps/desktop/src/kernel.rs`, and the
  four-phase `tick.rs` scheduler stages (`INGEST_*`, `DERIVE_*`, `REACT_*`, `PERSIST_*`;
  `apps/desktop/src/tick.rs:15-70`). `struct App` is ratcheted at ≤94 effective fields across
  `app.rs`/`shell/app_state.rs` (Dev `AGENTS.md` `Working here`). Viz uses a plain `Desktop` struct,
  `poll` + handlers, and a couple of explicit enums; do not add slots/DI/feature registration.
- **Client-side server/storage engine and shadow domain model.** `crates/opencode-kit` (HTTP/SSE/WS client,
  service discovery, session/transcript model), `crates/opencode-runtime` (state machines for draft/queue/
  reconnect/etc.), `crates/opencode-servers`, `crates/opencode-storage` (SQLite write-behind, draft journal),
  `crates/opencode-search` (FTS/fuzzy index). Viz owns conversations in server SQLite; `viz-client` is the one
  shared client model; desktop keeps only UI state and client prefs. Never add offline outbox, client SQLite,
  or a client-side transcript cache.
- **Window/layout/tab machinery beyond one screen.** Dev supports top/side tabs, Inbox, Customize, narrow
  (<768 px) layouts, tab groups/pins/snooze/hibernate/undo-close, multi-window tear-out, tab previews, matched
  flights between layouts (`apps/desktop/src/shell/{view,tabs,tab_hibernate,navigation}`, `features/tab-groups`,
  `features/restore`, `features/narrow`). Viz has one workspace screen and one simple tab list; no side-tab mode,
  no snapshots of tabs per layout, no undo/hibernate.
- **Embedded engines and sidecars.** CEF browser panes (`crates/browser-pane`, `apps/browser-engine`), office
  previews (`crates/office-preview`, `apps/office-engine`), Ghostty terminal (`crates/terminal`), media playback,
  `crates/rune-drive`, and the fork-like `crates/opencode-code-view` (custom virtualized code/diff/highlight
  pool) and `crates/opencode-ui` design system (200+ `Pal` tokens, popovers, sheets, drums, odometers, keycaps,
  theme swatches, 45-theme catalog, 332 KiB `themes.json`). Viz uses `rune-kit-core` directly and its own ~6
  files for UI; no sidecars, no browser/terminal.
- **i18n, telemetry, updater, OS integrations, perf/allocator apparatus.** Fluent catalogs (`crates/opencode-i18n`),
  updater/delta, net-trust, credentials, Windows installers, mimalloc `mi_option_set` hacks, `procwatch`
  gauges, `RetainedRegion`/perf breakdown tables, memory ratchets, metrics captions. Viz's AGENTS says keep it
  small: `scripts/app-audit` + Clippy + `arch.rs` are the budget.
- **No-tests policy.** Dev's `AGENTS.md` forbids all tests; viz requires black-box E2E + insta snapshots
  (`AGENTS.md` Testing, `crates/viz/tests/e2e/`). Dev's `--fixture`/stories are useful as fixture shapes; do not
  copy the "no tests" rule.
- **Sunset migration modal.** Exists only in the archived `opencode-rune-ref`
  (`apps/desktop/src/dialogs/sunset.rs`); not in Dev and irrelevant to viz.

**Conventional Rune usage to copy (keep):** plain views/state, `Latest`+`Waker`+`poll`, `El::virtual_rows`,
`memo`/`region`, hover groups, `Kit`/`SyntaxTheme`/`DiffLook`, `TabStrip`/`SplitView`/`Sidebar`/`WindowTitlebar`,
`DiffView`/`Tree`/`Markdown`/`CodeView`/`Combobox`, `AnsiLog`, `Keymap`, `Tx::open_files`/`open_path`, explicit
small state-machine enums for request phases, headless `--snap`/`--tree` and `headless_runtime` tests, and
`scripts/app-audit`.

---

## 4. `viz-desktop` design

### 4.1 Dependencies on `viz-client` (existing vs proposed)

At `fba4cf6`, `viz-client` has:

- `WorkspaceClient` — `connect(endpoint, ClientOptions)`, `state() -> watch::Receiver<Arc<ClientState>>`,
  `snapshot()`, `subscribe_notices()`, `wait_connected()`, `request(Request)`, `open_thread(id)`,
  `close_thread(id)`, `load_older(id)`, `send(id, text, attachments)`, `send_draft(&drafts, id, attachments)`,
  `stop(id)`, `steer(id, text, attachments)`, `complete_mention(root, query, limit)`
  (`crates/viz-client/src/client.rs:127-340`). `ClientState { connection, workspace }`,
  `ConnectionStatus::{Connecting, Connected { hello }, Reconnecting { error, retry_in }}`, `Notice`,
  `SendDraftError`, `SentDraft` (`client.rs:26-78`).
- `Workspace`/`RepoGroup` — `snapshot()`, `threads()`, `harnesses()`, `bots()`, `thread_summary()`,
  `repo_groups()`, `thread(id) -> Option<&ThreadView>` (`crates/viz-client/src/workspace.rs:296-412`).
  `ThreadView` — `detail()`, `entries()`, `turns()`, `has_more_older()`, `overlay()`, `turn_groups()`;
  `OverlayEntry::{text, ..}` and `StreamOverlay` (`workspace.rs:18-178`). `turns::{TurnGroup, group_turns}`
  (`turns.rs:9-31`).
- `Drafts` — `path_for(&StateRoot)`, `load`, `open(dir)`, `path`, `get`, `set` (atomic tempfile), `remove`;
  `$STATE/client/drafts/<thread_id>.md` (`crates/viz-client/src/draft.rs:68-160`).
- `brand::Brand` — `ALL`, `for_harness`, `for_provider`, `svg(theme)` (`brand.rs:35-88`; fix return type as
  noted in §2.1).
- `completion::{MentionKind, MentionItem, MentionToken, mention_token, rank_mentions, short_thread_id}`
  (`completion.rs:16-95`) and `commands::{CommandId, CommandSpec, Surface, COMMANDS, on, parse, lookup, shadows}`
  (`commands.rs:7-330`). `Surface::DesktopSlash` already exists for the composer.
- `theme::{Appearance, Rgba, Toward, Roles, Syntax, Scheme, ThemeConfig, SchemeSource, TEXT, SECONDARY,
  LEGIBLE, GRAPHIC}` (`theme/mod.rs:17-21`, `roles.rs`, `scheme.rs`, `color.rs`); `ClientConfig { environment,
  theme }` (`config.rs:14-27`).

Still missing at `fba4cf6` and needed by the desktop design (W3 deliverables — brief API sketches):

```rust
// crates/viz-client/src/draft.rs (proposed DraftSlot — one per open composer)
pub struct DraftSlot {
    /* thread: Option<ThreadId>, text: String, attachments: Vec<DraftAttachment>,
       dirty/debounce state; replaces the old TUI draft task machinery */
}
impl DraftSlot {
    pub fn open(drafts: &Drafts, thread: Option<ThreadId>) -> Self; // async load via a handle or task
    pub fn text(&self) -> &str;
    pub fn set_text(&mut self, text: impl Into<String>);
    pub fn attachments(&self) -> &[DraftAttachment];
    pub fn attach(&mut self, a: DraftAttachment);
    pub fn detach(&mut self, index: usize);
    pub fn is_empty(&self) -> bool;
    pub async fn save(&mut self, drafts: &Drafts) -> Result<(), DraftsError>;
    /// Launch a draft tab (thread.launch) or send_draft for an existing thread;
    /// clears text only after the server accepts.
    pub async fn submit(&mut self, client: &WorkspaceClient, drafts: &Drafts)
        -> Result<SentDraft, SendDraftError>;
}
```

Desktop consumes `DraftSlot` for the composer and draft tabs; TUI consumes the same type so draft persistence,
autosave debounce and send-clear semantics are written once. If W3 implements equivalent functionality under a
different name, keep the desktop's composer mapping to it instead of adding a second draft store.

- **Shared presentation (`viz_client::presentation`, proposed W3):** pure, UI-agnostic helpers used by both
  frontends: `repo_label(repo) -> &str`, `thread_title(&ThreadSummary) -> Cow<str>`, `status_label(ThreadStatus)
  -> &'static str` / `status_tone(ThreadStatus, unread) -> Tone`, `tool_title(&ToolCall) -> String`,
  `tool_preview(&ToolCall) -> String`, `format_time(ms) -> String`, `format_duration(ms) -> String`,
  `format_tokens(u64) -> String`, `permission_action(kind: PermissionKind) -> PermissionAction`. Currently only
  `turns::group_turns` is shared; move any formatting that both TUI and desktop would otherwise duplicate here.
- **Highlight (`viz_client::highlight`, proposed in `docs/evals/highlighter.md`):** `Span { range,
  kind: SyntaxKind }`, `SyntaxKind` → `Syntax<C>`, `highlight(lang, code)`. Desktop uses the kit's
  `SyntaxTheme` for built-in widgets and `highlight` only for custom spans; TUI uses it directly.
- **Scene fixture constructors:** `ThreadView::from_parts` is `pub(crate)` and `Workspace` has no public
  insertion API (`crates/viz-client/src/workspace.rs:110-133,306-312`). Headless scenes need to construct a
  deterministic `Workspace`/`ThreadView` without a server, and `Desktop` must not keep a shadow model. Propose a
  small public fixture seam in `viz-client`, e.g. `Workspace::from_snapshot(snapshot)` plus
  `ThreadView::from_parts(detail, entries, turns, has_more) -> ThreadView`, or `#[doc(hidden)] pub mod
  fixture { pub fn workspace(...) }` reusing `crates/viz-client/tests/support/mod.rs`. This is ~10 LOC and lets
  scenes, `AppSpec::scenes`, and live code share the exact same types.
- **Multi-env endpoint listing:** propose `ClientConfig::endpoints(&self, config: Option<&Path>) ->
  Result<Vec<(String, Endpoint)>, ...>` (or `viz_client::connect_all`) using `Component::Environments`
  (`crates/viz-config/src/file.rs:190-203`) so desktop does not duplicate config parsing. TUI can keep resolving
  its single selected endpoint.

### 4.2 Proposed module layout (~13–15 files, ~7.4k LOC production)

`Cargo.toml`: `rune` from the workspace pin with the `native-file-dialog` feature (needed by `Tx::open_files`),
and `rune-kit-core` with `default-features = false, features = ["syntax", "markdown", "code-editor", "ansi-log"]`;
drop `mermaid`/`math` unless a scene needs diagrams. Depend on `rune-kit-core` directly, not the `rune-kit`
facade (its defaults pull in `studio`); do not depend on `rune-theme-opencode`. Keep `rune`'s default `json`
feature (debug tooling) and add `rune`'s `tooling` feature only if release binaries need `--snap`/`--tree`.

| File | Est. LOC | Responsibility |
|---|---:|---|
| `crates/viz-desktop/src/lib.rs` | 190 | `run(runtime, config, launch_dir, rune_args)`: install theme (`VIZ_SCENE_THEME`), build `AppSpec` with `scenes`, `setup` (waker/canvas), `poll`, `on_key`, `on_close/on_quit`, fonts, `prewarm_gpu()` (Rune discards the warmup in headless runs); `scene_summaries()` export for tests. |
| `src/app.rs` | 720 | `Desktop` state: env connections + latest `ClientState`s, open tabs/active tab, panes, preference snapshot, per-tab `DraftSlot`/composer state, disclosure open sets, completion state, question dialog state, usage popover, toasts; `poll` drains client/async updates; command methods (open/close tab, launch thread, send, stop, answer, refresh git). No shadow domain model. |
| `src/connections.rs` | 380 | Tokio bridge: per-env `WorkspaceClient`s, watch watchers that call `Waker`, command channels for RPCs (`open_thread`, `send_draft`, `stop`, `question.answer`, `thread.update`, `git.status`, `git.diff`, `file.read`, `attachment.get`), reconnect notices, cancellation on close. |
| `src/prefs.rs` | 190 | Typed `client/desktop.json`: `version`, `open_tabs`, `active_tab`, `sidebar_width/open`, `inspector_width/open`, `diff_mode`, `collapsed_envs/repos`, `filter`? (keep small); tolerant load, debounced atomic save off UI thread (existing `prefs.rs`/`state/prefs.rs` pattern). |
| `src/theme.rs` | 420 | `Roles<Rgba>` → `Roles<rune::Color>`, `Kit` palette/state colors, `SyntaxTheme`, `DiffLook`, typography `TextStyle`s, spacing/radii/icon-size constants, `VIZ_SCENE_THEME` scheme override, `Brand`/filetype `Icon::svg` statics. |
| `src/ui.rs` | 620 | Shared primitives: hairline/card/row helpers, status dot/spinner, pill/ghost button, tooltip/help, empty/error state, filter field, brand badge, vendored filetype icon lookup (`icons/files`), scroll/code-frame copy button, focus/hover helpers. |
| `src/tabs.rs` | 320 | `Tab` model (`env`, `thread: Option<ThreadId>`, draft state), `TabStrip` builder, status mapping, `+` button, tab activate/close/reorder/persist helpers. |
| `src/sidebar.rs` | 720 | `SplitView` sidebar content: filter header, flattened env→repo→thread rows + Bots section, status/age/monogram/actions, collapse state; usage footer trigger + popover (against proposed `subscriptions` presentation). |
| `src/timeline.rs` | 620 | Thread header/breadcrumb/context ring/menu; flatten `TurnGroup` into virtual rows; scroll pinning/load-older/visible-row follow; empty/offline/error states. |
| `src/entries.rs` | 620 | Row renderers: prompt bubble + attachments, Markdown prose/thought disclosures, tool card trigger/disclosure body (`CodeView`/`AnsiLogView`/`DiffView`), error/compaction/task-result rows; streaming overlay concatenation. |
| `src/composer.rs` | 820 | Composer card: editor, attachment chips + file dialog, harness/model/thinking/permission pills (`Combobox`), `@`/`/` completion popover, send/stop, `DraftSlot` wiring, draft-tab launch, keyboard. |
| `src/inspector.rs` | 560 | `SplitView` inspector: header/branch/toggle, changes filter + `Tree`, `DiffState` parse/mode/file selection, `DiffView`, refresh, truncated/clean/non-repo states. |
| `src/dialogs.rs` | 380 | Modal system: scrim, permission dialog (tool preview, options by kind, FIFO queue, busy state), question form (Text/Select/Boolean), accessibility/focus return, reopen banner. |
| `src/scenes.rs` | 600 | Deterministic fixtures (`Workspace`/`ThreadView` via the proposed fixture seam), 10–12 named scenes (empty, sidebar, timeline, streaming, tool-diff, composer-pills, completion, permission, question, inspector-diff-split, inspector-clean, bot-home), `SCENES` registry and `SceneSummary`. |
| `src/platform.rs` | 240 | Window title, `prewarm_gpu`, `Tx::open_files` wrapper, `open_path`/`reveal_path` for bot/thread folders, notifications (if enabled), quit/prefs flush hooks, `Keymap` registration. |

Total ≈ **7,500 LOC** production (+ ~600 LOC tests/fixtures helpers in `src/scenes.rs` counted above; tests in
`tests/`). That fits PLAN's ~7–9k target and is far below the deleted 33.9k-LOC crate. Files stay under ~850
lines so they remain reviewable and `cargo` builds stay incremental. `icons/files/` is retained (~280 SVGs,
MIT license) and `icons/files/LICENSE` stays; old code in `src/` is deleted wholesale except the prefs file
path/pattern and icon lookup pattern.

### 4.3 Build order

Each slice ends green with `just verify -p viz-desktop`, `scripts/app-audit crates/viz-desktop/src`, and light/dark
`--snap` inspection.

0. **Spine (≈500 LOC, before slice 1).** `lib.rs`, `theme.rs`, `prefs.rs`, `scenes.rs` skeleton: `Desktop` can
   start detached with fixture state; `AppSpec` with `scenes`; `VIZ_SCENE_THEME`; `Roles`→`Kit`/`SyntaxTheme`/
   `DiffLook`; an empty workspace shell with `SplitView` + `WindowTitlebar` renders in both themes. Requires
   the `viz-client` fixture seam (§4.1) and `Brand::svg` str fix.
1. **First slice: tabs + sidebar + timeline (≈2.1k LOC).** `connections.rs` live watchers + `WorkspaceClient`
   open/close/send stub; `tabs.rs` (`TabStrip`, draft tab, persistence); `sidebar.rs` (env→repo→threads, bots,
   collapsed state, statuses); `timeline.rs` + `entries.rs` (header, virtual rows, prompts, Markdown prose,
   tool trigger + bodies, streaming overlay, load older); `ui.rs` primitives. Scenes: `empty`, `sidebar`,
   `timeline`, `timeline-streaming`, `bot-home`, `permission-pending` (entries only). Demoable: browse an
   environment, open threads in tabs, read the timeline, launch a draft thread, send/stop a turn.
2. **Composer + permission dialog (≈1.2k LOC).** `composer.rs` (`@`/`/` completion, attachments `open_files`,
   pills via `Combobox` + `ThreadUpdate`, send/stop, draft autosave, draft-tab launch) and `dialogs.rs`
   (permission options/tool preview; form fields; queue/busy/a11y). Scenes: `composer`, `completion`,
   `question`, `permission`. Demoable: full prompt loop with attachments, harness/model/thinking/permission
   settings, and answers.
3. **Inspector + diff (≈600 LOC).** `inspector.rs`: GitStatus/GitDiff fetch on turn end/open, filter tree,
   `DiffState`/`DiffView`, split/unified toggle + persistence, clean/truncated states; tool diff cards reuse
   the same `Theme::diff_look`. Scenes: `inspector-diff`, `inspector-split`, `inspector-clean`.
4. **Polish + tests (≈600 LOC + tests).** Usage popover against `subscriptions` when protocol lands, bot
   "Open folder", keyboard `Keymap`, notifications/quit flush, toasts/offline states; insta JSON scene summary
   + headless interaction tests (tab open/switch/close, sidebar filter/collapse, permission answer, composer
   disabled/send, inspector filter/mode); both-theme PNG review; `just verify` + `just build`.

### 4.4 Headless scenes, snapshots, and element-tree tests at `f993510`

At `f993510`, Rune's agent tooling is built into `App::run`/`App::args`: `rune::tooling::Args` parses argv
(`--list-scenes`, `--snap`, `--tree`, `--tree-at`, `--scene`, `--theme`, `--at`, `--settle`, `--size`, `--scale`,
`--script`, `--trace`, `--video`, …; `crates/rune/src/tooling/args.rs:287-410`). Debug builds (or release builds
with `rune`'s `tooling`/`hot` feature; `tooling/args.rs:158-160`) enter the offscreen headless path; feature names
are `headless` / `devtools = [..., headless, json]` / `tooling = [devtools, headless]`
(`crates/rune/Cargo.toml:75-77`). Keep `rune` default features for `viz-desktop` so debug/test builds have it;
add `tooling` only if release `viz desktop --snap` is required. Do not hand-parse args or gate the scene registry
on `cfg(debug_assertions)`.

- **CLI scene registry:** `AppSpec.scenes: &'static [(&'static str, fn(&mut S))]` (`crates/rune/src/tooling.rs:35`)
  where each scene mutates the initial `Desktop` state after `init`/saved-state restore. `--scene NAME` is
  validated before `init` and applied after it (`crates/rune/src/app/run.rs:424-435`; unknown scene lists valid
  names, `tooling.rs:668-686`). `--list-scenes` (and `--list-scenes --json`, a JSON array) discovers names before
  any state/GPU/window setup (`tooling/headless/discovery.rs:8-35`; `README.md:380-426`). Our `scenes.rs` registers:
  `empty`, `sidebar`, `timeline`, `timeline-streaming`, `tool-diff`, `composer`, `completion`, `permission`,
  `question`, `inspector-diff`, `inspector-split`, `inspector-clean`, `bot-home`. Each scene seeds deterministic
  `Workspace`/`ThreadView` fixtures (fixed timestamps, titles, entries, `GitStatus`/`GitDiff` patch, pending
  `Question`, drafts) through the `viz-client` fixture seam, with no Tokio runtime or network.
- **PNG rendering:** `cargo run -p viz -- desktop --snap out.png --scene <name>` renders through the real
  layout/renderer on a deterministic virtual clock (frame 0 unless `--at`/script; `--settle` runs 3 zero-dt
  settle passes and optional `settle_ready`) with no display server. `--snap` needs a renderer and falls back
  from `HeadlessGpu` to `CpuPainter` when no Vulkan adapter exists (`tooling/headless/run_pool.rs:613-695`;
  `README.md:79,358-378`); `--tree`-only runs skip GPU setup entirely (`run_pool.rs:52-70`). `--scale` defaults
  to 2.0 in the CLI (`tooling/headless.rs:437`); `HeadlessStepperConfig::scale` defaults to 1.0. Rune's generic
  `--theme dark|light` only sets `Env::system_dark` (`headless/run_pool.rs:105`; default dark); `VIZ_SCENE_THEME`
  is viz-specific and maps a scheme name (`github`, `github-dark`, …) to the base16 scheme *and* forced
  appearance in `theme::install`, which `view` uses instead of `cx.system_dark()`. Capture writes via
  `render::write_png` (`tooling/headless/capture.rs:59-70`). For review, run both:
  ```sh
  cargo run -p viz -- desktop --list-scenes
  VIZ_SCENE_THEME=github-dark cargo run -p viz -- desktop --snap out-dark.png --scene sidebar
  VIZ_SCENE_THEME=github cargo run -p viz -- desktop --snap out-light.png --scene sidebar
  ```
  `--script`, `--trace`, `--video`, `--strip`, `--prefer reduce-motion`, `--text-scale`, `--font-smoothing` are
  also available (`README.md:353-485`); treat `--snap` in both themes as the review step required by
  `crates/viz-desktop/AGENTS.md:10-16`.
- **Element-tree inspection (CLI):** `--tree tree.json` writes the element tree + accessibility tree at the
  snapshot frame: `t`, `anim_t`, `viewport`, `scale`, `dark_system`, reduced motion/animating flags,
  `elements[]` (`path`, `key`, `role`, `label`, `text`, `rect`, `visible`, styles, states…), `warnings`, and
  nested `accessibility` (`tooling/trace/tree.rs:31-249`, `frame/host.rs:570-591`, `README.md:365`).
  `--tree-at T1,T2` writes `<tree>.<i>.json`; `rune::tooling::set_tree_hook` (`tooling.rs:178`) lets viz append a
  deterministic `SceneSummary` (selected tab, tab count, thread rows, timeline row count, draft length, open
  dialog, inspector mode, etc.) to `tree.json`. `--script FILE.json` drives taps/typing/key presses from JSON
  (`README.md:380-431`), including `focus_key` and modifier flags (`"cmd": true` for primary shortcuts on
  Linux/Windows, not `"ctrl"`). `--list-windows`/`--window KEY` handle secondary windows (viz has one).
- **Headless integration tests (in-process, primary):** `App::headless_runtime(size, Env::new(dark, scale))`
  creates a no-window, no-GPU, no-rasterizer `Runtime<S>` running init/setup/poll/on_key;
  `headless_runtime_with_on_ready` additionally runs `on_ready` after frame 0 (`crates/rune/src/app/headless.rs:25,62`;
  `Env` at `runtime/cx.rs:20-30`). To apply a named scene, call `rune::tooling::initial_state(&spec, Some(name))`
  (`tooling.rs:656`) and pass the result to `App::with_state` before `headless_runtime` (normal CLI headless
  runs skip `on_ready` unless `--realtime`/`--inspect-socket`). Drive it like `examples/react-port/tests/port.rs`:
  - `rt.frame(0.0)` builds frame 0; `rt.frame_snapshot(dt) -> SnapshotFrame` gives a GPU-free semantic paint
    stream if needed (`runtime/api/frame.rs:29,47`); `rt.verify_memos(MemoVerifyMode::STRICT)`
    (`runtime/api/motion.rs:303`) catches missing memo dependencies; `rt.settle_all()` (`frame.rs:247`);
  - `rt.click("key")` / `rt.click_by_role(role, name)` (`runtime/api/elements.rs:78,158`),
    `rt.key(KeyEvent::from(Key::Down))` (`runtime/input/api.rs:303`), `rt.update(|s, tx| ...)`
    (`runtime/api/update.rs:89`);
  - `rt.accessibility_json()` (`runtime/api/a11y.rs:111`) returns the semantic tree (key, role, name,
    description, states, children) — assert by key/role/name/state; `rt.elements()` returns `Vec<ElementInfo>`
    (`runtime/api/elements.rs:11`, `runtime/elements.rs:37-237`: path, key, test_id, role, label, accessible_name,
    text, rect, target, visible, focused, states…); `rt.a11y_audit()` runs the default WCAG 2.2 AA structural
    audit (`a11y.rs:99`); `rt.accessibility_action(key, Action, data)` triggers assistive actions (`a11y.rs:18`);
    `rt.take_announcements()`/`tx.announce` cover live regions.
  - Scenes in tests share the exact fixtures in `scenes.rs`; use `Env::new(false, 1.0)` for light and
    `Env::new(true, 1.0)` for dark.
- **Raw-pixel stepper (secondary):** when a test needs deterministic RGBA frames without a full CLI run,
  `App::headless_stepper(HeadlessStepperConfig { size, scale, fps, dark, scene, settle_passes, pixel_format,
  .. })` returns a `Result<HeadlessStepper<S>, String>` whose `step_frame`, `seek_to_time`, and
  `read_rgba_buffer` return `RgbaFrame` (`crates/rune/src/tooling/headless/stepper.rs:106-205,277-414`,
  `headless/rgba.rs:173-310`; real implementation gated by `devtools`/debug-`json`/`tooling`). For a bare runtime,
  `Gpu::test_headless()` + `Renderer::render_runtime_to_offscreen` + `Offscreen` is the lower-level path
  (`render/device.rs:256-265`, `render/offscreen.rs:7,196`).
- **Insta snapshots:** follow the existing crate convention (`crates/viz-desktop/tests/scenes.rs:1-5`):
  `insta::assert_json_snapshot!("registered_scenes", summaries)` over `scene_summaries()` (a compact,
  deterministic `SceneSummary` per scene) and targeted `insta::assert_json_snapshot!` on a filtered projection
  of `accessibility_json()` / `elements()` (key/role/name/states/text for visible rows, rounding/omitting rects
  and animation fields) rather than the whole tree. Keep interaction assertions (tab switch, sidebar collapse,
  permission answer, composer send/stop, inspector filter/mode) as ordinary `assert!` tests. The workspace's
  `insta` resolves to 1.49, which supports experimental `insta::assert_binary_snapshot!(name.ext, bytes)` for
  optional PNG goldens; use it only on a pinned platform/rasterizer with pinned fonts/smoothing, otherwise
  `--snap` in both themes is the primary visual check.
- **Fonts and determinism:** use explicit `AppSpec::fonts` + `AppSpec::families` (for exact Dev typography,
  vendor Inter + OpenMono; Rune's default `("Inter", "ui-monospace")` uses system mono, which varies by
  machine) and disable system-font discovery with `rune::text::set_system_fonts(false)` or
  `RUNE_SYSTEM_FONTS=off` for cross-OS `--tree` determinism (`crates/rune-text/src/fonts/system_fonts/switch.rs:1-50`).
  Do not carry over old `viz-desktop/src/theme/mod.rs:33-46`'s runtime `fontique` lookup. For PNG goldens also
  pin `FontSmoothing` (`App::font_smoothing`, `--font-smoothing`). Rune's headless clock is virtual
  (`Runtime::set_wall_time`, `runtime/api/settings.rs:706`; `Cx::wall_time` follows it); pass fixed timestamps
  in fixtures and settle or `--at` animations before snapping. Headless runs are deterministic virtual-clock runs
  at 60 fps by default (`tooling/headless/timeline.rs`), which keeps `--at` stable across machines.

### 4.5 Risks and open questions

1. **Multi-environment client ownership.** `viz-client` currently has one `WorkspaceClient` per endpoint and no
   aggregate; either desktop owns a `BTreeMap<EnvKey, WorkspaceClient>` (proposed) or W3 adds an
   `EnvironmentsClient` in `viz-client` shared with TUI. The desktop design assumes the former plus
   `ClientConfig::endpoints`; confirm during W3.
2. **`DraftSlot` / `presentation` / `highlight` / fixture seam** are not in the tree at `fba4cf6`; they are
   listed as W3 outputs. The desktop design depends on them; build order step 0 should land the fixture seam and
   `Brand::svg` str change before slice 1.
3. **Usage popover wire shape** (`WorkspaceSnapshot.subscriptions`, `SubscriptionsChanged`,
   `subscriptions.refresh`) is designed in `docs/evals/usage-limits-and-icons.md` but not implemented. The
   sidebar footer popover must hide cleanly until it exists; do not add client-side provider probing.
4. **Permission scope for subagents.** `ThreadDetail.pending_question` only reflects the open thread; child
   questions use `agent.answer`. First slice can show the active thread's question modal and surface child
   status in the sidebar; full subagent question routing can wait until child threads open as tabs.
5. **Diff mode/scroll state memory.** `DiffState` holds `FileDiff`/layout caches; keep one per active thread tab
   or clear on tab switch to bound memory (Dev packs/deduplicates; viz can start with lazy per-thread rebuild
   and only cache the parsed patch while the inspector is open).
6. **Rune version drift.** `opencode-dev` pins `0519b5b`, viz pins `f993510`; every API in §3 exists at
   `f993510`, and Rune follows `dev` without rewrites (`crates/viz-desktop/AGENTS.md:18`). Re-check the
   `--snap`/`--tree` flags and `TabStrip`/`DiffView` builders after any future Rune bump; prefer the public
   APIs in §3 over copying Dev helper code.
