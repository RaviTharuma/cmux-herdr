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

- A shell opened inside Herdr inherits `HERDR_SOCKET_PATH` of the live server.
  Strip `HERDR_*` and `CMUX_*` and pass a disposable endpoint in every test.
- `HERDR_CONFIG_PATH` does not isolate Herdr; set `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` to a short temporary path (socket paths are limited to about 104 bytes).
- cmux has no event for a mouse divider drag. No automated test performs a real
  mouse drag; say so wherever the feature is described.
- Raw research notes are in the main checkout under `.git/cmux-herdr-notes/`.
  They contain private details; never commit them.
