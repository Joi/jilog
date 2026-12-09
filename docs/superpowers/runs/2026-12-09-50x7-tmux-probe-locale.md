# Run: 50x7-tmux-probe-locale
Instruction: Read TASK-jilog#50x7.md in this worktree root, then run `kata show jilog#50x7` and follow the brief and the dispatch rules (/do-it, starting rung floored at medium; review jilog and opsctl, design, deploy, report; this issue's own code deliverable is ONE small jilog change, recommended: the red CI of jilog#d35r).
Stage: done
Rung: medium (start-floor medium: dispatch floor. Evaluator verdict: light, hard-trigger none, BR0 REV1 NOV0 INT0 FC1 = 2, Lens: none; the dispatch brief floors a dispatched run at medium, and the higher floor holds)
Spec: docs/superpowers/specs/2026-12-09-50x7-tmux-probe-locale-design.md   Plan: docs/superpowers/plans/2026-12-09-50x7-tmux-probe-locale.md
Agency project: — (no mcp__agency__* tools in this session; executed directly, see Notes)
Kata: jilog#50x7 (code deliverable closes jilog#d35r)
Last reviewed: spec 8b45f768e612ea2181c90792bc1d6fa0bbfbf73d (pass 1, final; fix is doc text, no delta owed at medium)
Last reviewed: plan a8eccf9c776e8d8fd25c90ef706c88e3b4226e2a (pass 1, final; fix is doc text)
Last reviewed: code:A 78a325feda3efc752eb1a91fd5a7f8e694fce4ad (whole branch, pass 1, final) +fix 332297a +fix 7638b4f (both test-only)
Pre-handoff review: — (not repoman-managed)

Wall-clock limit: 6 hours from dispatch for review, design and report (brief).
Review shape: one independent pass per artifact; one delta only when a BLOCKER fix changed behaviour.
Completion check: `cargo test` green on GitHub Actions for the pull request, and the report URL posted on jilog#50x7.

## Scorecards
Pass 1 [spec]: 1B/1S/0C/0R · fixed -/- · velocity = (—→2, escalation no)   (fresheyes gpt-6.1-sol/high, run 20261209-052816-af80b7, snapshot 8b45f76. BLOCKER: the regression test passes unfixed when TMUX is set, because a tmux client then assumes UTF-8 → FIXED: the test removes TMUX from the child, spec and plan say why. SUBSTANTIVE: the snapshot commit's message is "do-it review snapshot" → REBUTTED: the snapshot is a dangling review commit that never lands; the real commit carries a descriptive message.)
Pass 1 [plan]: 1B/0S/0C/0R · fixed -/- · velocity = (—→1, escalation no)   (fresheyes gpt-6.1-sol/high, run 20261209-053217-1505e9, snapshot a8eccf9. BLOCKER: A4 passed tmux's `%0` straight to a builder that adds its own `%` → FIXED in the plan text: strip it with pane_number first, which the test already did.)
Pass 1 [code:A]: 1B/0S/3C/0R · fixed -/- · velocity = (—→4, escalation no)   (whole branch origin/main...78a325f. Stage 2 fresheyes gpt-6.1-sol/high, run 20261209-053526-bd9c08: one major, the test guard's Drop called a helper that panics when tmux cannot be spawned, so a failed setup would double-panic and abort the test process → FIXED in the next commit by a non-panicking kill-server; test-only, no behaviour change, so no delta pass is owed. Stage 1 subagent: approve, 0B/0S/3C: duplicated test guard (a unit test cannot import the integration test's), an unevenly wrapped comment, internal refs in this ledger (the existing convention); all three left.)

## Chunks
- [x] A — tmux pane probe survives a non-UTF-8 locale (code + regression test)

## Notes
- CI, pull request 18: run 48283220987 on 332297a failed in the new unit test's setup, not in the probe: on the Linux runner a pane created with `new-session -c <dir with a non-ASCII name>` reported the caller's directory. Whether that is tmux 3.4 with a non-ASCII `-c` path in a C locale or a race before the child's chdir is not established; the end-to-end test, which uses `-c` with an ASCII path, passed. 7638b4f starts the server inside the directory instead. Run 48283664649 on 7638b4f: success, the first green run of the whole suite on this branch line since 2026-11-01.
- Commits after the reviewed sha 78a325f change test code only (`git diff 78a325f..7638b4f -- crates` touches `mod tests`), so no delta pass is owed.
- A5, the test bites: with `-u` removed from `pane_cwd_command`, `pane_probe_reads_the_directory_in_a_c_locale` fails with `unparsed reply: "0_/…/w_rk\n"`; with `-u` restored it passes. Also passes with `TMUX` set in the test process, since the child's is removed.
- Verification before commit: `cargo test --workspace` green (346 lib tests in jilog-review, 7 in reader_pipeline); `env -u TMUX -u LANG -u LC_CTYPE LC_ALL=C cargo test -p jilog-review --test reader_pipeline` green, which is the jilog#d35r failure reproduced on macOS before the fix.
- Skip-temptations: wanted to skip the plan pass for a 40-line fix; ran it anyway, and it and the spec pass each found a real defect in the test design.
- `cargo fmt --all` rewrites 46 files on main; it was run once by mistake, reverted with `git checkout`, and nothing but this chunk's lines changed.
- Agency MCP tools are not present in this session; the single chunk is executed directly, as run 1xmf recorded for the same reason.
- The review, design, deploy and report halves of jilog#50x7 are not code in this repo; they are tracked in kata comments and the published report, not in this manifest.
