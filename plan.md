# Viz Stage: Unified Interactive E2E Testing, Preview & Visual Tour Architecture

Replace static wire-snapshot scenes and duplicated story harnesses with **one** coherent, shift-left paradigm:

> **A scene = a real `World` (inputs) + `steps` (what a person and the world do).**

Every workflow becomes a different lens on the exact same run against the **real** in-memory daemon (`viz.workspace.Workspace` + `sql.sqlite.Memory` + `MemFs` + `Git.Memory` + `Blobs.Memory` + `Usage.Memory` + `discord.Town.Memory` + scripted `acp.Scenario`) and the **real** client routing paths (`src/desktop` and `src/screen`):

- **Test (`just stage test`):** run `steps` on fast CPU backends (`ui.Scene` + `FakeShell` + `OutlineText` for Desktop; `tui.TestApp` for TUI) with 5 automatic invariants after every step.
- **Capture (`just stage capture`):** run the exact same `steps` on `ui.app.Runner.open_headless` (GPU PNG) and `tui.TestApp` (`Sheet` PNG/TXT/ANSI), writing shots at `{ "shot": "name" }` checkpoints.
- **Watch / Tour (`just stage watch` / `just tour`):** run the exact same `steps` inside a real native window with animated pointer movement, hover states, full motion, pause/step/take-over, and optional frame recording.
- **Interactive Preview (`just stage preview`):** run `steps` to a checkpoint (or empty start) and hand the live window/terminal to the human — every click, prompt, slash command, Git commit, bot edit, and question works for real.
- **Fuzz (`just seeds` / `verify.property`):** pick random live affordances from `Seat.offers()`, run the 5 invariants after every step, and shrink failures into pasteable scene JSON.

---

## Core Design Principles

1. **Zero legacy hatches:** delete `Snapshot`, `Still`, `Stopped`, `scene_app`, `scene_screen`, `app.errands.clear()`, and the old `viz tui|desktop preview|capture` subcommands atomically on cutover. Never maintain parallel old/new scene formats.
2. **Zero fakes in shipped `viz`:** build `src/stage` as a separate leaf binary (`target/bin/stage`). Strengthen `check-dag` so `src/desktop` and `src/screen` only ever talk to `viz.client.Daemon`, and only `src/stage` + tests may reference simulation or memory layers.
3. **Strict host vs simulation isolation:** `MemFs`, `SimClock`, `Env.Fixed`, and `sql.sqlite.Memory` live strictly inside `World` operations — never wrapping `ui.app.Runner`, `Tty`, host fonts, or PNG output writes.
4. **No View-state backdoors in scenes:** `inspector`, `overlay`, `details`, `expanded`, and `narrow` disappear from the scene schema. Steps open panes, pickers, and resize the viewport. Odd/impossible client states belong in tiny unit tests with inline values.
5. **Frozen states are real quiescent daemon states:**
   - *Streaming / mid-turn:* `acp.Scenario` `.Pause` holds until `{ "resume": N }` (zero wire traffic → world settles cleanly).
   - *Open question:* agent genuinely waits for the client's answer.
   - *Git diffs:* scripted agent writes real files to `MemFs`; `Trail` + `Git.Memory` produce real diffs.
   - *Silent machine:* a `Links` wrapper toggled by `{ "silence": "studio" }`.
   - *Elapsed time / timers:* `{ "wait": "5m" }` advances `SimClock` explicitly; `World.beat()` never sleeps or jumps to future timers.
6. **Respect vendored upstream boundaries:** `vendor/*` (`ui`, `tui`, `verify`, etc.) is gitignored upstream Blood. Extend `pkg/acp` directly in-repo; keep tiny viz-side adapters for upstream `ui`/`tui` gaps until the Blood pin moves.

---

## Architecture & Module Boundaries

