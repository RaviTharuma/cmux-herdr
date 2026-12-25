# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.9.0] - 2026-12-25

The first feature release since v0.8.0. The plugin survives restarts of Herdr
and cmux, follows dividers and layout in both directions between the two, and
shows other machines as groups of cmux workspaces. State files written by 0.8.x
load unchanged; running viewers are replaced cleanly on the next `mirror`. Read
the upgrade notes below before the jump from 0.8.0.

The cmux side of these changes was checked with a simulated cmux and with a
modified, isolated copy of cmux 0.65.2, not with the untouched app.

### Upgrade notes from 0.8.x

- These notes hold for every 0.8.x release, including the 0.8.1 and 0.8.2
  maintenance releases; their fixes are part of 0.9.0 as well.
- No state migration: files written by 0.8.x load unchanged, and entries from
  before a Herdr restart are detected and refreshed instead of acting on stale
  pane ids.
- `layout-apply --tab` now needs `--force`: Herdr closes every pane of that tab,
  with the programs in them.
- Outside a Herdr pane, a command that changes Herdr needs `--socket` or
  `HERDR_SOCKET_PATH` now; read-only commands still pick the default server.
- A viewer you close by hand in cmux now stays closed instead of coming back
  at once; the Herdr pane keeps running. `mirror` or `watch --restore-hidden`
  brings it back.
- Known limits: renaming a tab in cmux does not rename the Herdr tab (cmux
  cannot tell a hand rename from a terminal title escape), a mouse drag of a
  divider reaches Herdr with the next look within a few seconds rather than
  live, and the untouched cmux app was not part of the automated proofs.

### Fixed

- Tabs that `watch` or `mirror` opened while another cmux workspace was in front get
  the Herdr order after their workspace is shown, with `watch` at its next resync
  (up to 30 seconds). They used to stay in reverse. Tabs that an older version left that way are sorted when the order in
  Herdr changes, or when their viewers are opened again.
- Viewers find `herdr` when cmux was opened with only the PATH of the system, for
  example from the Finder. Without it a viewer could not fall back to the
  `herdr` command when Herdr refused a read or its answer was too long.
- The agent skill now requires live Herdr and cmux context before any plugin
  command. Ordinary Herdr work no longer selects the integration merely because
  it mentions panes, agents, delegation or parallel work.
- `watch` receives Herdr events again. Herdr 0.8 and 0.9 refused the old
  subscription list, and the plugin quietly fell back to a resync every 15
  seconds. It now also follows agent status, new panes and lost events.
- Stacked and nested Herdr splits keep their shape in cmux. They used to appear
  side by side.
- Split ratios, tab order and focus use commands that cmux 0.65.2 has
  (`resize-pane`, `reorder-surface`, `focus-panel`). The ratio and
  tab order commands used before exist in no released cmux. A ratio that cmux could not set yet is tried again, and a
  divider that now runs in the other direction stays where it is.
- A second `mirror` or `watch` recognises the cmux tabs that are already there.
- Tabs follow the order in which Herdr shows them, also after a tab moved.
- A focus change in cmux reaches Herdr again. Starting a viewer, opening a tab in
  the background, sorting tabs or a mirror in the background no longer moves the
  focus. A Herdr focus that cmux cannot show yet is not undone.
- The cmux tab of a closed Herdr pane goes away. cmux 0.65.2 asks for
  confirmation while the viewer still runs. The plugin now looks first, and a tab
  that no longer runs its viewer stays open and is reported once. That includes
  the plain shells that cmux shows in place of the viewers after a restart. An
  entry from before a restart of cmux no longer closes a new viewer that got the
  same short id.
- `mirror --prune` and `watch` close no viewer when Herdr answers without a usable
  pane list. When Herdr says that it is empty, the viewers close only when a later
  run finds the same. `mirror` exits with 1 until then.
- A new Herdr tab opens next to the other mirrored tabs, not in whichever cmux
  pane has the focus, also after Herdr closed the first pane of a tab.
