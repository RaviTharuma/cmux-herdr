# cmux-herdr

**Ein cmux-Plugin für Herdr.**

cmux ist die offizielle Oberfläche von Herdr. Herdr ist die Engine.
Native cmux-Chrome — Maus, Reorderable, Tabs und Panes — kein
eingerahmtes Herdr-Fenster.

```bash
cmux-tui sidebar plugin install https://github.com/RaviTharuma/cmux-herdr.git
cmux-herdr doctor
cmux-herdr watch
```

Das GitHub-Projekt ist öffentlich:
**https://github.com/RaviTharuma/cmux-herdr**

Die technische Hauptsprache des Repos ist **Englisch** (README, Issues, PRs),
damit andere mitmachen können. Diese Seite ist der deutsche Produktüberblick.
Vollständige Befehle und Flags: [README.md](../../README.md).

## Was ist das Plugin?

Zwei Programme stecken ineinander:

1. **cmux** — die offizielle GUI: Fenster, Workspaces, Tabs, Panes.
2. **Herdr** — die Engine für KI-Agenten (Tabs, Panes, Status).

Ohne Plugin sieht cmux oft nur **eine** Fläche namens `herdr`. **cmux-herdr**
macht cmux zur Herdr-Oberfläche:

- Agent-Status von Herdr → Status-Pills in der cmux-Sidebar
- Herdr-Tabs und -Panes → echte cmux-Tabs und Splits (`watch`)
- Eine CLI (`cmux-herdr`), um die Engine zu steuern
- Agent-Skill, LaunchAgent, Status-Pills und `watch`
- Optionaler `update-service` (LaunchAgent / systemd): Herdr-Updates mit
  Backup/Rollback — nur wenn du ihn bewusst installierst; Manifest-URL musst
  du selbst angeben

Es ist **kein** Bestandteil von `cmux.app`. Du installierst das Plugin selbst.
Der Plugin-Manager lädt eine checksum-verifizierte Rust-Binärdatei; Nutzer
brauchen weder Python noch eine Rust-Toolchain.

Aktuelle Versionslinie: **v0.9.0**; bis ihr Tag veröffentlicht ist, ist v0.8.2 die neueste veröffentlichte Version. Der Plugin-Manager lädt die veröffentlichte Binärdatei; solange der Tag von v0.9.0 noch nicht existiert, installiert er automatisch die neueste ältere checksum-verifizierte Binärdatei statt zu scheitern.

## Installation

Offizielle Installation ist der cmux-Plugin-Manager plus die `cmux-herdr`-CLI.
Native Herdr-Chrome gehört in cmux selbst; die Vorschläge dafür (#8736 / #10045)
wurden ohne Merge geschlossen. Dieses Plugin kopiert
keine Custom-Sidebar nach `~/.config/cmux/sidebars/`.

```bash
cmux-tui sidebar plugin install https://github.com/RaviTharuma/cmux-herdr.git
cmux-tui sidebar plugin use cmux-herdr
cmux-tui sidebar plugin update cmux-herdr
cmux-tui sidebar plugin remove cmux-herdr
```

`./scripts/install.sh` ist nur für Mitwirkende (CLI-Symlink + Skill, siehe
CONTRIBUTING). Es kopiert keine Sidebar-Dateien.

Schnellstart in einer Herdr-Pane *in* cmux:

```bash
cmux-herdr doctor
cmux-herdr watch
```

`watch` reicht. Du bleibst in der cmux-Oberfläche. `sidebars/herdr.js` und
`herdr.swift` bleiben im Repo als experimentelle Reste, nicht als Default.

## Was du zum Benutzen brauchst

- macOS mit `cmux`, `cmux-tui` und `herdr` im `PATH`
- Eine `cmux-tui`-Version mit `sidebar plugin`
- Herdr 0.8+
- Einen funktionierenden Herdr-Socket

Zum **Testen der Quellen** brauchst du Rust/Cargo. Die vier unterstützten
Release-Ziele werden automatisch geladen; `cargo build --release` ist nur ein
Fallback für ungewöhnliche Architekturen oder Offline-Entwicklung.

## FAQ

**Ist das offiziell in cmux eingebaut?**
Nein. Es ist ein installierbares Plugin. Du behältst es, wenn du cmux
aktualisierst.

**Braucht es einen cmux-PR?**
Nein. Installieren und loslegen.

**Ersetzt es natives ssh-tmux?**
Nein. `watch` erzeugt zusätzliche cmux-Ansichten der laufenden Herdr-Sitzung.
Die echten PTYs bleiben bei Herdr.

## Aufbau des Repos (kurz)

| Ordner | Inhalt |
|---|---|
| `src/*.rs` | Rust-Laufzeit: CLI, Sidebar, Socket, Mirror, Status und Update-Service |
| `bin/*` | Dünne POSIX-sh-Launcher, die die Binärdatei starten |
| `tests/` | Cargo-Integrations- und Verhaltenstests |
| `cmux-plugin.toml` | Manifest für den offiziellen Plugin-Manager |
| `scripts/` | Entwickler-Install, Deinstallieren und Test-Skript |
| `sidebars/` | Experimentelle Reste (nicht standardmäßig installiert) |
| `agent-skill/` | Skill für Coding-Agenten |
| `docs/` | Diese Dokumentation |
| `LICENSE` | MIT — andere dürfen den Code nutzen und verändern |

Mehr: [ARCHITECTURE.md](../ARCHITECTURE.md).

## GitHub auf Deutsch

Wenn du GitHub zum ersten Mal als Maintainer nutzt: **[GITHUB.md](GITHUB.md)**.

## Lizenz und Privates

- Lizenz: MIT ([LICENSE](../../LICENSE)).
- Keine API-Keys, keine Konten, keine Telemetrie.
- Zustandsdateien liegen nur lokal unter `~/.local/state/cmux-herdr/`.
- Ein frühes Dump einer lokalen cmux/Herdr-Sitzung wurde aus `main`
  entfernt. Lade so etwas nie wieder hoch.