```text
scenes/*.json
   │
   ├─► World (src/daemon/in_memory.blood + src/run/scripted.blood + pkg/acp/scenario.blood)
   │     Real Workspace, SQLite Memory, MemFs, Git.Memory, Blobs.Memory, Usage.Memory,
   │     discord.Town.Memory, Links toggle, SimClock, explicit beat() + lasting subscription
   │        ▲ ask / put_blob / get_blob       │ beat() -> Vec<Update>
   │        │                                 ▼
   └─► steps ──► Seat (src/scene/seat.blood)
                   ├── DesktopSeat (src/desktop/seat.blood)
                   │     • Fast CPU: ui.Scene + FakeShell + OutlineText
                   │     • Native / Headless PNG: ui.app.Runner (slot.session.scene)
                   └── TuiSeat (src/screen/seat.blood)
                         • tui.TestApp + shared host route_event turn
                   │
                   ▼
             5 Invariants + Coverage Tracker + Capture / Watch / Preview / Fuzz
```

### Module Responsibilities

| Module | Responsibility | Forbidden Dependencies |
|---|---|---|
| `pkg/acp` | `Scenario` lifecycle: prompt→scenario dispatch, holding `Pause`, split tool start/output/done, `Write`/`Run` steps, configurable model/effort options | Any `viz.*` |
| `src/session` | `Model.told()` — daemon-owned slice of client `Model` with `Eq` + `Show` for shadow-model equivalence | Daemon, store, UI |
| `src/daemon` | Promoted `in_memory.blood` (`World` handle with `beat()`, `advance_time()`, `resume_agent()`, `set_online()`, lasting subscription + `InMemory` layer) & `memrepo.blood` | `src/desktop`, `src/screen`, `src/stage` |
| `src/run` | Promoted `scripted.blood` wired to `acp.Scenario` (bound at turn start, preserved across redial, never stolen by catalogue probes) | `src/desktop`, `src/screen`, `src/stage` |
| `src/{blobs,usage,forge,git}` | Promoted `memory.blood` layers (no longer locked inside `*_tests.blood`) | Frontends |
| `src/scene` | Declarative `File` (`now_ms`, `world`, `steps`), strict JSON decoder with diagnostics, `Step`, `Input`, `Spot`, and `Seat` trait | `viz.daemon`, `viz.store`, `viz.workspace`, `viz.desktop`, `viz.screen`, `viz.command` |
| `src/desktop` | Extracted `boot()`, `run_errand()`, post-frame sync from `open.blood`; `seat.blood` implementing `Seat` on CPU `ui.Scene` and `ui.app.Runner` | `viz.daemon`, `viz.store`, `viz.workspace`, `viz.stage` |
| `src/screen` | Extracted `route_event → msg_at / apply_key → dispatch` turn from `host.blood`; `seat.blood` implementing `Seat` on `tui.TestApp` | `viz.daemon`, `viz.store`, `viz.workspace`, `viz.stage` |
| `src/stage` | Leaf binary (`viz.stage.main`): world seeder, step runner, 5 invariants, enum coverage tracker, `test`, `capture`, `watch`, `preview` CLI | Production `src/main.blood` must never import `src/stage` |

### `Seat` Trait Contract (`src/scene/seat.blood`)

```blood
pub trait Seat {
    fn feed(mut s: Self, input: Input)              // through real client routing
    fn hear(mut s: Self, news: [viz.client.News])   // apply daemon updates
    fn drain_errands(mut s: Self) -> bool           // execute queued errands via Daemon
    fn frame(mut s: Self, dt_ns: u64) -> bool       // render & sync; returns wants_frame
    fn find(s: Self, name: str) -> Vec<Spot>        // visible/accessible control lookup
    fn offers(s: Self) -> Vec<Offer>                // all actionable controls right now
    fn faults(s: Self) -> Vec<str>                  // layout/frame/focus/a11y/asset lints
    fn told(s: Self) -> viz.session.Told            // daemon-owned model projection
    fn resize(mut s: Self, w: u32, h: u32)
    fn set_theme(mut s: Self, dark: bool, mono: bool)
}
```
*(Exact method signatures refined after Phase 0 compiler spikes so `src/scene` stays free of `viz.client`/`viz.session` imports if needed, keeping `check-dag` pristine.)*

