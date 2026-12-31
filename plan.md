# Rebuilding viz

**Build the complete headless product first.** A person or agent should be able to run viz, leave it working,
return from a second client, recover after a disconnect and delegate work across machines. The CLI will exercise
the same client library the interfaces use. Only after the server and client pass that test across the full
feature set do we start the TUI. Desktop follows review of the TUI MVP.

**Current status** — Phase 0, Phase 1 (0a, 0b, 1a–1d) and Phase 2 row 2a are complete. Start at **2b**. Every command named
`just …` below describes a deliverable unless explicitly marked current. The [research and experiments](plan-evidence.md)
are evidence from the old project and scratch workspaces.

**Blood workflow** — Use the `$blood` skill referenced in [AGENTS.md](AGENTS.md) throughout the rebuild.
Before writing a reusable helper, search with `blood pkg search <keyword>` and `blood map --sig 'std.*<keyword>*'`.
Run focused tests while editing. Finish with `blood check`, `blood lint` and `blood build` for affected binaries.

## Phase 0 · Name the parts and start clean

| Name | Public entry | Responsibility |
| --- | --- | --- |
| `server` | `viz server run`, `viz server logs` | Own durable state, agent lifetimes and external work on one machine |
| `client` | Blood library | Maintain a consistent view, issue requests and reconcile replies for any caller |
| `cli` | `viz` subcommands | Expose the full product headlessly to people, scripts and agents |
| `tui` | `viz tui` and bare `viz` once available | Terminal interaction and rendering |
| `desktop` | `viz desktop` | Native window interaction and rendering |

Use these names consistently in namespaces, help, logs, recipes, packaging and tests. Keep **viz** as the project,
executable and installed service name. Preserve what people and agents can accomplish. Design the client API
and wire protocol from scratch. The previous protocol has no role in design, testing or acceptance. No message
mapping, compatibility layer, history importer or old command aliases. Redesign storage, commands and UI freely.

