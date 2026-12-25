# cmux-herdr v0.9.0 E2E release report

Date: 2026-12-25
Release commit: filled in after the merge of this PR; every check below ran on
the release branch at `138b993` (version, changelog, documentation truth pass
and the merge-to-tag install-window fix), rebased on the main that contains
the two-way layout sync. The full gate and the live check were last green on
`138b993`; the only later commit on the branch updates HANDOFF.md. The final
repeat on the merged main commit is recorded here before the tag decision.
Tag: none yet — tagging and publishing is the maintainer's decision, this PR
only prepares it.

## What was NOT tested

- A real mouse drag of a divider or a real mouse click in the cmux app: no
  automated path exists; two short manual checks for a person are written down
  in the maintainer's release notes draft folder (outside this repository).
- The untouched cmux.app: every cmux-side proof runs against a strict fake of
  cmux 0.65.2 or a modified, isolated copy of it, never the shipping app.
- A real sleep of the computer: process pauses (SIGSTOP) and clock jumps stand
  in for it.
- Older real cmux versions: everything was checked against 0.65.2 behavior only.
- The proof in the isolated cmux copy on the second Mac is still to be repeated
  on the final main commit; it cannot run from a Linux host.

## Gate 1 — full test gate on Linux: PASS

`./scripts/test.sh` exited 0 on the release tree: offline packaging fixtures,
`cargo fmt --all --check`, strict clippy (`-D warnings`) and the locked Rust
suite, including the end-to-end behavior suites between a strict fake cmux
0.65.2 and a strict fake Herdr 0.9.5:

- `layout_sync` 11/11 — two-way layout sync: hand-closed viewers stay hidden
  without closing the Herdr pane, tab reorders move in Herdr without echo,
  opt-in split adoption, no double pane after a lost reply, a pane of an
  aborted adoption is closed again, restarts and failed reads never hide,
  `--no-cmux-ratios` keeps layout sync alive.
- `divider_sync` 16/16 — two-way divider sizes without echo or drag rollback.
- `cmux_restart` 44/44 — viewers return after a cmux restart, unfinished shell
  text is never overwritten, process pause leads to one full resync.
- `mirror_parity` 102/102, plus the watch, doctor, machines, event stream and
  packaging parity suites.
- GitHub Actions on the release PR: green on ubuntu-latest and macos-15
  (link recorded on the PR).

## Gate 2 — live check against a real Herdr 0.9.5: PASS (26/26)

`./e2e/live.sh` on the built release binary, real Herdr server of its own,
Linux x86_64, cmux-herdr 0.9.0 / herdr 0.9.5. Real output:

```
PASS  unknown session is refused                   attach --session nowhere: exit 1, no state, no cmux call
PASS  write without a named server is refused      send, close-pane, mirror and attach-pane: exit 1
PASS  event subscription is acknowledged           doctor reports the event stream for 2 panes
PASS  tab rename is seen once                      shown after 1.8 s, 2 cmux call(s), none repeated in 33 s
PASS  pane split is seen once                      shown after 3.2 s, 1 cmux call(s), none repeated in 33 s
PASS  pane close is seen once                      shown after 1.5 s, 1 cmux call(s), none repeated in 33 s
PASS  Herdr restart is noticed                     doctor: no stream while Herdr is down, a new one after the start
PASS  one marker reaches the selected pane only    1 in the pane, 0 in its neighbour, 0 in pane w1:p1 of the second server
PASS  output flows while nobody types              output arrived without a key press
PASS  pasted emoji stays intact                    89 bytes are equal, with an emoji across byte 64
PASS  viewer outlives a Herdr stop                 back after 3.8 s; 10 commands typed offline, none ran; no tab closed
PASS  viewer outlives a Herdr kill                 back after 0.8 s; 10 commands typed offline, none ran; no tab closed
PASS  viewer outlives a frozen Herdr               back after 3.7 s; 10 commands typed offline, none ran; no tab closed
PASS  viewer ends with its pane                    the viewer of the closed pane ended, the other one goes on
PASS  lost acknowledgement is not sent again       1 request, ran once, the viewer says: delivery uncertain
PASS  a link to the socket works                   a viewer behind a symbolic link shows its pane, sends keys with Enter and ends with the pane
PASS  agent rename reads back                      agent.get returns the new name
PASS  a saved machine is reached by name           marker in pane w1:p1 of the machine only; offline: exit 1 and nothing sent
PASS  a machine is a group that outlives its link  a new workspace appeared; group, workspaces and viewer outlived a frozen link; keys typed meanwhile never ran
PASS  terminal mode comes back                     Ctrl-C ended the viewer
PASS  dividers move both ways and come to rest     cmux to Herdr after 1.6 s; 20 drag steps changed Herdr pane sizes [(52, 29), (22, 29)] -> [(32, 29), (42, 29)]; 1 cmux call(s), same end; then 10 s without a write
PASS  viewers return after a cmux restart          the idle shell became a viewer again, the running program stayed until it ended, no new tab
PASS  a typed line stays until restore             the watch left a shell with an open heredoc alone and said so; restore in another tab brought the viewer back
PASS  paused watch reads everything again          stopped for 10 s; what changed meanwhile was shown 0.7 s later, one full read
PASS  of two watches one writes                    one tab per pane with two watches; the second one took over after a kill -9 of the first
PASS  everything is cleaned up                     both servers, the watch and all viewers are gone

26 passed, 0 failed
```