### 5 Always-On Invariants (Run After Every Step)

1. **Layout / frame / focus cleanliness:** `ui.lint_layout` on the exact rendered desktop frame; `tui.lint_layout` + `tui.audit_frame` + `tui.audit_focus` on TUI.
2. **Bounded settling:** all errands complete, `!wants_frame`, world is quiescent or deliberately paused; timeout prints pending errands, agent playback state, and last news.
3. **Shadow-model equivalence:** fold a fresh `Threads` + `Show` reply into an empty `Model` and assert `client.told() == fresh.told()`. Catches any dropped or misapplied SSE update immediately.
4. **Clean execution:** no unexpected error toasts, refused requests, or broken images/icons/marks (unless a step explicitly asserts an error).
5. **Accessibility hygiene:** every clickable control has a non-empty accessible/visible name; clicking by name fails on 0 or >1 ambiguous matches.

---

## Phased Execution Plan & Agent Ownership

### Phase 0 — Completed Verification Decisions
- **Leaf binary (`viz.stage.main`):** `Batch { name: "stage", marks: [.Leaf], include: ["src/stage/main.blood"] }` after `main`, before `tests` in `package.blood`. Counts as a production root for `blood lint` (`unwired_export == 0`); keep test-only fixture helpers in `*_tests.blood`.
- **Host vs simulation provider isolation:** construct `provide { viz.daemon.Memory } { provide { viz.daemon.InMemory(config, seed) } { provide { std.sys.Host, ui.WindowHost, ... } { ... } } }` so `InMemory` + `Simulation` retain `MemFs`/`SimClock`/`sqlite.Memory` while host rendering and file I/O stay real.
- **One reusable memory stack:** `pub bundle Memory = { ... }` in `src/daemon/in_memory.blood` using zero-arg `viz.git.Git.Memory` (`/state`) and zero-arg `discord.Town.Empty` (keeping parameterized `discord.Town.Memory(scene)` for custom Discord fixtures).
- **Desktop synthetic input & control discovery:** use `Window.post_event` (`EV_MOVE`/`EV_DOWN`/`EV_UP`/`EV_KEY`/`EV_TEXT`/`EV_A11Y_ACTION`) on `ui.app.Runner` (2 `next` turns per click for pixels); isolate low-level `scene.slab.out.hits` + `MARK_CLICK_LABEL` + `scene.a11y.node(id)` enumeration in `src/desktop/controls.blood` with a `TODO` to replace once upstream `ui` adds `Scene.controls()` and wires `MARK_CLICK_LABEL` into `a11y.blood`.
- **Accessible names & duplicate disambiguation:** add real accessible labels to all unlabeled desktop controls, treat unscoped ambiguous clicks as hard errors, and support optional scoping on `click` (`in` / `nth`).

### Phase 1 & Phase 2 — Core Foundations (Parallel Disjoint Tracks in Worktrees)
- **Track 1A — Share Real Client Paths + `Model.told()` (Opus 5.6):**
  - Extract `boot()`, `run_errand()`, and post-frame sync (pointer/anchors/tail/images/clipboard) in `src/desktop/open.blood`.
  - Extract the real `route_event → msg_at / apply_key → dispatch` turn in `src/screen/host.blood` and route TUI story `act()` through it.
  - Add `Model.told()` (`Told` projection with `Eq` + `Show`) in `src/session/model.blood`.
  - **Verify:** existing desktop & TUI stories pass through real routing (`just gate`).