**Keep the existing installed paths.** Honor `VIZ_STATE` and `VIZ_CONFIG` with the same XDG defaults
(`~/.local/state/viz` and `~/.config/viz/config.toml` on a standard setup). Keep `viz.service`, `viz.socket`
and the `viz.sock` location. There is no second default directory. The owner will back up before a fresh install.
The rebuild must never reset data on startup or during development. [Installation](#installation) is a separate event.

### First two changes

- [x] **0a · Name the parts and write the first story.** On a rebuild branch, adopt the names above. Start
  with a fresh project and two independent clients. A person sends a prompt, loses the connection before
  seeing a result, reconnects and retries. Both clients see one turn. Sending the same words again on purpose
  creates a second turn. Write these expectations before choosing any message types, encoding or storage.
  Use the Phase 2 rows as the remaining scope. Give each new story a stable name as it becomes executable.
- [x] **0b · Make a clean build root.** Replace the old build graph on that branch with the packages below.
  Remove the old server, client, CLI, both interfaces, Stage runners, associated stale tests, build recipes and
  packaging references from the new tree. Keep history in Git. Avoid renaming the discarded clients or temporarily
  wiring them to the new server. Keep the pinned Blood toolchain. Audit independent libraries such as ACP against
  contract tests before admitting them. A shared name alone is no reason to reuse an implementation.
  Build a headless binary with help and a diagnostic for unavailable commands. Test from build outputs.

**Check** — From a clean export, `nix develop` can check, test and build the headless packages without linking a UI,
GPU, PTY or window host. Update `workspace.blood`, package manifests, the justfile, Nix source lists and the
developer quick start together. Replace the current prohibition on nested manifests with a check of allowed
dependencies. A deliberately forbidden import must fail. No recipe starts, contacts or replaces an installed viz.

## Execution order

| Work | Depends on | Required demonstration |
| --- | --- | --- |
| [1 · Headless foundation](#phase-1--headless-foundation) | 0a–0b | Two clients converge across a lost reply and a restart |
| [2 · Full server and client](#phase-2--full-server-and-client) | 1 | All capabilities work through the library and CLI, including SSH, leads, bots and connectors |
| [3 · Headless acceptance](#phase-3--headless-acceptance) | 2 | Demonstrate every workflow, replay failures and exercise the packaged CLI in isolation |
| [4 · TUI MVP](#phase-4--tui-mvp) | 3 accepted | Try and review each increment on an interactive local project |
| [5 · Desktop MVP](#phase-5--desktop-mvp) | TUI MVP accepted | Review each desktop increment against the same behavior |
| [6 · Further iterations](#phase-6--further-iterations) | Both MVPs accepted | Choose one workflow at a time, TUI first, with explicit feedback |

The small local implementation in Phase 1 is a checkpoint inside the rebuild. **No UI work starts there.**
Testing, simulation, performance measurements and agent usability begin immediately. Build only the test tools
needed by the current behavior. The owner decides when to install, independently of development progress.

## Phase 1 · Headless foundation

### Package boundaries

These are Blood workspace members. The root package `viz` reads `app/`. Each entry under `src/` has its own
manifest when introduced. A [scratch experiment](plan-evidence.md#build-boundaries-tested-in-blood) confirmed
that Blood enforces this dependency structure.

| Path and package | Allowed application dependencies | Owns |
| --- | --- | --- |
| `src/contract` · `viz.contract` | None | Only typed values both sides need to express the current workflow |
| `src/server` · `viz.server` | Contract | Pure decisions, per-feature state transitions, ordered work and completion rules |
| `src/client` · `viz.client` | Contract | Public task API, pure projection, outstanding operations, resync and retry policy |
| `src/transport` · `viz.transport` | Contract | Wire format, codec tests, framing, limits, streams and connection drivers for local sockets and SSH |
| `src/runtime` · `viz.runtime` | Server, contract, transport | Execute plans, own SQLite, files, Git, tasks, ACP, timers and connector adapters |
| `src/connection` · `viz.connection` | Client, contract, transport | Drive the client library over a connection, deliver replies and events |
| `src/cli` · `viz.cli` | Client, connection | Parse, resolve targets, format, wait, complete and return exit status |
| `app/` · `viz` | Runtime and CLI, later the UI entry points | Parse startup mode and provide live layers only at composition roots |
| `tools/lab` · development executable | Both sides and test drivers, later the UI adapters | Simulate, inspect, record, replay and report. Production never imports Lab |

The first three packages declare `caps: []`, no FFI and no host services. Check transitive dependencies including
tests. Keep shared values independent of serialization, ACP versions, database rows, Git processes, toolkit controls and CLI
definitions. Split modules by feature inside each package. Introduce another package only for a compiler-enforced
boundary or a measured build benefit. Use `pkg/` for independently usable libraries.

### Standalone SDK libraries

Build two reusable Blood libraries under `pkg/` as workspace members, each with its own manifest, public API,
README example and tests. They must be useful to a project that knows nothing about viz. Take design inspiration
from T3 Code's agent, ACP and handoff behavior, the official ACP Rust SDK's role, connection-builder, handler and
session boundaries, and Serenity's (the Rust Discord library) typed models, builders, event dispatch, gateway
lifecycle and rate limiting. Do not copy their stacks, code or full scope.

| Path and package | Owns |
| --- | --- |
| `pkg/acp` · `acp` | ACP v1 and v2 client protocol: typed messages and codecs, version negotiation and capabilities, request and cancellation matching, permissions and forms, session lifecycle, resume and extensions |
| `pkg/discord` · `discord` | Discord v10 bot SDK: gateway heartbeat, resume and reconnect state machine, REST sends, replies, reactions, history, files and typing, rate-limit buckets, typed IDs and models, formatting and validation |

Requirements for both:

- **Independent.** No dependency on `viz.*`, `src/`, app configuration, storage, UI, Lab or application test code,
  including in tests. `pkg/acp` declares `caps: []`; `pkg/discord` confines live I/O to its own layers behind narrow
  interfaces. Existing `pkg/acp` and `pkg/discord` code must pass the new package contract tests before any of it is
  kept. Each README example exercises its public API against the package's test doubles.
- **Pure core, injected effects.** Protocol transitions, codecs, validation, formatting and retry or backoff
  decisions take explicit time, randomness, frames and responses. Production and simulated paths use the same
  logic. Process, network and sleep adapters live outside the core so package tests need no agent, account, network
  or wall clock.
- **Typed and bounded.** Closed sets are exhaustive enums, unknown protocol values survive where permitted,
  distinct IDs stay distinct, and errors classify refusal, malformed input, transport failure and cancellation.
  Enforce message, queue, reconnect and input bounds. Tokens and secrets stay redacted in errors, logs and
  formatted values.
- **Test doubles included.** Ship a scripted ACP agent and a local Discord gateway and REST double with
  deterministic replay cases. Package tests and viz adapter or Lab tests reuse the same doubles. Real process and
  network checks stay separate and opt-in; live Discord sends are never the default.
- **Extensible without forks.** Generic ACP follows the spec without per-provider branches; vendor extensions such
  as steering are opt-in typed modules. New Discord operations reuse the existing request, bucket and model
  machinery. Fix protocol behavior in the SDK instead of duplicating codecs in `src/runtime`.

`pkg/acp` starts in 1d and reaches full coverage in 2b. `pkg/discord` starts in 2h.

### How the boundary takes shape

Start each feature with the call a person writing a client would want and the result they can observe. Write
the example against the public library. Decide which facts the server must own and which the client can derive.
Run that example in memory before designing its transport. The first wire design comes in 1c, when separate
processes have to communicate. Justify each field with an executable case. Keep framing, batching and encoding
private to the transport so changing them leaves the client examples intact.

### One path through production and simulation

1. The client assigns one operation ID per intent, names the owning machine and target, then emits a command.
   A retry keeps the ID. An intentional identical prompt gets a new one. A client can disconnect without cancelling work.
2. An adapter reads a versioned set of facts. A synchronous [Sans-I/O](https://sans-io.readthedocs.io/how-to-sans-io.html)
   function decides the transition, refusal or next request for facts. Pass time, IDs and completion results as values.
   A command cannot open a database, call an agent or wait for a task inside a decision.
3. The runtime commits state, receipt, revision and any durable pending work together, conditional on the read version.
   Recheck conflicts. Publish only committed facts. Reject reuse of an ID with different input. Preserve receipts
   across restart and make unknown outcomes explicit. Never infer success by matching prompt text or titles.
4. Drivers perform external work outside transactions. Send completions back with operation, target and generation.
   Ignore events from retired generations. Reconcile a possibly completed external action before retrying it.
   Surface uncertainty when the external system cannot establish what happened.
5. Apply ordered updates after a revisioned snapshot. Detect duplicates, gaps, replacement servers and stale replies.
   Resubscribe without losing events between read and subscribe. At equal revisions, two clients agree on server
   facts. Each keeps its own draft, focus and navigation. Only the client library owns reconciliation.

Use exhaustive enums for closed protocols, small typed IDs for distinct targets and explicit `fails` for operational
errors. Use traits and generics to run a contract against different value implementations, including a small
independent reference model. Use Blood services with narrow `needs` for effects. Supply production or deterministic
layers once at the root. Only the interpreter performs I/O. Keep scoped tasks, linear resource ownership and
bounded queues at that edge. Preserve ordered user input under pressure and report overload.

### Deliver in order

- [x] **1a · Make the 0a story fail.** Define create, send, observe and retry. In memory, drop the acknowledgement
  after committing a send. Retry with the same ID. A second client observes exactly one accepted turn. Send
  identical text with a fresh ID and observe two. Test conflicting payloads, refusals and a stale event.
- [x] **1b · Deterministic loop.** Run both pure packages with typed steps, a virtual clock and an explicit
  pending-delivery queue. Share the production transition functions. Print a replay on failure. Prove a broken
  deduplication rule fails the intended check. Add `just test PATH`, `just test changed` and `just replay FILE`.
- [x] **1c · Durable local transport.** Connect the same client to a temporary Unix socket and file-backed SQLite
  server. Exercise version refusal, limits, lagging subscribers and crash points before commit, after commit
  and before reply. Restart, resolve receipts and compare with a fresh client. Verify the store lock excludes a
  second writer without touching any existing socket.
- [x] **1d · First working CLI.** Run the standalone `pkg/acp` client against an isolated scripted ACP process
  through real pipes. Create a thread, stream output, stop, detach, reconnect and inspect history from another
  CLI invocation. Kill the child mid-turn, preserve diagnostics, reap it and report interruption. Verify two
  concurrent threads make independent progress.

**Check** — Each step has one fast failing example, the smallest passing implementation and an observable result.
The same send/retry history runs through pure values, a simulated link and a real socket. One test records server
acceptance separately from attempted external delivery. A vanished client never silently kills the agent.

## Phase 2 · Full server and client

Ship each row as a sequence of small changes. Within a row start with its failure case, then implement the
decision, adapter, client projection and CLI path together. Add the host check where a real boundary could break.
Each row depends on the preceding rows in this order. Track partial rows as open. Do not reduce the server to
what a first chat screen needs.

| ID | Deliverable through the headless client | Demonstration required to close it |
| --- | --- | --- |
| 2a | Projects, leads as project identities, thread creation and lifecycle, titles, directories, archive/restore, delete, hierarchy, search, paging and transcript entries | Move a project, reopen an archived conversation, search old turns and paginate during a stream without gaps. Test refusal and deletion integrity. |
| 2b | ACP v1/v2 through `pkg/acp`, discovery, catalogue, harness differences, presets, models, settings, effort, session resume, context handoff, usage, quota providers and secret references | Switch harnesses and back, lose a session, rebuild context, process late probes and provider failures. Test both versions over real subprocess pipes. |
| 2c | [Steer by default and queue on request](#sending-while-work-is-running), stop a tree, cancel background work, agent commands, tools, notices, permissions, forms and URL questions | Run the delivery cases below. Race cancel against output, end and restart. Two clients answer concurrently. A late receipt for A cannot unlock B. |
| 2d | Files, mentions, ordered attachments, image ingestion and fallback, blob put/get, limits, retention and cleanup | Delete the source after ingestion. Fetch the saved image, reject oversized input, and keep referenced content through cleanup and restart. |
| 2e | Git status, branches, files, review by thread, turn, branch, commit and working tree, worktree creation, setup, copy and removal | Use real temporary repositories with staged and unstaged edits. Interrupt setup, refuse unsafe removal, discard stale diffs and show recovery for incomplete cleanup. |
| 2f | One-shot reminders, named schedules, repeats, replacement, cancellation, time zones, restart and missed deadlines | Jump wall time both ways, cross a timezone transition and race cancellation against firing. One scheduled occurrence cannot enqueue twice. |
| 2g | Bots and leads, own folders and instructions, pause/resume, wipe, delegated children, inter-thread messages, source attribution and parent notifications | Restart while paused. Only the responsible parent wakes for its child's completion or question. Preserve readable history through a wipe. Prevent duplicate wakeups. |
| 2h | Discord connector through `pkg/discord`: lifecycle, access rules, bot identity, inbound/outbound messages, replies, reads, reactions, files and redaction | Use a local service double. Replay duplicate, delayed, refused and interrupted deliveries. Check actor permissions, untrusted content and that private errors and secrets stay local. Keep live sends opt-in. |
| 2i | Independent servers over SSH, discovery, remote commands, catalogues, projects, files, search, history, timers, agents, bots and cross-machine children | Run two temporary servers via isolated SSH. Partition one. Local work continues, the remote stays authoritative, offline threads disappear and missed notifications catch up on return. Test incompatible peers. |
| 2j | Cross-machine move and adoption, repository transfer, local commits, dirty work, timers, source archive and destination session | Break each transfer step including a lost destination acknowledgement. Retry by transfer ID. Only one destination owns the result. Never archive the source before durable adoption. Refuse unsupported and busy moves. |
| 2k | Configuration validation and reload, logs, diagnostics, service activation, lifecycle, shutdown, CLI help and shell completions, Nix and Home Manager | Launch the packaged program with private temporary paths. Check activation, bad reload, concurrent starts, signal shutdown and offline completions. Prompts and answers stay out of logs, which remain readable by thread number while the server is down. No child, lock or subscription leaks. |

### Sending while work is running

**Send steers by default. Queue requests a separate turn.** Make that distinction once in the server.
The CLI, TUI and desktop express the same two intents. A client can have a stale view of whether a turn
is running. It must never implement queueing with a local timer or a second send after observing completion.

| User action | Result to demonstrate in 2c |
| --- | --- |
| Send to an idle thread | Start work immediately when eligible. A queued prompt with no earlier work can also start immediately. |
| Send while working | Keep the current turn alive. Deliver the correction at the next opportunity. Show where it joined the conversation. Keep earlier queued follow-ups waiting. |
| Queue while working | Show the waiting prompt on every client. After normal completion, start one turn per queued prompt in acceptance order. Preserve separate prompts even when the text is identical. |
| Send to an agent without steering | Explain why it will run next and keep it in the visible queue. Never silently interrupt work. |
| Edit or take back | Recover one chosen prompt or all waiting prompts in order, including attachment positions. If one has already started, identify it. Preserve anything already being typed. |
| Send now | Promote the chosen waiting prompt, defaulting to the oldest. Keep the others in order. A stale selection cannot promote its new neighbour. |
| Stop | Keep Stop available while work is queued. Halt automatic dispatch and return unsent work for editing, grouped by thread for a tree stop. Recover it even if the requesting client disappears. |

**Proposed change for review** — When steering is unavailable, keep “Send now” from cancelling a running
turn. Offer a separate **Stop and send** action that names the prompt and waits for the stop to succeed.
Leave the other prompts recoverable. Empty Enter should do nothing by default while we review this interaction.

Give each case a deterministic test with a controllable agent. Run these four sequences against the public client.

1. **Correct now, follow up later.** Start “Fix the bug”, queue “Write docs”, then send “Keep the public API”.
   Hold a tool open. The correction reaches the active turn. The docs start after it finishes. Repeat with
   steering unavailable and check that both waiting prompts are visible in acceptance order.
2. **Finish during steering.** End the turn just before or after the agent accepts the correction. Confirmed
   acceptance rules out a second delivery. Confirmed non-delivery puts it in line. An unknown outcome stays
   visible for reconciliation. Never guess by resending after a timeout.
3. **Race two clients.** Take back the same queued item another client promotes. Exactly one action wins.
   Lose its reply, reconnect and show both clients the result without duplicating work or losing the draft.
4. **Stop during a stream.** Queue two prompts with attachments, type a third draft, stop and restart the
   server. The first two remain recoverable, the open editor keeps the third and late output cannot restart work.

### Other behaviors worth preserving

These are headless acceptance examples within the indicated rows. UI controls can wait for their own reviews.

| Scope | What someone should be able to do |
| --- | --- |
| 2a–2b · Pick up where I left off | Quit every client while an agent works. Return to the latest turns, page back without moving the reading position, search within the thread and jump to a result. Resuming a session never duplicates history. |
| 2b · Change models mid-conversation | See what is running and what the next turn will use. Preserve supported effort choices. Record only changes that take effect. On handoff or session loss, carry the original goal, recent work, changed files and command outcomes forward. |
| 2b–2c · Leave work unattended | Observe background tools and detached children between prompts. Stop a supported task independently. Attribute unsolicited output to the right session even after a model switch. Keep it separate from the next prompt. |
| 2c · Defer a question | Leave a question pending, keep drafting, find the next blocked thread, then return and answer or explicitly decline. A normal message cannot grant permission. A waiting script gets the question and a usable answer command. |
| 2c–2d · Preserve what I wrote | Distinguish a literal slash, a viz command and an agent command even when names collide. Preserve interleaved text, files and repeated images through queueing and editing. Explain image fallback before delivery. |
| 2e · Review and respond | Inspect changes by tool or turn, quote selected lines with file and line numbers into a follow-up, and distinguish shared-folder edits from proven authorship. Copy uncommitted work without touching the source index or stash. Show exactly what removal would lose. |
| 2f–2h · Delegate without babysitting | Keep one permanent lead per project. Wake it for its own child's question or completion, never for an unrelated thread. Pausing blocks automatic wakes across timers, messages and connectors. A bot reset keeps searchable history outside its new context. |
| 2b–2c · Keep sessions and costs bounded | Keep an idle session warm for a configurable period, bounded by idle and background-session limits and evicted least recently used. Moving or deleting a thread stops its session and background work. Read what a warm session already wrote before sending the next prompt. Tree cost totals count each thread's latest report once, keep currencies separate and skip missing costs. |
| 2b · Show limits honestly | Check enabled subscriptions periodically, list used windows and reset times, mark usage ahead of pace and keep the last reading with a reason when a check fails. Missing secrets hide their entries. |
| 2e · Keep worktree changes safe | Copy uncommitted work without touching the index or stash and refuse conflicting overlap. Run setup only from viz's own configuration, never from the repository, with a timeout and cleanup of a failed worktree. |
| 2h · Keep connectors bounded and private | Limit interaction to configured owners, users and channels, while mentions and replies always arrive. Stop bot-to-bot chains after a bounded run with no person. Store the secret reference, never the token, and disconnect when it disappears. Treat quoted channel history as untrusted. |
| 2i–2j · Keep working offline | Show which machines search missed. Never route a remote action to a local thread with the same number. Guard a move against running work, a missing harness or an oversized transfer; leave bots and leads in place and keep the source until adoption is durable. After a move, find the destination from the archived source and verify local commits, dirty files and schedules arrived. |

### CLI acceptance across features

Design the CLI around tasks. Exercise these from a shell against the same isolated project as the library tests.

- A person opens a project, names it, starts a thread, detaches, finds it later by search and reads its
  transcript while the agent keeps working. Removing a project makes the consequences for its files clear.
- An agent takes input from stdin, attaches multiple files in order, resolves the right machine and thread,
  delegates several jobs, waits for any one to finish and collects a brief result. A wait timeout leaves
  the work running. An ambiguous target must never send a prompt to the wrong thread.
- A script consumes structured results and streamed progress. It distinguishes refusal, lost connection,
  timeout and interruption without parsing English or mixing diagnostics into data. A fresh invocation can
  resolve an uncertain submission. Test this with a killed CLI process.

Document stdout, stderr, exit status and machine-readable output as part of each feature. Generate parsing,
help and completions from one command definition. Exercise the examples published for agents, remote execution
and service management against the packaged binary.

## Phase 3 · Headless acceptance

**No TUI or desktop code yet.** Produce a local report grouped by the workflows in Phases 1 and 2.
Show missing workflows even when no tests exist. Link each example to its owning module, result, environment,
duration and replay. The compiler lists callers and reachable tests. Use explicit
case links for behavior that crosses processes or data files. Require a passing result for every required
boundary. A missing dependency is a visible skip and blocks a required check. Live external accounts are optional.

- [ ] **3a · Prove recovery across features.** From the CLI, create a project lead, delegate a remote child
  in a worktree, attach a file and disconnect. The child asks a question. Reconnect, answer from a second
  client, lose the acknowledgement, retry, finish and wake the lead. Check one accepted answer, one parent
  notification, remote ownership, correct history and no duplicate delivery. Restart both servers and inspect
  through fresh clients. Include a timer, paused bot and local Discord double in a second recovery scenario.
- [ ] **3b · Prove isolation and maintainability.** A clean checkout can run a single rule, a deterministic
  two-server trace and the packaged headless product independently. A contributor can change a late-reply rule
  without editing transport, persistence or the test runner. Check compile boundaries, test selection, replay
  determinism, memory and the timings below. No feature can require a renderer to be tested.
- [ ] **3c · Owner walkthrough.** Provide a working local CLI exercise, a capability report and the shortest
  command to reproduce each outstanding issue. Let the owner try “Correct now, follow up later” with steering
  on and off, then stop and recover a prompt from a second client. Review the proposed defaults. Resolve omissions
  before calling the core complete. Review the initial TUI job and its exclusions with the owner.

### Keeping changes local

Keep each rule, its examples and its failure cases together. Name cases by observable behavior. Start a fix
with the smallest failing case and make it runnable by file or name. The local report should supply that
command, the owning symbol and a way to find callers using [Blood’s symbol queries](plan-evidence.md#how-agents-can-locate-a-rule).
A new case should use ordinary typed calls and assertions without editing a registry, parser or central runner.
Extract a shared fixture after a second use shows what varies. Keep test setup explicit about pending work.

### Testing contract from the first change

Use the production state transitions in every environment. A deterministic driver controls delivery order,
virtual monotonic and wall time, randomness, connection faults and completion of external work. A real driver
executes effects. Never implement a second copy of the product's scheduling rules in the simulator.

| Question | Cheapest useful test | Escalate when |
| --- | --- | --- |
| Is a transition legal? | Plain Blood values with explicit inputs and expected commands | Order matters across a sequence |
| Does every order preserve the rule? | Small independent `verify.Model`, exploration and `Sut` conformance | Multiple actors, failures or time matter |
| Do both sides recover? | Seeded simulation, actual client and server, scripted boundaries | Real codecs, storage, tasks or OS behavior matter |
| Do the adapters honor their contracts? | Same contract against simulated and isolated real adapters | A packaged binary or installation boundary matters |
| Does the interaction feel right? | After 3c, real input, CPU frame checks and local human review | Actual presentation, terminal or GPU behavior matters |

Use [Blood's verification tools](https://github.com/anomalyco/blood/blob/635fdfc3b31d20361847ba01d5da6d3fd8193937/pkg/verify/README.md)
and [`std.sim`](https://github.com/anomalyco/blood/blob/635fdfc3b31d20361847ba01d5da6d3fd8193937/std/sim/env.blood)
where the adapters use those services. Start with named regressions, then generate enabled actions. Preserve
real FIFO and causal constraints. Check safety after each delivery and convergence at matching revisions.
Stop injecting faults and allow progress under explicit fairness conditions, following
[TigerBeetle's recovery tests](https://tigerbeetle.com/blog/2023-07-06-simulation-testing-for-liveness/).
Distinguish an unanswered question from a stuck loop. Assert `verify.simulate` verdicts and required
`ReachTracker` sites. Report proved, bounded, sampled and inconclusive separately.

Record a seed plus a concrete typed trace. Shrink on a fresh fixture against a stable failure ID. Catch a planted
duplicate, lost update and stale completion independently. A test may hold a reply, advance one deadline or
deliver one event without settling everything. On failure print the first divergence, pending work, owner,
build revision, expected and actual results and one replay command. Cases should read like this pseudocode.

```text
test "retry after lost acknowledgement" {
    let run = Atlas.two_clients()
    let send = run.alice.send("go")
    run.drop_reply_after_commit(send)
    run.alice.reconnect()
    run.alice.retry(send)
    run.bob.expect_turns(["go"])
    run.expect_acceptances(send, 1)
}
```

### Fast iteration and visible costs

Start with one reusable compiler store. Investigate repeated misses before adding caches. The
[measured baseline](plan-evidence.md#test-speed) includes a 38.151 s warm release run, of which 28.898 s
was test execution. Keep a stable reference workload. Report removed, replaced, new and omitted tests so
throwing away a UI or losing coverage cannot count as a speed improvement.

- **Local** — `just test PATH` runs the focused package or file. Aim for p95 under 1 s after an edit.
  `just test changed` batches affected consumers and fixtures, aiming for 10 s warm. Broaden for unknown inputs.
- **Routine** — `just gate` checks structure, formatting, types, lint and relevant regressions. Aim for 30 s warm.
  Compare selections to a full run and planted failures before relying on selection. Reuse built binaries.
- **Complete** — `just test all` runs every owned deterministic case. `just test host` runs isolated live
  boundaries. `just test deep` adds long campaigns and sanitizers. Run all three at headless acceptance and
  before release. Run affected host checks with each adapter change.

Measure changed code separately from no-op runs. Use 30 warm samples for p95, log first use, peak memory,
staging, selection, check, emit, link and test costs. Bypass verdict caching for benchmarks. Treat budgets
as provisional until measured. Keep results accessible locally as both a readable report and structured data.

## Phase 4 · TUI MVP

Start from an empty `src/tui` package. No port of `src/screen`, its keyboard map, panes, widgets, layout,
private fixtures or visual snapshots. Keep the working CLI. The TUI uses the public client and connection APIs.
A missing client operation goes back to its owning package with a headless test. The UI never reaches into
server state.

**MVP job** — In one local project, start a thread, send a prompt, read a streaming answer, steer the agent,
queue a follow-up, stop work, leave, return and continue. Give that experience a clear hierarchy and dependable
editing. Leave Git, project trees, inspectors, bots, rich media, model controls and other advanced surfaces out
of the MVP. All headless capabilities remain available. For unsupported interactions, surface the state and
the exact CLI action available, including a pending question. Never silently accept a request for approval.

| Review | Build only this increment | Put in the owner's hands |
| --- | --- | --- |
| T0 | Local Lab launcher with real terminal, a disposable Atlas fixture, reset and one review note | Run `just lab tui`. Switch between blank and sample content, resize, reset, and save a note. Confirm the feedback loop works. |
| T1 | Read-only conversation, empty and error states, minimal header and clear focus | Try normal and narrow widths, long lines, Unicode and keyboard or wheel scrolling. Review the information hierarchy and density. |
| T2 | Start a thread, edit, paste text, insert a newline, send and recover from refusal | Decide the input conventions with the owner. Type during a delayed acknowledgement. Preserve the newer draft. |
| T3a | Incremental output, visible progress, stop, disconnect and recovery | Scroll away from the end while output arrives. Reconnect and stop. Verify no jump, duplicate text or lost input. |
| T3b | Steer, queue, see what waits and recover unsent work | Try Enter to steer, Alt+Enter to queue and Shift+Enter for a newline. Repeat with a terminal that cannot distinguish those keys. Provide named actions too. Try the same agent with steering disabled. |
| T4 | Minimal thread choice, per-thread drafts, close and reopen | Start two conversations, switch under load, quit, return and continue. Review the complete MVP on a disposable local server. |

### Review protocol

**Stop after every row.** Offer one runnable local command, a short list of actions to try, the relevant
passing and failing cases and one design decision to evaluate. Let the owner navigate freely. Capture feedback
in their words with the checkpoint and build. If the owner wants a change, revise **that increment** and show
it again. Record acceptance, requested revisions or explicit deferral. Passing tests, screenshots and silence
do not advance the next row. Desktop starts only after the owner accepts the TUI MVP.

At T0, replay from reset and support one note. As the controls arrive, let the owner step a delivery or frame,
hold a reply, advance time, inject disconnects, take over at a checkpoint and replay the last interaction. Keep
controls outside the product layout. By T4 the note opens the same pre-failure state and offers a small editable
regression. Subjective feedback is valid even if no automated check fails.

Store private review bundles under ignored `target/lab/`. Include fixture and asset versions, input and delivery
order, seed, build and toolchain, viewport, palette, width settings, relevant frames and the note. Make replay
drift explicit. Use synthetic data and isolated clipboard, filesystem, agent, Git, URL, SSH and connector
drivers. Deny unexpected external actions. No automatic upload. Review and redact before sharing.
Temporary test paths apply only to tests and Lab.

## Phase 5 · Desktop MVP

Start an empty `src/desktop` after T4 approval. No old desktop application code, themes, widget assumptions
or golden images. Reuse the accepted behavior, traces and client library. Use desktop-native presentation.
Review **D0 through D4** individually with the same stop rule. Open the corresponding fixture with
`just lab desktop`.

| Review | Desktop-specific check |
| --- | --- |
| D0 | Native window, reset, inspection, pointer and keyboard feedback with no production connection |
| D1 | Conversation hierarchy, readable text, focus indication, resizing, scale and accessible names |
| D2 | Text editing, pointer selection, IME composition, keyboard traversal, paste, send and refusal |
| D3a | Streaming, anchored scroll, click and keyboard stop, reconnect under load and actual frame delivery |
| D3b | Steer and queue by pointer and keyboard. Keep Stop reachable and the draft intact as the queue changes under the pointer. |
| D4 | Thread choice, draft ownership, close/reopen and independent windows on the same server |

At each review show the same intent on the accepted TUI and the new desktop. Compare outcomes and reachable
actions. Exact geometry and gestures may differ. If the shared behavior needs revision, show it on TUI first.

### Grow the library as each control earns its place

Begin this practice at T0. [Switchblade's example](plan-evidence.md#interaction-tests) separates upstream
mechanics from product components. Audit the pinned Blood primitive before drawing a custom control. Try
`tui.kit`, `ui.kit`, `ui.doc`, `ui.tokens`, `terminal` and `motion` where applicable. Adapt style in one place per
surface. For a genuine gap write a failing component example, implement the minimum local behavior and name the
upstream change that could retire it. Do not patch generated vendor trees.

| Owner | Contract |
| --- | --- |
| Shared interaction library, added when used | Stable target, intent, availability, labels, focus return, validation, selection and semantic roles |
| TUI components | Cell measurement, graphemes, wrapping, key hints, narrow layouts, monochrome and terminal capabilities |
| Desktop components | Point metrics, text shaping, IME, pointer capture, hover, motion, focus and native accessibility |
| Feature | Compose controls and bind intents. No duplicate button, focus or list policy per screen |

Keep an executable example alongside each reusable control. The same cases appear in Lab and CPU tests.
Use real layout bounds for painting and hit testing. Locate controls by role and stable scoped target. Check
accessible names separately. Probe clipped edges, overlays, focus return and keyboard reach. Drive the real
input dispatcher and observe the resulting intent. Include disabled, pending, error, empty, reordered and
recovered states where relevant. Unsupported combinations are visible in the report.

Use the smallest shared abstraction that survives a second use. A list with stable keyed rows can be generic.
Keep geometry in native units. Avoid a cross-platform widget language, a service per helper or a new global
application model. No generic operation should carry every live driver through a pure compile path.

## Phase 6 · Further iterations

**The backlog is a menu for the owner.** Choose one workflow after both MVPs. Apply the review protocol
to a small TUI increment before building its desktop counterpart. No automatic return to the previous feature set
or visual design. The CLI remains the complete interface throughout.

1. **Questions and forms.** Exercise [the reproduced late reply](plan-evidence.md#reproduction) with real input.
   Target each submission by thread, question and operation. Test a replacement between press and release,
   a stale reply after a retry, an occupied composer, two windows answering concurrently and Escape returning focus.
2. **Control a busy agent.** Edit individual waiting prompts, promote one, cancel a tree, attach files and
   inspect tools. Try an external editor and copying the last reply. Verify queue actions keep their target.
3. **Choose work.** Search, projects, remote status, models and settings. Replace results under a pointer and
   ensure a queued click cannot land on a different item.
4. **Read and review.** History, selection, markdown, images, Git review, worktree actions and terminal integration.
5. **Coordinate.** Leads, bots, child activity, connectors, schedules, quotas, diagnostics and optional external status surfaces such as Herdr.

### What counts as polish

At each increment check narrow and wide viewports, relevant themes, long content and failure recovery.
Check transient frames while streaming or resizing. Preserve the visible message anchor, caret and selection.
Exercise 10,000 messages and large patches when relevant. Compare incremental projections with a full calculation.
Track work per frame, changed rows, idle wakeups, memory and allocations. Use `@budget` on measured hot helpers.

Use the [Bloodshot proof approach](https://github.com/anomalyco/bloodshot/blob/8b502b41e47622e29ab34fc0bbe3236d66e910ef/ARCHITECTURE.md)
to separate setup, evaluation and output costs. Pin input history, fonts, palette, scale and backend for visual comparisons.
Use semantic checks broadly. Keep a small set of reviewed screenshots with overlays and motion strips. Report the
first divergent step and an **Open here** action, following the idea of
[interactive executable examples](https://storybook.js.org/docs/writing-tests/interaction-testing). Visual approvals
are deliberate and specific to the change.

Provisional local targets under load are p95 below 50 ms and p99 below 100 ms to visible input feedback. Aim to
fit active 60 Hz animation work within 16.7 ms. Measure native presentation and terminal flush separately on
named hardware. CPU time alone cannot demonstrate smoothness.

## Installation

This is a future owner-directed operation. It can happen once the owner chooses a reviewed build. Completing
a milestone never triggers installation or a data reset.

1. Until installation, use isolated fixtures and private temporary sockets for all runs. Never inspect or modify
   the owner's state or a running viz. Keep package builds, checks and previews free of install-time side effects.
2. At the actual install, the owner backs up what they want to keep. Confirm the chosen machine, effective paths
   and backup completion then. Quiesce socket activation and the previous service before any reset. Review
   worktrees, bot homes and local edits under the state root as well as the database. Keep configuration, secrets
   and external repositories outside the reset. Do not follow symlinks into unrelated paths.
3. Only on explicit install-time direction, reset the agreed old state in place. Install viz using the same
   configured locations. Initialize a fresh store. Refuse unexpected existing formats with an actionable message.
   Never wipe automatically. No legacy reader, importer, fallback location or automatic restoration of pending work.
4. Verify service activation, fresh thread creation, restart, reconnect and the chosen client. Coordinate compatible
   builds across machines. If rollback is needed, stop the replacement and use the previous binary with the
   owner's matching backup. Never point either version at the other's database.
