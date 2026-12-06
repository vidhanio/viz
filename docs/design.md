# Design

**SQLite is the program; processes are disposable.**

Every rule below follows from that sentence. When code needs a mutex, a cache that
must be invalidated, a retry loop, or a recovery special case, it is usually holding a
fact in memory that belongs in a row, or sharing something that should have one owner.

## Rules

1. **Facts are rows.** Anything a restart must not forget is committed before it has an
   effect. Memory holds only what cannot be a row: open processes, sockets, and the
   channels that reach them.

2. **One owner per live thing.** A thread's harness process, its terminals, its
   outstanding question replies, and its checkout reservation belong to that thread's
   task. Everything else sends it messages. A registry of live things is a task that owns
   a map, never a map behind a lock.

3. **Intent, effect, outcome.** An effect on the outside world (a prompt, a cancel, an
   answer, a git change, a delegation) is a committed intent keyed by an id that already
   exists (run, request, task), performed by its owner after the commit, and closed by a
   committed outcome. The first commit wins. After any crash the intent is still there,
   and doing it again is harmless because it is keyed.

4. **Derive; never invalidate.** A value computable from rows is computed when it is
   needed. The only memoization allowed is keyed by immutable input (an entry revision, a
   blob digest, a file's content hash): it is never wrong, only evicted. A cache that has
   to be told when it is stale is a bug waiting for the event nobody told it about.

5. **Changes come from commits.** The change journal, written by triggers in the same
   transaction, is the only source of change notifications. Clients fold a snapshot and
   the changes after it into one replica. Nothing polls, and nothing calls "refresh".

6. **Crash, restart, reboot, and upgrade are one event.** On start, the daemon settles
   whatever was running and queues a continuation for each turn the user did not stop.
   The harness reloads its saved session and is asked to continue; when it cannot reload,
   viz primes a new session from its own transcript. A graceful shutdown just exits, so
   there is exactly one recovery path and it runs every time.

7. **Runs anywhere, needs nothing.** The daemon is a plain process with its state in one
   directory. A service manager may keep it running but is never required.

8. **Clients are a fold plus intents.** `viz-client` owns every rule two clients share.
   Desktop and TUI render the replica and send intents; they hold only transient
   interaction state.

## Durability, concretely

What survives a daemon restart, a crash, or a reboot:

- Threads, history, queued inputs, drafts, attachments: rows.
- A turn in progress: its run row and the transcript it had published. On start it is
  settled as interrupted and a continuation run ("Continue from where you left off.") is
  queued ahead of the user's queued inputs.
- A stop the user requested: the stop intent row. A stopped turn is not continued.
- A question the harness was waiting on: withdrawn as `Restarted`. The continued agent
  asks again if it still needs the answer.

What does not survive: the harness process, its running terminal commands, and output it
produced after the last published batch. The continuation prompt hands the turn back to
the agent, which can see from the workspace what it had done.

This replaces the per-session worker processes planned earlier (spooled events,
process leases, startup adoption). Keeping processes alive across restarts bought
continuity of terminal commands at the cost of a second state machine with its own
storage, liveness checks, and version skew. Continuing from durable state is simpler and
works the same after a reboot, which process continuity never could.

## Ownership in the server

| Live thing | Owner | Others reach it by |
| --- | --- | --- |
| A thread's ACP session, its turn's cancel and steer handles, and the reply channels of the harness's open questions | that thread's task | waking it; it reads its rows |
| The set of thread tasks | the supervisor task, which spawns a thread's task when its rows show work and drops it when it exits | `Wake`, `Configure`, `Rebind`, `Close` messages |
| A peer link | its link task | its channel |
| A client connection | its session task | its channel |

What a thread task acts on is a row, never a flag set in memory: the queue head and admission
(runs, thread capacity wait), a stop (`runs.stop_requested_at`), a steer (a queued steering input),
an answer (a request row in the answered state, delivered to the harness and then closed), and a
worktree removal in progress (a removal intent the run claim refuses to start under). Every effect
other code wants from a thread is "commit the row, then wake the thread".

## Where the code is not there yet

These are the known gaps, roughly in the order they should close.

- **Thread runtime behind shared maps.** `Workers` (drivers by thread, with an `active` watch and
  atomics shared with RPC handlers), `Requests` (question waiters), and `git::Reservations` are
  each shared through `Arc<Workspace>`. They become the thread tasks and supervisor above.
- **Question delivery through an in-memory waiter.** An answer becomes a row the thread task
  delivers (rule 3), so an answer committed while the harness is busy, or across a restart, is
  never lost in a map, and the RPC no longer waits on delivery.
- **Leases for files whose rows are not committed yet.** `ResourceLeases` keeps staged blobs and
  scratch directories from garbage collection with counted in-memory permits. A staged row
  committed before the file is written (and collected after a TTL when nothing adopted it) makes
  them facts.
- **Smaller shared sets.** Harness catalogue checks in flight (`harnesses::Checks`), watched
  threads (`notifications::Views`), and delegated runs being driven (`Delegations::driving`) each
  belong to one task (or a row: a failed check's time).
- **Branch changes are not journaled.** Projections read a checkout's branch from Git, so
  snapshots are right, but a `git switch` alone does not notify clients until another change
  touches the thread. The git watcher should commit the branch it observes (rule 5).
- **viz-acp's session state behind a mutex.** The ACP session's state, terminals, and pending
  tables are shared between the connection reader and callers. The session becomes one task
  owning its state, with callers sending it commands (rule 2).
