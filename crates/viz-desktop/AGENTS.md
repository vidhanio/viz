# viz-desktop

Follow the root [AGENTS.md](../../AGENTS.md) first.

- **Direct Rune, no framework layer.** Build directly on `viz-client`, `rune`, and `rune-kit-core` (`Markdown`, `AnsiLog`, `CodeView`, `DiffView`, `Tree`, `Combobox`, `Keymap`, `Prefs`). Keep view state local to the views that need it — do not build a custom `Kernel`, `StateSlots`, multi-phase frame loop, or shadow domain model. Anything shared with the TUI belongs in `viz-client`.
- **One clean workspace screen with thread tabs.** Tab strip of open threads (brand badge, status dot), sidebar (`Environments → Repos → Threads` + `Bots`), thread timeline, composer, Git diff/changes inspector, and question dialog. Visuals follow opencode-rune; colours map base16 slots onto semantic roles shared with the TUI. A bot opens as an ordinary thread with an "Open folder" action — no separate multi-tab bot admin dashboard.
- **Filetype icons.** Render file and language badges through vendored SVGs (`crates/viz-desktop/icons/files/`) via `rune::Icon::svg`.
- **Performance.** Use `.hover(...)` / `.hover_group()` for visual hover, `.virtual_rows(...)` for long timelines, `rune::memo` only for settled expensive rows, background Tokio/blocking tasks for I/O, and `rune::prewarm_gpu()` on startup.
- **Audit with Rune's `app-audit`.** Run Rune's `scripts/app-audit crates/viz-desktop/src` after desktop changes and resolve any avoidable hits.
- **Headless rendering (debug builds).** Inspect UI work in light and dark themes before finishing:

  ```sh
  cargo run -p viz -- desktop --list-scenes
  VIZ_SCENE_THEME=github-dark cargo run -p viz -- desktop --snap out.png --scene <name>
  VIZ_SCENE_THEME=github cargo run -p viz -- desktop --snap out-light.png --scene <name>
  ```

- **Rune pin.** Every Rune dependency follows Rune's `dev` branch (never rewritten), pinned in `Cargo.lock`. Rune ships no vendored forks, so no `[patch.crates-io]` entries.
