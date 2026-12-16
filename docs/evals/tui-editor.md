# TUI Vim composer editor evaluation

**Recommendation:** use `tui-textarea-2` (aliased as `tui-textarea`) plus a small composer-owned Vim layer. Reject `edtui` for the prompt composer and keep hand-rolling out of scope. Treat `ratatui-textarea` as the fallback fork if `tui-textarea-2`'s maintenance risk becomes unacceptable.

Evaluated against the workspace toolchain: Rust 1.99.1, `ratatui = 0.30.2` (`ratatui-core 0.1.2`, `ratatui-widgets 0.3.2`, `ratatui-crossterm 0.1.2`), `crossterm = 0.29.0`. All claims below were checked by throwing away small spike crates that depended on those exact versions; the spikes were run and removed without touching `viz-tui`.

## Candidates and maintenance

| Candidate | Latest | Published | Upstream activity | Dependencies vs our stack | Verdict |
|---|---|---|---|---|---|
| `edtui` | 0.11.11 | 2026-12-06 | Active (165★, 5 open issues; releases Dec 2 and Dec 6, 2026) | `ratatui-core ^0.1`, `ratatui-widgets ^0.3`, `crossterm ^0.29`; compiles with our pins with `default-features = false` and with all features (`arboard`, `syntect`, `mouse-support`, `system-editor`) | Reject for composer |
| `tui-textarea` | 0.7.0 | 2024-10-22 | Stale (last push 2024-12-01, 51 open issues) | `ratatui ^0.29` only; resolves a second ratatui 0.29.0 and fails to render into a 0.30 `Buffer` (`Widget` trait mismatch) | Eliminated |
| `ratatui-textarea` | 0.9.5 | 2026-11-28 | Active Ratatui-org fork (100★, 6 open issues) | `ratatui-core ^0.1.1`, `ratatui-widgets ^0.3.1`, `ratatui-crossterm ^0.1.1`; compiles with our pins | Fallback |
| `tui-textarea-2` | 0.14.1 | 2026-12-10 | Active maintained fork (11★, 3 open issues) | `ratatui-core ^0.1`, `ratatui-widgets ^0.3`, optional `crossterm ^0.29`; compiles with our pins | **Recommended** |

`tui-textarea` 0.7.0 was the original option in PLAN.md. It is dead and incompatible with ratatui 0.30; two active forks exist, so the evaluation covers both. `tui-textarea-2` exposes the familiar `tui_textarea` crate name and can be depended on as `tui-textarea = { package = "tui-textarea-2", version = "0.14" }`.

## Feature comparison

