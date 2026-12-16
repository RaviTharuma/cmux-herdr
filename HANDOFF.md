# Handoff

Last updated: 2026-12-16. Read docs/superpowers/specs/2026-12-16-native-sync-design.md first.

```toon
work[6]{order,item,branch,state}:
  1,Compatibility with Herdr 0.9.5 and cmux 0.65.2,fix/herdr-095-compat,in progress
  2,Reconnect and restore,feat/reconnect,not started
  3,Divider resizing,feat/divider-resize,not started
  4,Two-way layout sync,feat/layout-sync,not started
  5,Multi-machine navigation,feat/multi-machine,not started
  6,Version PR and notes (no tag without the maintainer's go),release/next,not started
```

## Gotchas

- Compatibility part 2 (one named server, no second send, viewer terminal,
  `e2e/live.sh`) is committed on the same branch. The live check passed on Linux and
  macOS with Herdr 0.9.5 and the fake cmux. Viewers have not run in the cmux app.
- A viewer that 0.8.0 opened keeps running with its old command, which names no
  server. `mirror` keeps it, so it has to be closed once to get the new one.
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
- Raw research notes are in the main checkout under `.git/cmux-herdr-notes/`.
  They contain private details; never commit them.