- `move-tab`, `workspace-move`, `rename-agent`, `agent-prompt`, `agent-wait`,
  `wait-output`, `agent-view`, `release-agent`, `worktree`, `layout-apply`,
  `send-key`, `read-pane --ansi` and `set-ratio --path` send the parameters that
  Herdr 0.9.5 expects.
- `set-ratio --path` refuses a number other than 0 or 1. It used to take the
  second child.
- `focus-pane` also works on a pane without an agent. When the plugin refuses the socket
  file and asks the `herdr` command, it still reaches agent panes only.
- Viewers that `mirror` and `watch` open talk to the Herdr server they were opened
  for. They used to talk to the default server, so with a named Herdr session a
  viewer could show and type into the wrong pane. The next `mirror` starts the
  viewers of an older version again in place, when they belong to such a session.
- Text and keys that Herdr did not confirm are not sent a second time. The viewer
  shows `delivery uncertain`.
- The viewer sends every key at once instead of a line at a time, and Enter
  arrives as Enter. Pasted emoji stay intact.
- The viewer drops what was typed when Herdr gave no answer for 2 seconds or longer,
  and says so. Over a frozen connection such keys ran when it came back.
- On macOS the viewer shows new output without waiting for a key press.
- The terminal gets its normal mode back after Ctrl-C or an error, and keys typed
  for a pane that is gone do not reach your shell.
- `worktree remove` finds a worktree through a symbolic link or with a slash at the
  end, and `workspace-move --block --index` counts like `--index` alone.
- An unknown or ambiguous `--session` is an error in `attach`, `restore`,
  `detach`, `sessions` and `observe`. A wrong `--socket` no longer falls back to
  another server.
- The Dock actions of `rail` run as they are written.
- `sync` and `watch` write the pills again that cmux forgot in a restart, and find the
  workspace again although its short id changed. When cmux does not know your tab, they
  no longer take the workspace you happen to look at.
- Two `watch` or `mirror` runs for the same Herdr and cmux workspace open no second
  viewer for a pane, also from different cmux tabs. One writes. A second `watch` waits and
  takes over, a second `mirror` prints `SKIPPED` and ends with success.
- A cmux that answers only in part no longer leads to second viewers. `mirror` ends with
  an error then.
- `mirror` and `watch` ask cmux for its long ids in the way that also cmux before 0.64.5
  understands. This follows its source code; only a fake of such a version was run.
- Text that goes through the `herdr` command, because the plugin refuses the socket file,
  keeps its Enter and its spaces at the end.
- The plugin-manager install no longer hard-fails in the window between a version merge
  and the maintainer's tag: `bin/cmux-herdr-fetch` then walks the older versions the
  changelog records and installs the newest checksum-verified binary that exists.

### Changed

- A viewer no longer ends when Herdr stops, crashes or hangs, so cmux keeps the tab.
  It says once that it is offline, throws away everything typed until Herdr is back,
  and goes on with the same pane. It says so when a new program runs there. It ends
  only when Herdr lists other panes but not this one, or when you leave.
- `watch` waits for Herdr in the same way, with one line for each outage, and can be
  started before Herdr. It notices a Herdr that hangs and one that was replaced at
  the same socket path.
- `watch` and `attach-pane` also wait when the socket you named does not exist, where
  they used to exit at once. Check the path when one keeps saying that Herdr does not
  answer. `doctor` shows the event stream as waiting for Herdr.
- A request to Herdr has a limit of 8 seconds instead of 15, and a read that got no
  answer in time is not sent again. A viewer no longer tries the `herdr` command when
  its socket does not answer. It still does when the plugin refuses the socket file, for
  example a symbolic link.
- A snapshot that failed or lacks the tabs of its panes closes no tab and clears no pill.
- Pills stay in their cmux workspace after a restart of cmux. `sync` with a short
  workspace id no longer drops the stored UUID, `watch --pills-only` stays with the
  workspace it started in, and a stored short id is never used: when cmux does not say
  where the plugin runs, `sync` and `mirror` end with an error instead of guessing.

### Added