| Criterion | `edtui` 0.11.11 | `tui-textarea-2` + thin Vim layer | `ratatui-textarea` 0.9.5 | Hand-rolled |
|---|---|---|---|---|
| Modes | Normal, Insert, Visual (incl. linewise via `V`), Search | Normal, Insert, Visual/VisualLine, Operator pending; we define exactly the subset we need | Same widget primitives; vim example adds Replace mode | We implement everything |
| Motions | `h/j/k/l`, `w/e/b`, `f/t` (forward only), `0/_/$`, `gg/G`, `%`, `{/}`, page/half-page; no counts; no `F/T/;/,`, `W/E/B`, `?`, `H/M/L` | Widget has `CursorMove` (`Forward/Back/Up/Down`, `Head/End`, `Top/Bottom`, `WordForward/WordEnd/WordBack`, `Paragraph*`, `Jump`); visual-row Up/Down under wrap; counts and find/till are ours (~100 LOC) | Same primitives as `tui-textarea-2`; `screen_to_data`; no `cursor_at_position` | Current editor has grapheme-aware horizontal/vertical motion; Vim motions still ours |
| Text objects | `iw/iW`, `di/ci/vi` with `" ' ( ) [ ] { }`; no outer (`aw/a"`), no `di(` variants beyond inner | We scan `lines()` and select with `start_selection`/`Jump`/`cut`/`copy` (~150–250 LOC) | Same as `tui-textarea-2` | Ours |
| Operators | Hard-coded pairs only: `dd/dw/dW/df/dt/diw/diW/di…`, `cw/cW/cf/ct/ciw/ci…`, `D`, `J`, `o/O`, `A/I/a/i`, `p/P`, visual `d/c/y/p`; `d$`, `d0`, `dj`, `dk` are no-ops; no `r<char>`, `C`, `S`, `Y`, `cc`, `ca…`, counts | We build a proper pending-operator + count + motion/text-object reducer (~200–300 LOC) | Same primitives; no atomic ranges/custom highlight | Ours |
| Undo / redo | Whole-buffer snapshots, max 100; one snapshot per insert session; `u`/`Ctrl+r` verified | Widget `undo`/`redo`, optional typing-run coalescing (`set_undo_coalescing(true)`: `hello` + undo clears the run); yank/paste via `insert_str` is one undo step | Widget undo/redo, one char per typing undo step (no coalescing) | Ours (none today) |
| Visual | `v`, `V` linewise, `viw`, `vi"`/`vi(` etc., visual `d/c/x/y/p` verified | We implement selection + linewise semantics; widget selection is half-open char ranges with styling | Same primitives; no custom highlight | Ours |
| Multiline | Yes (`Jagged<char>` rows) | Yes (`Vec<String>`); `insert_str` normalizes CRLF and splits lines | Yes | Yes |
| Unicode / wide chars | Scalar-char storage; CJK width OK; combining/ZWJ cursor positions drift and edits split clusters; e.g. moving to col 1 of `👨‍👩‍👧‍👦` and pressing `x` removes the first ZWJ | Grapheme-aware wrapping, but cursor/edit unit is still scalar chars: same combining/ZWJ drift and scalar deletion; wide CJK and hit-testing OK | Same scalar cursor limitation; grapheme wrapping OK | Current editor is grapheme-aware for cursor/layout (best here) |
| Soft wrap | Char-width wrap, splits words (`alpha be` / `ta gamma`); `j/k` move logical lines only and skip wrapped rows; source notes wrap has mouse issues; no word wrap | `WrapMode::{None, Glyph, Word, WordOrGlyph}`; all modes split oversized words at graphemes; `Down` moves through visual rows; horizontal scroll when unwrapped | `WrapMode` exists, but `Word` clips oversized words instead of wrapping (`supercalif` then blanks); `Glyph`/`WordOrGlyph` work; visual-row navigation works | Existing `Editor::layout` does grapheme soft wrap and visual-row Up/Down with goal column |
| Rendering / theming | `EditorTheme` (base, cursor, selection, block, status line, line-number style) + char-coordinate `Highlight`; widget owns block/status/gutter; cursor drawn as cell style | `set_style`, `set_block` (optional), `cursor_style`, `selection_style`, `cursor_line_style`, line numbers, `placeholder_style`, `custom_highlight(range, style, priority)`, `CursorRenderMode::{Cell,Hidden}`, `set_min_rows/max_rows`, `measure(width)` | Similar basic styles + placeholder; **no** arbitrary custom range highlight; no cursor render mode/measure | Full control (already renders pills/popups/theme); more code |
| Mouse | Built-in click/drag selection + scroll when `mouse-support` enabled (verified click/drag/scroll; clicks outside ignored) | Widget `scroll` + `cursor_at_position` hit-test (wrapped/wide/scroll-aware, verified); click/drag selection in our layer (~30 LOC) | `scroll` + `screen_to_data` + `scroll_offset` (verified wrapped/wide hit-test); no `cursor_at_position` | Ours |
| Paste | `Event::Paste` built-in; normal-mode paste semantics odd (`abc` + `XY\nZ` → `aXY\nZbc`); no collapse markers | No widget paste handler; we handle `Event::Paste` with `insert_str` (one undo step, multiline verified); collapse markers in our layer | Same as `tui-textarea-2` | Existing collapse markers + expansion already implemented |
| `@` popup + placeholders | Popup can be overlaid after render anchored on `cursor_screen_position()` (verified). No placeholder API; placeholder-before-render workaround conflicts with cursor styling. Mentions only char-coordinate `Highlight`; no atomic edits | Built-in styled multiline placeholder (verified); `custom_highlight` for mention styling (verified); `AtomicRange` skips over mentions on cursor movement and deletes them atomically (verified); `rendered_cursor_position()` anchors popups (verified); easy popup overlay with `Clear` | Built-in styled placeholder; popup anchor via `screen_cursor`/area; **no** custom range styling or atomic ranges | Pills, completion tokens, and paste markers already modeled in `editor.rs`/`completion.rs` |
| LOC we own | ~10.6k external + ~2.1k `edtui-jagged`; ~250–400 integration | ~8.3k external; ~400–600 Vim layer + ~150–250 integration = ~550–850 | ~7.4k external; ~650–950 owned (must reimplement missing features) | Current `editor.rs` is 461 LOC non-modal; Vim modal + selection/undo/operators/text objects adds ~600–1,000+, total ~1.1–1.6k |

## Evidence from spikes

Spikes used our exact versions and drove widgets in-memory with `ratatui::Buffer`/crossterm `KeyEvent` (no real terminal or external services).

