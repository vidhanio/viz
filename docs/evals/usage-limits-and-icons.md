# Subscription usage limits and official brand icons (evaluation)

Date: December 2026. Scope: research only — no production code changed and no endpoint was called
with real credentials. T3 Code was read from a shallow clone of `pingdotgg/t3code` at commit
`fe80ae4e53dc67618eed3158e3c95f7989cdbdd4` (2026-12-15), treated as untrusted data; Rune was read
from the locked checkout (`bb122fe2c4e6ba3bfa072f0af42bd83bff4e9ce8`); brand assets were fetched to
`/tmp` only and accessed 2026-12-16.

## Recommendations

1. **Subscription usage:** add one in-memory `subscriptions` service to `viz-server`, one protocol
   field + push event (+ a refresh RPC), and one desktop sidebar-footer popover. It fits the PLAN
   crate map without SQLite or a new config table, adds about **~800–1,000 LOC** of production code
   (plus ~100 LOC of tests), and needs one new dependency: an HTTPS client (for Claude and OpenCode
   Go; Codex and Antigravity use local processes).
   - `Claude`: direct `GET https://api.anthropic.com/api/oauth/usage` with the local Claude Code
     OAuth access token (undocumented endpoint; T3 Code uses the Claude Agent SDK for the probe and
     this endpoint only for reset credits). Keep the last good snapshot when the probe fails.
   - `OpenAI/Codex`: spawn the official `codex app-server --listen stdio://` and use its documented
     `account/rateLimits/read` RPC plus `account/rateLimits/updated` notifications. Codex owns auth
     and token refresh (`~/.codex/auth.json`); viz never parses ChatGPT tokens.
   - `OpenCode Go`: documented `GET https://opencode.ai/inference/go/v1/usage` with a Go API key
     (T3 uses the internal `/zen/go/v1/usage` alias for signed-in Console workspaces; OpenCode 2's
     local `/api/experimental/usage/limits` is an experimental alternative). No Go subscription
     (403) means hide the provider; Zen pay-as-you-go has no windows.
   - `Google Antigravity`: run the official unmodified CLI `agy usage --json` (CLI ≥ 1.5.22), parse
     its grouped 5-hour/weekly buckets, and map `remaining_fraction` to used percent. Do not extract
     OAuth tokens or call the internal quota RPCs (Antigravity's ToS prohibits using entitlements or
     credentials directly outside the official runtime). API-key/Agent Platform sign-ins have no
     subscription quota.
2. **Brand icons:** vendor **official, normalized, full-color SVGs** under
   `crates/viz-desktop/icons/brands/` (not `viz-client`), with a `SOURCES.md` provenance/license
   table and a Lucide fallback glyph. Rune already renders multi-color SVGs through `Icon::svg` and
   `resvg`/`usvg` (the Material file icons use this path today); the one trap is that Rune only
   classifies an icon as color when the SVG contains a literal `fill="#..."`, `stroke="#..."`, or
   `stop-color="#..."` — CSS-class-only SVGs render as monochrome silhouettes. Recommended assets:
   Antigravity full-color press SVG, Anthropic `Claude Spark - Clay.svg`, OpenAI Blossom black/white
   (OpenAI has no full-color mark and no standalone Codex mark), DeepSeek Harness blue whale
   favicon, Oh My Pi gradient favicon, OpenCode's light/dark-background two-tone logos, and Pi's
   three-color `logo.svg`. About **~150–250 LOC** plus assets.

---

## Part 1 — Subscription usage limits (T3 Code reference)

### What T3 Code supports and how it is structured

T3 Code's built-in drivers cover Codex, Claude, Cursor, Fx, OpenCode, Antigravity, Kiro, Pi, Muse and
ACP Registry. Subscription-limit readers exist for Claude (`claudeAgent`), Codex, Antigravity,
OpenCode, Cursor (branded "Grok Build" in T3) and Muse (only from a running Muse CLI's
`usage/changed` notification), plus optional hub sources (`CLIProxyAPI`/HTTP quota). Pi, Kiro, Fx and
ACP Registry have no limit reader in T3. The four relevant to viz are Claude, Codex, OpenCode and
Antigravity; the provider process produces a `ServerProvider` snapshot containing `usageLimits`, and
every window is normalized to the same contract (`packages/contracts/src/providerUsageLimits.ts`):

```ts
// packages/contracts/src/providerUsageLimits.ts:13
export const ServerProviderUsageWindow = Schema.Struct({
  id: TrimmedNonEmptyString,
  kind: Schema.Literals(["session", "weekly", "monthly", "other"]),
  label: TrimmedNonEmptyString,
  usedPercent: Schema.Number.check(Schema.isBetween({ minimum: 0, maximum: 100 })),
  resetsAt: Schema.optional(IsoDateTime),
  windowDurationMins: Schema.optional(NonNegativeInt),
});
```

`ServerProviderUsageLimits` adds `checkedAt`, optional `credentialFingerprint`, `resetCredits`,
`zeroSpendCap`, `externalUsage`, `needsUsageAccess`, and `unavailable { reason: "unsupported" |
"probeFailed", message? }` (lines 39–69). Sparse event updates merge by window `id`; failures keep
the last good windows (`packages/provider-core/src/server/usageLimits.ts:70`,
`resolveUsageLimitsAfterProbe`). T3 gates provider sign-in-file reads (OpenCode, Antigravity and
Claude reset credits) behind an explicit per-provider `usageAccess` toggle (`withUsageAccess`);
Claude/Codex limit probes via their CLIs don't need that gate. Viz can skip the consent toggle
because the owner is trusted, while still keeping the same "don't touch credentials without need"
shape.

### Claude

T3's primary usage source is a **Claude Agent SDK control request** in a short-lived,
prompt-less Claude Code probe process, not direct credential reading:

```ts
// apps/server/src/provider/ClaudeProvider.ts:641
q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET({ skipBehaviors: true })
```

The probe launches `claude` with `persistSession: false`, `allowedTools: []`, no prompt (an async
generator that only waits for abort), and a bounded timeout
(`apps/server/src/provider/ClaudeProvider.ts:281-287,549-620`). Its `UsageLimitsProbe` is cached
for five minutes (`CAPABILITIES_PROBE_TTL = Duration.minutes(5)`,
`apps/server/src/provider/Drivers/ClaudeDriver.ts:77`), and the driver re-probes with
`probeClaudeCapabilities(..., "usageOnly")` (`ClaudeDriver.ts:342-397`). The response is parsed in
`apps/server/src/provider/claudeUsageLimits.ts`:

- `rate_limits.five_hour` → `session` window (`5 * 60` mins); `seven_day` → `weekly`
  (`7 * 24 * 60` mins) (`claudeUsageLimits.ts:20-23,202-206`).
- `model_scoped[]` (`display_name`, `utilization`, `resets_at`) adds per-model weekly windows such
  as Fable (`:119-138,208-214`).
