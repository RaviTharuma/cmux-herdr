# Decisions

Locked choices for this repository, newest first.

```toon
decisions[16]{date,choice,why}:
  2026-12-16,A command that changes Herdr needs a named server; a read may still use the default one (this narrows the older row on the default server),A wrong read shows the wrong list; a wrong write lands in live work
  2026-12-16,A viewer gets its socket through env and not through --socket,The cmux-herdr on PATH can be older than the one that opens the viewer
  2026-12-16,A write with an unknown outcome is never sent again by any path,Typing a command twice is worse than saying that it is uncertain
  2026-12-16,The viewer does not resize the Herdr pane,"herdr terminal session control resizes the pane under an open Herdr window, confirms no input and is missing in older Herdr"
  2026-12-16,The viewer waits with poll and leaves O_NONBLOCK alone,The flag has another value on macOS and also hits the output of the same terminal
  2026-12-16,Tab order is the order of Herdr's tab list,A moved tab keeps its number
  2026-12-16,Use an older cmux command only when cmux does not know the new one,A real failure must be reported and not hidden by the next attempt
  2026-12-16,Build only on calls stock cmux and Herdr already have,"The plugin should feel built in; no cmux fork and no imitation controls"
  2026-12-16,Keep existing viewers and commands,Released software; current users must not break
  2026-12-16,Compatibility fixes ship before the four features,The event stream and divider calls did not work against real versions
  2026-12-16,Poll cmux system.tree for divider moves,cmux publishes no event for a mouse drag
  2026-12-16,Herdr wins when both sides move the same divider,Herdr owns the panes
  2026-12-16,Divider identity is the pane ids on each side,Split ids are positional on both sides and change
  2026-12-16,One ssh socket forward per machine,herdr --machine refuses events and attach
  2026-12-16,Never fall back to the default Herdr server,A wrong target could type into live work
  2026-12-16,Draft the cmux drag-event request; do not post it without the maintainer's go,It is a public post
```
