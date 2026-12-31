# Evidence for the viz rebuild

These measurements, examples and failure traces support the [execution plan](plan.md).
They describe revision `e1958be6ee9e946d71cdd6c2e17995bf632a26e6`. Paths and commands in this note refer
to that snapshot. They stay useful after the old clients are removed. Recover any source file with
`git show e1958be:path/to/file`. Keep experiments isolated from user state.

## Build boundaries tested in Blood

I built a minimal scratch workspace using Blood 0.0.27 with a root package reading `app/` and three
sibling packages for the client, server and shared values. All three used `caps: []`. Each side depended only
on the shared package. The root assembled them. Checking all packages, running a focused client test and
building the root executable passed. Adding a client call to `viz.server.start` without a dependency made
`blood check viz.client` fail with `undeclared_dep`. This verified the dependency shape. Package naming,
the application API, runtime, packaging and test selection remain design or implementation work.

## Test speed

### Where the speed ideas came from

- [Switchblade's test script](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/scripts/test.sh)
  accepts explicit targets, batches discovered files into one invocation and logs slow runs. It defaults to
  `.blood/store`, shared with [builds](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/scripts/build.sh)
  and symbol queries. Its five-second threshold classifies runs for logging.
- [Bloodshot's test runner](https://github.com/anomalyco/bloodshot/blob/8b502b41e47622e29ab34fc0bbe3236d66e910ef/scripts/lib/build.sh#L369-L438)
  accepts explicit targets or filters discovered paths with `--only`, then batches those files into one command.
  Its [environment setup](https://github.com/anomalyco/bloodshot/blob/8b502b41e47622e29ab34fc0bbe3236d66e910ef/scripts/lib/env.sh#L200-L207)
  relies on Blood's incremental workspace cache. Its standalone tools can have separate workspaces.
- **Viz experiments.** The numbers below come from running viz with the profiling flags exposed by
  `blood test --help`. Changing the store, extracting forms and timing actual fixture edits were local experiments.
  Neither project's ordinary test script separates focused and full test stores. Neither supplied a speedup factor.
  Viz already runs its default suite in one invocation. Compare explicit file selection with the existing
  `--all-reaching` selection by test identity and wall time before changing it.

### What I measured

Linux, 12 logical CPUs available, Blood 0.0.27 in `nix develop`. Wall time excludes entering the shell.
I used `BLOOD_NO_VERDICT_CACHE=1` and `BLOOD_TEST_PROFILE=1` so the tests ran while compiled objects could be reused.
These are samples from one machine. They do not measure the whole `just gate`.

| Current workload | Observed wall time | What matters |
| --- | ---: | --- |
| `blood test src/session/model_tests.blood`, repeat | 3.296 s | Seven tests reported 1–2 ms each. Zero newly compiled objects. |
| `blood test src/session/form_tests.blood`, three warm runs | 2.246 s median | One separate self-profile spent 910 ms in compiler staging, 588 ms checking and 7 ms running tests. |
| Same forms, same checkout, fresh dedicated `--db` with self-profiling | 2.448 s first, 0.437 / 0.439 s repeats | The check went from a miss to a hit. Store history deserves an experiment before a rewrite. |
| Same five form tests after changing a fixture label and its assertion in two scratch workspaces | 0.691 s vs 0.376 s median | Three alternating edits each, current package layout vs a separate dependency with `caps: []`. Both included the rest of viz. |
| `blood test src/stage/stories/scenes_tests.blood`, dev repeat | 18.627 s | The four tests reported about 8.4 s combined. The largest ran 36 scene jobs. |
| Release `--all-reaching viz acp discord systemd`, existing store | 62.416 s | 680 passed. Two real-process tests reported 8.036 s and 2.912 s. The scene matrix reported 1.388 s and a second coverage traversal 0.779 s. |
| Same release suite with a separate `--db` and `--self-profile` | 91.868 s first, 38.151 s repeat | 680 passed each time. On repeat, 28.898 s went to test execution, 4.288 s to emission and 2.729 s to linking. |

**Follow-up comparison.** I alternated the same five profiled form tests across three existing stores, with no
source edits. Each cell is wall time in seconds. The first column of timings includes the cost of switching work.

| Compiler store | First | Second | Third | Compiler check |
| --- | ---: | ---: | ---: | --- |
| Previously ran the full release suite | 5.971 | 0.440 | 0.444 | Miss, hit, hit |
| Used for focused tests and a Stage build | 0.570 | 0.428 | 0.429 | Three hits |
| Checkout default | 4.458 | 2.294 | 2.236 | Three misses |

**Recommendation** — Start with one reusable workspace store. Investigate why the default repeatedly missed
on unchanged input. Capture a minimal compiler reproduction if it persists. Both experimental stores were fast
once warm. Test a split only if switching between real edits, builds, previews and full runs repeatedly invalidates
useful work. Include first use, disk cost and total session wait. A new store per run discards the observed benefit.

The extracted forms package passed `blood check viz forms` in the scratch workspace. A tiny workspace containing
only the form files and `verify` reached 0.134 s warm. **Do not attribute the entire difference to packages.**
Even an unsplit scratch copy beat the main checkout. Compare identical edits, compiler stores and test selections.
The compiler's “stage” timing here is unrelated to the viz Stage executable.

To repeat the focused experiment in the dev shell, create the directory once and rerun the second line.

```sh
db=$(mktemp -d)
BLOOD_NO_VERDICT_CACHE=1 BLOOD_TEST_PROFILE=1 blood --db "$db" test src/session/form_tests.blood --self-profile --slowest 5
```

## How agents can locate a rule

**Give agents a short path from symptom to evidence.** Use the compiler for discovery, as in
[Switchblade's store commands](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/scripts/store.sh).
At the starting revision I checked these commands.

```sh
blood show --callers viz.session.client.heard_answer
blood test --list src/session/client/question.blood
blood test src/session/client/question_tests.blood
```

The first query found both client handlers. The second listed four local tests, including a desktop story, and
reported 272 omitted. Treat that list as discovery. A passing subset cannot establish that both clients are covered.

## Interaction tests

### What to borrow from Switchblade

Switchblade has [six replayable simulations](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/docs/SIMULATION.md).
Each starts with directed regressions, then defaults to 64 sequences of 48 weighted steps. In its
[actions test](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/src/simulation/simulation_actions_tests.blood)
the launcher gets synthetic input through its dispatcher. An independent inbox can deliver old or new results
while a menu is open. The test checks which item still owns the menu, whether input leaked through, whether
each visible row hits itself and whether picking allocated. It can probe a queued click after dismissal.

The [runner](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/src/simulation/simulation_tests.blood)
shrinks against the same failing property, resets on every attempt and prints a replay independent of future
generator changes. Its [headless controls](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/AGENTS.md)
expose layout, inspection and captures on synthetic data. Borrow that separation. Give viz readable typed actions
instead of single-character traces, and select sequence counts from measured cost and reach.

[Switchblade's design](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/docs/ARCHITECTURE.md)
combines a pinned upstream runtime and kit with local host integration, tokens, shared view primitives and custom
feature rendering. One geometry calculation feeds paint and hit testing. Its
[primitives](https://github.com/anomalyco/switchblade/blob/386b9d77bb9a0aa6b00a0306437fce731f0015a0/src/views/view_primitives.blood)
are the important unit of reuse. For viz, share **what a control means** and implement it in each renderer's native units.

## Prior preview

From the repository root in `nix develop` with `jq` installed, stop `scenes/questions.json` at
`01-choice`. The synthetic project asks “Where should the preview go?” Choose staging, type a title, try
multi-select and decline. Run the last line again with `tui` to compare. The preview lacks reply controls and feedback recording.

```sh
preview=$(mktemp -d)
jq '.steps |= .[:4]' scenes/questions.json > "$preview/question.json"
blood build viz.stage.main -o "$preview/stage"
"$preview/stage" test "$preview/question.json"
"$preview/stage" preview "$preview/question.json" --surface desktop
```

I verified the four-step input headlessly on both clients at the starting revision. The current preview can
invoke real host actions. Avoid opening links, launching terminals or pasting private data during this exercise.

## Reproduction

In a temporary copy of `e1958be` I added a test to `src/desktop/update_tests.blood` and ran it with
`blood test src/desktop/update_tests.blood -k "late reply"`. The sequence is useful as a client regression.

1. Present question A and choose an answer. Hold confirmation.
2. Present question B in the same thread and choose an answer. Two submissions have left the client.
3. Choose B again while it is pending. The count stays at two.
4. Confirm A. Choose B again with B still pending. The count should stay at two.

The last check reported three submissions. In a scratch control, clearing pending state only for the matching
thread and question made all five tests in the file pass. That isolates the cause in this sequence. It does
not establish whether a server accepts duplicate answers. The new client also needs a case where two attempts
target the same question and a delayed confirmation belongs to the earlier attempt.
