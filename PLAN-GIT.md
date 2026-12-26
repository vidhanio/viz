# Git panel

Plan for reviewing, committing and finishing work without leaving viz. Each stage is deleted once it is built. The first, the panel for
looking, is: [README.md](README.md#review) tells how it is used. What follows builds on it.

## What others do

**T3 Code** (its docs and source at `ce782207e`)

| It can | Take it? |
|---|---|
| Diffs by source: a turn, uncommitted, the whole branch, one commit | Yes, and keep our "since the thread began", which it doesn't have |
| One button for the next step, worked out from the state: commit, then push, then open a pull request. A greyed-out step says why | Yes. The best idea in it |
| Commit chosen files only, with a message a model writes | Yes, but the message is always shown before it is used |
| Refuses if the branch changed since you looked, and won't switch branches under a running agent | Yes |
| New thread in a worktree, from a chosen base, with a setup script | Yes |
| Deleting the last thread in a worktree offers to delete the worktree | Yes, with stricter checks |
| Moving a thread's unpushed and uncommitted work to another machine as a Git bundle | Later, on top of this |
| Shows the branch's pull request, and wakes the agent when a check fails | Shows it: yes. Waking: later |
| Issues, a review inbox, review guides, stacks, eight more hosts, several accounts | No. A browser and `gh` do this |

It has **no local merge**: work is finished through a pull request. You work alone and mostly on `main`, so for us merging is the main way.

**Terminal tools**
- **OpenCode** docks its diff viewer beside the chat and can make it full screen. Side by side only from 100 columns.
- **lazygit** and **diffmate**: files above, diff beside, one letter per action, and a conflict mode.
- **mdiff** and **Hunk**: comments on lines go to the agent. We do this already with Tab.
- **pando**: source control beside the session, per worktree.
- **Herdr**: branch and ahead/behind in the sidebar, and separate layouts below 64 columns.

## The panel

`Ctrl+X G` opens it on the right **instead of** the session pane. `Ctrl+R` brings the session pane back. The pull request, the ticks and the
keys Space, g, c, p, m and r come with the stages below.

```
 Agents                    +  • Fix login   • Search            +  search → main              ↑3
 ● Fix login             now                                       Branch  Uncommitted  Thread  Turn
   viz · fix-login · claude     Make the login retry once.
 • Search                 5m                                       ✓ M src/login.blood      +48 −6
   viz · search · dsh           ✓  Edit src/login.blood            ✓ A src/retry.blood      +20
 • Slow tests             2h    Done. It retries once now.           M notes.md             +2
   viz · main · voyager · c…                                       ────────────────────────────────
                                                                   src/login.blood
                                                                     41   let tries = 0
                                                                     42 + while tries < 2 {
                                Ask anything…                        43 +     if login() { break }

                                Build  Opus · High · claude         Commit 2 files
```

- **Top line:** branch, what it goes into, commits to push or pull, and the pull request once there is one.
- **Sources:** the whole branch, uncommitted, since the thread began, the last turn. Enter on a commit shows only that one.
  It opens on *Branch* in a worktree, and on *Thread* in a shared folder, where other people's edits are mixed in.
- **Files, then the diff** of the one you are on. Ticked files go into the commit.
- **Bottom line:** the one next step, or why there is none. No key reminders: `Ctrl+X` lists the panel's keys while it has focus.

**Focus:** opening it moves the keys there. Esc gives them back to the prompt and leaves it open. `Ctrl+X G` focuses it, or closes it if it has
focus. The mouse works throughout.

| Key | Does |
|---|---|
| ↑ ↓, Enter | Go to a file, open or close it |
| Space | Tick it for the commit |
| Tab | Quote the line into the prompt, as now |
| ← → | Next source |
| f | Full width and back |
| g | Do the next step |
| c, p, m, r | Commit, push, merge, pull request |

**Width:** 40% of the screen, from 44 to 90 columns. Below 100 columns it takes the conversation's place, and side by side starts at 100.

## Stages

Each can be merged and used by itself.

### 2. Commit and push
- Commits the ticked files whole, runs your hooks and leaves anything you staged yourself alone (`git commit --only`).
- The message is written in the prompt box. One key drafts it with the thread's harness, in a session of its own so that the
  conversation doesn't see it.
- Refuses when the branch or the files changed since you looked, or when an agent is at work in that folder.
- Push sets the upstream the first time. It never forces. Behind means pull first, fast-forward only.

*Done when* failing at each step in turn loses nothing and trying again works, and a failing hook shows its output.

### 3. Worktrees from the terminal workspace
- A new thread chooses *here* or *new worktree*, as it chooses a machine. The branch is named after the title.
- Remembers its base in `branch.NAME.gh-merge-base`, which `gh` and T3 read too.
- Can **copy** uncommitted work along, using the snapshots viz already takes. Your folder stays as it is.
- Runs a setup command, such as `direnv allow`. It is set in viz's own config, never read from the repository, since it would run whatever a
  clone contains.

*Done when* a thread started with half-finished work sees it, on this machine and on another.

### 4. Merge and clean up
- Tries the merge first without touching a file (`git merge-tree`). On a conflict nothing changes: the panel lists the files and
  offers to have the agent merge the base into its branch.
- **Squashes to one commit** by default, like your history, or keeps the commits.
- Refuses if the folder with the base branch has edits in the way.
- Then offers to remove the worktree, and the branch if all of it was merged. Deleting a thread offers the same. A worktree with
  uncommitted or unmerged work, or another thread in it, stays unless you say so.

*Done when* no order of crashes, edits and failures loses a commit or an edit, verified by an E2E fault-injection sweep.

### 5. Pull requests
Create one through `gh`, with a drafted title and text you can edit. Its number, state and checks show in the panel and the sidebar. GitHub only.

### After that
Moving a thread to another machine is stages 2 to 4 with a Git bundle in between. Perhaps: discarding a file, committing single hunks,
switching branches, and waking an agent when a check fails.

## How it is built

- **Everything goes through the daemon** and names a thread, so `relay` makes the panel work for other machines without more code.
- **New requests** beside `Look` and `Checkout`: `Commit`, `Push`, `Land`, `Clear`, `Propose`. Agents get the same as `viz commit`, `viz push`
  and `viz land`.
- **`viz.git.Git` grows by what viz wants**: `commit`, `push`, `land`, `clear`, in both `Git.Memory` and the real layer, and tested end to end
  in both. A separate `Forge` service has `gh` and a memory layer.
- **The next step stays a pure function** of the checkout, `viz.git.next`. The panel and `viz checkout` show it, and the daemon refuses by it, so
  they can't disagree.
- **What you looked at travels with the act**: `Seen { head, tree }`, which every `Checkout` already has, and the daemon compares it.
- **Acting is remembered** in the database before it starts, as with undo, so a crash halfway is finished or taken back.
- **No polling.** It looks again after an act too, and on a key press if what it shows is over five seconds old. It fetches when it opens,
  once a minute at most.
