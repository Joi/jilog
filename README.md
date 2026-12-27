# jilog

[![Rust](https://github.com/Joi/jilog/actions/workflows/rust.yml/badge.svg)](https://github.com/Joi/jilog/actions/workflows/rust.yml)

> An append-only event ledger and nightly learning loop for personal AI infrastructure.

**Status: alpha — running in production on the author's systems; API may shift until 1.0.**

Works with Amplifier: a built-in reader scans Amplifier session transcripts, and the same nightly loop covers Claude Code, Codex, and GitHub Copilot sessions.

📐 **[Architecture overview](https://raw.githack.com/Joi/jilog/main/docs/architecture.html)** — illustrated walkthrough of how jilog works.

---

## What it does

jilog watches what your AI agents actually do — not call-level traces, but semantic events: content ingested, task supervised, correction applied, workaround used. It keeps a durable record of those events, then runs a nightly scan of your agent session transcripts to surface patterns: what the system keeps getting wrong, where prompts are failing, what's worth fixing.

The output of a nightly run is:
- A structured digest (markdown + JSON) of patterns found
- New issues filed in your issue tracker for novel learnings
- A check on whether last week's issues are still open ("did we actually improve?")
- Structured signal ready for your agent to synthesize prompt improvement suggestions

jilog is the **observation and structuring layer**. LLM synthesis, prompt rewrites, and triage decisions sit one level up — in the agent or workflow that wraps jilog. This keeps jilog Rust-pure, usable without an API key, and integrable with any agent stack.

**Cross-machine and cross-harness by design.** Pluggable readers normalize sessions from Claude Code, Amplifier, Codex, GitHub Copilot, the [agentsview](https://github.com/kenn-io/agentsview) archive (every agent and machine it syncs, with spend), or any JSONL agent stack into one `Signal` type, so the same nightly loop runs across all of them — including NanoClaw cell bots, whose signals carry persona + channel dimensions. `ledger-spool` replicates segment files between hosts, giving you one logical event ledger across a fleet — desktop, laptop, cloud worker, agent host — without a server in the middle: every machine runs `jilog spool emit` (own-host segments into a synced spool directory), one always-on authority runs `jilog spool ingest` (validate, deduplicate, commit into the single-writer fleet store), and any file-sync tool you already run (Syncthing here) is the transport.

### Why not LangSmith / Langfuse?

Those tools do call-level tracing: spans, token counts, latency, cost per request. jilog does something different: it aggregates *patterns across sessions over time* and asks whether the system is actually getting better. The two are complementary — trace your LLM calls with OTEL/Langfuse; use jilog to close the loop on whether yesterday's corrections and workarounds are still happening next week.

---

## Architecture

```
Event Plane      ── Append-only segment files (source of truth)
Projection       ── SQLite index (rebuildable at any time)
Action           ── jilog CLI
```

Segment files are the authority. SQLite is a rebuildable index. Nothing generated is manually edited.

---

## Quick Start (5 minutes)

**1. Install** — pinned release or moving main:

```bash
cargo install --git https://github.com/Joi/jilog --tag v0.5.0 jilog   # pinned
cargo install --git https://github.com/Joi/jilog jilog                # moving main
```

From a checkout, `scripts/install` fast-forwards `main` to `origin/main`,
runs `cargo install --locked --path crates/jilog`, and checks that the
installed binary names that commit; `scripts/install --check` installs
nothing and reports `CURRENT`, `STALE` or `ABSENT` against `origin/main`
(exit 0, 1, 2). `jilog --version` prints the build's commit:
`jilog 0.9.0 (commit <40-hex>)`, with `-dirty` for a build from modified
files and `unknown` outside a git checkout. A merge to `main` installs
nothing on its own; run `scripts/install` on every Mac that runs jilog.
Each digest `jilog review nightly` writes names the same commit as its
second frontmatter line, `jilog_commit: <40-hex>`, so a digest written by
a stale build says so.

Fleet replication (`jilog spool`, below) ships in v0.5.0 — it requires
v0.5.0 or later; earlier tags (v0.2.0–v0.4.0) do not have the `spool`
command. (The v0.5.0 tag is created with the release this section ships
in.)

**2. Configure one reader.** Create `~/.jilog.toml` pointing at whichever agent you already run — one reader is enough to start (add more later; see the readers table below):

```toml
[[reader]]
type = "claude-code"
path = "~/.claude/projects"
```

**3. Run the review:**

```bash
jilog review nightly --since 7d
```

**4. Read the digest.** The path is printed on completion (default `~/.jilog/digests/learning-digest-<date>.md`) — corrections, errors, workarounds, deferrals, health patterns, and spend from the last 7 days. That's the loop; run it nightly from cron/launchd.

From there, grow into the rest:

```toml
# More readers — amplifier/context-intelligence/pi add health patterns + spend
[[reader]]
type = "amplifier"
path = "~/.amplifier/projects"

[[reader]]
type = "pi"
path = "~/.pi/agent/sessions"

# Fleet chat bots (NanoClaw cells): persona + channel dimensions, health
# patterns, and a per-cell trust-tier allowlist (exclude wins; a non-empty
# include admits only matching agents — matched on agent id/persona/folder;
# with any filter set, agents the v2.db can't resolve are skipped: fail closed)
[[reader]]
type = "nanoclaw"
path = "~/nanoclaw/data"
exclude = ["bifbot"]

# Raw signals are filed nowhere: the digest and the signal ledger keep the
# record, and a weekly synthesis over the digests is what files issues.
# (`kata` and `github` file every raw signal; `jilog config check` warns.)
[tracker]
type = "none"

# Zones for the event ledger (jilog query; supervise is planned)
[[zone]]
id = "ops"
ledger_path = "~/.jilog/ledgers/ops"
```

```bash
# Query the event ledger
jilog query --since 7d
jilog query --since 24h --subsystem "review-*" --json

# Nightly loop with issue filing, machine-readable output
jilog review nightly --create-issues
jilog review nightly --json | your-agent synthesize-suggestions
```

---

## Readers — pluggable session log types

jilog can scan transcripts from different agent systems. Configure one or more readers:

| Reader | Scans | Health signals | Status |
|---|---|---|---|
| `claude-code` | `~/.claude/projects/**/*.jsonl` (`{type, message: {role, content}}` wrapper format). `paths = [...]` scans several roots; `discover_profiles = true` adds every `~/.claude-pool/profiles/*/projects` and `~/.claude-profiles/*/projects` found at scan time, tagged `seat = <profile dir>`; `default_seat = "main"` tags the sessions under `path`/`paths` too (off by default: explicit roots carry no seat) | — | ✅ built-in |
| `agentsview` | The [agentsview](https://github.com/kenn-io/agentsview) archive over its REST API (`http://127.0.0.1:8080` by default; bearer token from `~/.agentsview/config.toml` read per request): every agent it syncs (Claude Code seats and profiles, Codex pool, cowork, cursor, copilot, hermes, pi, …) and every machine it collects from, tagged `agent` + `machine`; per-session usage → spend; the digest's Archive spend block. List it after the raw readers (session-id dedupe) | — | ✅ built-in |
| `amplifier` | `~/.amplifier/projects/<project>/sessions/<sess>/{transcript,events}.jsonl` (both legacy flat and current nested layouts; `events.jsonl` is synthesized into Schema-B on the fly) | ✅ (events.jsonl sessions) | ✅ built-in |
| `context-intelligence` | `~/.amplifier/projects/<project>/sessions/<sess>/context-intelligence/events.jsonl` (amplifier-bundle-context-intelligence event streams; sibling `metadata.json` is version-gated per contract — format `context-intelligence`, semver major 1 — incompatible sessions are skipped with a warning) | ✅ | ✅ built-in |
| `codex` | Main `~/.codex/sessions` and every `~/.codex-pool/profiles/*/sessions` discovered at scan time; user + assistant rollout messages, tagged with `seat` | — | ✅ built-in |
| `worker-signals` | Kata dispatch/kickoff/review records, kata-dispatch hook state, and the local Codex pool allocation log | — (emits P3 errors) | ✅ built-in |
| `copilot` | `~/.copilot/session-state/<uuid>/events.jsonl` (GitHub Copilot CLI; `user.message` + `assistant.message` events) | — | ✅ built-in |
| `pi` | `~/.pi/agent/sessions/<project-slug>/<timestamp>_<uuid>.jsonl` ([pi.dev](https://pi.dev) coding agent, session format v3; user + assistant + toolResult messages, per-call usage/cost → spend section) | ✅ | ✅ built-in |
| `generic` | Any JSONL of `{"role","content","name"}` lines at a configured glob (`path`, `~` ok) with `session_id_from = "parent_dir" \| "file_stem"`; an optional first line `{"_jilog": {"persona": …, "channel": …}}` stamps the fleet dimensions (persona/channel stamps + Personas rollup) — how Hermes profiles on jibotmac reach jilog (cell-fleet `scripts/hermes-jilog-export.py`) | — | ✅ built-in |
| `nanoclaw` | `<data>/v2-sessions/<agent-id>/.claude-shared/projects/**/*.jsonl` (NanoClaw cell agent sessions — Claude Code format plus queue-operation entries; persona + channel mapped from the cell's `v2.db`, trust-tier `include`/`exclude` allowlist; run on-cell or against a read-only mirror) | ✅ | ✅ built-in |

Configure pooled Codex scanning and dispatch evidence together:

```toml
[[reader]]
type = "codex"
# Optional override: paths = ["/archive/main/sessions", "/archive/codex-01/sessions"]
# Legacy path = "/one/sessions" still selects one root. paths takes precedence.

[[reader]]
type = "worker-signals"
```

Explicit `path` or `paths` replaces automatic root discovery; an empty `paths`
list scans nothing. Seat tags appear on signals, digest lines, and Kata issue
bodies without changing coding-session correction heuristics. See
[Codex worker signals](docs/codex-worker-signals.md) for evidence and rollout limits.

Claude Code across the pool seats and context profiles on one Mac, plus the
agentsview archive for everything else:

```toml
# The zone the nightly digest is dated in: the digest date, the archive
# spend window and agentsview's `--timezone`. Optional — `JILOG_TZ` wins
# over it, and without either jilog uses `TZ` when it names an IANA zone,
# then the system zone, then UTC with a warning (jilog#0qpq). Top level:
# it must come before the first [[reader]] table.
# timezone = "Asia/Thimphu"

[[reader]]
type = "claude-code"
path = "~/.claude/projects"
discover_profiles = true      # + ~/.claude-pool/profiles/*/projects, ~/.claude-profiles/*/projects
default_seat = "main"         # seat label for the sessions under path/paths
# or: paths = ["~/.claude/projects", "/archive/seat-01/projects"]
# (paths wins over path; an empty paths scans no explicit root — profile
# roots from discover_profiles are unaffected; explicit roots carry no seat
# unless default_seat is set, even when the same directory is reachable
# through a profile parent. default_seat is off by default so a config
# without it produces the same digest as before 0.8.1.)

# The agentsview archive: other machines and agents without a raw reader,
# plus the digest's "Archive spend" block. Keep it LAST — a session both a
# raw reader and the archive know is scanned once, by the raw reader.
[[reader]]
type = "agentsview"
# url = "http://127.0.0.1:8080"            # http://<ip>[:port] only: no TLS, no DNS
# token_file = "~/.agentsview/config.toml"  # auth_token = "…", or a bare token file
# since_days = 7                            # archive window cap, 1..=3650
# timeout_secs = 30                         # per request and for `agentsview usage daily`, 1..=3600
# bin = "agentsview"                        # for the daily spend fetch
```

The archive reader talks plain HTTP to an IP-literal origin (the daemon is
loopback or tailnet-HTTP; a hostname would put DNS resolution outside the
request timeout, and the client has no TLS), sends `Authorization: Bearer
<token>` on every request with the token read from `token_file` at request
time (a TOML config's `auth_token`, or a bare token; a TOML without
`auth_token` is an error, never a fallback), and asks for automated,
one-shot and child sessions too. It loads `user`/`assistant` rows only —
the archive's message rows carry no tool name, so archive sessions produce
corrections, workarounds and deferrals, never error signals. Dedupe: a
Claude session's archive id is its transcript uuid and a Codex session's is
`codex:<rollout uuid>`, so a session a raw reader listed earlier in the
config already scanned is skipped, in-run and across runs through the
processed file (both the id and the shared key are recorded; a tracker
failure unmarks both). One-time effect on upgrade: Codex sessions processed
before 0.8.0 are recorded under their rollout stem only, so the archive may
report those still inside its window once more. Signals from the archive
carry `` `agent:<name>` `machine:<label>` `` spans on their digest lines and
`agent`/`machine` fields in JSON; local readers leave both absent, so their
output is unchanged. A daemon that is down costs a few warning lines (the
spend probe, the machine-label lookup, the session listing); the rest of
the run is unaffected.

Each reader emits normalized `Signal` types: corrections, errors, workarounds, deferrals, patterns. The nightly loop doesn't know which reader produced them. See the `Reader` trait in `crates/jilog-review/src/reader.rs` to implement your own.

**Health signals** require a richer event stream than chat messages (compactions, resumes, tool calls with arguments). Readers with ✅ implement `Reader::load_events`; the others degrade gracefully — the same pipeline runs, they just never produce `Pattern` signals.

### Why errors and patterns can read zero

The errors detector reads `role: tool` results; the patterns detector reads the event stream. A digest whose readers carry neither reports `errors: 0` and `patterns: 0` every night, and that is the reader set, not a bug:

| Reader | Tool-role results (errors) | Event stream (patterns) |
|---|---|---|
| amplifier, context-intelligence | yes | yes |
| pi, nanoclaw | yes | yes |
| worker-signals | yes (dispatch diagnostics) | no |
| generic | only if its files hold tool-role lines | no |
| claude-code | yes — user-role `tool_result` blocks (jibot-code#xbpq) | no |
| codex | no — tool calls are dropped | no |
| copilot, agentsview | no | no |

Claude Code marks every non-zero Bash exit `is_error: true`. The errors detector counts a Claude Code result as failed when it carries `is_error: true` or is WebFetch's own `The server returned HTTP 4xx/5xx` sentence, once per `tool_use_id`. A bare `Exit code N` and a denied permission prompt are noise, as in jilog#42fd. Failures the call caused itself (a nonzero exit, an invalid or blocked call, a hook refusal, an HTTP 4xx) are listed under Errors but do not count toward a P0 alert, and neither do subagent transcripts (`agent-<id>`). On macazbd, three days of Claude Code sessions gave 541 errors in 48 sessions, 471 of them Bash. `jilog config check` prints which configured readers feed each detector.

---

## Trackers — pluggable issue backends

Learnings from the nightly loop can be filed as issues in any supported tracker. The recommended fleet setting is `none`: the nightly scan records raw signals in the digest and the signal ledger, and a weekly synthesis over the digests decides what becomes an issue. Filing every raw signal nightly produced thousands of near-duplicate records (jilog#1xmf); `jilog config check` exits 1 with a warning when `kata` or `github` is configured.

| Tracker | Notes | Status |
|---|---|---|
| `kata` | Local SQLite daemon ([kenn-io/kata](https://github.com/kenn-io/kata)) | ✅ built-in |
| `github` | `gh issue` CLI wrapper | ✅ built-in |
| `none` | Markdown digest only, no issue creation | ✅ built-in |

```toml
[tracker]
type = "github"
repo = "Joi/jilog"
labels = ["jilog-learning"]
```

Or against a kata local daemon ([kenn-io/kata](https://github.com/kenn-io/kata)):

```toml
[tracker]
type = "kata"
project = "jilog"
```

`project` is the kata project name, created via `kata init --project jilog` in any workspace directory. Set `KATA_AUTHOR=jilog-extractor` so unattended runs are filterable in the events stream.

kata's `--idempotency-key` is wired up natively: a re-run of the extractor against the same digest is a no-op even if `list_open()` misses, because kata returns `duplicate_candidates` on a repeat key. Labels emitted are `jilog` and `jilog:<kind>` (kata enforces `[a-z0-9._:-]` on label charset, so `:` replaces the slash separator used by the github backend).

On subsequent nightly runs, jilog checks which `jilog-learning` issues are still open. If a pattern re-appears for an already-open issue, it's a bump — not a new filing. If the issue is closed and the pattern hasn't recurred, it counts as resolved.

See the `Tracker` trait in `crates/jilog-review/src/tracker.rs` to implement your own.

---

## Signal anatomy

Six signal types are detected today.

| Signal        | What triggers it                                                    | Detector heuristic                                                                                       |
|---------------|---------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------|
| `Correction`  | User pushes back on an assistant turn in 15–200 chars               | `assistant → user → assistant` window with a short user message that carries corrective language (`no,` / an imperative `don't` / `wrong` / `revert` / `I meant` / `you missed` / …) in every session kind; questions ending in `?`, bare confirmations and harness injections (`<system-reminder>`, `[structured-output-enforce]`, …) never count |
| `Error`       | A tool call returned a structured failure                           | A `role: tool` message whose JSON content has `success: false` — minus the ruled-expected `mode` denials and content-free `bash` failures (see the expected-noise filter below) |
| `Workaround`  | Assistant text admits a temporary or hacky path                     | First-match across the whole words `for now`, `temporary` followed by a fix-like noun (`fix`, `patch`, `shim`, …; at most one word between, so a temporary directory or file does not count), `workaround`, `hardcoded`, `TODO`, `FIXME`, `quick fix`, `hack`; skips a code review (a message opening with `## Files Examined` or carrying an `INDEPENDENT CODE REVIEW PASSED/FAILED` verdict), which reports on another agent's work |
| `Deferral`    | Assistant text postpones work to a later session                    | First-match across `come back to`, `defer`, `punt on`, `leave for later`, `skipping for now`, `park for now`, `next session`, `circle back`; skips a code review, as the workaround detector does |
| `Pattern`     | The session's event stream shows a mechanical health problem       | Four detectors over `SessionEvent` streams — see the table below                                          |
| `P0 Alert`    | The same tool failed in **3+ distinct root sessions** in the window | Aggregation pass over `Error` signals (sub-agent sessions with the all-zero prefix are excluded)         |

Each emitted signal carries the `session_id` it came from, so digest and tracker entries always link back to the conversation that produced them.

### One count and one filing per signal (signal ledger)

The processed-sessions file keeps a clean session from being scanned twice, but a session can still come back: a failed tracker create puts it in the `.retry` sidecar, and a session whose signals no digest has shown yet goes into `.render` (below). Before 0.9, every signal in such a session was counted again in the next digest and offered to the tracker again — the same corrections five nights running.

`review nightly` keeps a signal ledger beside the processed file, `<processed-file>.signals`, one line per signal: `<first-seen date>\t<c|f|cf>\t<session modified>\t<kind>:<session id>:<hash>`. The hash is FNV-1a over the signal's own fields (a correction's text, an error's tool and message, …), so a signal keeps its identity when its session grows; the session id is part of it. Two flags, independent:

- `c` (counted): a written digest has rendered it. A signal without `c` is **new**: it is listed and counted in the next digest written, then gains `c`.
- `f` (filed): the tracker accepted it. Whenever creates are attempted, every signal without `f` in the sessions that run scans is offered — new or not — so a failed create (whose session stays in `.retry`) retries the next night without being counted again. A run without `--create-issues` still marks its sessions processed, as before 0.9, so turning creates on later does not go back to them.

A session whose new signals no written digest has rendered yet (a same-date rerun that preserved the earlier digest, or a failed digest write) goes into a second sidecar, `<processed-file>.render`, which widens discovery like `.retry`; the next digest written renders those signals once. Entries older than 90 days leave the ledger. A dry run reads the ledger but writes nothing; a run without a processed file keeps no ledger and behaves as before.

The digest header keeps its keys: `corrections:` … `patterns:` and `signals_captured:` now count **new** signals. Added lines count everything detected among the sessions this run scanned, new or already counted: `signals_detected:`, `corrections_detected:` … `patterns_detected:`. Those cover only sessions this run scanned, since sessions an earlier run already processed are skipped, so a third block gives the window total from the ledger: `signals_in_window:`, `corrections_in_window:` … `patterns_in_window:` count every counted signal whose session was last seen modified inside the review window (`--days`/`--since`, the same test the scan applies to transcripts), plus this run's new signals from sessions in the window. A fourth block, `signals_already_counted:`, `corrections_already_counted:` … `patterns_already_counted:`, is the part of `*_detected` the ledger already held as counted, seen again because a long session grew and was rescanned: signals an earlier digest rendered, and the history recorded unrendered when the session was baselined. None of them is rendered again, so `*_detected` minus `*_already_counted` is the new count, and `corrections_detected: 10` with `corrections_already_counted: 10` means nothing new, not ten dropped corrections. The block can overlap `*_in_window`: a counted signal whose session time falls in the window is in both, while baselined history has no session time and is in neither. P0 alerts and the persona rollup (headed `## Personas (detected)`) cover everything detected, since a P0 is a standing alarm. The CLI summary adds `(<n> detected, <m> in window)` and `--json` the `detected` and `in_window` objects.

### Persona and channel dimensions (fleet sessions)

Readers for chat-bot fleets (nanoclaw) stamp each handle with a **persona** (which bot: `jibot`, `bifbot`, …) and a **channel** (which group/surface). Every signal from those sessions carries both, digest bullets are prefixed `` `persona@channel` ``, and a **Personas** section rolls up per-bot counts — including bots that produced *no* signals, so the digest can say one bot needed four corrections this week and another needed none. The rollup also carries usage: summed `input_tokens` / `output_tokens` per persona, and a `cost_usd` sum (string-decimal, or null) only for sessions whose transcripts carried a cost field — cell transcripts have tokens but no cost, and jilog keeps no price tables, so fleet rows stay tokens-only. Digest persona lines append the usage as `— <in> in / <out> out tokens[, $<cost>]`. `review nightly --json` exposes the same rollup (counts + `input_tokens`, `output_tokens`, `cost_usd`) under a `personas` key. Coding sessions carry no persona or channel stamps.

Chat and coding sessions share one correction detector (jilog#1xmf): in either, a short user message after an assistant turn is usually a new request, an approval or plain conversation, so a correction needs corrective language (`no, …`, an imperative `don't`, `stop …`, `wrong`, `should never`, `revert`, `I meant`, …). Before 0.9 that requirement applied to chat sessions only, and coding sessions counted every 15–200 character reply.

### Health-pattern detectors

`Pattern` signals come from four pure-Rust detectors over the kernel-ish event stream of readers that implement `load_events` (amplifier, context-intelligence, pi, nanoclaw). Thresholds follow the amplifier context-intelligence signals-reference, tuned conservatively; the constants live in `crates/jilog-review/src/health.rs`.

| `pattern_kind`      | Fires when                                                        |
|---------------------|-------------------------------------------------------------------|
| `compaction_storm`  | ≥3 compaction events within a 10-minute window                    |
| `stuck_loop`        | Same tool called with identical arguments ≥4 times consecutively  |
| `resume_storm`      | ≥3 resumes of one session within 30 minutes                       |
| `iteration_runaway` | ≥150 tool calls with no intervening user message; sub-agent sessions (`0000000000000000-…`) are exempt |

Each `Pattern` carries an `evidence` string (e.g. `4 compactions 09:01-09:08`) that lands verbatim in the digest's Patterns section and in filed issues.

The runaway bar sits above the observed normal on purpose: 25–100 tool calls without a user turn is what an agent doing its job looks like (ruled 2026-09-01, jilog#42fd), and a sub-agent's call count measures the task it was handed, not its health — `stuck_loop` still covers it.

### Expected-noise filter

`Error` signals come from `role: tool` messages whose JSON content has `success: false`. Two classes are ruled expected and never emitted (no digest line, no issue — jilog#42fd): the `mode` tool refusing a switch or clear (`output.status: "denied"`, an `output.denied_mode` field, or a `*_denied` error code), and two content-free `bash` shapes — the bare `Command timed out after N seconds` sentence with no stdout or stderr (the bash tool echoes that sentence into a string `output`, and a string `output` counts as blank only when, ignoring surrounding whitespace, it is empty or is that sentence; any other text emits), and a nonzero integer `returncode` with no error text and blank stdout and stderr. The filter is an allowlist of those exact shapes: a `mode` error that is not a denial, a bash failure with any stderr or stdout (even a one-line banner), a structured error other than the message-only timeout object (`{"message":"Command timed out after N seconds"}`, which is how the bash tool reports a timeout), a field the shapes do not read, or an unfamiliar envelope is still emitted.

### Cost-weighted digests

Amplifier providers stamp `cost_usd` per LLM call into the session files jilog already reads. Readers with an event stream (amplifier, context-intelligence) sum `usage.{cost_usd,input_tokens,output_tokens}` across `llm:response` events per session; money math is `rust_decimal` end to end, never floats. Two things come out of this:

- A **Spend** section in the digest — total, per-role, and per-model breakdowns. Sub-agent roles are parsed from the session-id suffix (`<uuid>_<role>`). The section renders only when at least one scanned session carried usage data; unpriced models (cost `null`) count tokens but no dollars.
- A **week-over-week cost annotation** — a signal whose issue was already open before the run is a recurrence, and its digest line gains the summed cost of the sessions it recurred in: `(recurred in sessions totaling $4.20)`. Cost as weight: the recurring problems burning the most money surface first.

Boundary: jilog reports spend it **observed** in session files. It does not fetch prices, maintain rate tables, or reconcile with provider billing.

### Archive spend (agentsview)

With an `agentsview` reader configured, the nightly also runs `agentsview usage daily --json --breakdown --since <date−7> --until <date−1> --timezone <zone> --no-sync` and adds an **Archive spend** block to the Spend section: yesterday's total per agent, the trailing seven days per agent, and the five most expensive models. `<date>` is the digest date in the resolved zone: `JILOG_TZ`, then the top-level `timezone` in jilog.toml — an explicit value that is not an IANA zone is an error, not a fallback — then `TZ` when it names an IANA zone, then the system zone, and only when none of those is available does it fall back to UTC, with a warning. The block names that zone so it can be compared with a report bucketed on a different one:

```markdown
### Archive spend (agentsview)

- **Yesterday (2026-09-15)**: $332.138392 — codex $224.554060, claude $104.943456, cowork $2.640876
- **Trailing 7d (2026-09-09 – 2026-09-15, days in Asia/Thimphu)**: $2101.500000 across 7 day(s) — codex $1300.250000, claude $800.250000, cowork $1.000000
- **Top models (7d)**: `gpt-6-astra` $900.000000, `claude-opus-5` $700.500000, `gpt-5.6-sol` $400.000000
```

Costs come from agentsview's own pricing (integer `microdollars`, summed with `rust_decimal`); jilog still keeps no price tables. The daemon is probed first (`GET /api/v1/machines`) because `usage daily` answers from the local archive even when the daemon is down, and the CLI runs under `timeout_secs` in its own process group (a daemon mid-sync blocks the command for minutes; the nightly never waits on it). The block — and the `archive_spend` key in `--json` (`yesterday`, `week`, `week_from`, `week_to`, `timezone`; costs as decimal strings) — is absent when agentsview is not configured, the daemon is unreachable, the binary is missing, the call exceeds the timeout, the output is unparseable, or the window has no rows. None of those fail the run, and for a given digest date a host without agentsview emits exactly the digest and JSON it emitted before (two golden files under `crates/*/tests/golden/` pin the bytes); what the zone changes on such a host is only which calendar day an un-pinned run is dated.

### Expired workarounds (P0 candidates)

An environment workaround in use instead of a fix gets a row in a register: a markdown file whose `## Standing` table has at least the columns `Workaround | Hosts | Tracking | Owner | Added | Expires`, with `Expires` at most 30 days after `Added` (the format of jibot-code's `docs/operations/environment-workarounds.md`, which also carries `Upstream` and `Reviewed`). Columns are found by header name, so a register that adds or reorders columns still parses; a `Reviewed` column, when present, must hold dates no earlier than `Added`. List the registers in jilog.toml:

```toml
workaround_registers = ["~/repos/jibot-code/docs/operations/environment-workarounds.md"]
```

The nightly then reads each register and adds one line to **P0 Alerts** per row whose `Expires` date is before the digest date, and one per register it could not read or parse, so a broken register cannot hide an expiry:

```markdown
- **P0 CANDIDATE**: workaround `jibot-code#3x7y` expired 2026-11-26 (owner macct host): Codex cannot run shell commands on macct; ...
- **P0 CANDIDATE**: workaround register `~/repos/jibot-code/docs/operations/environment-workarounds.md` was not checked: cannot read: ...
```

These lines count in `p0_count`, and the frontmatter gains `workarounds_standing`, `workarounds_expired` and `workaround_register_problems`; `--json` gains a `workaround_registers` object, whose expired rows carry `upstream` and `reviewed` (null when the register has no such column). With no register configured the digest and JSON are unchanged. `jilog config check` reads each register's shape and warns, exit 1, on one it cannot read. The check is offline: it does not ask the tracker whether a tracking issue is still open.

---

## Example: a real digest

`jilog review nightly` writes `<digest_dir>/learning-digest-<YYYY-MM-DD>.md`. The format is byte-stable — downstream tooling greps these files, so detectors and the renderer preserve the exact layout shown here.

This is a real digest from the author's machine (2026-07-05, 7-day window, 348 sessions), trimmed to a few lines per section:

````markdown
---
date: 2026-07-05
signals_captured: 77
p0_count: 0
corrections: 12
errors: 56
workarounds: 6
deferrals: 1
patterns: 2
---

# Learning Digest — 2026-07-05

## P0 Alerts

_No P0 alerts._

## Corrections

- `842c45ce-77b2-4d72-b995-f2a10466eb40` — 'do granola re-auth'
- `842c45ce-77b2-4d72-b995-f2a10466eb40` — 'it looks like you skipped the dash.ito.com build'
- `842c45ce-77b2-4d72-b995-f2a10466eb40` — 'fix the launchd issue'

## Errors

- `0000000000000000-907abeae456d42fe_self` / `todo`: {"message":"Todo 0 missing required fields (content, status, activeForm)"}
- `842c45ce-77b2-4d72-b995-f2a10466eb40` / `bash`: {"error":null,"output":{"returncode":101,"stderr":"error[E0308]: mismatched types","stdout":""},"success":false}
- `ee58d934-1049-4da0-b5b3-9a00f50efcc7` / `read_file`: ~ was not expanded; use $HOME

## Workarounds

- `0000000000000000-79f0e43ee2304cdb_self` pattern=`TODO`: 'All data collected. Let me update the todo list and finalize — this is the "nothing new to process" path.'

## Deferrals

- `ae5a0552-47f6-4030-af78-09fe71542d3d` pattern=`next session`

## Patterns

- `842c45ce-77b2-4d72-b995-f2a10466eb40` kind=`iteration_runaway`: 212 tool calls without a user message 04:02-05:38
- `ee58d934-1049-4da0-b5b3-9a00f50efcc7` kind=`stuck_loop`: `bash` x6 identical arguments 01:35-01:54

## Spend

- **Total**: $441.83598225 across 323 of 347 session(s) with usage data
- **Tokens**: 127488222 in / 1619003 out

### Spend by role

- `(root)`: $68.89777650
- `joi-gtd-morning-runner`: $5.59667100
- `self`: $364.83495800

### Spend by model

- `claude-haiku-4-5-20251001`: $0.62172475
- `claude-opus-4-8`: $439.32940550
- `claude-sonnet-5`: $1.88485200
````

The frontmatter is machine-parseable. A common downstream check is "did yesterday's digest go silent on P0?" — `yq '.p0_count' learning-digest-*.md` gives a per-day series. The Patterns lines are the health detectors at work (a root session ran 212 tool calls without a user turn; another retried one `bash` call six times unchanged), and Spend is what those 347 sessions actually cost, split by sub-agent role and model.

---

## Example: dry-run output

`--dry-run` skips writing the digest file and skips creating issues, but still prints the summary counts. Useful for tuning detectors or inspecting a fresh window before letting it touch the tracker (real output, same run as the digest above):

```
$ jilog review nightly --dry-run --since 7d
12 corrections, 56 errors, 6 workarounds, 1 deferrals, 2 patterns, 0 P0 alert(s), 348 session(s) scanned
Spend: $441.83598225 across 323 of 347 session(s) with usage data
```

Add `--json` for the machine-readable version — same counts plus per-tool P0 session lists, the spend breakdown, and refs for any issues created.

---

## Example: issues filed from a digest

When the tracker isn't `none` and `--dry-run` is off, each signal not yet filed becomes an issue. `Tracker::create` checks `list_open()` first and returns the existing handle if a matching open issue is already filed, so re-running the same window doesn't churn duplicates.

The issue title is built by `signal_title()` (see `crates/jilog-review/src/tracker.rs`):

```
[jilog/correction] <session_id>: <truncated context>
[jilog/error]      <tool_name>:  <truncated message>
[jilog/workaround] <pattern>:    <truncated context>
[jilog/deferral]   <session_id>: <truncated item>
```

With `tracker.type = "kata"`, a run fetches the full open and closed listings once (`kata list --limit 0`, memoized for the run; kata >= 0.14.1 required for `--limit 0`), then shells out to `kata create` once per signal not yet filed. The digest reference in the body is the run's real digest file (the configured `--digest-dir`, tilde-contracted, with the same date as the digest filename; the CLI default without a config zone is `~/.jilog/digests`). This is the exact invocation jilog builds for a `bash` failure that printed to stderr, on a host whose digest dir is `~/.amplifier/health`:

```console
$ kata --project jilog --json create \
    "[jilog/error] bash: cargo test: error[E0308]: mismatched types" \
    --body "Detected by jilog review pipeline on 2026-05-09.

## Source
- Session: 0e91a2b4-7d3f-4e2a-9c1b-44a7f3d8a1e2
- Kind: error
- See \`~/.amplifier/health/learning-digest-2026-05-09.md\` for the full digest window this signal came from.

## Signal
Tool: bash
Message: cargo test: error[E0308]: mismatched types" \
    --label jilog --label jilog:error \
    --idempotency-key "[jilog/error]-bash:-cargo-test:-error[E0308]:-mismatched-types" \
    --priority 3
```

Priorities are fixed per kind: corrections and patterns file at priority 2; errors, workarounds and deferrals at 3. Errors are not P1 because an auto-filed error signal is unreviewed — most are one-off session failures — and a P1 is the triager's call after reading the issue, never the detector's (jilog#vs28). The idempotency key is the whitespace-slugged title, so re-filing the same signal is a no-op at the kata daemon even if the `list_open()` dedup pass misses.

Recurrence reopens rather than duplicates — when the close was a completion claim. If a **closed** kata issue carries the same title and its `closed_reason` is `done`, jilog reopens it, then adds a `Recurred on <date> — closure may have been premature.` comment and the `jilog:recurred` label. The reopen is fail-loud; the comment and label are advisory best-effort (a failure there is logged as a warning, never re-queued — retrying would hit the open-title dedup before ever reaching the annotations). A match closed `wontfix`, `duplicate`, `superseded`, or `audit-no-change` is a recorded decision, not a claim that the problem went away: jilog returns that issue's ref untouched — no reopen, no comment, no label — and the digest links the signal to it (jilog#42fd). A closed row with no `closed_reason` at all is treated the same way: every closed row on a kata ≥0.15 daemon carries the field, so its absence is schema drift, and drift must never turn back into a mass reopen.

The next nightly run that observes the same `cargo test` failure will see the existing `[jilog/error] bash: cargo test: error[E0308]: mismatched types` issue in `list_open()` and **not** file a duplicate — it will return the same `IssueRef`, which is what the digest links back to.

---

## Recurring patterns we've actually seen

Examples of the kinds of things the pipeline tends to surface, drawn from real runs against Amplifier and Claude Code transcripts (paraphrased here to avoid leaking session content):

- **`P0 ALERT bash`** — agents hitting the default 30-second timeout on long-running builds, tests, or `find`, when the timeout came with partial output (a bare timeout with no output is filtered before aggregation — see the expected-noise filter). The fix is invariably one of `timeout=`, `run_in_background=true`, or "scope this to a directory."
- **`workaround [for now]`** — feature work that landed with a hardcoded config value waiting for an env-var or settings plumbing pass.
- **`workaround [TODO]`** — error paths the assistant explicitly flagged as incomplete; these are the highest-signal source of follow-up tickets.
- **`correction`** — short user pushbacks like *"wrong path"*, *"that's the old API"*, *"don't auto-resolve conflicts"*. Each one is a signal that some piece of context (a skill, an `AGENTS.md` note, a frontmatter convention) wasn't loaded or wasn't followed.
- **`error read_file: ~ was not expanded`** — recurring tilde-expansion bugs in tool surfaces; the fix is to either pass an absolute path or use `$HOME`.

The point of the nightly review is not that any single one of these is interesting in isolation — it's that the **same** signal showing up across many distinct sessions is a load-bearing operational fact. P0 aggregation turns "annoying-but-tolerable" into "file an issue tonight."

---

## Commands

```bash
jilog review nightly [--json]       # Nightly learning digest + issue filing
jilog config check                  # Which readers feed errors/patterns; exit 1 if raw signals are filed
jilog query [--since N] [--json]    # Filter ledger events
jilog spool emit                    # Producer: this host's new segments -> spool
jilog spool ingest                  # Authority: spool -> deduped fleet store
jilog spool status                  # Spool counts + emit cursors per zone
```

### Fleet replication (`jilog spool`)

One logical ledger across many machines, no server. Every host emits its
own segments into a spool directory that your existing file sync
(Syncthing) already replicates; a single always-on authority ingests —
validate, dedup, commit — into a fleet store only it writes. Configure
the spool per zone; only the authority sets `fleet_store_path`:

```toml
[[zone]]
id = "public-ops"
ledger_path = "~/switchboard/ops/ledgers/public-ops"
# spool_path defaults to <ledger parent>/spool/<zone-id>
# AUTHORITY MACHINE ONLY:
fleet_store_path = "~/switchboard/ops/ledgers/public-ops-fleet"

[[zone]]
id = "public-ops-fleet"
ledger_path = "~/switchboard/ops/ledgers/public-ops-fleet"
spool = false
# index defaults to ~/.jilog/index/public-ops-fleet.sqlite (local disk,
# NEVER inside the synced tree); override with index_path = "..."
```

Add the fleet store as a read-only `[[zone]]` on every machine and
`jilog query --zone public-ops-fleet` sees the merged, deduplicated
history anywhere. The `spool = false` flag is required on that mirror
zone: without it, every host's `spool emit` would re-emit the synced
fleet mirror into an orphan spool of its own. It also moves the zone's
SQLite index to a LOCAL default (`~/.jilog/index/<zone-id>.sqlite`) —
a SQLite file must never live inside a synced tree, where a background
sync of a mid-transaction db ships corruption. Each consumer builds its
own local index: `jilog query` refreshes it lazily on mirror zones, and
on the authority `spool ingest` refreshes it right after committing.
Emit rescans every own-host segment on every run (O(segments), a read
per segment) and is idempotent through two layers — spool
content-compare and store dedup; the cursor is only a status high-water
mark, so losing it costs nothing.

Planned (the ledger crates already support them; CLI wiring pending): `supervise` (wrap tasks with ledger events + retry), `review sessions`, `issues list`, `issues pending`, `rebuild`, `status`.

---

## Event model

Ten core event classes. All stored as append-only segment files; nothing is deleted.

| Class | When |
|---|---|
| `ingest` | Content arrived |
| `route` | Content directed to destination |
| `decision` | Human or system decision |
| `state_change` | Object state transition |
| `health` | System health observation |
| `delivery` | Notification delivered |
| `projection` | Projection refreshed |
| `note_meta` | Operational note lifecycle |
| `review` | Nightly review run |
| `learning` | Pattern extracted from session |

---

## Crates

| Crate | Purpose |
|---|---|
| `ledger-core` | Event types, segment format, CRC32 integrity, zone store |
| `ledger-sqlite` | Rebuildable SQLite projection, event queries |
| `ledger-spool` | Cross-machine transport with dedup and integrity checks (wired via `jilog spool emit`/`ingest`) |
| `jilog-review` | Nightly review engine: `Reader` + `Tracker` traits, signal detectors, digest renderer |
| `jilog` | CLI binary: review, query (supervise/issues/status planned) |

Built-in readers and trackers live as modules within `jilog-review`. Implement the `Reader` or `Tracker` trait to add your own without forking.

---

## Used by

- **opsctl** — Joi Ito's private personal AI infrastructure control plane, uses jilog as its ledger substrate and extends it with manifest validation, claims, and Joi-specific readers. Migration to jilog as an external dependency in progress.
- **deshi** — *(planned)* Executive assistant by Tatsuya Ishibe / [isbtty/deshi](https://github.com/isbtty/deshi).

---

## License

MIT
