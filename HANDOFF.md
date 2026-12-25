# Handoff

Last updated: 2026-12-25 (release 0.9.0 PR #118: first review ACCEPT, second REJECT for the install window between merge and tag — `cmux-herdr-fetch` now falls back to the newest published older release from the changelog; minors of both reviews fixed). Read docs/superpowers/specs/2026-12-16-native-sync-design.md first.

```toon
work[7]{order,item,branch,state}:
  1,Compatibility with Herdr 0.9.5 and cmux 0.65.2,fix/herdr-095-compat,merged
  2,Reconnect and restore,feat/reconnect,done
  2b,Small safety fixes after it,fix/reconnect-leftovers,merged as part of #101
  3,Divider resizing,feat/divider-resize,merged as #100 including its pause fixes
  4,Two-way layout sync,feat/layout-sync,merged as #110
  5,Multi-machine navigation,feat/multi-machine,merged as #99 including its late-judgement and error-resilience fixes
  6,Version PR and notes (no tag without the maintainer's go),chore/release-0.9.0,release PR #118 prepared; tag and publish are the maintainer's decision
```

## Release PR #118 review state (2026-12-25)

Two independent reviews ran on the pre-fix head. First (gpt vendor): ACCEPT with
minors — leftover `(unreleased)` README label, missing CHANGELOG link refs for
0.9.0, no 0.8.1/0.8.2 changelog sections, install window risk noted as minor.
Second (gemini vendor): REJECT with one BLOCKER — between the version merge and
the maintainer's tag, fresh plugin installs hard-fail because `bin/cmux-herdr-fetch`
looks for release assets that do not exist yet, plus a dangling `mouse-check.md`
reference in the E2E report.

Fixes on the branch now, each test-first where it is behavior:

- BLOCKER: `cmux-herdr-fetch` falls back to the newest published older release
  the changelog records when the preferred tag has no assets yet, so installs
  keep working in the merge-to-tag window; checksum verification is identical
  on the fallback path (tests/fetch_bootstrap.rs: two new behavior tests, red
  before the fix, green after).
- README label, CHANGELOG link refs and 0.8.1/0.8.2 sections, E2E report
  reference: corrected.
- README and docs/de now document the fallback.

PR #118 head `138b993cdc39d1765ad4e81520001868b11a8149`: full gate green,
live E2E 26/26 on the exact head, both new behavior tests green (red before
the fix). The two round-1 verdicts cover the older head `e9824e9d…` and are
invalidated by this commit; a fresh review round of `138b993` runs next.
Landing additionally waits on the sa-1 decision about the b30eb99e (#110)
review, which this worker does not own.

## Flaky tests (#106, #107) — fixed in #108

The parallel-load flakes of the cmux restart and divider suites had three root
causes, fixed in `tests/cmux_restart.rs`, `tests/divider_sync.rs` and
`tests/fake_cmux.py`:

- Watch tests ran with a 3 s lease against production's 45 s. One scan turn
  under load outlives that, so the lease expired mid-cycle. Default test TTL is
  30 s now; only the two failover tests that are about losing the lease pin 3 s
  (`watch_with_lease`). Process death is noticed through `pid_alive` regardless
  of TTL — the short pin is only for the SIGSTOP cases.
- `a_write_that_herdr_has_left_behind_is_not_sent` raced wall clocks. The fake
  cmux has a one-shot write gate (`<name>.entered`/`.release`/`.done` sentinel
  files inside the flock) that orders drag-back and write deterministically.
- 44 heavy tests at once fork-stormed the host until `ps` exceeded its 10 s
  timeout. `Run::start` takes a host slot now: at most 4 runs at once
  (`CMUX_HERDR_TEST_RUNS_AT_ONCE` overrides). Verified 44/44 and 16/16 green in
  parallel on the loaded host the issues came from.

## Abandoned worktrees — cleaned up 2026-12-23

The pre-squash branches of #99/#100/#101 (feat/divider-resize, feat-multi-machine,
fix/reconnect-leftovers, w33-cleanup) plus the merged dependabot seat
(agent/95-...) are deleted. Their fix commits looked unmerged, but every one is
in main: squash merges rebase the content, so `git branch --contains` can never
find them — judge by content (reverse-apply or semantic presence), not by hash.

## Multi-machine

`machines open` and `machines watch` make and update the groups
(`src/machine_group.rs`), `machines.json` in the state directory says which cmux
workspace belongs to which Herdr workspace. `tests/machine_groups.rs` has the outages,
with `tests/fake_ssh.py`. The same was run over a real ssh to a Linux machine with a
disposable session and the isolated copy of cmux 0.65.2.

Open: no service starts `machines watch` by itself. Workspaces keep the order in which
they were made. The screen of a viewer shows one pane, not the splits of the workspace.

The viewer now keeps its terminal open and drops input after the shown pane closes.
Otherwise cmux closes the last terminal's workspace before `machines watch` can
retarget it. Startup also retries an unavailable catalog without accepting a different
session for the same profile. The PTY regressions and both machine suites passed on
Linux. Repeat pane close, offline startup and typing, and focus restoration in the
isolated cmux app on the final commit; these tests do not exercise actual cmux
child-exit or focus behavior.

## Tasks (Beads)

The board is maintainer-only: `bd` in server mode against the Homelab Dolt
server, database `cmux_herdr`, prefix `cmux-herdr`. Only `.beads/` config is
tracked; the data stays on the server, because this repo is public.
`dolt.local-only` disables `bd dolt push/pull`, `bd sync` and
`bd dolt remote add`; do not add federation peers or a `bd backup`
destination either, and export only to stdout or outside the repo. The
tracked `prepare-commit-msg` does nothing on purpose: bd's own writes an
`Executed-By` trailer when `BD_ACTOR` is set. If `bd hooks install` overwrites
it, restore the tracked file. A client supplies
host, port, user and password through `BEADS_DOLT_SERVER_*` and
`BEADS_DOLT_PASSWORD`; on the maintainer's machines a `bd` wrapper injects
them. In a worktree, `bd` resolves its own `.beads/`. Never run `bd init`
here: the board exists, and from a worktree without `.beads/` it writes into
the main checkout.

## Packaging

v0.8.2 is published from release/0.8.x and main carries its packaging version. Main reconnect and restore remain unreleased. The viewer PATH was checked in the untouched cmux 0.65.2 app, opened with `PATH=/usr/bin:/bin`, with a Herdr session of its own: v0.8.1 failed, v0.8.2 showed both panes, took typing and followed a new and a closed tab.

## Gotchas

- An empty `tab_index` of a viewer means that its place in cmux is not agreed yet
  (#114). Two-way layout sync (#110) must not read a cmux order without one as a move
  by a person.
- Tab order (#114, merged as #119) was checked in the untouched cmux 0.65.2 app with a
  Herdr session of its own: `watch` 0.8.2 kept four tabs in reverse after their
  workspace came to the front, main sorted them after 25 to 28 seconds. A new tab showed
  up in order after about 2 seconds; in one early run it was not there after 30.
- `machines_shows_the_state_and_the_workspaces_of_each_one` fails on a Mac with Herdr
  from Homebrew: its machine without `herdr` finds the real one. CI has none.
- An empty cmux resize reply does not establish agreement. The next projection
  reads the divider again before deciding whether another resize is needed.
- The snapshot a projection runs on can be seconds old when Herdr sends an event
  for every step of a drag and cmux answers slowly. Before every divider write
  the projection re-reads the live ratio and writes that one instead: a write
  must never put back a position the person has already left behind. When that
  read fails there is no write at all: a failed read is no answer and no change,
  and the next run tries again.
- A write whose answer never came (uncertain Herdr write, empty cmux reply) is
  looked up before it is sent again; a repeat only matches what it looks up, so a
  lost answer never moves the divider twice. After two fast drags cmux can report
  any position the chain of moves passed through, so `Divider` keeps that chain
  and a match against any of its entries is a stale read, not a new drag.
- The periodic resync of `watch` is housekeeping: it does not reset the idle
  clock of the dividers, or the quiet minute after which a selected workspace is
  polled every 3 seconds would never come.
- Dividers: `src/divider_sync.rs` finds what moved in cmux, the projection moves cmux. The
  failure cases are tests in `tests/divider_sync.rs`. `tree` in cmux shows an old position
  for a while after a resize, so a position only counts as a change when it is neither the
  one from before our move nor younger than a second.
- Dividers in the isolated copy of cmux 0.65.2 with a real Herdr: both directions, a drag in
  a Herdr window, a move on both sides, a hidden workspace and a cmux restart, each followed
  by 10 seconds without a write. The move in cmux was `workspace.equalize_splits`, which
  sends no event either. Nobody dragged with a real mouse, and the untouched app, an older
  cmux and several watches on real cmux were not tested for this.
- The fake Herdr now really carries out `layout.set_split_ratio` and refuses a split it
  does not have, and `fake_cmux.py` has `fake-drag` for a move without an event.
- Reconnect, Herdr side: the failure cases are tests in `tests/viewer_terminal.rs` and
  `tests/event_stream.rs`, and `e2e/live.sh` repeats a stop, a kill -9 and a freeze with
  a real Herdr. It passed with 0.9.5 on Linux and macOS and with 0.8.2 on Linux. The
  same three were run with viewers in the isolated copy of cmux 0.65.2. A dead or
  silent forward and a replaced socket file were only tested with fakes, not over ssh.
- Reconnect, cmux side: the failure cases are tests in `tests/cmux_restart.rs`, and
  `e2e/live.sh` repeats four of them with real shells and a fake cmux. A quit and a new
  start with session restore, a busy tab, `sh` and `zsh` prompts, two watches and a stopped
  watch were also run in the isolated copy of cmux 0.65.2. A real sleep, a crash of cmux
  and the untouched app were not tested for this, and no real cmux older than 0.65.2.
- A continuation prompt looks like a prompt: the shell leads its terminal and the line
  editor is on. Only the text tells them apart (`ends_with_empty_prompt`). Test it with a
  shell that is older than 10 seconds; earlier typing is not noticed.
- Whoever carries out a restore request deletes its file. Otherwise a `watch` that takes
  over later does it again and drops what a person typed meanwhile.
- Both safety fixes ran in the isolated copy of cmux 0.65.2 with a real Herdr: open
  heredocs in `sh` and `zsh` stayed over `mirror` and `watch`, empty prompts got their
  viewers, `restore` brought the rest back, and `sync` and `watch --pills-only` kept their
  workspace over a restart. The version before failed both. The takeover of a restore
  request was only tested with fakes.
- `tests/cmux_restart.rs` has short time limits. On a build host with a load far above its
  cores some `watch` tests fail, on main as well; run it again when the host is calm.
- The plugin must look at a socket file only once to call it refused (`is_refused`). Two
  looks made a file that came or went between them look refused. The fake Herdr puts its
  socket in place with the final mode for the same reason; whether the real one shows it
  earlier for a moment was not checked.
- macOS throttles a hidden cmux about 30 seconds after its start. Under heavy load its
  commands then time out. For tests of the copy set `NSAppSleepDisabled` in its own
  preferences. A `new-split` that timed out in a frozen cmux was not carried out later.
- The event stream record that `doctor` reads has the modes `stream`, `polling`, `offline`
  and `cmux_away`, and `since_ms`.
- `a_stream_that_always_ends_is_not_opened_in_a_hurry` used to count the openings in 5
  seconds. On a slow host `watch` was still busy with its first projection then, and the
  count was 0 (36 of 36 runs on one slow core). It now measures the least time that four
  openings take, so a slow host cannot fail it.
- A test that starts a shell on a pseudo terminal must read it all the time, as cmux does.
  On macOS the shell otherwise stops before its prompt, so it does not look idle, and it
  never ends after a kill. That made the CI job on macOS hang.
- The sample LaunchAgent still ends when the socket file is missing (`test -e`), although
  `watch` could wait by itself now.
- A Herdr that shuts down still answers for a moment, with an error. Only
  `pane_not_found` counts as an answer about a pane.
- `herdr pane list` against a frozen server waits for more than a minute. Do not fall
  back to the command line after a socket timeout (`ApiError::is_timeout`).
- A socket read timeout can end a few milliseconds early, and Ctrl-C interrupts the
  read. Recognise a timeout by its error, not by the time that passed.
- cmux 0.65.2 closes the connection without an answer on about every second request of
  more than 1 to 2 KB (measured with `respawn-pane` in the isolated copy: 0 of 12 at 1000
  characters, 4 of 12 at 1500, 8 of 12 at 4500). Keep commands for cmux short. The fake
  cmux refuses long ones.
- cmux removes a group with an untouched header when its last workspace closes.
- `tests/fake_ssh.py` knows only the ssh options in use; a new one fails there first.

- Compatibility part 2 (one named server, no second send, viewer terminal,
  `e2e/live.sh`) is committed on the same branch. The live check passed on Linux and
  macOS with Herdr 0.9.5 and the fake cmux. Viewers, focus, pruning and ratios also
  ran in an isolated copy of cmux 0.65.2 with a Herdr session of its own.
- A viewer that 0.8.0 opened names no server. When its server is not the default
  one, `mirror` starts it again in the same cmux tab.
- A command started in a hidden cmux workspace moves the focus inside it. cmux
  cannot undo that without bringing the workspace to the front, so the mirror
  clears its focus note and puts the focus right when the person returns. The tab
  that the pane showed before is not selected again.
- cmux puts a new tab next to the selected one. Without `--order` new Herdr tabs
  can therefore appear in another order.
- Compatibility part 1 (events, requests, layout, cmux commands) is committed on
  its branch. Its cmux side was run against `tests/fake_cmux.py` and an isolated,
  modified copy of cmux 0.65.2, not against the untouched app.
- In cmux 0.65.2 `reorder-surface` and `respawn-pane` move the focus, also with
  `--focus false`, and `focus-panel` brings its workspace to the front.
- A focus change in Herdr reaches cmux with the next resync, up to 15 seconds
  later. Focus events do not start a projection yet.
- `tab.move` and `workspace.move` take the gap to insert into, not the final
  position: `insert_index` 1 leaves the first tab where it is.
- All Herdr tabs of a projection share one cmux pane, so the splits of several
  Herdr tabs nest into each other in cmux.
- A shell opened inside Herdr inherits `HERDR_SOCKET_PATH` of the live server.
  Strip `HERDR_*` and `CMUX_*` and pass a disposable endpoint in every test.
- `HERDR_CONFIG_PATH` does not isolate Herdr; set `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` to a short temporary path (socket paths are limited to about 104 bytes).
- cmux has no event for a mouse divider drag. No automated test performs a real
  mouse drag; say so wherever the feature is described.
- `empty_since` in the association file is the time of the first read of an empty
  Herdr. Any projection that is saved, and any `sync` that sees a pane, removes it. A branch that skips pruning for
  an empty Herdr must keep this rule instead, or the viewers never close.
- After a restart of cmux the viewers are plain shells: cmux does not run their
  command again. Pruning leaves such a tab open.
