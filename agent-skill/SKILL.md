---
name: cmux-herdr
description: "Use the cmux-herdr integration only when the current process is inside Herdr nested in cmux. Requires HERDR_ENV=1, HERDR_SOCKET_PATH, and CMUX_SOCKET_PATH. Do not use merely because a task mentions Herdr, cmux, panes, agents, harness titles, delegation, subagents, or parallel work."
---

# cmux-herdr plugin

Use this skill only when the current process is inside Herdr nested in cmux. The
plugin CLI is `cmux-herdr`.

## When this skill applies

Before issuing any plugin command, verify all three required markers:

```bash
test "${HERDR_ENV:-}" = 1 &&
  test -n "${HERDR_SOCKET_PATH:-}" &&
  test -n "${CMUX_SOCKET_PATH:-}"
```

If any check fails, stop without running `cmux-herdr`: this skill does not
apply. Do not load it merely because a task mentions Herdr, cmux, panes, agents,
delegation, or parallel work. Use the standalone `herdr` or `cmux` skill only
when its own trigger matches.

After the checks pass, inspect the nested context when needed:

```bash
cmux-herdr status
```

## Dual hierarchy (do not collapse them)

| Layer | Outer (cmux) | Inner (herdr) |
|-------|--------------|---------------|
| Top   | window       | session/server |
| Mid   | workspace    | workspace (`w2`) |
| Tab   | tab/surface row | tab (`w2:t11`) |
| Leaf  | pane → surface (terminal) | pane (`w2:p34`) hosting an agent |

**Never assume tmux exists.** herdr is the inner mux. cmux is the outer macOS terminal workspace app.

## Which CLI to use

### Use `herdr` when you need to…
- List/focus **inner** tabs and panes: `herdr tab list`, `herdr pane list`
- Split an agent pane: `herdr pane split --current --direction right|down`
- Drive agents: `herdr agent list|focus|prompt|wait`
- Read pane output: `herdr pane read <pane_id>`

### Use `cmux` when you need to…
- Outer layout: workspaces, surfaces, windows (`cmux tree`, `cmux open`, …)
- Sidebar status pills / progress: `cmux set-status`, `cmux set-progress`
- App settings/docs: `cmux docs …`

### Use `cmux-herdr` when you need to…
- Diagnose install / fingerprint / LaunchAgent: `cmux-herdr doctor`
- See both contexts: `cmux-herdr status`
- Pretty inner topology: `cmux-herdr tree`
- Mirror agents into outer sidebar: `cmux-herdr sync` or `cmux-herdr watch`
- Project Herdr tabs/panes into real cmux tabs/splits: `cmux-herdr watch` (product path) or `cmux-herdr mirror` (one-shot / current tab)
- Follow one pane in this terminal: `cmux-herdr attach-pane <pane_id>`. It waits when
  Herdr is away and drops what is typed meanwhile; it ends only when the pane is gone
- Keep deep mirror live: `cmux-herdr watch` (defaults to pane projection; `--pills-only` skips it)
- After a cmux restart: `cmux-herdr restore` (or `watch`, `mirror`) starts the viewers again
  in their old tabs. `left as it is` means a program runs there: do not close it, ask the person.
  `may wait there for Enter` means an unfinished command, or a prompt that the plugin does
  not know: `restore` brings the viewer back and drops what is typed.
  `SKIPPED` or `another cmux-herdr` means another process already does the work; a
  `watch` gets the request of `restore` and does it
- Split sizes follow in both directions while `watch` runs; `watch --no-cmux-ratios` stops the
  way from cmux to Herdr. The `dividers` line of `doctor` says which ones do not follow
- Compact agent list: `cmux-herdr agents`
- Other machines saved in Herdr: `cmux-herdr machines --json`, then `cmux-herdr --machine NAME <command>` (an error never falls back to this computer). `cmux-herdr machines open NAME` shows one as a cmux workspace group, `machines go NAME WORKSPACE` selects a workspace (this moves the person's view, so only when asked)
- Focus helpers: `focus-workspace`, `focus-tab`, `focus-pane`, `focus-agent`
- Read helpers: `read-pane <pane_id>`, `read-agent <target>`
- Inner mux control (socket-first, same methods as native): `api`, `new-tab`,
  `close-pane` (`--force` if busy), `send`, `agent-prompt`, `agent-wait`, `layout`
- Herdr-only (no tmux analogue): `agent-explain`, `agent-view`, `process-info`,
  `worktree`, `manifests`, `window-title`, `start-agent`, `notify`
- Writer lease (plugin↔native handoff): `cmux-herdr lease`
- Inspect / clear mirrored pills: `cmux-herdr associations`, `cmux-herdr clear`

## Safe agent splitting

To spawn parallel agents **without breaking the outer cmux layout**:

1. Stay inside herdr — do **not** open a new cmux workspace per subagent by default.
2. Split the current herdr pane:
   ```bash
   cmux-herdr split --direction right
   # or
   herdr pane split --current --direction down
   ```
3. Start/attach the agent in the new pane (`herdr agent start reviewer --kind codex --pane …` or your usual launcher).
4. Refresh outer visibility:
   ```bash
   cmux-herdr sync
   ```

Outer cmux still shows one (or few) surfaces hosting herdr; inner topology is what multiplies.

## Status bridge contract

- Keys: `herdr:<pane_id>` (e.g. `herdr:w2:p34`)
- Colors: working=orange, idle=gray, done=green, blocked=red, unknown=gray
- Progress: `working / (working+idle+done+blocked)` via `cmux set-progress`
- Stale keys for gone panes are cleared on each sync
- The `herdr` custom sidebar binds live cmux workspaces, statuses, agents, and tabs. It does not invent a team roster.

## Common pitfalls

1. **Wrong workspace for set-status** — nested shells may have stale `CMUX_WORKSPACE_ID`. Prefer `cmux-herdr sync` (auto-resolves via host fingerprint) or pass `--workspace`.
2. **Missing host fingerprint** — auto sync/watch need `CMUX_SURFACE_ID` + `HERDR_SOCKET_PATH` (optional `HERDR_SERVER_PID`). Without them the CLI errors instead of writing pills to a random outer host. Outside a Herdr pane, every command that changes Herdr needs `--socket PATH` (or `HERDR_SOCKET_PATH`); it never picks the default server.
3. **Using cmux to split agent fleets** — that creates outer surfaces; use herdr splits instead.
4. **Assuming `herdr pane focus <id>`** — directional only; use `herdr agent focus <pane_id>` or `cmux-herdr focus-pane`.
5. **Looking for tmux sockets** — use `$HERDR_SOCKET_PATH` / `$CMUX_SOCKET_PATH`.

## Debug

```bash
cmux-herdr json-dump
herdr pane list
cmux tree --id-format both
cmux list-status --workspace <resolved>
```

## Hybrid association cache

`cmux-herdr sync` rewrites `~/.local/state/cmux-herdr/associations-<fingerprint>.json` (and matching `parent-<fingerprint>.json`) keyed by outer surface + Herdr socket (+ optional server pid). Inspect with `cmux-herdr associations`. Treat it as cache only.

If native nested attachment is live (`CMUX_HERDR_NATIVE_LIVE=1` or a fresh `native-live-*` / `writer-*.json` lease), `sync`/`watch`/`attach` skip competing projection. A dead native pid does not hold the lock. `CMUX_HERDR_FORCE_PLUGIN=1` overrides. Use `cmux-herdr lock-title` / `unlock-title` so polls do not thrash a locked display name.
