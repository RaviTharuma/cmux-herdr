# Handoff

Last updated: 2026-12-19 (packaging, multi-machine merge resolution). Read docs/superpowers/specs/2026-12-16-native-sync-design.md first.

```toon
work[6]{order,item,branch,state}:
  1,Compatibility with Herdr 0.9.5 and cmux 0.65.2,fix/herdr-095-compat,merged
  2,Reconnect and restore,feat/reconnect,done
  3,Divider resizing,feat/divider-resize,not started
  4,Two-way layout sync,feat/layout-sync,not started
  5,Multi-machine navigation,feat/multi-machine,review fixes in progress
  6,Version PR and notes (no tag without the maintainer's go),release/0.8.x,maintenance release and packaging update in progress
```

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

## Packaging

The maintenance tag v0.8.1 must be published before the main packaging PR is merged. Main reconnect and restore remain unreleased.

## Gotchas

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
