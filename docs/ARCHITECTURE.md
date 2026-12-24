# Architecture

**cmux-herdr** is a released **cmux plugin for Herdr**: a Rust binary with
CLI, sidebar, mirror engine, and opt-in update service, plus thin POSIX-sh
launchers and an agent skill. Users install prebuilt checksum-verified assets;
contributors use Cargo.

```text
your Mac
  └── cmux.app          outer terminal workspace (macOS GUI)
        └── a terminal running herdr
              └── Herdr tabs / panes / AI agents
                    └── cmux-herdr (this plugin)
                          talks to both CLIs + the Herdr Unix socket
```

When Herdr is nested inside cmux, cmux normally sees **one** terminal. The
plugin copies Herdr agent status into cmux sidebar pills and can create extra
cmux tabs that *follow* Herdr panes. It cannot steal Herdr's real TTYs into
Ghostty; that is native cmux work, tracked upstream.

## Build and distribution

The plugin manager runs `bin/cmux-herdr-fetch`, which detects one of four
supported targets (`aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), downloads the release
binary and `SHA256SUMS` over HTTPS, verifies the checksum, and installs it
atomically. `bin/cmux-herdr` and `bin/cmux-herdr-sidebar` are thin launchers.
Users need neither Python nor Rust. Unusual architectures and offline
development may use `cargo build --release` as a source fallback.

Develop against the clone:

```bash
./bin/cmux-herdr --help
./scripts/test.sh
```

## How the CLI is assembled

```text
cmux-herdr (Rust binary)
        │
        ├── CLI / sidebar / update-service
        ├── socket + API + state + handoff
        └── mirror / layout / live / lifecycle engines
                    ├── subprocess: `herdr` and `cmux` CLIs
                    └── Unix socket: Herdr NDJSON RPC (Herdr 0.8 and 0.9)

```
Runtime modules live in `src/*.rs`; `bin/*` only resolves and execs the binary.

| Module | Job |
|---|---|
| `src/model.rs`, `src/bridge.rs` | Snapshot and topology models, status pills, fingerprints |
| `src/rail.rs` | Right-rail projection (`rail-<fp>.json`, Agents/sessions/feed/dock) |
| `src/mirror.rs`, `src/layout.rs`, `src/impose.rs` | Tab/pane mirror and split planning |
| `src/engine.rs`, `src/live.rs`, `src/host.rs`, `src/io.rs` | Reconcile and pane I/O |
| `src/session.rs`, `src/control.rs`, `src/lifecycle.rs` | Session, focus, attach/detach/restore |
| `src/machine.rs`, `src/machine_list.rs` | Machines saved in Herdr, their state and workspaces |
| `src/machine_link.rs`, `src/guarded_ssh.rs` | The sockets of another machine on this computer |
| `src/machine_group.rs`, `src/machine_record.rs`, `src/cmux_listing.rs` | One machine as a cmux workspace group, its record, what cmux shows now |
| `src/machine_commands.rs`, `src/machine_watch.rs`, `src/machine_server.rs` | `machines open`, `go`, `close` and `watch` |
| `src/api.rs`, `src/socket.rs`, `src/pump.rs` | Allowlisted RPC and event pump |
| `src/state.rs`, `src/handoff.rs` | State store and writer lease |
| `src/viewers.rs`, `src/plain_shell.rs`, `src/viewer_writer.rs` | Viewers after a cmux restart, proof of an idle shell, one writer per workspace |
| `src/divider.rs`, `src/divider_sync.rs` | Place and move of one cmux divider, and dividers moved in cmux |
| `src/update.rs` | Opt-in `update-service` and platform registration |

Version comes from the `VERSION` file at the repo root.
`cmux-herdr --version` reads that file.

### Which Herdr server a command uses

`run_from` in `src/cli.rs` settles this before it reads anything:

1. `--socket PATH`, else `HERDR_SOCKET_PATH`. Every socket request and every
   `herdr` child process of the command then uses that path.
2. With neither, reads go to Herdr's default session. A change is refused in one
   place, `HerdrApi::call`. `mirror`, `watch` and `attach-pane` check it before
   their first read.

A viewer that the plugin opens in cmux runs as
`/usr/bin/env PATH=… HERDR_SOCKET_PATH=… cmux-herdr attach-pane <pane_id>`, because
a cmux surface has no Herdr environment and may have only the PATH of the system. `--session` chooses a workspace on that
server; an unknown or ambiguous name is an error.

`--machine NAME` is the same as `--socket` with the socket of a **machine link**.
`use_named_machine` opens it before the command starts and refuses commands that
are about this computer or whose viewers would outlive the link.

### Machine link

`herdr --machine` refuses events and `attach`, so the plugin forwards
`herdr.sock` and `herdr-client.sock` itself, with one `ssh -N` per machine:

- The sockets are in `$XDG_RUNTIME_DIR/cmux-herdr/<hash>/`, else
  `$TMPDIR/cmux-herdr-<uid>/<hash>/`, mode 0700. The hash is made of profile id,
  ssh target and session, so the path survives a reconnect and two machines never
  share one. `/tmp` is the fallback when a socket path would pass 103 bytes.
- The ssh holds the file `lock` there. Other commands find it locked, open the pipe
  `users` and use the same sockets. The ssh ends when the last of them is gone, also
  after `kill -9`, because a small shell next to it waits for both pipes to close.
- `herdr session list --json` on the machine names the socket of the saved session.
  A session that is missing or not running is `server stopped`.
- A silent link ends after 6 to 8 seconds (`ServerAliveInterval=2`, three times).
  The next ssh starts after 1, 2, 4 … up to 30 seconds.
- ssh accepts a connection also when no server listens behind it. So a link counts
  only after Herdr answered `ping`; a closed connection is `server stopped`, never an
  empty list.

### Machine groups

`machines open` uses what cmux has: `workspace.group.create` with an `external_id`,
`workspace.create` in that group, the group icon and `set-status`. The plugin adds only
what cmux does not know: which Herdr workspaces and agents a machine has.

- A group belongs to profile id and session, a cmux workspace to a Herdr workspace in it.
  Pane ids alone are never compared, because two machines have the same ones.
- A workspace runs `cmux-herdr --machine ID attach-pane PANE`, the same reconnecting
  viewer as everywhere. It uses the shared machine link, and looks up `terminal_id`
  before every send.
- `machines watch` has one reading thread per machine, so a machine that hangs does not
  delay the others. Only the main thread changes cmux.
- A failed or empty answer closes nothing. A workspace closes when the machine lists
  others but not this one, and only while its tab still runs our viewer.
- Why a link is down is in the file `failure` next to its sockets, because only one
  process has the ssh and the others must be able to say it too.
- cmux without `workspace.group.*` or without `layout` in `system.tree` gets one message
  and no change.

### When a write fails

`ApiError::is_uncertain` is true when Herdr may have carried the request out:
the answer was lost, or the `herdr` command ended without a Herdr error. Nothing
sends such a request again. The `herdr` command line is a fallback only while the
socket gives no connection, and a key goes out as a terminal sequence only after
Herdr refused its name.

### When Herdr does not answer

`watch` sends one `ping` with a limit of 5 seconds before each turn. Without an answer
it skips the turn, keeps its writer lease alive and tries again after 0.5 to 5 seconds.
The return always means a new subscription, then a snapshot, then a reconcile. It also
leaves a stream whose socket file was replaced (device, inode and time).

A socket file that the plugin refuses (`assert_socket_secure`: a symbolic link, or open to
others) is not an outage. The `herdr` command asks the server then, for `watch` and for
the viewers.

A viewer (`attach_pane_loop` in `src/mirror.rs`) uses only the server it was given. It
first throws away what waits in its terminal: that was typed for the shell before it. Each
answer about a pane is one of three:

- **Here**, with the `terminal_id`. It is checked again before every send, because Herdr
  restarts faster than the viewer polls and can give a pane id to another program.
- **Gone**: `pane_not_found`, and `pane.list` names other panes but not this one.
- **No proof**: everything else, also an empty list. The viewer waits. A thread asks
  Herdr, so the viewer can read and drop keys all the time.

`bridge::fetch_snapshot` refuses a snapshot without its panes or their tabs. An empty
pane list is valid there; `confirm_empty_herdr` closes viewers only when a later run finds
Herdr still empty.

### Divider sizes in both directions

One writer per side. The projection alone moves cmux dividers (`set_split_ratio_with`),
and `DividerSync` alone calls `layout.set_split_ratio`. Both compare with what was last
agreed, which is kept with the viewer behind the divider in the association file:

| Field | Meaning |
|---|---|
| `split_ratio` | The ratio as Herdr reports it. The projection acts when Herdr reports another one. `null` asks it to set the divider again |
| `cmux_ratio` | Where cmux said that its divider is |
| `cmux_ratio_pane` | The cmux pane behind it. cmux gives its panes new ids when it starts, so another id means: Herdr wins |
| `cmux_ratio_ms`, `cmux_ratio_before` | When the plugin moved it, and from where |

`DividerSync::look` reads `tree` once. When the workspace is the same as at the last look,
that is all. Otherwise it reads a Herdr snapshot and takes each divider in turn:

1. Less than 1 second after a move by the plugin, or up to 10 seconds while cmux shows the
   position from before it: unknown, look again.
2. Both sides are equal within 0.01: note it, write nothing.
3. cmux or Herdr (its socket file) is another one than before, or Herdr moved too: the
   projection brings cmux to the ratio of Herdr.
4. Only cmux moved: send it to Herdr once. After a lost answer the next look reads what
   became of it.

Splits are matched by the panes on each side, through the cmux pane of each viewer. A
resize in cmux runs once, since a failed command may have been carried out.

### When cmux restarts

| | After a quit and a new start with its session |
|---|---|
| Workspace and surface UUID | the same |
| Short refs, pane ids | new, and an old ref can name something else |
| Programs and status pills | gone; a surface shows a plain shell, or nothing before it was shown |
| `boot_id` (`cmux events --snapshot`) | new |

cmux restores the tabs; the plugin only puts its viewers back into them. `cmux
restore-session` gives plain shells, `cmux session restore` knows only its own agent
sessions, `cmux surface resume set` runs a command by itself only after the person approved
it in a cmux dialog, and `cmux restore --surface` replaces the program that calls it, so it
reaches no other tab. A later cmux reattaches `herdr` clients (cmux pull request 20293), but
not viewers.

`Listing` in `src/viewers.rs` compares one `tree` and `list-panels` with the record of
this host, and with the records of other cmux tabs for the same Herdr socket and workspace
(`state::load_other_mirrors`). When one of the two calls fails, the run ends with an error
and changes nothing. A recorded tab that does not run its viewer gets `is_left`: it is kept
in the record, but not renamed, resized, sorted, focused or closed.

A viewer starts there again when the noted `boot_id` is another one than now. The same one
means that a person ended the viewer. When one of the two is not known, only `restore` goes
on. A tab with `initial_command` or `resume_binding` belongs to cmux. For the rest
`ShellFinder` in `src/plain_shell.rs` asks for proof, and what cannot be proven stays:

1. `debug.terminals` says that the surface never started a process: free.
2. The process table shows a shell that leads the foreground group of its terminal,
   with nothing else on it, and the terminal is in line-editor mode.
3. `agent.resolve_delivery_target` with `controlling_tty` says that this shell has the
   live terminal of this very surface. The `tty` that cmux prints is no proof: it can be
   from before the restart.
4. Nothing was typed there: the terminal was not read since 10 seconds after the shell
   started, or the last line of its text (`surface.read_text`) is one of the usual prompts
   and nothing else (`ends_with_empty_prompt`). A bare `>` or `heredoc>` continues an open
   command. macOS also notes a new window size as reading, so the time alone is not enough.
   `restore` skips this step.

Each look that finds a program adds the time since the last one, at most 10 seconds, to
`refused.watched_ms`. From two minutes on only `restore` takes the tab back. Other
refusals do not count. `restore` next to a running `watch` writes
`restore-request-<hash>.json`, and the `watch` of that workspace acts on it at its next
turn and then deletes the file. A `watch` that waits for the lease leaves the request alone,
so it finds it after a takeover when the first one died before its turn.

Between the proof and `respawn-pane` a moment is left in which somebody could start
something.

### Two writers, pause and sleep

`ViewerWriter` in `src/viewer_writer.rs` holds a lease for one Herdr endpoint and one cmux
workspace, beside the lease of the host. It is renewed before every cmux command, so a
process that hung does not go on next to the one that took over.

`writer.guard` protects the lease files for milliseconds. A process that keeps it for 5
seconds stands still; the next one puts a new guard file in its place, and the old holder
finds out before it writes a lease (`StateLock::is_held`).

`watch` asks cmux with `ping` only after a turn failed. While cmux is away it keeps its
leases and tries again after 0.5 to 5 seconds. A steady and a wall clock that drift apart
by more than 5 seconds mean sleep. A second thread sleeps for a second at a time; when that
takes 5 seconds too long, the process stood still, whatever it was doing. Both lead to a new subscription and one full read.

## Runtime data (stays on your machine)

Default directory: `$XDG_STATE_HOME/cmux-herdr/`
(usually `~/.local/state/cmux-herdr/`).

Files are keyed by a **host fingerprint** (`CMUX_SURFACE_ID` +
`HERDR_SOCKET_PATH` + optional pid + Herdr workspace id) so two cmux windows
do not overwrite each other.

| File | Meaning |
|---|---|
| `parent-<fp>.json` | Which outer cmux workspace this host writes to |
| `associations-<fp>.json` | Pane → status / mirror / title-lock map |
| `writer-<fp>.json` | One-writer lease (`owner`, `pid`, heartbeat) |
| `writer-view-<hash>-<workspace uuid>.json` | The same for the viewers of one Herdr in one cmux workspace |
| `restore-request-<hash>.json` | When `restore` last asked a running `watch`, and for which cmux workspace |
| `machines.json` | Which cmux groups and workspaces `machines open` made, and for which Herdr workspaces |
| `rail-<fingerprint>.json` | Right-rail agent snapshot for sessions/feed/dock |
| `restore-<hash>.json` | Last attach, `mode: reattach` only |

Never commit these files. They can contain local pane ids and titles.

On macOS the plugin also **reads** `~/Library/Application Support/cmux-herdr/`
if a native cmux build wrote a lease there.

## macOS vs Linux

| | macOS | Linux (CI / this kind of VM) |
|---|---|---|
| Product use (`sync`, `mirror`, sidebar, LaunchAgent) | Yes, with `cmux` + `herdr` | No (those apps are macOS) |
| `./scripts/test.sh` | Yes | Yes |
| `--version` / `--help` / most of `doctor` | Yes | Yes (`doctor` skips LaunchAgent) |

CI runs the hermetic Cargo suite on Ubuntu with fake `herdr`/`cmux` scripts. That
is enough to catch Rust regressions. `e2e/live.sh` checks a real Herdr, see
[README.md](README.md#live-check).

## Optional extras

| Path | Role |
|---|---|
| `cmux-plugin.toml` | Plugin-manager manifest (`kind=sidebar`) |
| `bin/cmux-herdr-sidebar` | Sidebar TUI the official manager runs |
| `sidebars/herdr.js` | Experimental leftover sidebar (not default-installed) |
| `sidebars/herdr.swift` | Experimental leftover Swift sidebar (not default-installed) |
| `agent-skill/SKILL.md` | Dual-hierarchy notes for coding agents |
| `scripts/com.cmux-herdr.watch.plist` | LaunchAgent template (`/Users/PLACEHOLDER` is replaced on install) |

## What lives under `docs/upstream/`

Design notes and paste-ready text for **native** Herdr support inside cmux.
You do not need them to install or run this plugin. Start at
[upstream/README.md](upstream/README.md).
