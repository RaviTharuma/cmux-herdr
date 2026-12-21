# Documentation index

Product docs for **cmux-herdr**, the cmux plugin for Herdr.

| Doc | Audience | What it is |
|---|---|---|
| [../README.md](../README.md) | Everyone | Plugin landing page: install, features, commands |
| [de/README.md](de/README.md) | Deutsch | Produktüberblick |
| [de/GITHUB.md](de/GITHUB.md) | Deutsch | Issues, PRs, Releases, Secrets |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Contributors | Rust layout, distribution, macOS vs Linux |
| [RIGHT_RAIL.md](RIGHT_RAIL.md) | Contributors | Right-rail Agents/sessions/feed/dock (Moshi keep/discard) |
| [PLUGIN_DESIGN.md](PLUGIN_DESIGN.md) | Contributors | How the plugin talks to cmux and Herdr |
| [../CONTRIBUTING.md](../CONTRIBUTING.md) | Contributors | How to test and open a PR |
| [MAINTAINING.md](MAINTAINING.md) | Repo owner | GitHub open-source checklist |
| [../mapping/concept-map.md](../mapping/concept-map.md) | Contributors | cmux ↔ Herdr ↔ tmux vocabulary |
| [../OPEN.md](../OPEN.md) | Contributors | What the plugin does not claim |
| [../RELEASE.md](../RELEASE.md) | Maintainers | How to cut a tag |
| [upstream/README.md](upstream/README.md) | Native-track readers | Design notes for **cmux**, not this plugin |

Runtime is a checksum-verified Rust binary. `./scripts/test.sh` runs the exact
Cargo checks: `cargo fmt --check`, `cargo clippy -- -D warnings`, and
`cargo test`.

## Live check

`e2e/live.sh [path/to/cmux-herdr]` runs the plugin against a real Herdr. It needs
`herdr` and `python3`, takes about seven minutes and skips with a message when one
is missing.

- It starts two Herdr servers of its own under `/tmp` and removes them at the end.
  It refuses to run when Herdr would use your default session or the one you are in.
- cmux is the strict fake from the test suite. A pass says nothing about the cmux
  app.
- It checks the event subscription, one reaction each to a rename, a split and a
  close, a Herdr restart, a marker that reaches only the selected pane, a viewer that
  outlives a stopped, a killed and a frozen Herdr without running what was typed
  meanwhile, a viewer that ends with its pane, a lost answer that is not sent again, an unknown session, an emoji paste, an agent
  rename, a saved machine behind a simulated ssh, its group in cmux through a frozen link and the
  terminal mode.
- It moves a divider in the fake cmux and drags one in a Herdr window, and checks that
  both sides end at the same place and that nothing is written for 10 seconds after.
- With the fake cmux and real shells it also checks that viewers return after a cmux
  restart without replacing a running program or an unfinished command, that `restore`
  reaches a running `watch`, that a stopped `watch` reads everything
  again, and that of two watches one writes.
- It prints a PASS/FAIL table and writes it to `target/live-e2e.txt`
  (`CMUX_HERDR_LIVE_REPORT` names another file). The table has no path or host name.