The same check on macOS with the isolated cmux copy is the repeat that is
still owed on the final main (see above); an earlier run of it on this feature
set passed on the second Mac during the layout sync work.

## Gate 3 — release build dry-run: PASS

The release workflow's build steps, run locally without publishing:

- `cargo build --release --locked --target x86_64-unknown-linux-gnu`: built,
  `cmux-herdr --version` prints `cmux-herdr 0.9.0`.
- `cargo check --locked` passes for the other three release targets on this
  host: `aarch64-unknown-linux-gnu` (31 s), `x86_64-apple-darwin` (39 s) and
  `aarch64-apple-darwin` (28 s) — every crate type-checks for its target,
  linking runs in the release workflow on the native runners.
- `bin/cmux-herdr-fetch` against locally served files with checksums:
  the happy path installed the served 0.9.0 binary and it printed
  `cmux-herdr 0.9.0`; with a corrupted SHA256SUMS the fetch exited 1 with
  `checksum mismatch` and installed nothing. The download stays restricted to
  https (`--proto '=https'`), verified in the shimmed run.
- The merge-to-tag window: with the preferred release answering 404 for every
  file (the v0.9.0 tag does not exist yet), the fetch walked the changelog,
  skipped the versions without a published release, and installed the served
  0.8.0 binary with the same checksum verification; with a corrupted fallback
  SHA256SUMS it installed nothing and left an existing binary untouched
  (behavior tests `untagged_preferred_release_falls_back_to_a_published_older_release`
  and `untagged_fallback_never_installs_an_unverified_asset`).
- `tests/packaging_release.py` exercises the publish workflow shell itself
  offline for the ok/existing/corrupt/missing modes: PASS in the gate.

## Gate 4 — upgrade from the published v0.8.0: PASS

- The published v0.8.2 maintenance binary (Linux x86_64) was downloaded
  and checksum-verified against its published SHA256SUMS (sha256
  `137dff85…88d7`, matches); it runs and prints `cmux-herdr 0.8.2`. 0.8.1 and
  0.8.2 write the same state file version (1) as 0.8.0, so the checks
  below cover the upgrade from any 0.8.x.
- The real published v0.8.0 binary was downloaded and checksum-verified
  against the published SHA256SUMS (sha256 `84bda5ea…1b93`, matches).
- State files are versioned (`"version": 1`) in both releases and the loader
  tolerates keys that 0.8.0 did not write: missing `mirrors` is added, missing
  `terminal_id` in a mirror entry is refreshed instead of acting on the stale
  pane id — the behavior test
  `stale_saved_state_with_reused_pane_id_updates_terminal_id_without_pushing_stale_cmux_layout`
  covers exactly the 0.8.0-era file shape and passes.
- Running viewers started by 0.8.x are not killed by an upgrade in place: the
  binary is only replaced after a complete checksum verification, and the next
  `mirror` or `watch` adopts the running viewer surfaces by their stable cmux
  surface UUIDs (covered by the mirror parity suites, 102/102).

## Gate 5 — private data and attribution scan: PASS

The tree and the history since v0.8.0 were scanned for hostnames, user names,
home paths, IP addresses and AI attribution: clean. Test fixtures use generic
names only (`devbox`, `me`, example workspace ids).

## Final result: PASS on the release branch — repeat on final main owed

Everything above reruns on the merged main commit before the maintainer tags;
the cmux-copy proof on the second Mac is part of that repeat.