- **`edtui` Vim subset works, but has hard composer gaps.** `i`/text/`Esc`, `dw`, `diw`, `di"`, `di(`, `dw`+`u`+`Ctrl+r`, `x`+`.`, `cw`, `ve`+`d`, `Vj`+`d`, `gg`/`G`, `f;`, `/` search+`n/N`, `yy`+`p`, `Event::Paste`, and `Highlight` all worked. But `3j` moved one row, `2dd` deleted one line, `d$`/`d0`/`ca(`/`rX` did nothing, and `r` is not bound to replace. Wrapping a long line at width 8 split mid-word and `j` jumped from visual row 0 to row 3 (next logical line); with a single logical line `j` is a no-op. Cursors drift across combining/ZWJ clusters and edits delete scalars. Wrap mouse handling is explicitly noted as problematic in source.
- **`edtui` placeholder/popup.** `cursor_screen_position()` after render anchors popup overlays cleanly (`Clear` + `Paragraph`). Placeholder text has no API; rendering a `Paragraph` before or after `EditorView` works visually but collides with the in-buffer cursor cell. Mouse click/drag/scroll works with `mouse-support`.
- **`tui-textarea-2` widget primitives are the best fit.** Verified: styled multiline placeholder; custom highlights styling cell backgrounds; atomic range cursor skip (`Forward` from inside `@file.rs` jumped to end, `Back` jumped to start), atomic deletion via Backspace/Delete, and `atomic_ranges` cleared after edits (must reapply after every mutation); `insert_str` multiline paste + one-step undo/redo; `undo_coalescing`; word/glyph wrapping and oversized-word splitting; `Down` across wrapped visual rows (`(0,0)→(0,6)→(0,11)`, screen row `0→1→2`); `cursor_at_position` on wrapped and wide chars; `rendered_cursor_position` anchored a popup overlay; `measure(width)`.
- **`tui-textarea-2` ships no reusable Vim layer.** Its `examples/vim.rs` reducer is 381 LOC (449 with terminal loop). It compiles against our versions and handles basic Normal/Insert/Visual/Operator plus `u`/`Ctrl+r`, but is a demo: `diw` enters Insert and inserts `w` (unguarded `i`), `3j` moves one row, `cw hi` produces `hiworld`, `yy p` produces `abcabc`, and there are no counts, text objects, find/till, dot repeat, registers, or replace. We would own a clean reducer (~400–600 LOC) rather than copy it verbatim.
- **`ratatui-textarea` is usable but loses features we need.** Verified placeholder, wrap, `screen_to_data`, scrolling, multiline paste undo. `WrapMode::Word` on `supercalifragilisticexpialidocious` rendered only the first 10 columns and clipped the rest; no atomic ranges, no custom highlight API, no `cursor_at_position`, no `rendered_cursor_position`, no `undo_coalescing`, no `CursorRenderMode`/measure. Its vim example reducer is 502 LOC and has a byte-length vs char-column bug in `is_before_line_end`.
- **`tui-textarea` 0.7.0 is not an option.** `cargo tree` showed `ratatui 0.29.0` alongside `0.30.2`; rendering its `TextArea` into our `ratatui::Buffer` fails with `E0599` because it implements ratatui 0.29's `Widget`, not 0.30's.

## Recommended shape (sketch, not yet implemented)

```rust
pub struct Composer {
    text: TextArea<'static>,       // tui-textarea-2, aliased as tui-textarea
    vim: Vim,                      // thin reducer: mode, count, operator, pending find, visual
    mentions: Vec<MentionSpan>,    // char ranges for @files/threads/bots/models
    pastes: Vec<String>,           // collapsed bracketed paste expansion
    history: Vec<String>,
}

pub enum Mode { Normal, Insert, Visual, VisualLine, Operator(Operator) }

impl Composer {
    /// Route one key event. Returns Submit/OpenCompletion/... side effects;
    /// edits go to TextArea methods (move_cursor, start_selection, cut, copy,
    /// insert_str, undo, redo).
    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction;

    /// Bracketed paste: collapse long pastes into markers, else insert_str.
    pub fn handle_paste(&mut self, text: &str);

    /// Recompute mentions from lines()+text, then reapply AtomicRange +
    /// clear_custom_highlight/custom_highlight (atomic ranges clear on edit).
    pub fn sync_mentions(&mut self);

    /// Render the widget into `area`; returns cursor anchor for overlay popups.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<Position>;

    pub fn text(&self) -> String; // expand paste markers before send
}
```

Vim layer scope for the composer: Normal/Insert/Visual(+line), counts, `h/j/k/l/w/e/b/W/E/B/0/^/$/gg/G`, `f/t/F/T/;/,`, `i/a/A/I/o/O`, `d/c/y` with motions and `iw/iW/aw/aW/i"/a"/i(/a(/i[/a[/i{/a{`, `x/X/D/C/S`, `s`, `p/P`, `u`/`Ctrl+r`, `.`, visual `d/c/y`, and `V`. Intentionally skip named registers, macros, marks, visual block, folds, and search (search over a prompt has low value; the widget's optional `search` feature is available if needed later). Placeholder is `set_placeholder_text`/`set_styled_placeholder`; mentions are `AtomicRange` + `custom_highlight`; `@` popup is a normal Ratatui overlay drawn after `render()` anchored by `rendered_cursor_position()` (or `cursor_at_position()` for mouse).

## Verification

- All four candidate crates resolved/downloaded and compiled in scratch crates pinned to `ratatui = 0.30.2` and `crossterm = 0.29.0` (except dead `tui-textarea 0.7.0`, whose expected incompatibility was captured).
- Probes run: `edtui` (keymap/undo/wrap/unicode/highlight/paste/mouse/overlay), `tui-textarea-2` (widget features, atomic ranges, placeholder, Vim example reducer, composer overlay), `ratatui-textarea` (widget features/wrap/unicode), and `tui-textarea 0.7.0` compatibility check.
- `edtui` full default features compile check passed. `tui-textarea-2` and `ratatui-textarea` were exercised with crossterm features enabled against crossterm 0.29.
- No `viz-tui` rewrite or crate dependency change was made. Spikes were removed; this report is the only committed artifact.
