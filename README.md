<h1 align="center">cmux-herdr</h1>
<p align="center"><strong>A cmux plugin for Herdr</strong></p>
<p align="center">
  Herdr pane viewers and agent status inside cmux.
  External attach through the plugin today; native Herdr UI is a roadmap.
</p>

<p align="center">
  <a href="https://github.com/RaviTharuma/cmux-herdr/actions/workflows/ci.yml"><img src="https://github.com/RaviTharuma/cmux-herdr/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/RaviTharuma/cmux-herdr/releases/latest"><img src="https://img.shields.io/github/v/release/RaviTharuma/cmux-herdr" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License" /></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/runtime-Rust-brown.svg" alt="Rust binary" /></a>
  <a href="https://github.com/topics/plugin"><img src="https://img.shields.io/badge/kind-cmux%20plugin-4c71f2.svg" alt="cmux plugin" /></a>
</p>

<p align="center">
  English ·
  <a href="docs/de/README.md">Deutsch</a>
  ·
  <a href="https://github.com/manaflow-ai/cmux">cmux</a>
  ·
  <a href="https://github.com/herdrdev/herdr">Herdr</a>
  ·
  <a href="CHANGELOG.md">changelog</a>
</p>

**cmux-herdr** is a plugin for [Herdr](https://github.com/herdrdev/herdr)
running inside [cmux](https://github.com/manaflow-ai/cmux). In two sentences:
it shows your Herdr agents and their status inside the cmux window, and it
opens cmux tabs that follow the Herdr panes live, so you can watch and steer
every agent without leaving cmux. What you do on the cmux side — close a
viewer, move a tab, drag a divider — flows back into Herdr.

```text
cmux window
├── workspace "my-project"        pill: ● 3 agents working
│   ├── tab viewer  ←→  Herdr tab w1:t1 (pane p1, agent building)
│   ├── tab viewer  ←→  Herdr tab w1:t2 (split panes p2+p3)
│   └── your own terminals, untouched
└── workspace group "devbox"      one cmux workspace per Herdr workspace
```

It does not transfer Herdr TTY ownership into Ghostty or implement cmux's
builtin native tmux integration. Making cmux the native UI of Herdr is a
roadmap, not a capability shipped by this plugin.

The current release line is **v0.9.0**; until its tag is published, the newest published runtime is v0.8.2. The plugin manager downloads a checksum-verified Rust binary from the published tag. Users need neither Python nor a Rust toolchain. See the [release notes](https://github.com/RaviTharuma/cmux-herdr/releases) for the published changes.

## Install

Official install is the cmux plugin manager plus the `cmux-herdr` CLI.
Native Herdr chrome is roadmap work. The upstream proposals
[#8736](https://github.com/manaflow-ai/cmux/pull/8736) and
[#10045](https://github.com/manaflow-ai/cmux/pull/10045) were closed without a
merge on 2026-09-24. Native Herdr chrome is not present in the
audited cmux commit `829c6af45478ef5c2196801824c35f5cb4dc5d69`.
Native Sidebar issue #75 remains **blocked**.
This plugin does not copy a custom `herdr` sidebar into `~/.config/cmux/sidebars/`.

```bash
cmux-tui sidebar plugin install https://github.com/RaviTharuma/cmux-herdr.git
cmux-tui sidebar plugin use cmux-herdr
cmux-tui sidebar plugin update cmux-herdr
cmux-tui sidebar plugin remove cmux-herdr
```

That clones into `$XDG_DATA_HOME/cmux/mux-plugins/cmux-herdr` (or
`~/.local/share/cmux/mux-plugins/cmux-herdr`). The plugin-manager build step
uses `bin/cmux-herdr-fetch` to select one of four release targets, download the
matching binary and `SHA256SUMS` over HTTPS, verify the checksum, and install it
atomically. When the version on the cloned branch has no published release yet
(the short window between a version merge and the maintainer's tag), the fetch
walks the older versions the changelog records and installs the newest
checksum-verified binary that exists, so installs never hard-fail in that
window. `bin/cmux-herdr` and `bin/cmux-herdr-sidebar` are thin POSIX-sh
launchers for that binary. A source build (`cargo build --release`) is only a
fallback for unusual architectures or offline development.
## Development

The canonical checks are:

```bash
./scripts/test.sh          # cargo fmt --check, cargo clippy -- -D warnings, cargo test
./bin/cmux-herdr --version
./bin/cmux-herdr --help
./bin/cmux-herdr doctor
./bin/cmux-herdr-sidebar --help
```

Runtime implementation is under `src/*.rs`; `bin/*` contains only thin POSIX-sh
launchers. Layout of the repo: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
Index: [docs/README.md](docs/README.md).


### After install

```bash
cmux-herdr doctor
cmux-herdr watch
```

`watch` is the live GUI path (tmux-parity on by default). Contributor symlink
of the CLI (not a custom-sidebar copy): [CONTRIBUTING.md](CONTRIBUTING.md).
Release notes: [RELEASE.md](RELEASE.md). `sidebars/herdr.js` and `herdr.swift`
remain in the repo as experimental leftovers, not the default install.

## Capability matrix

This is the release capability summary. Native design documents describe targets,
not additional features shipped by the plugin.

| Capability | Status | Scope |
|---|---|---|
| **External pane viewers** | Shipped plugin path | cmux terminal surfaces run `attach-pane`; Herdr retains the TTYs. |
| **Live watch and mirror** | Shipped plugin path | Userspace tab/split, layout, focus, order and prune projection; not builtin ssh-tmux output streaming or native TTY takeover. |
| **Return after a Herdr stop, crash or hang** | Shipped plugin path | Viewers and `watch` wait and go on; keys typed meanwhile are dropped. Programs in the panes do not survive a Herdr restart. |
| **Return after a cmux restart** | Shipped plugin path | cmux brings back its tabs; the plugin starts its viewers again in them, only where an idle shell is. Needs a `watch` outside cmux, or one run of `watch`, `mirror` or `restore` after the start. Not native session restore. |
| **Split sizes in both directions** | Shipped plugin path | `watch` carries a divider move over to the other side. From cmux it looks every 1 to 5 seconds, since cmux reports no drag event ([cmux#8855](https://github.com/manaflow-ai/cmux/issues/8855) is the closest open upstream issue). Not a native divider link. |
| **Layout in both directions** | Shipped plugin path | A viewer closed by hand stays hidden (the Herdr pane keeps running) until `mirror` or `watch --restore-hidden`; reordered viewer tabs move their Herdr tabs; opt-in `--cmux-splits` adopts an idle shell split as a Herdr pane. Renaming a tab in cmux stays one-way: cmux cannot tell a hand rename from a terminal title escape ([cmux#18692](https://github.com/manaflow-ai/cmux/issues/18692) is open, [cmux#20657](https://github.com/manaflow-ai/cmux/pull/20657) proposes the rename event). |
| **Status pills** | Shipped plugin path | Agent status chips and session progress on the containing cmux workspace. |
| **CLI and agent skill** | Shipped plugin path | Topology, control, external viewers and the allowlisted Herdr socket API; never `server.stop`. |
| **Other machines** | Shipped plugin path | `machines` and `--machine NAME` over your own `ssh`. `machines open` shows a machine as a cmux workspace group with one external viewer per Herdr workspace. Needs cmux 0.64.23 or newer. |
| **Writer coordination** | Shipped protocol | Instance-owned leases and recognition of native ownership records; a record does not prove a native controller exists. |
| **Native Herdr attach / window mirror** | Planned, not shipped | Requires upstream AppKit/Bonsplit/Ghostty integration; plugin lifecycle models are not native attachment. |
| **Integrated multi-workspace native sidebars** | Planned, blocked | Native Sidebar issue #75 remains blocked. The plugin sidebar TUI and experimental custom sidebars are not this integration. |

Source evidence and command-level constraints:
[stabilization audit](docs/upstream/STABILIZATION_AUDIT.md#source-pinned-capability-matrix).

## Quick start

Run these **inside a Herdr pane nested in cmux** so both sockets are in the
environment:

```bash
cmux-herdr doctor
cmux-herdr watch
```

`watch` is enough. You live in cmux chrome. `--pills-only` writes status
chips without projecting tabs and panes.

Outside a Herdr pane, name the server yourself:

```bash
cmux-herdr --socket /path/to/herdr.sock send w1:p1 "hello"
```

`--socket` works with every command and beats `HERDR_SOCKET_PATH`.
`herdr status server --json` prints the path. Without either, commands that only
read use Herdr's default session, and commands that change something stop with an
error. They do not guess a server.

### Other machines

Save a machine in Herdr once (`herdr machine add user@host --remote-session NAME`).
Then:

```bash
cmux-herdr machines                          # state and workspaces of each one
cmux-herdr --machine devbox tree
cmux-herdr --machine devbox send w1:p1 "hello"
```

`machines` asks all of them at the same time and says `online`, `offline`,
`sign-in needed`, `server stopped` or `turned off`. One that does not answer is
listed as such after about 10 seconds. `--machine` takes the name or the id. An
unknown, ambiguous or unreachable machine is an error; the command never goes to
another server instead.

The plugin reads Herdr's list and never writes it. It starts one `ssh` per machine
that never asks for a password, so sign in once with `ssh` or
`herdr machine reconnect NAME` first. `watch --machine` connects again after a
lost link; its viewers work as long as it runs. `mirror`, `attach`, `restore` and
`rail` do not take `--machine`, because the link ends with the command.

Machines can also be groups in the cmux sidebar. Run this in a cmux terminal:

```bash
cmux-herdr machines open devbox        # or --all, which includes "This Mac"
cmux-herdr machines watch              # keeps the open groups current until Ctrl-C
cmux-herdr machines go devbox api      # select a workspace
cmux-herdr machines close devbox       # or --all
```

A group has one cmux workspace for each Herdr workspace. It shows the pane that had the
focus in Herdr when it was opened, not the splits. `machines watch` adds new workspaces,
follows renames, removes closed ones and shows the agent status. When a machine is away,
its group gets another icon and its workspaces say `offline`, `sign-in needed` or
`server stopped`. Nothing closes, the viewers connect again by themselves, and what you
type meanwhile is dropped. If the pane being shown closes but its Herdr workspace
remains open, watch switches the viewer to a remaining pane without closing the cmux
workspace. A viewer waits for its original machine profile and session, even if the
machine list is temporarily unavailable when it starts.

`machines close` removes only what the plugin made. Workspaces that you closed, renamed
or added stay as you left them; `machines open` brings a closed one back. Nothing of
this starts by itself and plain `watch` does not touch it.


## Sidebar philosophy (cmux-native)

- **Left sidebar** stays workspaces/machines navigation. Do not invent
  Herdr-only chrome there. The intended nesting is: Herdr workspaces appear as
  ordinary sub-workspaces under the relevant machine connection — the same way
  cmux already nests workspaces under machines.
- **Right sidebar** is the home for richer Herdr UI/actions/status beyond
  navigation (ssh-tmux fashion): Agents/sessions, Feeds, and Dock — not a
  foreign Herdr panel. Project with `cmux-herdr rail` / `agents --rail`; see
  [docs/RIGHT_RAIL.md](docs/RIGHT_RAIL.md).
- Until native nested workspace sync lands, use the CLI (`sessions`, `doctor`,
  `watch`, `rail`, `attach`) and existing status/mirror surfaces. Do not
  duplicate the same agent in pills, sessions, and a custom list.

## Commands

| Command | What it does |
|---|---|
| `doctor` | Diagnose plugin install, host fingerprint, LaunchAgent |
| `status` | Show nested cmux + Herdr context |
| `machines` | This computer and the machines saved in Herdr, with state and workspaces |
| `machines open` / `watch` / `go` / `close` | Machines as workspace groups in cmux |
| `tree` / `agents` | Inner topology, compact agent list (`agents --rail` → right-rail JSON) |
| `rail` | Project deduped agents into cmux right-rail JSON + `rail-<fp>.json` |
| `watch` | Live pills + real cmux tabs/panes (`--pills-only` skips projection) |
| `sync` | One-shot status pills |
| `mirror` | Project Herdr tabs/panes into cmux tabs/splits (`--all`, `--prune`, `--dry-run`) |
| `attach-pane` | Follow one Herdr pane in this terminal |
| `attach` / `detach` / `restore` | Live apply host; detach leaves Herdr running; restore never replays a stale tree. `restore` also brings the recorded viewers back into their cmux tabs |
| `associations` | Read the pane → status-key cache |
| `lock-title` / `unlock-title` | Pin a pill display name |
| `lease` | Inspect the plugin ↔ native writer lease |
| `clear` | Remove `herdr:*` pills; leave other cmux status alone |
| `focus-workspace` / `focus-tab` / `focus-pane` / `focus-agent` | Jump in the inner mux |
| `read-pane` / `read-agent` | Read terminal output |
| `send` / `send-key` / `agent-prompt` | Type, key chords, wait-until-done prompts |
| `new-tab` / `close-pane` / `split` / `zoom-pane` / `resize-pane` | Inner layout |
| `layout` / `set-ratio` / `move-pane` / `focus-dir` / `move-tab` / `rename-pane` | Tab geometry |
| `start-agent` / `agent-explain` / `agent-view` / `process-info` | Agent extras |
| `worktree` / `manifests` / `notify` / `window-title` | Herdr-only surface |
| `api` | Allowlisted Herdr RPC (`--list`; never `server.stop`) |
| `sessions` | List Herdr sessions (`remote.tmux.sessions` JSON shape) |
| `observe` | Subscribe to a Herdr method (for example `pane_surfaces` / `sessions`) |
| `json-dump` | Full snapshot for debugging (redact personal paths before sharing) |
| `update-service` | Opt-in Herdr auto-update (LaunchAgent / systemd user timer); off by default |

`cmux-herdr --help` lists flags for every subcommand. Herdr-only verbs with no
tmux analogue: [docs/upstream/HERDR_BEYOND_TMUX.md](docs/upstream/HERDR_BEYOND_TMUX.md).

### Optional Herdr auto-update

`update-service` is **opt-in**. It is not installed by the plugin manager. When
enabled, it registers a LaunchAgent (macOS) or systemd user timer (Linux),
writes only a marker-owned block under `[update]` in Herdr's config, checks
about every six hours, runs `herdr update --handoff`, and restores the previous
binary if the update fails after replacing it. You pass the release manifest
yourself — the plugin does not pin a third-party Herdr fork.

```bash
cmux-herdr update-service install \
  --manifest-url https://example.com/herdr-preview.json \
  --channel preview
# plist  → ~/Library/LaunchAgents/com.cmux-herdr.herdr-auto-update.plist
# logs   → ~/Library/Logs/cmux-herdr-herdr-auto-update.{out,err}.log
# timer  → ~/.config/systemd/user/com.cmux-herdr.herdr-auto-update.timer
# logs   → journalctl --user -u com.cmux-herdr.herdr-auto-update.service

cmux-herdr update-service status
cmux-herdr update-service run       # one-shot check (same path the timer uses)
cmux-herdr update-service uninstall
```

Install refuses to overwrite a different active channel or manifest URL. Uninstall
removes only the managed marker block and the service units this command
registered. Backups of prior Herdr binaries are kept under the plugin state dir
(bounded retention).

## Requirements

- macOS with `cmux`, `cmux-tui`, and `herdr` on `PATH`; a `cmux-tui` build that includes `sidebar plugin`
- A working Herdr socket (usual when `HERDR_ENV=1`)
- Herdr **0.8+** (agent name may live under `agent_session.agent`)
- `sync` / `watch` / `mirror` from a nested pane so both contexts exist; `tree` and `agents` still work without cmux
The plugin manager supplies the checksum-verified runtime binary. Contributors
building from source additionally need Rust/Cargo; users do not.

## How it works

```text
cmux.app  (outer terminal host; plugin creates external Herdr viewers)
   └── Herdr engine
          └── tabs / panes / agents
                 └── cmux-herdr
                       herdr CLI + Unix socket  →  snapshot
                       cmux CLI                 →  pills, tabs, splits
```

`sync` and `watch` keep a user-owned cache under `$XDG_STATE_HOME/cmux-herdr/`
(default `~/.local/state/cmux-herdr/`):

| File | Role |
|---|---|
| `parent-<fingerprint>.json` | Locked outer cmux workspace for this host |
| `associations-<fingerprint>.json` | Live `pane_id → status_key / agent_session / status`, plus mirrors and title locks |
| `writer-<fingerprint>.json` | Single-writer lease (`owner`, `pid`, `heartbeat_ms`) |
| `restore-<endpointHash>.json` | Last attach (`mode: reattach` only) |

**Host fingerprint** (selects which files to read/write):

| Piece | Source | Required for auto-resolve |
|---|---|---|
| Outer surface | `CMUX_SURFACE_ID` | yes |
| Herdr socket | `HERDR_SOCKET_PATH` | yes |
| Herdr server pid | `HERDR_SERVER_PID` or a pid file beside the socket | optional |
| Inner workspace | `HERDR_WORKSPACE_ID` | scopes associations (defaults to `default`) |

Missing fingerprint pieces fail closed with a clear error — the plugin will not
guess a host and write pills onto a random workspace. `--workspace` still
overrides. This cache is not authoritative restore state for cmux.

**Single writer.** Plugin `sync` / `watch` / `mirror` / `attach` / `observe` /
`restore` yield to a fresh foreign writer. A dead pid or expired heartbeat
is stale. Native records are a compatibility protocol for future integration,
not evidence of shipped native topology. `CMUX_HERDR_NATIVE_LIVE=1` explicitly
asserts native ownership; `CMUX_HERDR_FORCE_PLUGIN=1` forces the plugin.
`CMUX_HERDR_LOCK_TITLES=1` locks each display name after the first successful
write. This is a handoff, not Ghostty PTY theft.

Full design: [docs/PLUGIN_DESIGN.md](docs/PLUGIN_DESIGN.md) ·
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) ·
[mapping/concept-map.md](mapping/concept-map.md).

## Status mapping

| Herdr status | Native icon | Priority |
|---|---|---|
| working | `hammer` | 80 |
| idle | `pause.circle` | 40 |
| done | `checkmark.circle` | 30 |
| blocked | `exclamationmark.triangle` | 90 |
| unknown | `questionmark.circle` | 10 |

Every sync removes stale `herdr:*` keys and leaves unrelated cmux status alone.
Progress is the fraction of agents still working. The sidebar shows the status
label (working, idle, done), not the raw key.

Native metadata receives text, SF Symbols and priority, without `--color`.
cmux owns theme and selected-row contrast. Its audited generic status API
interprets explicit hex colors, not adaptive semantic color tokens; omission
also clears a previous explicit tint on successful replacement. Legacy cached
colors remain retryable until that write succeeds, then unchanged syncs deduplicate.
Status meaning remains visible in text and icons, not plugin-owned state colors.
cmux deliberately substitutes selected foregrounds for contrast; this is not
an upstream defect established by #75, and the full colored-selected request
is not closed by this change.

The plugin-manager `sidebar` entrypoint is a **terminal workspace fallback**,
not a native metadata component. It retains socket navigation, `>` selection
and `*` active-workspace markers, using terminal-default foreground/background
without a reverse-video selection palette. Agent status uses native metadata
where exposed; no separate custom sidebar/theme or invented native plugin API
is introduced. See the [source-pinned capability audit](docs/upstream/STABILIZATION_AUDIT.md).

## Deep mirror

`cmux-herdr watch` is the product path. It turns on the full reconcile
contract (all tabs, prune, layout tree, ratios, tab order, focus) so inner
Herdr sessions appear as real cmux tabs and panes. `mirror` remains the
one-shot / scoped tool. Shipped versus planned status is defined by the
[capability matrix](#capability-matrix); [tmux design targets](docs/upstream/TMUX_PARITY.md)
are not release guarantees.

| Herdr | cmux projection |
|---|---|
| Tab | cmux tab (first pane is the tab root); order follows Herdr |
| Extra panes | cmux splits from the layout tree (`horizontal` → right, `vertical` → down) |
| Split ratios | `cmux resize-pane` to the ratio Herdr reports; `watch` also takes a divider that you move in cmux back to Herdr ([limits](#divider-sizes)) |
| Focused pane | matching cmux surface |
| Pane contents | `cmux-herdr attach-pane` follower (`herdr pane read` + `pane send-text`) |

Each viewer carries the socket of its Herdr server in its command. When Herdr
does not confirm a key or a paste, the viewer shows `delivery uncertain` and does
not send it again. The viewer does not resize the Herdr pane: long lines wrap when
the cmux surface is narrower.

### Divider sizes

While `watch` runs, a divider has the same place in Herdr and in cmux, whichever side you
move it on. A drag in Herdr follows while it lasts. cmux tells nobody about a drag, so
`watch` looks at its layout: every second while the workspace is selected, every 3 seconds
after a quiet minute, and every 5 seconds while it is not. Herdr follows with the next look,
which took 1 to 4 seconds in the checks. A divider that goes back to exactly where it was
before Herdr moved it can take 10 seconds, because cmux also shows old positions for a while.

- When both sides move the same divider, Herdr wins. After a restart of either side the
  sizes of Herdr count too.
- A divider goes from cmux to Herdr only when the same panes lie on both sides of it. When
  several Herdr tabs have splits, cmux nests them into each other, and some dividers have
  no partner. These still follow Herdr. `cmux-herdr doctor` says how many there are.
- Both stop at 10% and 90%. cmux moves by whole points, so the two can differ by a
  fraction of a percent. Less than one percent is no change at all: a drag that small
  stays where it is, and an answer that never came is looked up before it is sent again,
  so a lost answer never moves the divider twice.
- It needs a cmux that reports its layout (0.64.23 or later) and a Herdr with
  `layout.set_split_ratio` (0.8 or later). It pauses while a cmux Dock is open. `doctor` says so.
- `watch --no-cmux-ratios` keeps the old behaviour: only from Herdr to cmux. `mirror` sets
  the sizes once, from Herdr to cmux.
- This was checked with Herdr 0.9.5 and a modified copy of cmux 0.65.2. On the cmux side a
  command moved the dividers that sends no event either; nobody dragged with a real mouse.

### When Herdr goes away

`watch` and the viewers wait for Herdr and go on by themselves. They look again after
a short pause that grows to 5 seconds. cmux tabs stay open meanwhile.

- A viewer says `offline` and throws away what you type. None of it runs later. After
  the return it listens again as soon as you stop typing for a moment.
- Herdr brings its tabs and panes back after a restart, but a pane then has a new
  program in it. The viewer says so, at the latest at the first key, which it does not
  send. After a crash, panes made in the last few seconds can be missing.
- When Herdr lists no pane at all, a viewer waits, because a Herdr that lost its session
  looks the same. `watch` closes the tab when a later look finds Herdr still empty.

### When cmux restarts

cmux brings its tabs back by itself, but as plain shells. `watch`, `mirror` and
`restore` start each viewer again in the tab it had. They find it by its UUID, because
the short ids change, and it does not matter in which tab of the same workspace you run
them.

- Only a tab that the plugin filled is touched, and only with proof that nothing runs
  there but a shell at its prompt. A program of yours stays, and the tab is reported as
  `left as it is`. cmux says which tab a shell belongs to, the Mac says what it does.
  A tab where cmux itself started something stays too.
- `watch` looks again until it has seen a program there for two minutes, and then
  leaves the tab to you. Sleep does not count. It writes each such tab and the reason to
  its output.
- What you typed but did not finish stays: a command without Enter, an open quote, loop or
  heredoc. After anything was typed, or the window changed its size, a tab counts as empty
  only when its last line is a plain prompt: `you@host … $`, `host:folder you$`,
  `bash-5.2$`, or a sign such as `$`, `%`, `#` or `❯` alone in its line (not `>` alone).
  With another prompt the tab stays a shell until you run `restore`. What you type in the
  first 10 seconds after the shell started is not recognised.
- `restore` tries again whenever you ask, also after the two minutes, and drops a
  command that waits for Enter. While a `watch` runs, `restore` names its process and
  asks it to do the work.
- When cmux does not answer completely, nothing is opened or replaced; the next look
  decides.
- A tab that did not come back is opened once. Running it twice adds nothing.
- A `watch` that runs in a cmux tab ends with cmux. Start it again, or run it outside
  cmux, where it waits while cmux is closed. cmux must then accept commands from outside
  (its `automation` socket mode). The sample LaunchAgent was not tested for this.
- This was checked with cmux 0.65.2. An older cmux may not be able to say what runs in a
  tab; its tabs then stay plain shells. Close them and run `mirror` for new viewers.

After sleep, or when `watch` itself stood still, it reads everything once more.

### Layout changes made in cmux

While `watch` runs, what you do with the viewers in cmux is followed back into Herdr:

- **Closing a viewer by hand never closes its Herdr pane.** `watch` remembers the
  closed viewer as hidden in its association file, and the pane stays alive in Herdr.
  `mirror` or `watch --restore-hidden` brings the viewer back. A restart or crash of
  cmux, or a read that fails, is never a close: after a cmux restart the viewers come
  back by themselves, as before. `doctor` says how many viewers are hidden.
- **Moving a viewer tab moves its Herdr tab.** The new order is carried over with
  `tab.move`. When both sides reorder at once, the order of Herdr wins. After Herdr
  restarts, its order wins too. Both sides come to rest without further writes.
- **A split you open next to a viewer stays a plain shell** — unless you pass
  `watch --cmux-splits`. Then an idle shell split becomes a Herdr pane, and the shell
  is replaced by its viewer. A split where something runs, or that cmux opened by
  itself, is left alone. A write whose answer never came is looked up before anything
  repeats, so a split never creates two Herdr panes.
- **Renaming a viewer tab in cmux stays one-way.** cmux exposes a single `title`
  string for both a rename by hand and the escape sequences a program writes, so the
  plugin cannot tell them apart and does not push cmux titles into Herdr. Herdr
  renames still reach cmux. Upstream proposals
  [cmux#18692](https://github.com/manaflow-ai/cmux/issues/18692) and
  [cmux#20657](https://github.com/manaflow-ai/cmux/pull/20657) would make this two-way.

Only one `watch` or `mirror` writes the viewers of one Herdr into one cmux workspace.
A second `watch` says which process it waits for and takes over when that one ends or
does not move for about a minute. A second `mirror` is skipped and says so.
`doctor` shows since when `watch` is connected or waits, and its last refresh.

Reconcile is idempotent: each pane is keyed `herdr-mirror:<pane_id>`. A second
`watch` keeps existing surfaces and only creates, renames, or prunes diffs.

```bash
cmux-herdr watch                  # product path: live tabs/splits + pills
cmux-herdr watch --pills-only     # pills, no projection
cmux-herdr watch --no-cmux-ratios # a divider moved in cmux does not move in Herdr
cmux-herdr watch --cmux-splits    # an idle shell split becomes a Herdr pane
cmux-herdr watch --restore-hidden # bring back viewers you closed by hand
cmux-herdr mirror                 # current $HERDR_TAB_ID only (safe one-shot)
cmux-herdr mirror --all           # full Herdr session
cmux-herdr mirror --tmux-parity
cmux-herdr mirror --dry-run       # plan only
cmux-herdr mirror --prune         # close cmux surfaces whose Herdr panes are gone
```

Pruning closes only a tab that still runs the viewer of that pane. When Herdr
reports no panes at all, nothing closes until a later run finds Herdr still empty;
`mirror --prune` exits with 1 the first time. The cmux side was checked with a
modified, isolated copy of cmux 0.65.2, not with the untouched app.

This cannot steal Herdr PTYs into Ghostty. It creates **extra cmux viewers** of
the live Herdr session — the same idea as attaching a second tmux client.

## Limitations

- Extra viewers, not TTY takeover. `RemoteHerdrWindowMirror` is roadmap work, absent from the audited cmux source. Native Sidebar issue #75 remains blocked.
- `--machine` needs a saved machine with a Unix Herdr. If your ssh configuration has a `LocalForward` for that host and its port is in use, the link does not start.
- Machine groups: without `machines watch` the icons and pills keep the last state. New workspaces go to the end of the group; the order is not changed later. After a start of cmux without its session restore, run `machines open` again. Less than 2 seconds without an answer count as a slow connection, so keys typed meanwhile still arrive.
- Nested shells can carry stale outer cmux IDs. The plugin re-resolves the live containing workspace before writing status.
- Multi-parent hosts need a complete fingerprint (`CMUX_SURFACE_ID` + `HERDR_SOCKET_PATH`).
- The plugin does not inject a fake `tmux` binary; see [shims/README.md](shims/README.md).
- Titles and renames are owned by Herdr title tracks, not this plugin.

Inventory and open checklist: **[OPEN.md](OPEN.md)**.

## FAQ

**Is this shipped inside cmux.app?**
No. It is a user-installed cmux plugin. You keep it when you upgrade cmux.

**How is this different from `herdr-plugin-cmux`?**
[lachieh/herdr-plugin-cmux](https://github.com/lachieh/herdr-plugin-cmux) is a
*Herdr* plugin (`herdr plugin install …`) that adds sidebar rows from the Herdr
side. **cmux-herdr** is the *cmux* plugin: official `cmux-tui sidebar plugin`
install, `cmux-herdr` CLI, `watch` as the live GUI path, and agent skill.
You can use one or both; they share the idea, not the install.

**Will native cmux nested topology replace this?**
Not soon. The design issue
[cmux#8737](https://github.com/manaflow-ai/cmux/issues/8737) is closed, and the
two proposals were closed without a merge. This plugin provides external viewers today. Its lease
protocol anticipates native cooperation but does not ship a native controller.

**Does it need a cmux PR to work?**
No. Install it with the plugin manager and run it.

## Planned native Herdr GUI

Integrated multi-workspace native sidebars and native pane attachment are
**planned capabilities, not shipped features**. They require upstream cmux
integration; installing this plugin does not enable them. Native Sidebar issue
#75 is **blocked**; plugin stabilization does not close it. The
[capability matrix](#capability-matrix) above defines current release scope;
[the stabilization audit](docs/upstream/STABILIZATION_AUDIT.md) provides source evidence.
Design notes live in [docs/upstream/](docs/upstream/README.md).

| Track | Link |
|---|---|
| Community poll | [Discussion #10106](https://github.com/manaflow-ai/cmux/discussions/10106) |
| Compat dispatcher | [PR #8736](https://github.com/manaflow-ai/cmux/pull/8736), closed without a merge |
| Nested topology sidebar | [PR #10045](https://github.com/manaflow-ai/cmux/pull/10045), closed without a merge |
| Window-mirror engine | [RaviTharuma/cmux#8](https://github.com/RaviTharuma/cmux/pull/8) |
| Full design issue | [Issue #8737](https://github.com/manaflow-ai/cmux/issues/8737), closed |

## Development

The canonical checks are:

```bash
./scripts/test.sh          # cargo fmt --check, cargo clippy -- -D warnings, cargo test
./bin/cmux-herdr --version
./bin/cmux-herdr --help
./bin/cmux-herdr doctor
./bin/cmux-herdr-sidebar --help
```

Runtime implementation is under `src/*.rs`; `bin/*` contains only thin POSIX-sh
launchers. Layout of the repo: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
Index: [docs/README.md](docs/README.md).

## Contributing

Bug reports and PRs are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md)
and the [Code of Conduct](CODE_OF_CONDUCT.md). Security issues go through
[SECURITY.md](SECURITY.md) (private advisory), not a public issue.

Maintainer notes: [docs/MAINTAINING.md](docs/MAINTAINING.md) (English) and
[docs/de/GITHUB.md](docs/de/GITHUB.md) (Deutsch).

## License

[MIT](LICENSE) © 2026 Ravi Tharuma.