- `watch` now follows layout changes made in cmux back into Herdr:
  - Hand-closed viewers stay hidden in the association file instead of closing the Herdr pane or recreating the viewer at once; `mirror` or `watch --restore-hidden` brings them back, and `doctor` shows how many are hidden. Crashes, restarts and failed reads never hide a viewer.
  - Reordered viewer tabs move their Herdr tabs via `tab.move` without echo loops; Herdr wins order conflicts.
  - Opt-in `--cmux-splits` turns a new idle plain-shell split opened next to a viewer into a Herdr pane (`pane.split` with `focus: false`) and respawns it as the viewer, without double-splitting on a lost reply and leaving busy splits alone. A split whose adoption stops halfway — the person typed at the shell while the request was in flight — closes the pane it just created instead of leaving one no viewer shows.
  - Renaming a tab in cmux stays one-way because `cmux` exposes a single `title` string for both user renames and terminal escape sequences.
  - `--no-cmux-ratios` turns only the divider sync off: the layout sync keeps following closed viewers, moved tabs and adopted splits.
- `watch` also takes a divider that you move in cmux over to Herdr, so split sizes stay
  the same on both sides. `--no-cmux-ratios` turns that off. cmux has no event for a
  drag, so Herdr follows with the next look, mostly within 1 to 4 seconds. `doctor` has
  a `dividers` line. A drag in Herdr ends where the mouse ends, also when cmux answers
  slowly: a resize never puts back a position the drag has already left behind, and a
  write whose answer never came is looked up before it is sent again, so a lost answer
  never moves a divider twice. Smaller than one percent is no change.
- After a restart of cmux, `watch`, `mirror` and `restore` start the viewers again in
  the tabs they had, from any tab of the same workspace. They replace only a shell that
  waits at an empty prompt. A tab with anything else in it is left alone and reported,
  also by `watch`. `restore` takes back what `watch` gave up and asks a running `watch`
  to do it, and that request also survives when this `watch` ends before it could act.
  cmux itself brings its tabs back, but not the viewers in them. This needs calls that
  cmux 0.65.2 has. A shell with an open quote, loop or heredoc, or with any prompt that the
  plugin does not know, counts as used; `restore` brings the viewer back there.
  This also holds while cmux answers slowly.
- `watch` waits for a closed cmux with one line for each outage, can be started before
  cmux, and reads everything again after the computer or the process slept.
- `doctor` says since when `watch` is connected or waits.
- `doctor` shows whether `watch` receives Herdr events or polls, the last refusal
  and the last refresh.
- `release-agent --source` and `--agent`.
- `--socket PATH` works with every command.
- `machines` lists this computer and the machines saved in Herdr, with their state
  and workspaces. `--machine NAME` sends a command to one of them over ssh.
- `machines open` shows a machine as a group of cmux workspaces, one for each Herdr
  workspace, with the focused pane in it. `machines watch` keeps the groups current and
  shows an offline machine, `machines go` selects a workspace and `machines close`
  removes what the plugin made. Losing the connection or the pane being shown does not
  close the cmux workspace while the Herdr workspace remains. Needs cmux 0.64.23 or
  newer; nothing of it happens without these commands.
- `e2e/live.sh` checks the plugin against a real Herdr server of its own.

### Changed

- With `--all`, the tabs of several Herdr workspaces are now grouped by workspace
  instead of mixed by tab number.
- `mirror --focus` and `watch` move the cmux focus only while you are in a viewer.
  In a terminal of your own you are not interrupted.
- `layout-apply --tab` needs `--force`. Herdr closes every pane of that tab, with
  the programs in them, and opens new ones.
- `set-ratio` keeps the ratio between 0.1 and 0.9, as Herdr and cmux do.
- Outside a Herdr pane, a command that changes Herdr needs `--socket` or
  `HERDR_SOCKET_PATH`. It used to pick the default server. Commands that only read
  still do.
- `attach-pane --no-resize` is accepted and has no effect. The viewer never
  resized the Herdr pane.

## [0.8.2] - 2026-12-24

Maintenance release from the release/0.8.x branch; every fix is part of 0.9.0.

### Fixed

