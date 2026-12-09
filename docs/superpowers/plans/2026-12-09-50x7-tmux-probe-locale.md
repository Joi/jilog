# Plan: the tmux pane probe survives a non-UTF-8 locale

Spec: `docs/superpowers/specs/2026-12-09-50x7-tmux-probe-locale-design.md`.
Kata: jilog#50x7; closes jilog#d35r. One chunk, one commit.

## Chunk A — probe command, parse, regression test

File: `crates/jilog-review/src/readers/worker_signals.rs`.

- [ ] **A1. Command builder.** Above `impl HookProbe for LiveHookProbe`
  (now at line 671), add

      fn pane_cwd_command(socket: &str, pane: &str) -> Command

  returning `tmux -u -L <socket> display-message -p -t %<pane>
  "#{pane_dead}\n#{pane_current_path}"`. `-u` goes first, before `-L`: it is
  a client option, not an option of `display-message`. The doc comment says
  why: without it a client in a non-UTF-8 locale gets `_` for the newline
  and for every non-ASCII byte of the path (jilog#d35r).
- [ ] **A2. Parser.** Add `fn parse_pane_cwd(reply: &str) -> Option<String>`
  holding the existing rule unchanged: first line trimmed must be `0`, second
  line trimmed must be non-empty.
- [ ] **A3. Compose.** `LiveHookProbe::pane_cwd` (lines 672–696) keeps the
  `unresponsive` check, calls `run_bounded(pane_cwd_command(socket, pane),
  Duration::from_secs(15))`, records the socket as unresponsive on `None`,
  returns `None` on a non-zero exit, and otherwise
  `parse_pane_cwd(&String::from_utf8_lossy(&output.stdout))`.
- [ ] **A4. Unit tests** in the file's `mod tests`:
  - `parse_pane_cwd_reads_a_live_pane_only`: `"0\n/w\n"` → `Some("/w")`;
    `"1\n/w\n"`, `"0\n\n"`, `"0_/w\n"`, `""` → `None`. The `0_/w` case pins
    that a sanitized reply stays silent instead of being misread.
  - `pane_probe_reads_the_directory_in_a_c_locale`, `#[cfg(unix)]`: create a
    `tempfile::tempdir()`, inside it a directory named `wörk`; start
    `tmux -L jilog-test-<pid>-locale new-session -d -c <dir> sh` behind a
    drop guard that runs `kill-server`; ask tmux for the pane id (`%0`),
    trim it and strip the `%` with `pane_number(...)`, as the reader does
    before it builds the target, since the builder adds the `%` itself; build
    `pane_cwd_command(socket, pane)`; on that `Command` only call
    `.env("LC_ALL", "C").env_remove("LANG").env_remove("LC_CTYPE").env_remove("TMUX")`
    (a client that finds `TMUX` set assumes UTF-8 whatever the locale, so
    without the last one the test passes unfixed inside a tmux pane); run it
    with `run_bounded`; assert the exit is success and
    `parse_pane_cwd(stdout)` is `Some(cwd)` with
    `same_directory(&cwd, <dir>)`. The test process's own environment is
    never changed, so it is safe beside the other tests.
- [ ] **A5. Prove the test bites.** Temporarily drop `-u` from A1, run
  `cargo test -p jilog-review pane_probe_reads_the_directory_in_a_c_locale`,
  confirm it fails; restore `-u`, confirm it passes. Record both in the
  manifest.
- [ ] **A6. Docs.** `docs/codex-worker-signals.md`: where it describes the
  live pane probe, one sentence that the probe passes `-u` so the result does
  not depend on the locale of the process that runs the nightly. Skip if the
  document does not describe the probe's command.

## Verification

    cargo test --workspace
    env -u TMUX -u LANG -u LC_CTYPE LC_ALL=C cargo test -p jilog-review --test reader_pipeline missing_hook_state

No `cargo fmt` or clippy step: the workflow runs neither, and the tree is not
rustfmt-clean (`cargo fmt --all` rewrites 46 files), so new code is written
in rustfmt's style by hand and no other line is reformatted.

The last line is the failure jilog#d35r describes, reproduced on macOS; it
must pass. Then the pull request's GitHub Actions run (ubuntu-latest) must be
green: that is the deciding check, since it is the environment that failed.

## Acceptance

- Both commands above pass locally.
- The pull request's `Rust` workflow run is green.
- After the merge, the `main` push run is green.
- A5's fail-then-pass is recorded.

## Rollback

`git revert <commit>`; the probe goes back to returning `None` outside a
UTF-8 locale, which is silent, not wrong.

## Order of work after the chunk

1. Commit (code, test, spec, plan, manifest).
2. One independent review of the whole branch
   (`git fetch origin && git diff origin/main...HEAD`) in parallel with the
   Stage 1 pass.
3. Push the branch, open the pull request, wait for CI, merge
   (ruling jibot-code#39wn: unmanaged repo, the opening session merges).
4. Close jilog#d35r on the merge commit.
