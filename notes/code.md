# How viz's code is written

Read this before changing anything in `src/` or `pkg/`. The design behind it is in [PLAN.md](../PLAN.md).

## Rules

- Write Blood, not Rust in Blood's syntax. Read `blood guide list`, then `language`, `style`, `naming`, `effects`, `testing`,
  `concurrency` and `traps` before your first line.
- Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`. See [Already built](#already-built).
- Make it an effect if it leaves the process, can fail or be slow, and a test wants a say in it. Otherwise it is a function.
- Protocol and state logic does no I/O; real processes, sockets and files sit in thin loops around it. Test a promise at the lowest
  place that can break it, and tell a story if it is about parts working together ([testing.md](testing.md)).
- `pkg/` holds libraries that know nothing about viz (`acp`, `discord`). `src/` is viz.
- Shared client behavior belongs in `src/session`. Keep it independent of terminal APIs, rendering, sockets and clocks.
  `src/screen` owns keys, menus, the editor and cell layout. A desktop view can reuse the same model and `viz.client`.
- Views never name a colour. Ask `ink(v, .Faint)` or `v.theme` for a meaning; `src/screen/theme.blood` maps meanings to Base16
  slots, and `src/theme` is the scheme itself, shared by every client.
- Types say what a value is. An id is a one-field struct with a private value, a name or other checked text has a `parse`
  that can fail, a number with limits is a refinement (`type Hops = u64 where self <= 20`), a status is an enum. Plain `str`
  is for text people or models wrote. Viz's own are in `src/types`. Text becomes a type once, where it enters. Never refine
  a `str`: a failed check can only trap.
- Make nonsense unwritable. Fields that only make sense together are one type (`Turn.ending`, `Timer.repeat`), flags that exclude
  each other are one enum (`Mode`, `Armed`), "nobody" is `None` and never 0 or `""`. Text is parsed where it enters: a bad cron
  line fails the config, a choice nobody offered fails `viz answer`. A row whose columns disagree fails to decode.
- When a second thing looks almost like the first, change the first; don't add a twin. A field that every arm of an enum repeats
  belongs around the enum (`Request.To { thread, ask }`), `XOn { machine }` beside `X` is one `X` with an optional machine, an enum
  with one arm is that arm, and a flag that other fields already tell is a function of them. Fix it when you see it.
- Harnesses differ, and only `src/bridge` may know how. viz speaks ACP v2, and `viz.bridge.Harness` is the one wrapper around
  `acp.v2.Client` and, for harnesses that only have v1, `acp.v1.Client`; what comes out of it is `viz.bridge.Said`, the same for every
  harness. Nothing else in `src/` names `acp.v1` or `acp.v2`. When some harnesses say a thing as ACP has it and others don't, the
  gap gets a file there that takes ACP's word first and makes the best of the rest, a row in the table atop `harness.blood`, and an
  test that both ways read the same. A name of a harness anywhere else is a mistake.
- Log with `viz.journal.write(.Info, .Turn, "what happened", [fields])`: a fixed sentence, and what varies in fields. Lines written
  while a turn runs get its thread, turn and harness by themselves (`log.With` in `run_turns`); others about a thread name it with
  `viz.journal.THREAD`, or `viz logs ID` can't find them. Never log what people or agents wrote.
- A crash marks a running turn interrupted and the owner retries. Don't build recovery for anything rarer.
- Never touch `~/.local/state/viz` or a running viz.

## Layer order

`package.blood` assigns a file to its first matching batch. Read down for build order. Dependencies point up.
`tools/gate` checks the directory graph too. Production code in `screen` and `command` reaches the daemon only through
`client`. Keep `daemon`, `store` and `workspace` out of both.

| Batch | Contents |
|---|---|
| `types` | IDs, names, changes, settings, fault and wire derives |
| `values` | Attachments, bot messages, pull requests, Git requests and checkout, quotas, timers, tools |
| `transcript` | Harness news and the entries it becomes |
| `protocol` | Requests, replies, updates and the records shared by clients and storage |
| `services` | Remote thread rules, blob storage, ACP bridge, forge, journal, session and theme |
| `git` | Git operations and snapshots |
| `config` | Owner and Discord configuration |
| `storage` | SQLite store and subscription polling |
| `runtime` | Client, connector drivers, Herdr and harness sessions |
| `workspace` | Request decisions and their continuations |
| `frontends` | Shell commands and terminal screen |
| `daemon` | Server, workers and links to other machines |
| `main` | Program entry point and live service wiring |
| `tests` | Module tests, stories, helpers and in-memory stand-ins, skipped by builds |

| Term | Meaning |
|---|---|
| Thread | A conversation owned by one machine, with a working directory and a chosen harness |
| Turn | One prompt and what the harness does in response |
| Harness | An agent program that speaks ACP |
| Seat | The session and settings a thread keeps for one harness |
| Deed | A Git operation recorded before it runs so a restart can finish cleanup |
| Order | A request to start a remote thread, keyed so retries cannot start a second one |

## ACP

`pkg/acp` is ACP as its schemas have it, and decides nothing. `acp` holds what v1 and v2 share, `acp.v1` and `acp.v2` each their own
messages (`schema`), where the JSON looks different (`wire`), a `Client` with one method for each request, and a `Script` that plays an
agent. It never turns one version into the other, and what to do after a refusal is up to the caller: both are for `src/bridge/v1.blood`.

- A newer agent may say more. A word becomes `Other`, an item of a list `Open.Other`, an update `SessionUpdate.Other`. Only what is
  broken in a known update is an error.
- v2 updates patch: `Patch.Keep` was left out, `Clear` was `null`, `Set` has a value. A type with such fields derives `acp.Patched`,
  which writes them the same way. v1 mostly can't clear.
- A v2 prompt is answered once it is part of the conversation. The turn ends with an idle state after that, and only if the session
  was working: agents repeat states, stop reasons and all. A session may be at work on something older when the prompt is sent, so a
  rest only counts if the work began since, or the prompt was added during it: before that rest, not after. `unknown` is no work, so
  only a message of the user shows that a prompt was added during it. A prompt refused with `-32800` never got in: its turn
  ends at once, or once the work that goes on without it does.
- Ids of requests come back, so a question that was withdrawn has to be gone everywhere (`News.Withdrawn`). What another session or an
  old request asks is cancelled in the bridge.
- What viz can do without is a favour (`favours` in `v1` and `v2`): a title, or that one tool stops. Whatever the answer is, it is dropped.
- Whoever only looks at a thread's settings asks `session/options` about its old session (`Origin.Inspect`), and opens it only if the
  harness can't tell.
- A lost session is replaced by a new one, any other refusal is an error. v2 has one code for lost; for v1, `is_lost` in
  `src/bridge/v1.blood` has what real harnesses say.
- A connection can't change its version. Asked for v2, a harness of v1 answers with 1, and the client fails with `DowngradeToV1`. The
  `Session`, which has nothing open yet, then starts over in v1 and has its link start the harness again. `Shelf` remembers that, until the daemon ends.

## Derives, requests and machines

A derive must save a mistake or four copies, and only connects a type to ordinary functions that do the work.

| Derive | On | Gives |
|---|---|---|
| `viz.types.Id`, `viz.types.Name` | A struct around one `i64`, or one `str` that `@Name(like: "a check", what: "a name for people")` checks | `new` (and `parse`), printing, JSON, SQL and the command line |
| `viz.fault.Faulty` | A service | `Git.Faulty`, `Links.Faulty` and `Daemon.Faulty`, layers that go around another one and fail where `viz.fault.Fate` says: before the call (`Broken.broken`), or after it with the answer lost (`Broken.lost`) |
| `viz.wire.Shape` | `Request`, `Reply`, `Update` | Everything a message can hold, as text. `viz.protocol.dialect()` is its hash: builds that differ refuse each other |
| `acp.Word` | An enum of words ACP defines | `as_str` and JSON, each word spelled like its arm. Unknown ones become `Other` |
| `acp.Patched` | An update with `Patch` fields | JSON that leaves out each `Keep`, writes `Clear` as `null`, and keeps `_meta`. A required field that is missing is an error |
| `viz.screen.Bound` | `Command` | The palette and keys. A command without a hint, or with a taken key, doesn't compile |

A caller that sees `viz.client.Error.Lost` must look before it asks again: viz may have done it. `src/screen/unsure.blood` is the pattern.

Every request is decided in `src/workspace`. `begin` returns the answer, or the one thing to do first: ask another machine, or have a
session ready (`src/workspace/step.blood`). A new request is a new arm there, never a branch in a daemon.

What is slow and has to do with a folder is a step too, done outside the daemon's lock: `Step.Act` commits, pushes or pulls, `Step.Fetch` asks
the remote, and `Step.MakeWorktree` copies files and runs the owner's `worktree_setup`. A worktree is claimed in single steps, so many can be
made at once, and `house` takes it away again unless a thread lives in it afterwards. A `viz.git.Deed` is in the table `deeds` from before it starts until its result is known, and nothing else starts in its folder
meanwhile, nor is its thread deleted. `Workspace.taken` says whether a checkout is free, for deeds, undo and redo alike. It compares
checkouts as Git finds them, never paths (`src/workspace/deed.blood`). After a crash `Git.mend` tidies up what the table still has. In the terminal such requests are
errands (`src/screen/commit.blood`), so that keys never wait for them. `Visit.prompt` asks a harness something in a session of its own, which
no thread hears of, in an empty folder that is gone afterwards.

A request says how long it may take in `pace` (`src/client/client.blood`). There is no arm for the rest, so a new one doesn't compile without.
What Git gets as an argument is a type that can't be an option: `BranchName`, `CommitId`, `Tree`, `Remote`.

The real daemon and the in-memory one only move bytes. They share `beat` and `wrap_up` (`src/daemon/daemon.blood`) for turns, `prepare`
for sessions and `Shelf` (`src/daemon/idle.blood`) for idle ones. A `viz.run.Session` runs whole turns by itself. A session that a thread
has talked in is never given to another thread.

A thread belongs to the machine it runs on, which decides everything about it. Others only list it: whatever they show comes from
that machine (`seen_away`), and whatever they are asked goes there (`relay`). A listing is never listed again by a third machine.

What another machine has to hear is written down before it is said (`src/workspace/away.blood`), so that neither a lost connection nor a
crash forgets it. A thread that moves (`src/workspace/move.blood`) is kept whole in `moves` until it arrived, under a key by which
the other machine knows it when it comes twice. A refusal means that it isn't there; only silence leaves that open. As long as it is
open nothing is done to the thread, even if that machine is gone from the config: two of a thread are worse than one that waits.

Packing a branch is a `Deed` (`.Pack`), and laying one out is a `Plot` whose tenant is `.Moved`, so neither holds up the lock. Where it
is laid out is in `arrivals` until the thread lives there, and `mend_arrivals` takes away what a crash left. Every thread has a key in
`started_as`. Its stand-in elsewhere keeps that in `away.key`, and a parcel names it in `was`, so a thread that comes back takes the
place of its stand-in instead of getting another number.

A daemon reads requests up to `viz.protocol.LONGEST`. One that is longer is answered with an error a client can't tell from a lost
answer, so whatever may grow that big has to be measured before it is sent.

Anything done in steps gets a fault sweep (as in `undo_tests.blood`, `checkout_tests.blood`, `machines_tests.blood`, and `conversation_tests.blood`):
fail at each step in turn and verify that retrying works and loses nothing.

## Already built

| Need | Use |
|---|---|
| Reading a patch | `diff.patch_rows`; `viz.git.Trail` tells what a turn changed |
| Anything from Git | The `viz.git.Git` service, named by what viz wants and not by Git's commands |
| What a tool call does, whichever harness made it | `src/bridge/tools.blood`: add names and input keys to its tables |
| Splitting a stream of JSON values | `std.json.Framer` |
| Backoff, jitter, retries, cron | `schedule`; time zones in `time` |
| Reading a repository | `git` (read-only; run the program for `worktree add` and `remove`) |
| Local server, live events, clients | `http` over a Unix socket with `SseHub`; `src/daemon/` is the pattern. `HttpStream` for clients (read, not yet tried here) |
| Terminal UI, Markdown, pickers, diffs, highlighting | `tui`, `md`, `tui.filter_commands` in `src/screen`. Also available are `diff` and `syntax` |
| Command line | `@derive(cli.Command)` |
| Another machine's viz | The `viz.daemon.Links` service, only from the daemon: clients talk to the viz next door and nobody else. What may be asked of a thread there, and what silence means, is `viz.away` |
| Logging | `viz.journal` over the `log` package. `log.Ring` catches lines in a test |
| Secrets | `std.Redacted` |
| Keeping bytes | `viz.blobs.Blobs`, by digest. `put_blob` and `get_blob` of `viz.client.Daemon` for clients. What is known of a blob is in the `blobs` table |
| A prompt with things attached | `viz.protocol.Written`: text, and anchors to what some of its words stand for. `Spec.blocks` makes ACP's blocks of it, once the session is ready and says whether it takes images (`Session.feed`) |
| Reading, scaling and measuring pictures | `image`. `viz.blobs.Blob.meta` tells what one is by its bytes, whatever its sender says |
| Telling the terminal something that isn't a frame | `Screen.outbox`; what it answers comes out of `Replies.take` (`src/screen/replies.blood`), as the decoder drops long strings |
| Doing something slow beside the screen | `Screen.errands`: a request (`.Ask`) or a picture to fetch and scale (`.Picture`). `run_errand` in `host.blood` does them, and tests call it too |
| What a tool put out | `Entry.Tool.output`, kept by `viz.transcript.latest`. Whatever else a turn can have any number of must be bounded in `Entry.fit`, or a thread stops opening |
| How much of a subscription is used | `viz.limits`. Only the daemon's `Poller` asks providers; everyone else reads what the desk has. A new provider is an arm of `Provider` |
| Asking another machine | `run_errand` in `src/daemon/links.blood`, also for what is owed: it brings along what the request attaches |