- Viewers get a PATH that contains `herdr` even when cmux itself was opened
  without one, so the fallback to the `herdr` command keeps working.

## [0.8.1] - 2026-12-20

Maintenance release from the release/0.8.x branch; every fix is part of 0.9.0.

### Fixed

- Real Herdr 0.9.5 and cmux 0.65.2 answers the plugin used to misread are now
  understood.

## [0.8.0] - 2026-10-07

### Documentation

- Document the opt-in `update-service` CLI in the README command table and a
  short install/status/run/uninstall section (LaunchAgent / systemd user timer,
  marker-owned Herdr `[update]` block, explicit `--manifest-url`).

### Dependencies

- Upgrade `sha2` from 0.10.9 to 0.11.0 and `rustix` from 0.38.44 to 1.1.4.

### Added

- Right-rail projection: `cmux-herdr rail` (+ `agents --rail`) writes
  `rail-<fingerprint>.json` for cmux `sessions`/`feed`/`dock` without
  duplicating `herdr:<pane_id>` status pills. Docs: `docs/RIGHT_RAIL.md`.
- `cmux-herdr sessions` lists Herdr sessions in the `remote.tmux.sessions` JSON
  fashion (`ok`, `method: remote.herdr.sessions`, `socket`, and
  `sessions[{id,name,windows,attached}]`). Also available via
  `observe --method remote.herdr.sessions`. This is CLI/control-plane surface
  only — not left-sidebar chrome.

### Changed

- `doctor` human output follows cmux `ssh-tmux` help fashion: short product
  framing, checklist, then `next:` / `fix:` guidance that points at
  `sessions` / `rail` / `watch` / `attach` (or install/fingerprint repair).
- Correct the official plugin-manager command for current Homebrew cmux builds:
  use `cmux-tui sidebar plugin install|use|update|remove`; `cmux sidebar plugin`
  is not available in the cask's `cmux` command.
- `attach --no-focus` is a visible alias of `--no-activate` (cmux `ssh-tmux` naming).
- Missing-herdr / unresolved-workspace errors name the fingerprint contract and the
  ssh-tmux analogue so the CLI reads first-party rather than bolted-on.

### Fixed

- Workspace auto-resolve now matches the PLUGIN_DESIGN / cmux ssh-tmux launch-context
  contract: require a complete host fingerprint, reuse `parent-<fingerprint>.json`,
  then `cmux identify --surface <CMUX_SURFACE_ID> --json` (caller/focused
  `workspace_ref`), and only then a fingerprint-pinned `CMUX_WORKSPACE_ID`. Incomplete
  fingerprints fail closed instead of trusting stale nested-shell env or bare focused
  workspace.
- Prevent `cmux-herdr status` from panicking when counting the first agent in
  each status category.


## [0.7.0] - 2026-09-04

### Changed

- Replaced the Python runtime with one Rust binary while preserving all 61 CLI
  commands, the sidebar TUI, socket protocol, status/state contracts, mirror
  engine, attach/restore lifecycle, I/O routing, and writer handoff behavior.
- Official plugin installation now downloads one of four prebuilt macOS/Linux
  binaries, verifies it against the release `SHA256SUMS`, and installs it
  atomically. A local Cargo source build is only a fallback for unsupported or
  offline developer environments.
- CI and release publishing now run `cargo fmt`, strict Clippy, and the Rust
  parity/behavior suite. Release tags publish four target binaries plus
  `SHA256SUMS`.
- Release capability clarification: pane mirroring uses external `attach-pane`
  viewers, not native Herdr attachment or TTY takeover. Integrated multi-workspace
  native sidebars and the native window mirror remain planned upstream work;
  native Sidebar issue #75 is blocked. The [README capability matrix](README.md#capability-matrix)
  is the current release scope; older native-sidebar descriptions below are
  historical and do not establish shipped native integration.

### Added

- Opt-in `update-service` support ported from `dakesan/cmux-herdr`: reversible
  comment-preserving Herdr config ownership, transactional binary update and
  rollback, bounded backups, stale-lock takeover, and launchd/systemd-user
  installation without a Python or Bash runtime dependency.
