# The tmux pane probe fails in a non-UTF-8 locale (jilog#d35r)

Date: 2026-12-09. Kata: jilog#50x7 (review), jilog#d35r (this defect).

## Problem

`reader_pipeline::missing_hook_state_flows_through_the_reader` has failed on
GitHub Actions since the test landed, and passes on every developer Mac.
jilog#d35r guessed at a tmux or `/proc` difference on Linux. The cause is the
locale, and it is a defect in the reader, not in the test.

`LiveHookProbe::pane_cwd` (`crates/jilog-review/src/readers/worker_signals.rs`)
asks tmux for two values in one call:

    tmux -L <socket> display-message -p -t %<pane> "#{pane_dead}\n#{pane_current_path}"

and reads the reply as two lines. When the tmux client does not consider its
terminal UTF-8, which it decides from `TMUX` being set, then `LC_ALL`,
`LC_CTYPE` and `LANG`, tmux
sanitizes what `display-message -p` prints: every control byte and every
non-ASCII character becomes `_`. The reply is then one line, `0_/path`, the
first line is not `0`, and the probe returns `None`.

Measured on tmux 3.7c on macOS, 2026-12-09:

- `LC_ALL=en_US.UTF-8`: `0\n/private/tmp\n`
- `LC_ALL=C`, `LANG` unset: `0_/private/tmp\n`
- `LC_ALL=C` with `tmux -u`: `0\n/private/tmp/...ö...\n`, newline and
  non-ASCII path intact
- `env -u TMUX -u LANG -u LC_CTYPE LC_ALL=C cargo test -p jilog-review --test
  reader_pipeline missing_hook_state` fails at the same assertion as CI
  (`left: 0, right: 1`).

Consequences:

1. CI is red on `main`, so every pull request merges over a failing check and
   a second failure would be invisible.
2. `None` from the probe suppresses the `codex_missing_hook_state` finding by
   design ("could not confirm"). A nightly run started by a service manager
   usually has no `LANG`, so the detector cannot fire there at all. It has
   been silent where it matters, without an error.
3. Without `-u` a worktree path with a non-ASCII character is also mangled,
   and would read as "the pane left the worktree".

## Success criteria

1. `pane_cwd` returns the pane's directory whatever locale the jilog process
   inherited, including a path with a non-ASCII character.
2. A regression test fails on the old command line and passes on the new one
   on macOS and on Linux, without depending on the locale of the machine that
   runs the suite.
3. `cargo test` for the workspace is green on GitHub Actions for the pull
   request and on `main` after the merge.
4. No behaviour change for a UTF-8 locale: same findings, same silence rules.

## Approach

Pass `-u` to the tmux client in the probe. `-u` tells tmux the client
supports UTF-8 regardless of the environment, which turns the sanitizing off:
the newline survives and so does a non-ASCII path. The format string and the
two-line parse stay as they are.

To make the command testable, build it in one function,
`pane_cwd_command(socket, pane) -> Command`, and parse the reply in another,
`parse_pane_cwd(&str) -> Option<String>`. `pane_cwd` composes them with the
existing `run_bounded` timeout and the `unresponsive` cache.

Regression test, in the module's unit tests, `#[cfg(unix)]`: start a tmux
server on its own socket in a temporary directory whose name contains a
non-ASCII character, build the probe's command, set `LC_ALL=C` and remove
`LANG`, `LC_CTYPE` and `TMUX` on that `Command` only (never on the test
process). `TMUX` matters: a tmux client that finds it set assumes UTF-8
whatever the locale says, so a suite run from inside a tmux pane would pass
against the unfixed command. Then
run it, and assert the parsed directory resolves to the same directory. A
drop guard kills the server, as `tests/reader_pipeline.rs` does for its own
(jilog#kqs6). The existing end-to-end test then also passes on a runner with
a C locale, which is what CI is.

## Alternatives considered

- **Two tmux calls, one value each.** Works for the newline but costs a
  second process per candidate, leaves the non-ASCII path mangled, and the
  two answers can describe different moments.
- **A printable separator (`0 /path`) parsed with `split_once`.** Fixes the
  newline, still mangles a non-ASCII path.
- **Set `LC_ALL` on the child.** Depends on a UTF-8 locale being installed
  under a name we would have to guess; `C.UTF-8` is absent on older macOS.
  `-u` asks tmux directly for the behaviour we need.
- **Fix only the test (export a UTF-8 locale in the workflow).** Turns CI
  green and leaves the detector dead under a service manager.

## Blast radius and rollback

One reader, one command line. The probe runs only for a candidate that has
passed every other condition, so the change can only add findings the rule
already intended to produce. Expect `codex_missing_hook_state` to start
appearing in a nightly digest where it was silent; that is the fix working.
Rollback is a revert of the one commit.

Assumes: tmux on every host is 1.8 or later (`-u` is far older than
`#{pane_dead}` in a format, which the probe already needs).

## Out of scope

- The second failure jilog#d35r names,
  `util::timeout_tests::run_with_timeout_returns_inside_the_deadline_when_a_descendant_holds_the_pipe`,
  was seen once, on 2026-11-01, and not in the 30 runs since. It stays
  described in the issue's close message and gets its own issue if it recurs.
- Every other finding of the jilog#50x7 review. Each is filed separately.

## Open questions

None.
