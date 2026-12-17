# Native sync: design

Scope: make four capabilities work with what stock cmux and stock Herdr already
offer. No cmux fork, no overlays, no imitation controls. A capability that stock
cmux cannot do is left out and said so.

## Evidence (Herdr 0.9.5 probed live; cmux 0.65.2 read from source at the same commit)

| Need | Herdr | cmux |
|---|---|---|
| Read split ratios | `layout.updated`, `session.snapshot` | `system.tree` → `workspaces[].layout.split` (first in 0.64.23) |
| Set a ratio | `layout.set_split_ratio {tab_id, path:[bool], ratio}` (0.8.0+) | `pane.resize {absolute_axis, target_pixels}` or relative `resize-pane` |
| Learn of a user's divider drag | one event per motion | **no event**; poll `system.tree` |
| Restart marker | `terminal_id` changes; pane ids return | `boot_id` changes; workspace/surface UUIDs return, pane UUIDs do not |
| Machines | `herdr machine list/status --json`; no streaming through `--machine` | `workspace-group --external-id`, one level |

## Order

1. **Compatibility.** Valid subscription, real event names, existing cmux
   commands, `splits[]`, `ref`, explicit endpoint for every viewer, input safety.
2. **Reconnect and restore.**
3. **Divider resizing** both ways.
4. **Two-way layout sync.**
5. **Multi-machine navigation.**

Each is one PR. They edit the same files, so each branches after the previous merge.

## Rules every part follows

- **Fail closed on target.** Missing, unknown or ambiguous endpoint, session or
  machine is an error. Never fall back to the default Herdr server.
- **An empty or failed read is not a change.** Never prune, close or resize
  because a tree, a socket or a tunnel returned nothing.
- **Echo control by content.** Neither side carries an origin id. Keep the last
  agreed layout as the baseline; write only when a side differs from the baseline
  by more than 0.01; then adopt the read-back as the new baseline. One change must
  settle to zero further writes.
- **Dividers are identified by the pane ids on each side**, never by split id.
- **Ratios clamp to 0.1–0.9** on both sides.
- **Both sides changed the same divider:** Herdr wins, because it owns the panes.
  Changes to different dividers both apply.
- **Identity** is (machine profile id, session, pane id) and is rechecked against
  `terminal_id` before input or restore.
- **An uncertain write is never repeated**, on any path.
- **Older versions:** probe with read-only calls (`cmux capabilities`, the
  `layout` key, Herdr `invalid_request` + "unknown variant"). Missing support
  turns that one capability off and `doctor` says why.

## Approaches considered

- *Fork or patch cmux for a drag event:* rejected, out of scope. Drafted as an
  upstream request only.
- *Rebuild the layout on each change* (`layout.apply`, close and re-split):
  rejected, it restarts shells.
- *`herdr --machine` for remote sync:* rejected for streaming, Herdr refuses
  events and attach there. Chosen: one `ssh -L` forward of the remote Herdr
  socket per machine; the same code then serves local and remote endpoints.

## Ways it can fail (each needs a test)

Machine offline · auth required · frozen link · remote server stopped while the
tunnel still accepts · connection lost between write and acknowledgement · Herdr
restart (clean, killed) · socket file replaced · cmux restart · sleep and wake ·
two watchers on one endpoint · echo loop on an unchanged ratio · burst of resizes ·
same divider moved on both sides · different dividers moved on both sides · stale
read directly after a write · workspace never shown (0×0 container) · Dock open
(`layout` null) · zoomed tab · state from an older plugin version · pane ids reused
after a crash · same pane id on two machines · cmux without `layout` or
`pane.resize` · Herdr 0.8.x (empty error id, replayed events) · a stopping Herdr that
still answers, with an error · an empty pane list that looks like a lost session ·
a frozen Herdr on which the `herdr` command hangs too · Ctrl-C during a pending
read · keys typed while nothing answers.
