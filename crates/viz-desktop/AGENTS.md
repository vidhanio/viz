# viz-desktop

Follow the root `AGENTS.md` first.

- **Crates.** `viz-desktop-ui` is the design system (`theme`, `motion`, `keymap`, shared `ui` widgets, `icons/`, `themes/`) and knows nothing about the app; widgets needing app state take a lens over a generic host. `viz-desktop` re-exports it as `crate::{theme, motion, keymap, ui}`. The `state` module holds the screen state (`Model`, selection, composer, pickers, sidebar) as plain data with pure derivations; widget controllers and anything holding Rune types live in `ShellWidgets`. A rule the TUI would need too goes in `viz-client`, not `state`.
- **Architecture.** `Desktop` owns the client replica (`state`), Rune widget controllers (`widgets`), and direct action methods calling `viz_client::SessionHandle`, `Desktop::spawn_rpc`, `Desktop::spawn_rpc_toast`, and `Desktop::spawn_blocking`, followed by `Desktop::finish_mutation`.
- **UI conventions** cover layout, flat surfaces, tokens, and motion. They live in the `//!` docs of `src/lib.rs` and `viz-desktop-ui`'s `theme`, `motion`, and `ui`.
- **Rune and `rune-kit` components.** Build UI from `rune_kit` primitives (`Button`, `IconButton`, `TextInput`, `Switch`, `Popover`, `Dialog`, `Menu`, `HoverCard`, `ProgressCircle`, `Toast`, `scrim`/`scrim_tx`) and shared `src/ui/` helpers (`ui::list_row`, `ui::combobox_shell`, `ui::disclosure`, `ui::file_icon`, `ui::language_icon`). Pass `&'static Theme` down from `view`.
- **Filetype icons.** Render file and language badges through `ui::file_icon` and `ui::language_icon`, backed by vendored full-color SVGs from `material-extensions/vscode-material-icon-theme` (MIT, `crates/viz-desktop-ui/icons/files/LICENSE`) via `rune::Icon::svg`.
- **Performance (`FastApps` / `Launch fast`).**
  - Drive visual hover states with `.hover(...)`, `.hover_group()`, `.group_color(...)`, and `.group_opacity(...)`. Reserve `on_hover_change` with `hover_delays` for semantic popovers like `HoverCard`, and mark timer/`Live`-only handlers with `tx.live_only()`.
  - Read viewport dimensions with `cx.window_size()`.
  - Virtualize long lists with `.virtual_rows(...)` and wrap settled expensive rows (such as Markdown prose) in `rune::memo` keyed by cheap versions/counters.
  - Keep blocking I/O and process spawns on background pools (`spawn_blocking` / Tokio runtime), schedule `wake_after` only for active timers or live turns, and call `rune::prewarm_gpu()` on GUI startup.
- **Audit with Rune's `app-audit`.** Run Rune's `scripts/app-audit crates/viz-desktop/src` (from the pinned Rune checkout in Cargo's git cache) after desktop changes and resolve any avoidable hits.
- **Headless rendering.** Debug builds only. Before finishing UI work, inspect the result in light and dark themes:

  ```sh
  cargo run -p viz -- desktop --list-scenes
  VIZ_SCENE_THEME=github-dark cargo run -p viz -- desktop --snap out.png --scene <name>
  VIZ_SCENE_THEME=github cargo run -p viz -- desktop --snap out-light.png --scene <name>
  ```

  Optional flags: `--size WxH --scale N --crop <key> --tree out.json --script steps.json --video out.mp4 --trace out.jsonl`.
- **Rune.** Every Rune dependency and `[patch.crates-io]` entry follows Rune's `dev` branch. `cargo update` moves them together, and `Cargo.lock` pins the commit.