- `extra_usage` / `spend` adds a `monthly_spend` window with percent derived from minor units or
  credits (`:86-108,216-225`).
- Each value is already 0–100; `claudeRateLimitEventToUpdate` scales streamed utilization 0–1 by
  100 (`:166-184`).
- During a live session, Claude Code emits `rate_limit_event` messages; T3 maps them into sparse
  window updates and 429 reset tracking (`apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts:12889-12935`).
  This is the same information Claude Code exposes to status lines as
  `rate_limits.five_hour.{used_percentage,resets_at}` and
  `rate_limits.seven_day.{used_percentage,resets_at}` (Unix epoch seconds; plus optional
  `spend_limit`), documented at <https://code.claude.com/docs/en/statusline>.
- T3 reads `~/.claude/.credentials.json` only for **reset credits**, and not on macOS:

```ts
// apps/server/src/provider/claudeResetCredits.ts:197-218
if ((yield* HostProcess.Platform) === "darwin") return undefined;
const credentials = yield* readJson(Credentials, path.join(configDir, ".credentials.json"));
return credentials.claudeAiOauth?.accessToken?.trim() || undefined;
// GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1
// authorization: Bearer <token>
// anthropic-beta: oauth-2025-04-20
// user-agent: claude-cli/<version> (external, cli)
```

Claude Code's documented credential storage is `~/.claude/.credentials.json` (0600) on Linux and
Windows, macOS Keychain with a file fallback, and `CLAUDE_CONFIG_DIR/.credentials.json` when that
variable is set (<https://code.claude.com/docs/en/authentication>). Claude Code's `/usage` shows
plan bars and caches last-known bars for up to 60 minutes when its usage endpoint is rate limited
(<https://code.claude.com/docs/en/costs>). T3's CLIProxyAPI path notes the usage endpoint can 429
without a Claude Code `user-agent` header (`apps/server/src/usage/cliproxyApi.ts:374`), so a client
should send the `claude-cli/<version> (external, cli)` user agent shown above.

### Codex / OpenAI

T3 uses the official Codex app-server JSON-RPC protocol. It spawns an app-server process and calls:

```ts
// apps/server/src/provider/CodexProvider.ts:716
client.request("account/rateLimits/read", null)
```

The probe also calls `account/read` and `config/read` to decide whether the current account/models
route to native ChatGPT quota (`probeCodexUsageLimits`, `CodexProvider.ts:976-1050`). A live
session subscribes to the server notification, merges partial updates, and refreshes on a 429:

```ts
// apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts:5994-6020
client.handleServerNotification("account/rateLimits/updated", (payload) =>
  mergeCodexRateLimits(previous, payload.rateLimits))
// ...
codexRateLimitsToUpdate(payload.rateLimits, previous)
// apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts:6029
client.request("account/rateLimits/read", null)
```

Normalization is in `apps/server/src/provider/codexUsageLimits.ts`:

- `primary`/`secondary` are positions, not fixed labels: `windowDurationMins` determines
  `session` (< 1 week), `weekly` (≥ 1 week), or `monthly` (≥ 30 days); fallbacks are 5-hour /
  weekly for paid plans, monthly for `free`/`go` (`codexUsageLimits.ts:44-74`).
- Only the `codex` bucket (`rateLimitsByLimitId.codex ?? rateLimits`) is shown in the main rows;
  model-specific `limitId`s are ignored.
- `individualLimit` becomes a `monthly` "Monthly credit limit" window (`100 - remainingPercent`).
- `resetsAt` is Unix seconds; sparse updates merge; `resetCredits` are carried separately.

Auth is entirely Codex's business: the app-server reads `$CODEX_HOME/auth.json` (default
`~/.codex/auth.json`; `codex-rs/login/src/auth/storage.rs:61,177`) and refreshes ChatGPT tokens
itself. The official protocol is documented at
<https://developers.openai.com/codex/app-server> ("Auth endpoints" and "Rate limits (ChatGPT)"),
including `account/rateLimits/read`, `account/rateLimits/updated`, and `account/usage/read`
(summary/daily buckets). Codex's own Rust client also contains an HTTP fallback to
`GET https://chatgpt.com/backend-api/wham/usage` (`https://api.openai.com/api/codex/usage` on the
Codex API host) with payload `{"plan_type": "...", "rate_limit": {"primary_window": {"used_percent",
"limit_window_seconds", "reset_after_seconds", "reset_at"}, ...}}`
(`codex-rs/backend-client/src/client/rate_limit_resets.rs:125-131`,
`codex-rs/codex-backend-openapi-models/src/models/rate_limit_window_snapshot.rs`), but that is an
internal backend contract rather than the documented app-server surface.

### OpenCode (Go subscription)

T3's OpenCode provider reads the Go usage endpoint directly (legacy/1.x path,
`packages/provider-opencode/src/server/usageLimits.ts`):

- Credentials: `$XDG_DATA_HOME/opencode/auth.json` under `opencode-go` with
  `{"type":"api","key":"..."}` (`:35-42,119-122`), the `OPENCODE_API_KEY` environment variable, or
  OpenCode 2's SQLite `credential` table from `$XDG_DATA_HOME/opencode/opencode.db` (`:44-104,125-135`).
  `OPENCODE_AUTH_CONTENT` can inject JSON for tests. Multiple candidate keys are tried on 401/403.
- Request: `GET https://opencode.ai/zen/go/v1/usage` with `Authorization: Bearer <key>` (`:140-145`).
- Response shape (`:33-38`): `{ "usage": { "rolling": { "percent": 0..100, "resetsAt": ISO },
  "weekly": { ... }, "monthly": { ... } } }`.
- Mapping (`:166-195`): `go_rolling` → session (300 mins), `go_weekly` → weekly (10080 mins),
  `go_monthly` → monthly. HTTP 403 means "valid key without a Go subscription" → `unsupported`;
  401/other errors fail; timeout 5 s.
- OpenCode 2 path (`packages/provider-opencode/src/server/v2/usageLimits.ts:72-160`): ask the local
  OpenCode server for `GET /api/experimental/usage/limits?location[directory]=...` (undocumented,
  experimental), which returns `data.go.{rolling,weekly,monthly}` meters plus Console budgets and
  a workspace `usageURL`; `/api/provider` is consulted to label provider-scoped budgets. T3 falls
  back to the legacy key reader when the server has no workspace data. `driver.ts:575-604` selects
  between them.

