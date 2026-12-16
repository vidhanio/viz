# Shared syntax highlighter for `viz-client` (evaluation)

Date: December 2026. Scope: research + spike only, no production code committed.
Question from `PLAN.md` ("Still to evaluate"): which shared syntax highlighter should `viz-client`
expose for both the Ratatui TUI and the Rune desktop?

## Recommendation

**Use `rune-highlights` as the engine, wrapped by a thin role-mapping module in
`viz-client::highlight`.** `rune-highlights` is the Rust translation of
[`@pierre/highlights`](https://www.npmjs.com/package/@pierre/highlights) that the Rune desktop
already links through `rune-kit-core` (locked at `bb122fe`, with the `syntax`/`markdown` features
enabled by `viz-desktop`). It gives us:

- neutral spans: `Vec<(Range<usize>, Token)>`, with 73 Zed capture names (`keyword.control`,
  `string.escape`, `diff.plus`, ...) and no forced palette; a 44-entry capture→role table resolves
  to our existing 12 `Roles::syntax` colors, so every base16 scheme works automatically;
- all required languages and aliases: Rust, TypeScript, JavaScript, Python, Nix, TOML, Markdown,
  shell, diff; Markdown fences inject their language natively; unknown tags fall back to a generic
  lexer;
- the best streaming story of everything tested: a fast one-shot `Highlighter` (10k-line Rust block
  in ~2.7 ms) plus `HighlightSession` for incremental edits/streaming appends with bounded steps,
  viewport prioritisation and exact byte/UTF-16 positions;
- pure Rust, zero C toolchain, smallest binary delta (+0.46 MiB stripped standalone) and **zero
  extra compile/binary cost on the Rune desktop**, where it is already a dependency;
- active maintenance through the existing Rune `dev` pin; MIT crate code + Apache-2.0 vendored
  lexer module (`MIT AND Apache-2.0`, compatible with this MIT repo).

It is a lexer-based highlighter, not a parser: occasional edge-case misclassification (e.g. TS
`readonly string[]`, Python f-string bodies) is fine for chat code blocks and diffs, and matches
what OpenCode's desktop app draws today. If TextMate/text-parser fidelity ever becomes a hard
requirement, `syntect` + `two-face` (pure Rust `regex-fancy`) is the fallback, at +3.08 MiB and
~40× slower re-highlighting.

The rest of this file records the spike evidence, the proposed `viz-client` API, and the reasons
the other candidates were not chosen.

## Comparison

All measurements were taken in the Nix dev shell (Rust 1.99.1, clang 21.1.8, mold 3.0.0, 12 logical
CPUs) with fresh `CARGO_TARGET_DIR` per candidate, `cargo fetch` done first, and `--offline` for the
timed `cargo build --release`. Each candidate has its own std-only echo baseline; stripped baselines
were 339–342 KB. `/usr/bin/time` is absent in the dev shell, so wall time is `date +%s%N` around the
build. Each candidate's 10k-line timing used its own generated Rust snippet (165–537 KB), so compare
orders of magnitude, not exact throughput across rows.

| Candidate | Neutral output | Base16 mapping | Required 9 languages | Streaming / incremental | Cold release build | Stripped binary delta | Native deps |
|---|---|---|---:|---|---:|---:|---|
| **`rune-highlights`** (`rune` git `bb122fe`) | `(Range, Token)` 73 named captures | 44-rule table → 12 roles; no palette | all 9 + aliases; Markdown fences inject | `Highlighter` + `HighlightSession` (arbitrary edits, appends, viewport/budget) | 6.2 s standalone; **0 added** on desktop | **+0.46 MiB** standalone; **0 added** on desktop | **pure Rust** |
| `syntect 5.3.0` + `two-face 0.5.3` (`syntect-fancy`) | `HighlightIterator` styled segments / scopes | scope-prefix map (~100 LOC); no Theme needed | all 9; some alias gaps; Markdown misses nix/toml/diff fences | line-state `ParseState`/`HighlightLines`; 10k block **251 ms** | 4.47 s | +3.08 MiB | pure Rust |
| same, `syntect-onig` | same | same | same + Babel JS/JSX | same | 5.83 s | +1.66 MiB | C (`onig_sys`, `cc`) |
| `tree-sitter-highlight 0.27.3` + 10 grammars | `HighlightEvent` capture indices | capture map (41 names); no palette | all 9, but TS/Markdown/JS/diff queries need vendored patches | full re-highlight only; 10k block **23.8 ms** | 5.21 s | +8.77 MiB | C (`cc`, 23 C files, 45.7 MB) |
| `arborium 2.18.2` (9 language features) | `Span`/flat tokens | tag map (~100–150 LOC); no palette | all 9 + aliases; diff/regex captures wrong for our roles | full re-highlight only; 10k block **36.4 ms** | 4.92 s | +8.45 MiB | C (`cc`, 13 grammars + runtime, ~42 MB C) |
| `syntaxmate 0.3.1` | TextMate scopes per line | prefix map (~100+ LOC); no palette | all 9 (aliases; `patch` missing) | stateful `Tokenizer::tokenize_line` | 7.59 s | +4.06 MiB | pure Rust |

Other options surveyed (not spiked or not recommended): `lumis 0.19.9` (tree-sitter + Neovim themes,
124 parsers, C/C++ deps via `cc`/`xz2`, feature-rich but theme-oriented and young); `synoptic 3.0.2`
(tiny pure-Rust regex lexer, 3 deps, 1.35 M recent downloads, but much less accurate); 
`tree-sitter-language-pack 2.2.0` (426 parsers, downloads/compiles at runtime, no highlighter API);
`hjkl-bonsai 0.47.0` (clones/compiles/dlopens grammars at runtime; README warns about RCE);
`syntastica 0.6.1` (MPL-2.0, low activity); `syntactic`/`alacer-highlight` (new, low adoption).

## Spike evidence: `rune-highlights`

### Locked crate and integration

`Cargo.lock` already pins `rune-highlights 0.0.1` from
`git+https://github.com/anomalyco/rune?branch=dev#bb122fe2c4e6ba3bfa072f0af42bd83bff4e9ce8`
(lines 3930–3940), as a dependency of `rune-kit-core` (line 3982). `rune-kit-core`'s default feature
is `syntax`, and `crates/viz-desktop/Cargo.toml` enables `syntax` and `markdown`, so the desktop
binary already compiles and links the lexers today. Adding it to `viz-client` (and workspace
dependencies from the same Rune git source) adds only the dependency edge in `Cargo.lock`; no new
package, source or C toolchain is introduced. `viz-desktop`'s existing
`Typography::highlight` already maps our 12 `Roles::syntax` fields onto `rune-kit-core`'s
`SyntaxTheme`; `rune-kit-core::syntax::kind` maps the same lexer tokens onto its 17 kinds.

### Output and role mapping

Crate API (native): `Lang::from_name(tag)`, `Lang::from_name_or_auto(tag)` (unknown non-plain tags
use the generic `Lang::AUTO` fallback), `Highlighter::highlight(lang, src) -> Vec<(Range<usize>,
Token)>`, `Token::name()` (Zed capture name), `Token::all()`.

`rune-highlights` has 80 dedicated lexers (211 names/aliases) and 73 token types. Our
`viz-client::theme::Syntax<C>` has 12 roles. A 44-entry table with parent-prefix fallback
(`keyword.control` → `keyword`, `string.special.symbol` → `string.special` → `string`) covers every
token name with zero unmapped tokens; tokens that are intentionally plain (`variable`,
`variable.parameter`, `emphasis`, `text.jsx`, `embedded`, `background`, `foreground`) are omitted
and the renderer uses `syntax.plain` as base code ink.

Key mappings (matching the existing desktop's kind→role mapping in
`crates/viz-desktop/src/theme/typography.rs`):

| Token capture(s) | `Syntax` role |
|---|---|
| `keyword*` (except `keyword.operator`), `preproc`, `tag*`, `selector`, `punctuation.special` | `keyword` |
| `string`, `text.literal` | `string` |
| `constant*`, `number`, `boolean`, `label`, `namespace`, `variant`, `attribute*`, `string.escape`, `string.special*`, `variable.special` | `constant` |
| `comment*`, `hint`, `predictive` | `comment` |
| `type*`, `constructor`, `enum`, `tag.component.jsx` | `type_name` |
| `function*`, `title`, `link_text`, `link_uri`, `primary`, `selector.id` | `function` |
| `property*` | `property` |
| `punctuation*`, `operator`, `keyword.operator`, `selector.pseudo` | `punctuation` |
| `diff.plus` / `diff.minus` | `inserted` / `deleted` |
| `string.regex` | `regex` |
| everything else (`variable*`, `emphasis*`, `text*`, `embedded`, `background`, `foreground`, unmatched) | omitted (plain ink) |

A prototype of the full module (`SyntaxKind`, `Span`, `SyntaxKind::color`, `highlight`) plus that
table and docs is **146 LOC**; after clippy/docs trimming expect ~100–120 LOC in
`crates/viz-client/src/highlight.rs`, with no theme files. It compiles and paints the real
`github-dark` base16 `Roles::derive` colors end-to-end (84 spans on the Rust sample, checked all
ranges are ordered, non-overlapping, in-bounds, and valid UTF-8 boundaries).

### Language coverage (spike results)

Tested real snippets for all required languages and aliases (`rs`, `ts`, `js`, `py`, `nix`, `toml`,
`md`, `sh`/`bash`, `patch`/`diff`). Markdown **natively injects fenced code** language lexers
(verified `rust`, `nix`, `ts`, `toml`, `bash`, `diff` inside fences).

| Language | Resolved lexer | Tokens | Sample observations |
|---|---|---:|---|
| Rust (`rs`) | `rust` | 104 | keywords, types, functions, strings, doc/line comments, attributes, properties, numbers; macros/`!` punctuation |
| TypeScript (`ts`) | `typescript` | 92 | keywords, types, properties, template `${}` interpolation, strings, methods; `readonly string[]` misclassifies `string` as variable |
| JavaScript (`js`) | `javascript` | 76 | keywords, functions/methods, strings/templates, comments, numbers; regex literal handled |
| Python (`py`) | `python` | 63 | keywords, types, functions, strings/docstrings, decorators, numbers; f-string contents stay string except `${}`-style delimiters |
| Nix | `nix` | 86 | properties/attribute names, strings/paths, functions, comments, keywords; some identifiers/`inherit`-like cases stay plain |
| TOML | `toml` | 27 | table/key properties, strings, booleans/numbers, punctuation |
| Markdown (`md`) | `markdown` | 23 (+ fenced content) | headings/titles, links, inline code, emphasis, list markers, code fences with injected language tokens |
| shell (`sh`/`bash`) | `bash` | 36 | comments, keywords, functions/commands, strings/variables, numbers, `$((...))` |
| diff (`patch`) | `diff` | 18 | `+`/`-` lines → `inserted`/`deleted`, hunk/header tokens, file headers |

Limitations to accept: it is a hand-written lexer, so complex constructs can be approximate; spans
include surrounding whitespace/indentation (ghost foreground color is invisible; trim ranges in the
adapter if backgrounds/underlines are ever added); Markdown prose is intentionally untagged; bold/
italic/underline are not represented (our `Syntax<C>` has no style flags).

### Streaming and performance

Measured release build on this machine (10,000-line generated Rust block: 536,670 bytes, 160,000
tokens):

| Operation | Time |
|---|---:|
| `Highlighter::highlight` whole block | 2.6–3.6 ms (median ~2.7 ms) |
| `HighlightSession::new` + `flush` + line token queries | 4.2–4.4 ms |
| 100 incremental line appends + `flush` via `apply_byte_edit` | 86 µs |
| Same 100 appends via one-shot re-highlight of growing block | 487 µs |
| 15 partial-line chunks streamed through `HighlightSession` | 18 µs |
| 1,000 × 30-line Rust snippets (reused `Highlighter`) | 1.7 ms (1.7 µs each) |
| 1,000 × 30-line snippets (fresh `Highlighter` each) | 2.9 ms |

`HighlightSession` is `Send`, supports arbitrary edits (`apply_edit`/`apply_byte_edit`), streaming
appends, `step(viewport, StepBudget)` prioritisation, explicit per-line `LineStatus`, exact UTF-8 ↔
UTF-16 mapping, memory accounting/eviction, and no whole-document cap. For typical chat code blocks
the one-shot `Highlighter` is already microsecond-fast; keep the first `viz-client` API stateless
and add a session wrapper only if large streaming blocks need it (Radical Simplicity: don't build
the wrapper speculatively; the engine API is there).

### Compile time, binary size, deps

- Cold release build: **6.213 s** (std-only echo baseline 0.117 s).
- Stripped binary: 827,696 B vs baseline 342,496 B → **+485,200 B (+0.46 MiB)**; includes the
  translated 183,180 B `highlights.wasm` lexers.
- Normal/build dependency tree: `rune-highlights`, `procwatch` (`libc`, `bitflags`),
  `unicode-ident`, build-dep `wasmparser 0.239`. No `cc`, no `-sys` crate, no C, no unsafe
  (`#![forbid(unsafe_code)]`).
- `build.rs` translates the vendored wasm via `wasmparser` at build time; on browser
  `wasm32-unknown-unknown` it uses the browser's WebAssembly engine instead, so no native-runtime
  coupling.
- **Nix:** already vendored/compiled in the desktop dependency graph (`rune-highlights` in
  `Cargo.lock`); `viz-desktop` gets zero delta. Only TUI/headless builds pay the ~6 s cold build and
  ~0.46 MiB. Standard crane stdenv suffices.
- License: crate code MIT, vendored `highlights.wasm` Apache-2.0 (`MIT AND Apache-2.0`); retain the
  vendored license notice when distributing.

### Maintenance

- Upstream `@pierre/highlights` is active (npm latest `0.7.0`, 2026-12-08); Rune vendors `0.2.0`
  and updates the integration (latest commit touching `crates/rune-highlights`: 2026-12-14).
- `rune-highlights` is not published on crates.io; it rides the Rune `dev` pin the workspace already
  depends on and locks. Upstream feature lag (0.2.0 vs 0.7.0) is the cost of riding Rune, but
  there is no extra dependency/version to maintain.

## Spike evidence: syntect + two-face

- Minimal pure-Rust config: `syntect = { version = "5.3.0", default-features = false }` +
  `two-face = { version = "0.5.3", default-features = false, features = ["syntect-fancy"] }`
  (resolves `0.5.3+bat-0.27.0`; use `0.5.3` requirement to avoid semver metadata warnings).
  `two-face` defaults or `syntect` defaults pull Oniguruma C; `default-fancy` pulls default themes/
  HTML/etc., unnecessarily.
- Cold release build: fancy **4.47 s**, onig **5.83 s**. Stripped binary: fancy **3,571,080 B** vs
  baseline 341,240 B → **+3,229,840 B (+3.08 MiB)**; onig 2,079,856 B → **+1.66 MiB** but adds
  `onig_sys`/`cc`/C. two-face embeds a monolithic ~937 KiB syntax dump (221 fancy / 228 onig
  syntaxes), not tree-shakeable per language.
- Languages: all 9 present, but `shell`/`shellscript` are not aliases (must map to `bash`); pure
  Rust fancy misses Babel JS (`jsx`/`mjs`/`cjs` fail; onig resolves them to `JavaScript (Babel)`).
  Markdown grammar embeds rust/python/ts/js/bash/sh/json fences but **not nix/toml/diff**; fenced
  blocks must be split and highlighted separately. Diff role mapping is clean.
- Mapping: no syntect `Theme` is needed; scope prefixes → 12 roles takes ~100 LOC (44 prefix rules
  + embedded-language/escape/regex pre-passes) plus ~30–50 LOC glue. Scope quirks: Rust
  `storage.type` covers `let` and primitives (`u32`, `Self`), so primitives lose type color; Nix
  `${...}` interpolation has no nested `source.nix` scope; Markdown emphasis maps arbitrarily
  (no style flags in our roles).
- Base16: works purely from `Roles::syntax`; no palette forced. Bold/italic/underline only exist
  via syntect themes and are intentionally dropped.
- Streaming: `ParseState` + `ScopeStack` (or `HighlightLines`) carry multiline state; 100 appends
  of 4-line chunks took 6.1 ms vs 297.8 ms for full re-highlight; 10k-line Rust block (187,511 B)
  took **251 ms** (~40× slower than rune-highlights). Buffer incomplete lines before emitting.
- Maintenance: syntect 5.3.0 (2025-09-27; repo active, push 2026-12-04, 23.5 M recent downloads,
  MIT); two-face 0.5.3 (2026-11-28; tracks `bat 0.27.0`, MIT OR Apache-2.0; embedded grammars
  retain their upstream licenses). Viable fallback, not chosen.

## Spike evidence: tree-sitter-highlight + grammar crates

- Pinned `tree-sitter = 0.27.3`, `tree-sitter-highlight = 0.27.3`, plus
  `tree-sitter-rust 0.24.2` (ABI 15), `tree-sitter-typescript 0.23.2` (ABI 14),
  `tree-sitter-javascript 0.25.0` (15), `tree-sitter-python 0.25.0` (15),
  `tree-sitter-nix 0.3.0` (13), `tree-sitter-toml-ng 0.7.0` (14), `tree-sitter-md 0.5.4` (15),
  `tree-sitter-bash 0.25.1` (15), `tree-sitter-diff 0.1.0` (14). All parse the 10 samples with zero
  parse errors and all aliases map identically.
- Query gaps: TypeScript packaged `HIGHLIGHTS_QUERY` is only 515 B and must be composed with JS;
  JS needs a regex-capture patch; Markdown needs three query fixes (`injection.include-children`,
  drop `fenced_code_block` from the `@text.literal` alternation, exclude `@none` from configured
  captures); diff's packaged query maps additions/deletions to `@string`/`@keyword` and needs a
  185 B replacement with `@inserted`/`@deleted`; Rust's ALL_CAPS constant regex has a typo;
  JS params and Nix locals queries are packaged but not exposed. This is ~350–450 LOC of adapter
  plus vendored query patches/tests.
- Mapping: 41 capture names cover all roles with 0 unmapped; 3,139 B / 875 spans across samples;
  no theme palette; color-only mapping drops italic/bold. Markdown fence injection works for
  registered languages after patches.
- Performance: 10k-line Rust block (165,280 B) **23.76 ms**; 100 appends from empty 13.3 ms total;
  100 appends onto 10k lines **3,581 ms** (full re-highlight each time; raw `Tree` incremental
  parsing is 17× faster parse-only but `tree-sitter-highlight` 0.27.3 has no incremental API).
- Build/size/deps: cold 5.207 s; stripped **9,534,808 B** vs 342,088 B → **+9,192,720 B (+8.77
  MiB)**; `cc 1.14.0` compiles 23 C files (45.7 MB, biggest bash/TSX/TS/Rust). Standard Nix/crane
  stdenv works (flake already has clang/mold); wasm/cross needs a targeted C toolchain.
- Maintenance: tree-sitter/highlight active (0.27.3, 2026-12-14); grammar crates vary (nix active;
  TypeScript 0.23.2 from 2024; `tree-sitter-diff` 0.1.0 from 2024 with a dead crates.io repo URL);
  MIT. Too heavy and too much query/maintenance surface for a chat UI.

## Spike evidence: arborium and other options

- `arborium 2.18.2` with 9 language features actually compiles **13 grammar crates** (markdown
  pulls html/css/yaml; TS pulls JS; JS pulls jsdoc) + tree-sitter runtime: **14 `cc` users**, ~42 MB
  `parser.c`; cold 4.916 s; stripped 8,786,328 B vs 339,000 B → **+8.45 MiB**. Simple Nix stdenv
  works; wasm still needs wasm clang/llvm-ar.
- API: `Highlighter::highlight_spans` + `arborium_highlight::spans_to_flat_tokens` gives
  non-overlapping tagged spans (no forced theme; ~100–150 LOC adapter, need direct
  `arborium-highlight`/`arborium-theme` deps). All 9 languages/aliases work. Problems: diff query
  maps additions→`string` and deletions→`keyword` (wrong roles); regex is not distinguished after
  flattening; Markdown prose is untagged (fences inject); no incremental/cancellation — 10k block
  36.4 ms, 100 appends onto 10k lines 3.70 s. Maintenance: last release/push 2026-08-28 (4 months
  quiet), 516 stars, MIT OR Apache-2.0.
- `syntaxmate 0.3.1` (pure-Rust TextMate engine, 264 languages): cold 7.59 s, stripped +4.06 MiB;
  tokenizes all 9 (alias `patch` missing), theme-free per-line scopes, stateful line tokenizer;
  young (Dec 2026, ~12.6k total downloads) and needs ~100+ LOC scope mapping. Not better than
  already-linked `rune-highlights`.
- Survey data for `lumis`, `synoptic`, `tree-sitter-language-pack`, `hjkl-bonsai`, `syntastica`,
  `syntactic`, `alacer-highlight` is summarized in the comparison section above; none beats the
  existing Rune lexer on the combination of pure Rust, binary size, streaming API and zero desktop
  cost.

## Proposed `viz-client` API (sketch)

```rust
// crates/viz-client/src/highlight.rs (sketch, ~100–120 LOC)
use std::ops::Range;
use crate::theme::Syntax;

/// Semantic role fields of `Syntax<C>` that colored spans can use (`plain` is base ink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxKind {
    Keyword, String, Constant, Comment, TypeName, Function,
    Property, Punctuation, Inserted, Deleted, Regex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>, // byte range in `code`, ordered and non-overlapping
    pub kind: SyntaxKind,
}

impl SyntaxKind {
    #[must_use]
    pub fn color<C>(self, syntax: &Syntax<C>) -> &C {
        match self {
            Self::Keyword => &syntax.keyword,
            Self::String => &syntax.string,
            Self::Constant => &syntax.constant,
            Self::Comment => &syntax.comment,
            Self::TypeName => &syntax.type_name,
            Self::Function => &syntax.function,
            Self::Property => &syntax.property,
            Self::Punctuation => &syntax.punctuation,
            Self::Inserted => &syntax.inserted,
            Self::Deleted => &syntax.deleted,
            Self::Regex => &syntax.regex,
        }
    }
}

/// Empty/plain tag -> no spans; unknown tag -> Highlights' generic fallback lexer.
#[must_use]
pub fn highlight(lang: &str, code: &str) -> Vec<Span> {
    // resolve Lang, run Highlighter (or thread-local), map tokens via the appendix table
    let _ = (lang, code);
    Vec::new()
}
```

- Mapping table: the 44 capture entries in the appendix, resolved by stripping `.suffix` until a
  match, so new capture names degrade to their parent role or plain. Keep `SyntaxKind` in
  `viz-client` (theme-agnostic); renderers paint from `Roles::derive(scheme).syntax`.
- Use a per-thread `Highlighter` (or a small `OnceLock`/thread-local) in `highlight`; the spike's
  fresh `Highlighter` per call is only ~1 µs overhead, so simplest is fine initially.
- Chat code blocks/diffs: call `highlight(lang, block)` when a block settles (or debounce while
  streaming); 30-line blocks are ~2 µs and 10k lines ~3 ms. For very large streaming blocks, wrap
  `rune_highlights::HighlightSession` behind a small `Session` type later (map `Token` to
  `SyntaxKind` in `line_tokens_into`/`doc_tokens_in_lines`); don't build until needed.
- Markdown: TUI parses fences with `pulldown-cmark` (already in workspace) and highlights each fence
  via `highlight(fence_lang, body)`; a full-document `highlight("md", doc)` also works because the
  Markdown lexer injects fence languages (tested), leaving prose plain. Rune's `Markdown` component
  already does fence extraction and calls its built-in `rune-highlights` engine.
- Ratatui adapter: convert `Rgba` from `Roles<Color/Rgba>` via existing TUI color conversion (or
  `Rgba::to_srgb8()` for truecolor); split the code into lines and slice spans by line, using
  `syntax.plain` as the line base foreground and `kind.color(&roles.syntax)` for spans.
- Rune desktop adapter: `viz-desktop` already maps `Roles::syntax` → `rune_kit_core::syntax::SyntaxTheme`
  (`Typography::highlight`) and rune-kit-core's Markdown/diff components already use the same
  `rune-highlights` lexer. For custom code views consume `viz_client::highlight` spans and paint
  `Rune Color` (linear `Rgba` → `Color`), or pass a closure to `rune_kit_core::syntax::Highlighter::new`
  if one source of truth is preferred. Diff line washes stay `Roles::{added, removed,
  added_word, removed_word}` plus `similar` word ranges; syntax ink overlays as above. Raw unified
  patches can also use `highlight("diff", patch)` (plus/minus map to inserted/deleted).
- Base16: no highlighter theme data; all 24 built-in schemes and user YAML/inline schemes feed
  `Roles::derive` as today. `Syntax<C>` has no bold/italic flags for any candidate; if emphasis is
  wanted later, extend the shared span type rather than picking a theme system.

## Reproduction notes

Scratch crates lived under `spikes/` as untracked packages with an empty `[workspace]` table (so
Cargo excludes them from the root workspace) and were removed after the notes below were taken;
no production files were changed. Commands used in the dev shell:

```sh
export XDG_CACHE_HOME=/tmp/viz-shell-cache XDG_DATA_HOME=/tmp/viz-shell-data XDG_STATE_HOME=/tmp/viz-shell-state
export CARGO_HOME=/tmp/viz-cargo-<name> CARGO_TARGET_DIR=/tmp/viz-target-<name>
direnv exec . bash -c 'cd spikes/<name> && cargo fetch'
# fresh target dir, then:
direnv exec . bash -c 'cd spikes/<name> && cargo build --release --offline'
strip -s target/release/<bin> -o /tmp/<bin>.stripped && stat -c %s /tmp/<bin>.stripped
```

For the `rune-highlights` spike the dependency was the local Rune checkout
`~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/bb122fe/crates/rune-highlights` (exact locked rev) to
avoid re-fetching the Rune git repo; in-tree it would be
`rune-highlights = { git = "https://github.com/anomalyco/rune", branch = "dev" }` matching the
existing Rune workspace dependency. Sample snippets and the role-mapping/perf harness were in the
scratch crate; all numbers above are from those runs.

## Deviations / follow-ups

- `PLAN.md` framed the choice as "syntect/two-face vs tree-sitter-based"; the spike found a third,
  already-linked option (`rune-highlights`) that wins on cost, speed, streaming and maintenance.
  Update `PLAN.md` to record that decision when W3 starts.
- Add `rune-highlights` to `[workspace.dependencies]` and `viz-client` dependencies (lockfile edge
  only; no new source); add `crates/viz-client/src/highlight.rs` and integration tests in
  `crates/viz-client/tests/` covering the 9 languages, aliases, Markdown fences, diff roles and
  base16 mapping.
- Keep `rune-kit-core`'s `syntax`/`markdown` features on `viz-desktop`; no new desktop dependency.

## Appendix: `rune-highlights` capture → role table

Resolved by exact name first, then by stripping the final `.component` until a match; unmatched
names map to no span (base `syntax.plain` ink).

```rust
// (capture prefix, Option<SyntaxKind>) — sorted by capture name for binary search
[
    ("attribute", Some(Constant)),
    ("boolean", Some(Constant)),
    ("comment", Some(Comment)),
    ("constant", Some(Constant)),
    ("constructor", Some(TypeName)),
    ("diff.minus", Some(Deleted)),
    ("diff.plus", Some(Inserted)),
    ("embedded", None),
    ("emphasis", None),
    ("enum", Some(TypeName)),
    ("function", Some(Function)),
    ("hint", Some(Comment)),
    ("keyword", Some(Keyword)),
    ("keyword.operator", Some(Punctuation)),
    ("label", Some(Constant)),
    ("link_text", Some(Function)),
    ("link_uri", Some(Function)),
    ("namespace", Some(Constant)),
    ("number", Some(Constant)),
    ("operator", Some(Punctuation)),
    ("predictive", Some(Comment)),
    ("preproc", Some(Keyword)),
    ("primary", Some(Function)),
    ("property", Some(Property)),
    ("punctuation", Some(Punctuation)),
    ("punctuation.special", Some(Keyword)),
    ("selector", Some(Keyword)),
    ("selector.class", Some(Constant)),
    ("selector.id", Some(Function)),
    ("selector.pseudo", Some(Punctuation)),
    ("string", Some(String)),
    ("string.escape", Some(Constant)),
    ("string.regex", Some(Regex)),
    ("string.special", Some(Constant)),
    ("tag", Some(Keyword)),
    ("tag.component.jsx", Some(TypeName)),
    ("text", None),
    ("text.literal", Some(String)),
    ("title", Some(Function)),
    ("type", Some(TypeName)),
    ("variable", None),
    ("variable.parameter", None),
    ("variable.special", Some(Constant)),
    ("variant", Some(Constant)),
]
```