- Golden parity fixtures captured from the former Python implementation,
  covering CLI argv, topology/model parsing, layout/impose, state, handoff,
  mirror, sidebar, host/lifecycle, and the live engine/event pump.

## [0.6.1] - 2026-09-02

### Changed

- Demote the custom `herdr` sidebar. Official install is
  `cmux-tui sidebar plugin install` plus the `cmux-herdr` CLI (`watch` /
  `doctor` / `status` / `mirror`). `install.sh` no longer copies
  `sidebars/herdr.js` or `herdr.swift` into `~/.config/cmux/sidebars/`.
  README and the German overview no longer document `cmux sidebar open herdr`
  as the UX. Native Herdr chrome is parent cmux (#8736, #10045).
  `sidebars/herdr.{js,swift}` remain in the repo as experimental leftovers.
  Uninstall deletes leftover `~/.config/cmux/sidebars/herdr.{js,swift}` if
  present. Doctor treats a missing custom sidebar as expected; a leftover
  copy is reported softly as demoted.

## [0.6.0] - 2026-09-02

### Changed

- Sidebar is native cmux chrome named **Herdr**: `sidebars/herdr.js` is the
  product path (live drag; `.js` wins over `.swift`), with `herdr.swift` as
  fallback. No iframe, no bridge caption, no CLI cheat-sheet, no dual-hierarchy
  explainer. Click a row to `workspace.select` / `surface.focus`. Status chips
  show working/idle/done, not raw `herdr:` keys.
- `cmux-herdr watch` defaults to pane mirroring (layout, focus, order, prune).
  `--pills-only` writes status chips without projecting tabs.
- README marketing is "cmux as the UI, Herdr as the engine". Generated
  screenshot PNGs are removed (no fake cmux chrome).

### Added

- Interpreted JS sidebar with `Reorderable`, context menus, and Ghostty/cmux
  theme tokens.

## [0.5.0] - 2026-09-02

### Added

- Official cmux plugin-manager install for the CLI: `cmux-plugin.toml`
  (`kind = "sidebar"`, name `cmux-herdr`). `[build]` is chmod +x, not Cargo.
- README hero and feature screenshots of the **native** `herdr` sidebar
  (lab/mock chrome only).
- Interpreted Swift sidebar binds live cmux workspaces with `Reorderable`
  mouse/DnD and Ghostty/cmux theme tokens (no invented team; #63).

### Changed

- Documented user UI is the native sidebar: copy `sidebars/herdr.swift` to
  `~/.config/cmux/sidebars`, then `cmux sidebar validate herdr` /
  `cmux sidebar open herdr`. Plugin-manager install/use/update/remove remains
  the official CLI checkout. `./scripts/install.sh` is contributor/dev.
- Refreshed upstream status after Austin's direct #8736 follow-up fixes and
  the latest current-`main` update of #10045.

## [0.4.0] - 2026-08-22

### Changed

- README and German overview rewritten as a plugin landing page (product title,
  tagline, features, install-first, command table). CLI `--help` now describes
  **cmux-herdr** as the cmux plugin for Herdr.
- Plugin sizing yields while native cmux owns size authority.

### Added

- README release badge and public topic links (`cmux`, `herdr`, `tmux`,
  `macos`, `cli`, `python`).
- GitHub Actions `release` workflow: pushing tag `vX.Y.Z` runs tests and
  publishes the GitHub Release from `CHANGELOG.md`
  (`scripts/changelog_notes.py`).
- Native-writer lease heartbeat, title-lock diagnostics, and association-wire
  status in `doctor`.

### Fixed

- LaunchAgent installs replace only their own plist, so alternate `HOME`
  installs and tests cannot evict a same-label real-user agent.

## [0.3.4] - 2026-08-19

### Added

- MIT [LICENSE](LICENSE), [CONTRIBUTING.md](CONTRIBUTING.md),
  [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), [SECURITY.md](SECURITY.md),
  GitHub issue/PR templates, [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
  maintainer guides ([docs/MAINTAINING.md](docs/MAINTAINING.md),
  [docs/de/](docs/de/)), and GitHub Actions CI (`./scripts/test.sh` on
  Python 3.10–3.13).
- `cmux-herdr lease` — inspect plugin↔native writer lease.
- Ignore local agent scratch (`.tmp-push/`, `proto_push_args.json`).

### Security

- Removed `docs/live-env-snapshot.txt` (local hostname, home-relative paths,
  and workspace titles). No API keys were in that file. Older git history
  still contains the blob; `main` is not force-pushed.
- Removed `.github/workflows/auto-squash-merge.yml`, which could squash-merge
  public PRs whose branch name started with `cursor/`.

## [0.3.3] - 2026-08-19

### Added

- **CLI fallbacks for Herdr-beyond-tmux verbs** when the Unix socket is down
  (`agent.explain` / `agent.view.*` / `pane.process_info` / release+authority /
  window title / manifests / worktrees / workspace-move).
- Behavioral CLI tests for those wrappers.

- **Herdr-beyond-tmux CLI**: first-class commands for agent explain/view,
  process-info, release/clear agent authority, window title, layout-apply,
  agent manifests, worktrees, and workspace-move. See
  [docs/upstream/HERDR_BEYOND_TMUX.md](./docs/upstream/HERDR_BEYOND_TMUX.md).

- SessionHost watch ceiling, persistent Herdr RPC session, live apply host,
  attach/detach/restore, deep mirror, single-writer guard, and tmux-parity
  hardening. Full item list is on the v0.3.3 tag.

### Fixed

- **Herdr 0.8 CLI/RPC contract**: CLI fallbacks now match
  [herdr.dev/docs/cli-reference](https://herdr.dev/docs/cli-reference/).
  `pane.send_text` maps to `herdr pane send-text` (not `pane send --text`).
  `agent.start` is `herdr agent start <name> --kind <kind> --pane <id>`.
  Waits use `--timeout` (not `--timeout-ms`); `pane.wait_for_output` is
  `herdr pane wait-output --match/--regex`; `pane.swap` uses
  `--source-pane`/`--target-pane`; `pane.current`/`neighbor`/`layout` use
  `--pane`/`--current`. `agent.wait` no longer invents `--until done`.
  `agent.prompt --until` implies `--wait`. `tab.move` is socket-only.
  Plugin `--force` on `close-pane` stays a local busy-close gate and is
  not forwarded to Herdr. Named keys (`C-Up`, `F5`) encode to Herdr
  combos (`ctrl+up`, `f5`). User focus talks `agent.focus`; there is no
  `pane.focus` method (the event remains `pane.focused`). Claim-size
  `pane.resize --cols/--rows` is not a Herdr API and is no longer sent.
  README Herdr repo URL is `herdrdev/herdr`. Default cmux socket example
  is `/tmp/cmux.sock`.

## [0.2.0] — 2026-08-12

### Added

- **`cmux-herdr doctor`**: diagnose third-party install health — herdr on PATH /
  version, socket path (env or default) with mode/owner, host fingerprint
  completeness (never invents hosts), `$XDG_STATE_HOME/cmux-herdr/` binding state,
  LaunchAgent `com.cmux-herdr.watch` (macOS `launchctl` best-effort; skipped
  elsewhere), optional sidebar install path, and a one-shot dry sync summary.
  Exits non-zero on hard failures (herdr missing, or incomplete fingerprint when
  `HERDR_ENV` claims a nested env).
- **`cmux-herdr read-pane <pane_id>`** / **`read-agent <target>`**: thin wrappers
  over `herdr pane read` / `herdr agent read` with `--source` / `--lines` /
  `--format` / `--ansi` (and `--raw` for pane).
- **`cmux-herdr focus-workspace <id>`** / **`focus-agent <target>`**: complete the
  focus helpers alongside existing `focus-tab` / `focus-pane`.

### Fixed

- **Multi-parent host fingerprint bindings** ([#2](https://github.com/RaviTharuma/cmux-herdr/issues/2)):
  parent / association files are keyed by a stable host fingerprint
  (`CMUX_SURFACE_ID` + `HERDR_SOCKET_PATH` + optional Herdr server pid +
  `HERDR_WORKSPACE_ID`) so multiple outer cmux windows/surfaces keep concurrent
  `parent-<fingerprint>.json` / `associations-<fingerprint>.json` files under
  `$XDG_STATE_HOME/cmux-herdr/`. `sync` / `watch` select the binding for the
  invoking environment; `--workspace` remains an explicit override.
- Auto-resolve fails loudly when fingerprint pieces are missing (never probes the
  bare focused workspace / random host). Incomplete fingerprint with `--workspace`
  logs a warning that association keys may collide.
- **`focus-pane`**: remove misleading `herdr pane zoom … --off` “focus” fallback;
  report a clear error when `herdr agent focus` fails.

## [0.1.0] — 2026-08-12

First tagged stopgap release of the user-controlled cmux ↔ Herdr plugin bridge.
Works today without any cmux upstream merge.

### Added

- **CLI bridge** (`cmux-herdr`): `status`, `tree`, `agents`, `sync`, `watch`, `clear`,
  focus helpers, `split`, `json-dump`, and `associations`.
- **Status pills**: mirror Herdr agent state into cmux `set-status` keys (`herdr:<pane_id>`)
  with progress; stale `herdr:*` keys cleared each sync.
- **Hybrid associations cache** under `$XDG_STATE_HOME/cmux-herdr/` (default
  `~/.local/state/cmux-herdr/`): parent workspace binding + live pane/session map.
- **Custom sidebar** (`sidebars/herdr.swift`) for outer cmux workspace navigation.
- **LaunchAgent sample** + install helpers:
  `scripts/com.cmux-herdr.watch.plist`,
  `scripts/install-watch-service.sh`,
  `scripts/uninstall-watch-service.sh`
  (plugin issue [#1](https://github.com/RaviTharuma/cmux-herdr/issues/1) closed).
- **Agent skill** (`agent-skill/SKILL.md`) documenting the dual hierarchy.
- **Installer**: idempotent `./scripts/install.sh` / scoped `./scripts/uninstall.sh`.
- **Hermetic tests**: stdlib `unittest` only via `./scripts/test.sh` (no pytest).
- **VERSION** file as the version source of truth; `cmux-herdr --version` reads it.
- Dual-path tracking docs linking:
  - [manaflow-ai/cmux#8736](https://github.com/manaflow-ai/cmux/pull/8736) — hidden `__herdr-compat` MVP (open, mergeable)
  - [manaflow-ai/cmux#8737](https://github.com/manaflow-ai/cmux/issues/8737) — native nested topology (open; not implemented here)

### Fixed

- **Herdr 0.8** pane parsing: agent name nested under `agent_session.agent` when top-level
  `agent` is absent.
- CLI / bridge unit tests hermetic with mocks (no live sockets required for the suite).

### Notes / docs

- Upstream PR [#8736](https://github.com/manaflow-ai/cmux/pull/8736) tip includes the
  missing-`herdr`-on-PATH hermetic coverage tracked by plugin issue
  [#5](https://github.com/RaviTharuma/cmux-herdr/issues/5); that residual is closed in docs.
- Multi-parent binding ([#2](https://github.com/RaviTharuma/cmux-herdr/issues/2)) was
  deferred from this release; see **Unreleased / 0.2 prep**.
- Native nested topology ([#8737](https://github.com/manaflow-ai/cmux/issues/8737)) is
  intentionally out of scope for the plugin.

[Unreleased]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.9.0...HEAD
[0.9.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.8.0...v0.9.0
[0.8.2]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/RaviTharuma/cmux-herdr/compare/v0.3.4...v0.4.0
[0.3.4]: https://github.com/RaviTharuma/cmux-herdr/releases/tag/v0.3.4
[0.3.3]: https://github.com/RaviTharuma/cmux-herdr/releases/tag/v0.3.3
[0.2.0]: https://github.com/RaviTharuma/cmux-herdr/releases/tag/v0.2.0
[0.1.0]: https://github.com/RaviTharuma/cmux-herdr/releases/tag/v0.1.0
