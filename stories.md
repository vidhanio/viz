# viz stories

The project, executable and installed service keep the name **viz**.

| Part | Responsibility |
| --- | --- |
| `server` | Own durable state, agent lifetimes and external work on one machine. |
| `client` | Maintain a consistent view, issue requests and reconcile replies for any caller. |
| `cli` | Expose the full product headlessly to people, scripts and agents. |
| `tui` | Handle terminal interaction and rendering. |
| `desktop` | Handle native window interaction and rendering. |

## First story · `retry-after-lost-reply`

1. Start with a fresh project. Two independent clients, A and B, open the same empty thread.
2. A person sends “Go” from A. The server commits the send. A loses its connection before seeing the result.
3. A reconnects and retries the same intent with the **same operation ID**. Both clients see exactly one
   accepted turn containing “Go”. The server accepted that intent once, even though A tried twice.
4. Let the turn finish. The person deliberately sends “Go” again from A with a **new operation ID**.
   Both clients now see exactly two accepted turns, each containing “Go”.

Also try reusing the first operation ID with different input. The server refuses it and both histories
stay unchanged. Matching prompt text or titles never proves success. If the outcome is unknown, the
client says so. Count acceptance separately from attempts to deliver work to an agent.

## Phase 2 catalogue

Each heading gives the [plan row](plan.md#phase-2--full-server-and-client) for the stories beneath it.
Use the story names unchanged when making the examples executable. Demonstrate each outcome through
the client and the `cli` with isolated projects and services. A row stays open until all its examples pass.

### 2a · Projects and conversations

| Story | Demonstration |
| --- | --- |
| `move-a-project` | Name a project, create and title parent and child threads, then move the project directory. Reopen it with the same lead identity, hierarchy and transcripts, and verify where new work runs. |
| `restore-a-conversation` | Archive a thread, restore it and continue from its last turn. Show that a refused change leaves the conversation intact. |
| `find-an-old-turn` | Quit every client during work. Return to the latest output, page back while entries stream in without gaps, duplicates or a jump in reading position, then search within the thread and jump to an old match. |
| `delete-with-clear-consequences` | Show which files and conversations a project removal affects. Exercise thread and project deletion, checking for broken references and unintended loss in surviving projects. |

### 2b · Agents, context and usage

| Story | Demonstration |
| --- | --- |
| `discover-available-agents` | Exercise ACP v1 and v2 with real subprocess pipes. Compare available harnesses, capabilities, presets, models and settings. A late discovery result cannot replace a newer choice. |
| `change-model-mid-turn` | Distinguish the running model from the next selection. Keep supported effort choices and record only changes that took effect. |
| `resume-or-rebuild-context` | Switch harnesses and back. Resume without duplicate history, then lose a session. After handoff or loss, verify the agent knows the original goal, recent work, changed files and command outcomes. |
| `bound-warm-sessions` | Vary the idle period, exceed idle and background session limits and observe least-recently-used eviction. Read existing output before the next prompt. Moving or deleting a thread stops its session and background work. |
| `total-tree-costs` | Update usage twice for a child. Count each thread’s latest report once, separate currencies and skip missing costs. |
| `check-subscription-limits` | Check enabled providers periodically. Show usage windows, reset times and usage ahead of pace. On failure keep the last reading with a reason. Hide entries whose referenced secrets are missing. |

### 2c · Steering, queueing and questions

Use a controllable agent. The server decides what runs even when a client has an outdated view of the thread.

| Story | Demonstration |
| --- | --- |
| `start-when-idle` | Send to an eligible idle thread and observe immediate work. Repeat with Queue and no earlier work. |
| `correct-now-follow-up-later` | Start “Fix the bug”, hold a tool open, queue “Write docs”, then send “Keep the public API”. Show where the correction joined the active turn. Docs wait for completion. Without steering, explain the fallback and show both prompts waiting in order without interruption. |
| `queue-separate-turns` | Queue identical prompts while busy. Every client sees both waiting. After normal completion each starts a separate turn in acceptance order, even if the sender has left. |
| `finish-during-steering` | Finish just before or after the agent accepts a correction. Never repeat a confirmed delivery. Queue a confirmed miss. Keep uncertainty visible until resolved, even after a timeout. |
| `edit-waiting-prompts` | Take back one prompt or all in order, retaining attachment positions and the current draft. Identify any prompt that already started. |
| `promote-one-prompt` | Use “Send now” to promote a chosen prompt or the oldest by default. Preserve the remaining order. A stale choice cannot promote its new neighbour. |
| `race-takeback-and-promotion` | Two clients take back and promote the same item concurrently. Exactly one wins. Lose the winning reply and reconnect. Both agree on the result without duplicate work or lost drafts. |
| `stop-during-a-stream` | Queue two prompts with attachments, draft a third and stop during output. Race cancellation with completion and restart. Recover both unsent prompts after restart, keep the open draft and verify late output cannot restart dispatch. |
| `stop-a-tree` | Stop remains available with queued work. Stop the whole tree and disconnect the requester. Another client can recover unsent prompts grouped by thread, with automatic dispatch halted. |
| `follow-background-work` | Observe tools, notices and detached children between prompts. Stop a supported task independently. After a model switch attribute unsolicited output to its original session and keep it separate from the next prompt. |
| `resolve-slash-input` | Send a literal slash, invoke a viz command and invoke a same-named agent command. Verify which text or action reaches each target. |
| `defer-a-question` | Leave a permission, form or URL question pending, keep drafting, find the next blocked thread and return to answer or decline. Ordinary text cannot grant permission. A waiting script receives the question and a usable answer command. |
| `race-two-answers` | Answer the same question from two clients concurrently. Both see a single accepted answer, including after a lost reply and retry. |
| `ignore-late-confirmations` | Answer A, then B in the same thread. Confirm A while B is pending. Choosing B again still produces no third submission. Repeat with a delayed confirmation for an earlier attempt at the same question. |

**For owner review** — With steering unavailable, should “Send now” leave the active turn running, with a
separate “Stop and send” action that waits for a successful stop before sending the named prompt and keeps
the others recoverable? Should empty Enter do nothing?

### 2d · Files and images

| Story | Demonstration |
| --- | --- |
| `preserve-mixed-input` | Mention files and interleave text, attachments and repeated images. Queue, edit and send. Verify order and positions, and explain any image fallback before delivery. |
| `retrieve-a-saved-image` | Save a file or image, delete the source and fetch the same content. Reject oversized input. Run cleanup and restart, then retrieve referenced blobs and check that expired unreferenced content is gone. |

### 2e · Git and worktrees

Use real temporary repositories with both staged and unstaged edits.

| Story | Demonstration |
| --- | --- |
| `review-the-right-diff` | Inspect status, branches and files. Review by thread, tool, turn, branch, commit and working tree. Change targets mid-review and discard stale results. Distinguish shared-folder edits from proven authorship. |
| `quote-a-change` | Select changed lines and verify the follow-up includes the quoted text, file and line numbers. |
| `copy-uncommitted-work` | Copy edits into a worktree without changing the source index or stash. Refuse conflicting overlap. |
| `recover-worktree-setup` | Create a worktree. Run only setup configured by viz, ignoring repository instructions. Interrupt setup and exercise a timeout. Clean up failed worktrees or show how to finish incomplete cleanup. |
| `remove-a-worktree-safely` | Show exactly what removal would lose, refuse unsafe removal and demonstrate successful removal when safe. |

### 2f · Reminders and schedules

| Story | Demonstration |
| --- | --- |
| `replace-a-schedule` | Set a one-shot reminder and a named repeating schedule. Replace the schedule and verify only the replacement remains active. |
| `cross-a-deadline` | Jump wall time forward and back, cross a time zone transition and restart after a missed deadline. Show which occurrences ran or were missed. Race cancellation with firing. No occurrence enqueues twice. |

### 2g · Leads, bots and delegation

| Story | Demonstration |
| --- | --- |
| `keep-project-identities` | Verify one permanent lead per project and distinct working folders and instructions for leads and bots. |
| `wake-the-right-parent` | Delegate children to different parents and exchange attributed messages between threads. Each child question or completion wakes only its responsible parent once, even on repeat delivery. |
| `stay-paused-across-restart` | Pause a bot and restart. Timers, messages and connector activity cannot wake it automatically. Resume and demonstrate that it can work again. |
| `wipe-bot-context` | Start the bot with fresh context after a wipe. Find and read the previous history by search without bringing it into the new context. |

### 2h · Discord

Use a local Discord service double. Live sends require explicit opt-in.

| Story | Demonstration |
| --- | --- |
| `restrict-connector-access` | Connect as the configured bot. Check owners, users and channels against allowed and refused actions. Mentions and replies arrive within those rules. Quoted history cannot authorize actions. |
| `recover-discord-delivery` | Send and receive messages, reply, read history, react and exchange files. Replay duplicates, delays, refusals and disconnects. After reconnect check for duplicate effects and visible unresolved outcomes. |
| `bound-bot-conversations` | Let bots reply to each other without human participation. Verify that the chain stops at its limit. |
| `protect-connector-secrets` | Keep only the secret reference. Verify tokens stay out of logs and private errors and secrets stay out of Discord. Remove the secret and observe disconnection. |

### 2i · Independent machines

| Story | Demonstration |
| --- | --- |
| `work-on-two-machines` | Discover two temporary servers over isolated SSH. Inspect remote catalogues, projects, files and history. Run remote commands, set timers, use agents and bots and delegate a cross-machine child. Refuse incompatible peers clearly. |
| `work-through-a-partition` | Disconnect one machine. Local work continues, offline threads disappear and search names the missed machine. A remote action never hits a same-numbered local thread. On return the remote server remains authoritative and missed notifications catch up. |

### 2j · Moving work across machines

| Story | Demonstration |
| --- | --- |
| `retry-a-move` | Break each transfer step, including losing confirmation from the destination. Retry with the same transfer ID. Only one destination owns the result. The source remains unarchived until adoption is durable. |
| `continue-at-the-destination` | Follow the archived source to the new session. Check the repository, local commits, dirty files and schedules, then continue work there. |
| `refuse-an-unsafe-move` | Attempt moves during active work, with a missing harness, with an oversized transfer and with unsupported targets. Verify refusals leave the source intact and bots and leads in place. |

### 2k · Operating viz

Use the packaged program with private temporary paths and isolated activation.

| Story | Demonstration |
| --- | --- |
| `reload-configuration` | Validate configuration, apply a valid change and try an invalid reload. Show the diagnostic and verify the working configuration remains effective. |
| `start-and-stop-cleanly` | Exercise Nix and Home Manager activation, concurrent starts and shutdown by signal. Verify one active server and no leaked children, locks or subscriptions after shutdown. |
| `read-logs-offline` | With the server down, read diagnostics and logs by thread number. Check that prompts and answers are absent. |
| `discover-commands-offline` | Read `cli` help and exercise shell completions without contacting a server. |

### Across Phase 2 · `cli` acceptance

| Row | Story | Demonstration |
| --- | --- | --- |
| 2a, 2d, 2g, 2i | `delegate-from-stdin` | Read a prompt from stdin with multiple ordered files. Refuse ambiguous targets. Delegate several jobs on the intended machine, wait for any one and collect a brief result. A wait timeout leaves work running. |
| 2a–2k | `recover-a-scripted-submission` | Stream structured progress and results with diagnostics separate. Distinguish refusal, disconnect, timeout and interruption without parsing English. Kill the `cli` mid-send and resolve the uncertain outcome from a fresh invocation. |