- **Track 1B — Promote & Control `World` + `acp.Scenario` (Astra 6.3):**
  - Promote `in_memory`, `scripted`, `memrepo`, and the 4 `memory` layers out of `*_tests.blood`.
  - Split `World.beat()` from `listen()` (never sleeps, passes `until = now`, idle is quiescent not `.Down`), add `advance_time()`, `resume_agent()`, `set_online()` (connectivity toggle wrapper on `Links`), and one **lasting subscription** (`.Behind` once on connect, incremental updates thereafter).
  - Extend `pkg/acp/scenario.blood` (prompt→scenario dispatch, holding `Pause`, split tool start/output/done, `Write`/`Run` steps, configurable options) and wire `acp.Scenario` into `src/run/scripted.blood` (bound at turn start, preserved across redial, safe from catalogue probes).
  - Add reusable memory-stack provisioning helper to deduplicate test setup.
  - **Verify:** daemon story tests pause mid-stream, resume, answer a question, disconnect/reconnect, and verify shadow-model equivalence catches a deliberately dropped SSE update; `just gate-deep` green.

### Phase 3 — Vertical Slice (`src/scene` + `Seat` Adapters + `src/stage` + `working.json`)
- Land shared `src/scene/` types (`File`, `WorldSpec`, `Step`, `Seat` trait) with strict JSON diagnostics.
- **Track 3A (Opus 5.6):** Implement `src/desktop/seat.blood` (CPU `ui.Scene` + `ui.app.Runner` headless/live backends) and fix any unlabeled icon-only desktop buttons uncovered in Spike A.
- **Track 3B (Astra 6.3):** Implement `src/screen/seat.blood` (`tui.TestApp` + shared turn) and `src/stage/` (`seeder`, `runner`, 5 invariants, CLI for `test` / `capture` / `preview`).
- Port `scenes/working.json` (paused streaming → follow-up → question → answer → diff → resize) and verify on both clients (CPU test, headless PNG capture, live interactive preview).

### Phase 4 — Atomic Cutover (Zero Legacy Hatches)
- Capture pre-migration reference PNGs to a scratch directory for side-by-side visual review.
- Port the remaining 8 scenes (merging `narrow.json` into resize steps across scenes).
- Delete `Snapshot`, `Still`, `Stopped`, `scene_app`, `scene_screen`, old `src/desktop/scenes.blood` & `src/screen/scenes.blood`, and old `viz tui|desktop preview|capture` CLI subcommands.
- Give `find_tests.blood`, `history_tests.blood`, and `icons_tests.blood` tiny inline model fixtures.
- Update `justfile` (`build`, `stage`, `desktop`, `tui`, `tour`, strengthened `check-dag`), `AGENTS.md`, and `README.md`.
- **Verify:** all scenes pass across `(wide, compact) × (dark, light)` (+ `mono` for TUI); visual spot-check against pre-migration captures; `just gate` green.

### Phase 5 — Unify Stories, Coverage Gate, Fuzzing & `watch` / `tour`
- **Track 5A (Opus 5.6):**
  - Replace duplicated helpers in `src/desktop/stories/` and `src/screen/stories/` with `Seat`; replace `step(app, .Msg)` with real clicks/keys wherever a visible control exists; add overlay backdrop interception regression test.
  - Implement `just stage watch` / `just tour` (animated pointer interpolation along hover paths, visible cursor dot, full motion, pause/step/take-over, numbered PNG sequence + filmstrip manifest).
- **Track 5B (Astra 6.3):**
  - Implement enum coverage gate (`Command`, `Menu`, transcript `Entry`, `QuestionKind`, inspector tabs) with a tiny explicit exemption list (`/quit`, `$EDITOR`, PTY).
  - Implement `verify.property` seeded random-walk UI fuzzer over `Seat.offers()` with separate world/UI seeds, automatic shrinking, and printing shrunk counterexamples as pasteable scene JSON (short walks in `just gate`, deep walks in `just gate-deep`).
- **Final Verification:** full `just gate` and `just gate-deep` — every line `ok`.