OpenCode's official docs describe Go as $10/month (Go Plus $40/month; Go Teams $20/member): the
5-hour limit is 20% of the monthly allowance, the weekly limit is 50% and resets Monday 00:00 UTC,
and the monthly allowance resets each billing cycle (<https://opencode.ai/docs/console/go/>). The
same docs document a public usage endpoint for scripts:

```
GET https://opencode.ai/inference/go/v1/usage
Authorization: Bearer <token>    # personal key, service-account key, or OPENCODE_API_KEY
```

with response `usage.{rolling,weekly,monthly}.{status: "ok"|"rate-limited", percent: 0..100,
resetsAt: ISO}`; `401` for an invalid key and `403` when the workspace has no active Go
subscription. T3 uses the alias `https://opencode.ai/zen/go/v1/usage` (and, in the official
OpenCode client, an `x-opencode-org-id` header with a Console OAuth token or key:
`anomalyco/opencode` `packages/core/src/usage-limits.ts`). Use the documented
`/inference/go/v1/usage` path for viz; it is a documented public API, while the
`/zen/...` path is an internal client alias. The old "Zen" product is now the pay-as-you-go
Console balance/budgets, not a rolling-window subscription.

### Google Antigravity

Antigravity now documents the CLI usage command, statusline quota, and limits:

- `/usage` (alias `/quota`) refreshes model configuration and quota status from the backend;
  `agy usage --json` prints one row per quota limit (model group, limit, remaining percent/count,
  reset time) and "produces the same output as `agy -p "/usage"`"
  (<https://antigravity.google/docs/cli/commands/usage/>). Models in a group share a weekly and a
  5-hour limit; `agy usage` is unavailable when signed in with a `GEMINI_API_KEY` (BYOK).
- The statusline JSON exposes `quota` as a map of `bucketId` →
  `{remaining_fraction | remaining_amount, reset_time, reset_in_seconds, disabled?}`
  (<https://antigravity.google/docs/cli/statusline/>), e.g.
  `"gemini-weekly": {"remaining_fraction": 0.9378, "reset_time": "...", "reset_in_seconds": 560580}`.
- Usage limits are subject to modification (<https://antigravity.google/docs/plans/>), and the FAQ
  states (<https://antigravity.google/docs/faq/>): "Under our Terms of Service, you may not use
  Antigravity entitlements or credentials (such as OAuth tokens) directly inside third-party
  software, tools, or services outside the official Antigravity runtime. You also may not modify or
  bypass the Antigravity runtime, repurpose the Antigravity harness as a raw model proxy for an
  external agent loop or inference backend, or share, pool, or resell individual entitlements across
  multiple users." It continues: "Running the unmodified Antigravity harness through its supported
  interfaces is permitted—including wrapping it with a third-party UI (for example, via Agent Client
  Protocol), calling it as a tool or subagent from another harness, using the Antigravity CLI in
  headless mode, or configuring it through supported customization and extension mechanisms..." So
  a viz probe must invoke the official `agy` binary; it must not read keyring credentials or call
  the internal quota endpoint.

T3's implementation (`apps/server/src/provider/antigravityUsageLimits.ts`) runs the official CLI's
usage subcommand:

```ts
// apps/server/src/provider/antigravityUsageLimits.ts:36,44-65
const ANTIGRAVITY_USAGE_MIN_VERSION = "1.5.22";
// args: ["--log-file", logFile, "usage", "--json"]
// stdout: { status: "SUCCESS", command: { name: "usage", data: { groups: [
//   { name?: string, buckets?: [{ id, name?, window?: "5h"|"weekly",
//                                 remaining_fraction?: number, reset_time?: string }] }
// ] } } }
```

- `5h` → session (`300` mins), `weekly` → weekly (`10080` mins); unknown windows become `other`
  (`antigravityUsageLimits.ts:71-77,98-116`).
- `usedPercent = clamp((1 - remaining_fraction) * 100)`. A `reset_time` at Unix epoch means the
  window has not started yet and is omitted; groups such as Gemini and "Claude and GPT" are
  metered separately and their names are used as labels (`:93-118`).
- Only OAuth personal/business sign-ins have account quota; API-key and Agent Platform sign-ins
  report `unsupported` (`:157-175` in the probe). T3 copies the active profile token from
  `<profileDirectory>/antigravity-acp/antigravity-oauth-token` (or `...-unified` with its session
  marker when `AGY_UNIFIED_LOGIN` allows it) into a private temp `.gemini/antigravity-cli/` home,
  runs `agy` there with `extendEnv: false`, and deletes it (`:153-183,220-280`). This is how T3
  isolates its own managed profile; viz should simply invoke the official `agy` with the same
  environment as its `agy` harness instead of copying credentials. Timeout: 30 s; retries once if
  the credential file changed during the run; failures become `probeFailed`.

### Polling, caching and refresh triggers

- Default background provider-health interval is **5 minutes**
  (`packages/contracts/src/settings.ts:1177`: `DEFAULT_PROVIDER_HEALTH_REFRESH_INTERVAL =
  Duration.minutes(5)`); `managedProvider.ts:674-720` loops on that interval and re-runs
  `checkUsageLimits`, with a 30 s retry for failed checks. Claude's probe cache is also 5 minutes.
  Antigravity additionally throttles `agy` reads to 5 minutes (`AntigravityProvider.ts:62,399`).
- Live streams make updates event-driven: Claude SDK `rate_limit_event` frames and Codex
  `account/rateLimits/updated` notifications update the snapshot immediately; Codex also re-reads on
  a 429. OpenCode has no push stream for its Go usage endpoint and is only polled.
- Manual refresh: the UI sends `serverRefreshProviders { limitsOnly: true, fresh: true }`
  (`apps/server/src/ws.ts:2491-2501`), which calls `providerRegistry.refreshUsageLimits`, with
  in-flight dedup and a "fresh" flag that skips a provider's cache (`ProviderRegistry.ts:1576-1695`).
- Resulting bars survive `probeFailed`: a failed probe keeps the last good windows and updates the
  timestamp (`resolveUsageLimitsAfterProbe`, `packages/provider-core/src/server/usageLimits.ts`).

### UI

- A dedicated Usage page (`apps/web/src/routes/_chat.usage.tsx`) has a **Limits** section
  (`apps/web/src/components/usage/UsageLimits.tsx:397-437`) listing each provider/account with
  windows. Each window renders a label, a rounded progress bar, a **pace tick** where even spending
  would be (`paceRemainingPercent`; the tooltip says "The line is where even spending would be"),
  used-or-remaining percent (setting `usageLimitsShowUsed`), and a reset countdown (`WindowBar`,
  `UsageLimits.tsx:126-220`). Window labels come from the normalized shape ("Session", "Weekly",
  "Monthly spend", model/group names).
- Provider color accents, reset-credit cards with a confirmation dialog, usage-access prompts, and
  a refresh button on the Usage page (`UsagePage.tsx:466-472`) complete the view. The `/usage-limits`
  composer command opens a compact banner for the current thread's provider/account
  (`apps/web/src/components/chat/ComposerUsageLimits.tsx`, `useUsageLimitsPanel.ts`); thread
  details and a mobile Usage screen/widget reuse the same components. The mobile widget polls every
  5 minutes (`apps/mobile/src/widgets/subscriptionUsageSnapshot.ts:73`).

---

## Provider assessment for viz's subscriptions

Credential paths are recorded from docs/source only; none were opened and no credentialed endpoint
was called.

| Subscription | Source & call | Auth needed | Data shape | Stability | Main risks |
|---|---|---|---|---|---|
| **Claude** (Claude Code) | Claude Code's OAuth usage endpoint `GET https://api.anthropic.com/api/oauth/usage` (headers: `Authorization: Bearer`, `anthropic-beta: oauth-2025-04-20`, `user-agent: claude-cli/<version> (external, cli)`). T3 uses the Agent SDK `get_usage` control request; status-line docs expose the same windows. | `claudeAiOauth.accessToken` in `~/.claude/.credentials.json` (0600) or `$CLAUDE_CONFIG_DIR/.credentials.json`; macOS Keychain (not handled by T3's file reader). | `five_hour` / `seven_day` with `utilization` (0–100) + `resets_at`; optional `model_scoped[]`, `seven_day_opus/sonnet`, `extra_usage`/`spend` monthly window, optional `cedar_ember` reset credits. | **Undocumented** direct endpoint; T3 relies on the CLI's experimental SDK method and only uses the raw endpoint for reset credits. Fields match documented status-line JSON (`used_percentage`, epoch `resets_at`). | Endpoint can 429 (Claude Code caches last-known for 60 min); token can expire and viz won't refresh it; vendor may change fields/params; don't log token. |
| **OpenAI** (Codex / ChatGPT) | Official `codex app-server` JSON-RPC: `initialize`, `account/read`, `config/read`, `account/rateLimits/read`; listen for `account/rateLimits/updated`; optional `account/usage/read`. Direct internal fallback `GET https://chatgpt.com/backend-api/wham/usage` exists in Codex source but is not needed. | Codex manages its own OAuth in `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`) and refreshes tokens. API-key logins yield no ChatGPT rate limits. | `rateLimitsByLimitId` (use `codex`); each bucket has `primary`/`secondary` `{usedPercent, windowDurationMins, resetsAt}` plus optional `planType`, `credits`, `individualLimit` (`remainingPercent`, `resetsAt`), `rateLimitReachedType`; reset credits summary. | **Official/documented** app-server protocol (noted experimental CLI surface; T3 pins generated client schemas). | Spawning/supervising a second long-lived process; protocol/version drift; startup may do git/plugin work (T3 waits up to 1 min grace before killing a probe); sparse notifications require merge handling; only ChatGPT plan users get limits. |
| **OpenCode** (OpenCode Go; Zen has no limit windows) | Documented `GET https://opencode.ai/inference/go/v1/usage` with Bearer key. T3 uses the internal alias `GET https://opencode.ai/zen/go/v1/usage`; OpenCode 2's local server exposes experimental `GET /api/experimental/usage/limits?location[directory]=…` + `/api/provider`. Harnesses `opencode`, `dsh` (`opencode-go/*` models), `omp` and `pi` may all consume the same Go subscription. | `$XDG_DATA_HOME/opencode/auth.json` `opencode-go.type="api".key` (or `$XDG_DATA_HOME/opencode/opencode.db` credential table in OpenCode 2); fallback `OPENCODE_API_KEY` (`oc_sk_...` personal/service-account key). Console OAuth `/zen/...` alias also carries `x-opencode-org-id`. | `usage.{rolling,weekly,monthly}.{status, percent, resetsAt}` (`status` is `"ok"` or `"rate-limited"`; percent 0–100; rolling=5h, weekly=7d, monthly; `resetsAt` ISO; rolling resets 5h from now before it starts). OpenCode 2 adds `limited` boolean, budgets (`limit`, `spent`, `resetsAt` ms) and a workspace `usageURL`. | **Official/documented** public API for the Go endpoint (docs <https://opencode.ai/docs/console/go/>); local server route is marked experimental; ACP has no quota events. | Endpoint/key model can change; 403 means no Go subscription (hide, don't error); 401 means bad key; multiple stored keys may be stale; Console OAuth-only workspaces need the local-server path; don't attribute by harness id alone (dsh/omp can use OpenCode Go). |
| **Google Antigravity** | Official unmodified CLI `agy usage --json` (documented at <https://antigravity.google/docs/cli/commands/usage/>; ≥ 1.5.22 for JSON output; statusline JSON exposes the same buckets). | Google account OAuth token profile in the OS keyring, managed by `agy login`/the official CLI; no documented credential file path. `GEMINI_API_KEY` BYOK and Agent Platform/ADC sign-ins do not expose `agy usage`. All auth/refresh stays inside `agy`. | `status == "SUCCESS"`, `command.data.groups[].buckets[]` with `id`, `name?`, `window` (`5h`/`weekly`), `remaining_fraction` (0–1), `reset_time` (ISO; epoch means unstarted). Statusline JSON: `quota[bucketId].{remaining_fraction/remaining_amount, reset_time, reset_in_seconds, disabled?}`. | **Official documented CLI** surface; the JSON schema details are lightly documented, underlying backend RPC is internal. Version-gated to 1.5.22 by T3. | Requires recent `agy` and interactive OAuth login; spawning the CLI per probe (~30 s timeout); quotas are capacity-based and subject to change; ToS forbids using Antigravity credentials/entitlements directly in third-party tools or bypassing the runtime (running unmodified `agy` is explicitly permitted); no quota for API-key/Agent Platform logins. |

Two attribution notes: (1) `dsh`, `omp` and `pi` are harness identities, not subscription providers —
the user's OpenCode Go subscription should be shown once under OpenCode, regardless of which harness
spends it. (2) `viz-acp` already maps ACP `usage_update` to `HarnessEvent::Usage`, but ACP v1
`UsageUpdate { used, size, cost }` only carries context-window tokens and cumulative session cost
(`agent-client-protocol-schema-1.22.0/src/v1/client.rs:2353-2378`); it has **no subscription
rate-limit event**. Do not overload it.

### Minimal viz design

**Ownership.** Each `viz-server` process queries the credentials and CLIs on *its own machine* and
owns the result in memory. Nothing goes to SQLite; on restart every provider starts
`Unavailable`/unknown and the same async probe repopulates it. No new config table in v1: probe a
provider when the corresponding harness is configured (`claude`/`anthropic`, `codex`/`openai`,
`agy`/`antigravity`), and for OpenCode when `opencode`/`dsh`/`omp`/`pi` is configured (the Go probe
is a cheap file check before any network call; a missing key becomes `Unsupported`).

**Server refresh.** `crates/viz-server/src/subscriptions.rs` (one module, ~300–420 LOC):

- `Subscriptions` holds `Arc<RwLock<Vec<SubscriptionUsage>>>` plus a `Notify`/per-provider in-flight
  guard, owned by `Server` and stopped by the existing `CancellationToken`.
- On start, spawn one task that probes all configured providers concurrently (timeouts: 10 s for
  HTTP, 30 s for `agy`), then loop on a **5-minute** `tokio::time::interval` (first tick immediate,
  missed ticks skipped). Failures keep the previous windows as `Stale` and retry on the next tick; a
  429/rate-limit response backs off until the server-provided reset or the next tick. A manual
  refresh RPC joins an in-flight probe or starts a fresh one and returns the resulting slice.
- Optional ~20-LOC hook: when a thread turn finishes, mark the provider(s) used by that harness for
  refresh on the next tick (or immediately if data is older than 60 s). ACP `Usage`/`TurnDone`
  events can trigger this; they are not a data source.
- Provider probes are plain async functions/methods on a `SubscriptionProvider` enum (match
  dispatch, no new trait hierarchy):
  - **Claude ~60 LOC**: read `accessToken` from credentials file (respect `CLAUDE_CONFIG_DIR`,
    fall back to `Unsupported` on macOS when only Keychain is available), HTTP GET with the three
    headers, parse tolerant `rate_limits` or top-level window fields (`five_hour`, `seven_day`,
    `model_scoped`, `extra_usage`/`spend`), map to windows; on 401 return `Unavailable` with a
    sign-in message.
  - **OpenAI ~150 LOC**: spawn `codex app-server --listen stdio://` (JSON-RPC over stdio:
    `initialize`, `initialized`, `account/read`, `account/rateLimits/read`; read the
    `rateLimitsByLimitId.codex ?? rateLimits` bucket; keep the child alive to listen for
    `account/rateLimits/updated` if desired, or spawn per 5-minute probe for simplicity), kill on
    drop/timeout. Use Codex's own auth/refresh; treat "no account" as `Unsupported`.
  - **OpenCode ~60 LOC**: read `auth.json` (`opencode-go` API key) / `OPENCODE_API_KEY`; HTTP GET
    the documented `/inference/go/v1/usage`; 401 → `Unavailable` with key message, 403 →
    `Unsupported`; map `rolling`/`weekly`/`monthly` to windows, treating `status: "rate-limited"`
    as 100% (OpenCode 2's `limited` boolean similarly). (OpenCode 2 local-server path is optional
    follow-up for OAuth-only Console workspaces; skip in v1.)
  - **Antigravity ~60 LOC**: spawn the official `agy usage --json` with the same environment as the
    `agy` harness and a 30 s timeout, parse groups/buckets, `remaining_fraction` → used percent,
    epoch resets omitted. Never read the keyring or copy tokens; missing command/`unexpected
    argument "usage"` → `Unsupported` with update message; "please sign in" → `Unsupported`. This
    stays inside Antigravity's permitted "unmodified harness through supported interfaces" model.
- **Dependency note:** the workspace currently has `hyper`/`hyper-util` (for `viz-rpc`'s tailnet
  HTTP handshake) but **no TLS client**. Claude and OpenCode Go need HTTPS. Add `reqwest`
  (`default-features = false`, `json`, `rustls-tls`) as a workspace dependency, or use `ureq` in
  `spawn_blocking`; the flake's `vendorCargoDeps`/`Cargo.lock` will pick it up. Do not pass bearer
  tokens on a `curl` argv (visible in `ps`); if a CLI client were used it would need a 0600 config
  via stdin, which is needless complexity.

**Wire (`viz-protocol`, ~70 LOC).** Extend the snapshot rather than making every client poll:

```rust
// viz-protocol/src/types.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionProvider { Claude, OpenAi, OpenCode, Antigravity }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionUsage {
    pub provider: SubscriptionProvider,
    pub plan: Option<String>,
    pub status: UsageStatus,
    pub windows: Vec<UsageWindow>,
    pub checked_at: Option<i64>, // Unix timestamp in milliseconds (repo convention)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UsageStatus {
    Available,
    /// Last good windows retained; the latest probe failed.
    Stale { message: String },
    /// Signed out, API-key login, pay-as-you-go, or no subscription.
    Unsupported { message: Option<String> },
    /// Probe failed before any windows were obtained.
    Unavailable { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind { Session, Weekly, Monthly, Other }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    pub kind: UsageWindowKind,
    pub label: String,         // "Session", "Weekly", "Monthly spend", "Gemini", ...
    pub used_percent: f32,     // 0..=100 (clamped)
    pub window_mins: Option<u32>,
    pub resets_at: Option<i64>, // Unix timestamp in milliseconds (repo convention)
}
```

`used_percent: f32` means `WorkspaceSnapshot` and `Event` drop their `Eq` derive (keep `PartialEq`,
consistent with existing `types::Usage`); alternatively store hundredths as `u16` if `Eq` must stay.
Timestamps follow the repo's existing `created_at`/`due_at` convention (Unix milliseconds); provider
ISO strings/epoch seconds convert at the probe edge. Wire changes:

- `WorkspaceSnapshot.subscriptions: Vec<SubscriptionUsage>` (baseline on connect/reconnect).
- `Event::SubscriptionsChanged { subscriptions: Vec<SubscriptionUsage> }` — replace the whole
  tiny list; no diffing.
- `Request::SubscriptionsRefresh` (method `"subscriptions.refresh"`) → `Response::Subscriptions {
  subscriptions: Vec<SubscriptionUsage> }` — manual refresh from the popover; the handler also
  pushes `SubscriptionsChanged` to all connections. If no manual button is wanted in v1, this RPC is
  the only optional piece (~30 LOC); the snapshot and event are sufficient.

Note the current `viz-server` skeleton's `serve_connection` discards the push-event sender and
`WorkspaceSnapshot` has no subscriptions today; the implementation belongs with the W2 server
event broadcast (already planned as ~6 events) rather than adding a per-connection poller.

**Frontends.**

- **Desktop (`viz-desktop`, ~250–320 LOC):** add a `Usage` trigger (Lucide gauge/bar icon) to the
  existing 40pt sidebar footer next to the settings button (`src/sidebar/footer.rs`), using the
  existing `FooterMenu` enum (`src/state/shell.rs:311`) and `Popover` pattern (`FooterMenu::Info`).
  The popover (`placement: TopEnd`, ~300pt wide) lists live providers in fixed order with their
  official brand mark, name + optional plan, and one row per window: label, thin progress bar,
  `used_percent` right-aligned, and relative reset time (tooltip shows absolute time); `Stale`
  shows the bars with a muted "last updated …" and retry affordance, `Unsupported`/`Unavailable`
  show a single muted explanation row, and a Refresh action calls `subscriptions.refresh`. It is an
  environment-scoped view, so the footer (visible on home and thread screens) is better than the
  thread toolbar; no new dashboard.
- **Client (`viz-client`, ~80–120 LOC):** extend the PLAN W3 `Workspace` replica with the
  subscriptions field, apply `SubscriptionsChanged` in the event fold, expose
  `refresh_subscriptions()`, and put shared formatting helpers (window label, remaining/used,
  reset countdown, stale copy) here so TUI and desktop agree.
- **TUI (`viz-tui`, optional ~80 LOC):** a `/usage` command or a footer segment renders the same
  rows as text with ASCII/Unicode bars (no SVG). Defer if W3 is already tight; the server protocol
  is TUI-ready.
- **Desktop icons:** existing call sites (`harness_mark`, `harness_icon`, model picker, sidebar,
  composer) automatically get the new full-color marks once `harness_icon` returns them; they are
  reused inside usage rows.

**LOC and crate map.**

| Crate | Change | Estimate |
|---|---|---:|
| `viz-protocol` | provider/window/status types, snapshot field, event, refresh RPC/response | ~70 |
| `viz-config` | none in v1 (derive from configured harness ids) | 0 |
| `viz-acp` | none (`UsageUpdate` has no subscription windows; optional turn-end refresh hook) | 0–20 |
| `viz-server` | `subscriptions.rs`: probes, cache, timer, refresh, broadcast; `WorkspaceSnapshot` fill | ~300–420 |
| `viz-client` | workspace field, event fold, refresh call, shared formatting | ~80–120 |
| `viz-desktop` | footer trigger + popover + bars + brand marks in usage rows; footer/scene state | ~250–320 |
| `viz-tui` | optional `/usage` text view | 0–80 |
| tests/snapshots | headless light/dark usage popover scene, protocol fixture, no external services mocked in `src` | ~100–150 |
| **Total** | | **~800–1,050** |

**Risks and guardrails.** Treat the undocumented endpoints (Claude OAuth usage, OpenCode's
`/zen` alias) and young CLI/JSON surfaces (Antigravity `agy usage --json`, Codex app-server) as
version-sensitive: parse tolerantly, ignore unknown fields, never fail the whole service on one
provider, and keep last-known values visibly stamped. Never log tokens or write them to disk; send
secrets only in HTTP headers or subprocess stdin/env, not argv. Respect 429/`Retry-After`/reset times
and the 5-minute cadence (T3's Claude endpoint itself rate-limits; Claude Code's `/usage` also has a
"rate limited until" state). Antigravity must be probed only through the unmodified official `agy`
CLI (no token copying/keyring reads/internal RPCs; see its ToS). Don't add reset-credit redemption
or budget editing to v1; display-only windows keep the server small and read-only. Cross-environment
aggregation is deliberately absent: each machine reports its own subscriptions.

---

## Part 2 — Official full-color brand icons

### Current state

`crates/viz-desktop/src/ui/icons.rs` maps harness ids to five **monochrome** marks in
`crates/viz-desktop/icons/` (`claude.svg`, `codex.svg`, `pi.svg`, `omp.svg`, `antigravity.svg`) and
draws them with `icon(...).color(theme.text | theme.muted)`. Its comments credit mixed sources
(`@lobehub/icons-static-svg` for Claude/Codex, `pi.dev/favicon.svg`, `can1357/oh-my-pi`,
`antigravity.google/press/`). `dsh` and `opencode` currently fall through to the Lucide
`SquareTerminal` glyph (`HARNESS`). Only `claude.svg`, `codex.svg`, `pi.svg`, `omp.svg` and
`antigravity.svg` exist — no `dsh` or `opencode` mark. Provenance is mixed: `claude.svg` and
`codex.svg` are third-party LobeHub glyphs (the LobeHub `codex.svg` is a terminal-style `>_` mark,
not the official OpenAI Codex lockup), while `pi.svg`/`omp.svg`/`antigravity.svg` are monochrome
derivatives of official geometry; replacing them with the official assets below fixes both color
and provenance.

### Official asset survey

Every recommended asset below was fetched to `/tmp/brand-icons-inspection/` and inspected as XML
(no binaries were added to the repo). Sizes are after the official download.

| Brand (harness / subscription ids) | Official source (accessed 2026-12-16) | Full-color? | License / brand terms | Recommended vendored file |
|---|---|---|---|---|
| **Google Antigravity** (`agy`, `antigravity`; provider) | Press page <https://antigravity.google/press/> → <https://antigravity.google/assets/image/brand/antigravity-icon__full-color.svg> (5,301 B, `viewBox="0 0 180 180"`; 7 colors incl. `#3186FF`, `#749BFF`, `#00B95C`, `#FBBC04`, `#FC413D`, `#FFE432`, `#FFEE48`; uses a mask + `feGaussianBlur` filter; `style="mask-type:alpha"`), plus official one-color (`#202124`), white and lockup/wordmark SVGs | **Yes**, official multi-color icon; also one-color and white SVGs | Google trademark/brand guidelines via the press page ("Press guidelines"; generic Google trademark rules at <https://www.google.com/permissions/trademark/>; no OSS license for the mark). Use as brand identification, no implied endorsement. | `brands/antigravity.svg` (full-color; bright palette reads best on light backgrounds — use the official white variant on dark if contrast is weak) — verify its mask/filter render in Rune |
| **Anthropic / Claude** (`claude`, `anthropic`; provider) | Press kit <https://www.anthropic.com/press-kit> (redirects to `https://assets.claude.com/ae59ca4ca194dac9c9dc3bc78c5829468cb0e8af.zip`; inside: `Anthropic media resources/Anthropic logos/Claude logos/3 Claude Spark/SVG/Claude Spark - Clay.svg`, 2,580 B, `viewBox="0 0 94 94"`, fill `#D97757`); also `ClaudeIcon-Rounded.svg` (3,064 B, 128×128, gradient `#D97757`/`#DC6038` on `#FAF9F5` tile), and wordmark/Claude Code lockups | **Yes** — clay spark mark (`#D97757`) and rounded multi-color app icon; press kit also has Ivory/Slate one-color variants | Anthropic Trademark Guidelines (<https://www.anthropic.com/legal/trademark-guidelines>): logos/brand elements are trademarks; use only as specifically permitted, no alterations of color/proportion, no implied sponsorship. Press-kit assets are not open source. | `brands/claude.svg` from `Claude Spark - Clay.svg` (use `ClaudeIcon-Rounded.svg` only if a tile is desired; existing `claude.svg` is a third-party LobeHub glyph) |
| **OpenAI / Codex** (`codex`, `openai`; provider) | Brand guidelines <https://openai.com/brand/> (anchors `#logos`, `#product-logos`, `#usage-terms`); downloads `OpenAI-logos.zip` (`https://assets.ctfassets.net/kftzwdyauwt9/1HZOG40P2AQ264b9J2jklX/c16adce3ceff2f2c98669a1c5e100dd9/OpenAI-logos.zip`; SVG `OAI_OpenAI-Blossom_Black.svg` / `_White.svg`, 2,415 B, 716×716) and `Codex-logos.zip` (`https://assets.ctfassets.net/kftzwdyauwt9/2AG56hwUrWBCUH2PaLrLSq/0f4346b572a7f17cf59eef4b2322572c/Codex-logos.zip`; SVG `OAI_Codex_Lockup_Black.svg` / `_White.svg`, 4,734 B, `viewBox="0 0 1638 611"`, Blossom + "Codex" wordmark) | **No full-color variant** — official assets are black/white only. There is **no standalone Codex mark**: the product logo is the lockup with the wordmark. | OpenAI Brand Guidelines / Trademark Usage Terms: marks belong to OpenAI; don't alter proportion/color/shape (or add elements), don't crop or remove built-in clear space, use product logos whole; Blossom may be used alone where a standalone symbol is needed. `openai/codex` repo code is Apache-2.0, but the logo files are governed by brand guidelines, not Apache-2.0. | `brands/openai.svg` from `OAI_OpenAI-Blossom_Black.svg` (or `brands/openai-white.svg` for dark backgrounds); **do not crop the Codex lockup**; where space allows, show the whole Codex lockup; existing LobeHub `codex.svg` is not an official Codex mark |
| **DeepSeek Harness** (`dsh`) | Official repo <https://github.com/deepseek-ai/deepseek-harness> (MIT license, Copyright 2026 DeepSeek; default branch `master`) — `https://raw.githubusercontent.com/deepseek-ai/deepseek-harness/master/website/public/favicon.svg` (3,546 B, `viewBox="0 0 50 50"`, whale in brand blue `#4D6BFE`), `.../master/apps/web/public/favicon.svg` (black `#000` variant) / `favicon-dark.svg` (white), `.../master/apps/desktop/resources/icon.svg` (7,281 B, 1104×1104 app tile with gradients/filter) | Blue whale favicon is the official brand-colored mark (single ink); desktop app tile is multi-color gradient but too detailed for 16pt | Repo is MIT; `BRAND_GUIDELINES.md` reserves the "DeepSeek Harness" trademark, recommends "DSH" for project names, and forbids implying official endorsement. Logo files are official project assets, not a separate brand kit. | `brands/deepseek-harness.svg` from `website/public/favicon.svg` (DeepSeek blue; the black/white favicon variants can be used for monochrome fallback) |
| **Oh My Pi** (`omp`) | Official repo <https://github.com/can1357/oh-my-pi> (MIT, Stencil Labs, Inc.) — `https://raw.githubusercontent.com/can1357/oh-my-pi/main/site/public/favicon.svg` (also `packages/collab-web/public/favicon.svg`): 434 B, `viewBox="0 0 64 64"`, dark rounded tile `#0f0a14` + gradient mark `#f84fcc` → `#9362f4` → `#00dbe4`; `assets/icon.svg` (795 B, 120×90, white `#fafafa` + orange `#f97316` connector) | **Yes** — site favicon is full-color (gradient) and works on light/dark; `assets/icon.svg` is white/orange and washes out on light backgrounds | MIT for the repo; no separate brand/trademark page found. | `brands/oh-my-pi.svg` from `site/public/favicon.svg` |
| **OpenCode** (`opencode`; provider) | Brand page <https://opencode.ai/brand> and assets `https://opencode.ai/files/site/2026-11/opencode-brand-assets.zip`: direct SVG links e.g. <https://opencode.ai/brand/files/opencode-logo-transparent-light.svg> (dark ink for light backgrounds) / `opencode-logo-transparent-dark.svg` (light ink for dark backgrounds), square variants `opencode-logo-light-square.svg` / `opencode-logo-dark-square.svg` (631 B, `viewBox="0 0 300 300"`), and 240×300 logo variants | **No hue/full-color variant** — official light/dark two-tone greys: light-background logo `#1F1F1F` + `#D2D2D2` (default transparent inner shade), dark-background logo `#EEEEEE` + `#4B4B4B`; single-tone "simple" wordmark variants also exist | Brand page usage rules: light version on light backgrounds, dark on dark; logo is fixed 4:5 (min 16×20 px, whole-pixel stroke steps), never recolor/gradient/stretch/add effects, logo and wordmark are alternatives never combined; OpenCode and the logo are trademarks of Anomaly. | `brands/opencode-on-light.svg` from `opencode-logo-transparent-light.svg` + `brands/opencode-on-dark.svg` from `opencode-logo-transparent-dark.svg` (use square variants if the 16pt slot needs a square; keep 4:5 and light/dark selection) |
| **Pi** (`pi`) | Press kit <https://pi.dev/press-kit> → primary logo <https://pi.dev/logo.svg> (also `/logo-auto.svg`, identical 334 B, `viewBox="0 0 800 800"`): three paths, fills `#F09082`, `#4D9ABF`, `#F1BE58`; badge/favicon <https://pi.dev/favicon.svg> is a dark/light monochrome CSS variant | **Yes** — official three-color logo; works on light and dark | MIT license (Earendil Inc. & contributors; press-kit footer and <https://pi.dev/terms> say the software is MIT; press kit is for coverage/brand use). No stricter logo guideline found. | `brands/pi.svg` from `https://pi.dev/logo.svg` |

Subscription-provider mapping reuses the same assets: Claude/Anthropic → Claude clay spark;
OpenAI → OpenAI Blossom black/white; OpenCode → OpenCode light/dark logo; Google Antigravity →
Antigravity full-color icon. Third-party packs (e.g. `@lobehub/icons-static-svg`, Simple Icons)
should be dropped from the brand path where an official asset exists; keep attribution/provenance
in a repo file.

### How Rune renders multi-color SVG

The locked Rune (`Cargo.lock` git `bb122fe`; local checkout
`~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/bb122fe`) already supports this, and `viz-desktop` has
a working precedent: `crates/viz-desktop/src/ui/file_icons.rs` declares Material file icons as
`Icon::svg(name, include_str!(...))` and notes "Rune rasterizes in full color via `resvg`". Key
facts:

- Rune is consumed with default features (`rune = { ... }` in `Cargo.toml`), whose defaults include
  `svg` and `svg-raster` (ASCII: `rune/Cargo.toml:10,177-183`); `rune-kit-core` is a Rune widget
  layer and does not add a second SVG path. `rune-image` vendors `resvg`/`usvg` 0.50 and
  `tiny-skia` 0.12; `svg-text` is **not** enabled, so `<text>` in an SVG will not render.
- `rune-text/src/icon.rs:36-62` defines `Icon { name, view, body }`; `Icon::svg(name, body)` takes a
  complete `<svg viewBox="...">...</svg>` body, parses its `viewBox` (or uses `view`), and fits
  non-square bodies with SVG's default `xMidYMid meet` inside the square `size × size` box
  (`rune/src/el.rs:563-579`). The doc comment says a body that names its own colours (`fill="#…"`,
  gradients) "draws in them instead, as full SVG (`use`, clips, gradients)"; otherwise it is drawn
  in the element's color.
- `rune-text/src/icon/color.rs:378-397` classifies an icon by scanning its body for literal
  `fill="#"`, `stroke="#"`, or `stop-color="#"`. If found (and no `currentColor`) it is
  `IconKind::Color`; with `currentColor` it is `ColorAndCurrent`; otherwise `Mono`. **CSS-class-only
  SVGs are therefore misclassified as monochrome** (their `<style>` fills are ignored on the mono
  path). Normalize assets to explicit fill attributes; all recommended files except OpenAI's
  `fill="black"`/`fill="white"` already use hex attributes (OpenAI can stay monochrome-tinted via
  `.color(theme.text)`, which is actually convenient for light/dark; or normalize to
  `#000000`/`#FFFFFF` and keep light/dark variants).
- Color icons rasterize through `rune_image::svg_rgba` (`crates/rune-image/src/svg.rs`), which wraps
  `resvg`/`usvg`/`tiny-skia`. It supports CSS, masks, clip paths, gradients, transforms, patterns,
  filters, and `<use>`, with bounded node/pixel/CSS budgets, max 32 MiB input, max 4096 px side, and
  no external filesystem/HTTP references. So Antigravity's mask, OpenCode's mask/clipPath and Oh
  My Pi's gradient are all in scope; verify each with headless snapshots. Text and embedded fonts
  are gated behind `svg-text` and should not be used in brand assets.
- Static `Icon::svg` is **trusted** and skips the untrusted-SVG sanitizer
  (`rune-image/src/svg/sanitize.rs`; `OwnedIcon::from_restricted_svg` rejects `<style>`, gradients,
  clipPath, `use`, images, filters, masks and non-plain geometry). Vendored brand logos should use
  `Icon::svg` (or compile-time `include_str!`); do not route them through the restricted API.
- Rendering/theming: `rune::icon(icon, size)` (`crates/rune/src/el.rs:566`) yields an `El`; for
  `IconKind::Color`, `.color()` does not recolor or flatten it — the own-color snapshot emits no
  tint and only uses the color's alpha (`runtime/paint/build/snapshot/node.rs:601`); a caller must
  explicitly opt into a tinted silhouette with `.icon_one_color()`. Color icons are cached per
  `(icon, px, paint, stroke_scale)` in the bounded `ColorIcons`/image cache, so static
  `&'static Icon` via `include_str!` is the right path. Color icons cannot use the rotation/mirror
  paths; don't animate brand marks.
- Existing `harness_mark`/`harness_icon` call sites pass `.color(theme.text | theme.muted)`; with
  color icons, hue survives (only alpha changes), so use opacity or an explicit muted variant for
  the inactive state. For theme-dependent marks (OpenAI black/white, OpenCode on-light/on-dark),
  select the `Icon` from the active `Theme` dark/light appearance rather than recoloring.

### Vendoring and fallback proposal

- **Location:** `crates/viz-desktop/icons/brands/` next to `icons/files/` (the Rune-only asset
  directory that `flake.nix` already includes as `./crates/viz-desktop/icons`). `viz-client` stays
  UI-free and TUI cannot render SVG, so putting SVG binaries there buys nothing. Add
  `crates/viz-desktop/icons/brands/SOURCES.md` with the table above (official URL, retrieved date,
  license/brand terms) and any upstream `LICENSE` text for MIT repos. Keep each SVG < ~5 KB, no
  embedded raster/base64, no fonts, no external refs; keep normalization minimal (inline any
  CSS-only fills into explicit presentation attributes), store that normalized SVG plus a note in
  `SOURCES.md` about the transformation and the original URL so updates are auditable.
- **API shape:** keep semantic ids in `viz-client` or `viz-desktop::ui`: add `Brand` (Anthropic,
  OpenAI, OpenCode, Antigravity, DeepSeek, OhMyPi, Pi, Unknown) and match
  `claude|anthropic`, `codex|openai`, `opencode`, `agy|antigravity`, `dsh|deepseek`, `omp|oh-my-pi`,
  `pi`; unknown ids return the existing Lucide `HARNESS` (`SquareTerminal`) glyph tinted with
  `theme.text`/`muted`. In `viz-desktop/src/ui/brand_icons.rs` (~70–100 LOC), declare a
  `brand!` macro using `Icon::svg` (mirroring `file_icons.rs`), map `Brand + theme appearance ->
  &'static Icon`, and have `harness_mark`/`harness_icon` return it. Keep a `brand_mark` helper for
  the usage popover and `harness_icon` for existing call sites; fallback glyph stays for unknown
  harnesses. ~40–60 LOC in `icons.rs`/call sites; total ~150–250 LOC with tests.
- **Constraints:** OpenCode's 4:5 minimum 16×20 px means a 16pt square icon should use the padded
  square SVG (300×300) or a 20pt row height; don't squash it. OpenAI/Anthropic/Google marks are
  trademarked and their guidelines forbid altering colors/proportions; a base16 theme recoloring
  would violate them, so select official light/dark variants (or use the official silhouette
  monochrome variant) and never tint full-color logos arbitrarily. If `brands/` assets are missing
  at compile time, `include_str!` fails the build; the runtime fallback is only for unknown ids.
- **Verification:** add a headless usage-popover scene fixture (or a dedicated brand-strip scene)
  and inspect light/dark snapshots (`VIZ_SCENE_THEME=github` / `github-dark`) to catch mask/gradient
  rendering and contrast issues; run Rune's `scripts/app-audit` on `crates/viz-desktop/src`. No
  unit tests in `src/` per `AGENTS.md`.

### Open questions / flags

- **OpenAI/Codex:** no official full-color mark and no standalone Codex mark; only the Blossom or
  the whole Codex lockup. Recommended to show the Blossom at icon size and the complete lockup in
  wider spaces, or keep the existing third-party Codex glyph only if official-only is not required.
  The brand page requires permission for uses beyond its guidelines; this is a non-commercial
  personal app, but note the trademark restriction.
- **Anthropic/Google/OpenAI trademark terms** are permission-based, not open-source licenses; the
  press kits do not grant redistribution rights. For a personal single-user workspace the practical
  risk is low, but don't ship these marks as part of a public product without review.
- **Antigravity full-color SVG** uses a `<mask>` and a `<style>` block (`mask-type: alpha`);
  usvg supports masks, but confirm in a headless render and normalize the style if Rune's
  classifier/parser rejects it. **OpenCode** SVGs use `<mask>`/`clipPath`; verify them too.
- **DeepSeek Harness** has no separate public DeepSeek brand kit found on `deepseek.com`; the repo
  favicon is the official project asset (blue `#4D6BFE` whale) and the app icon is a gradient tile.
  The repo's `BRAND_GUIDELINES.md` governs name/trademark use; asset licensing is the repo's MIT
  license.
- **Oh My Pi** has no formal brand guideline; site favicon is the only full-color mark (its white/
  orange `assets/icon.svg` is not legible on light themes).
- **`viz-desktop` brand mapping** currently lives in `icons.rs` rather than `viz-client`; moving the
  semantic `Brand` enum to `viz-client` is optional and should follow the W3 client API. The TUI
  should not attempt to load SVGs.
