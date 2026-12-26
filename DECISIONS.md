# Decisions

Locked choices for this repository, newest first.

```toon
decisions[82]{date,choice,why}:
  2026-12-25,"A look at the shells that ran out of its time budget is unsure, not a program that runs there","It proves nothing about the tab: the shell of the tab may sit behind a crowd of foreign ones while cmux still lists the terminal from before its restart. As a program, an asked restore lost that tab"
  2026-12-25,"Only a pane that Herdr named in its answer to pane.split is closed again; after a lost answer a new pane stays","The request may never have arrived, and then the one new pane in the tab is somebody else's"
  2026-12-25,"A stored tab order without a terminal_id is dropped once and cmux gets the order of Herdr","v0.8.x noted the order of a tab in a hidden workspace before cmux had it; taking it as agreed reversed the tabs in Herdr"
  2026-12-25,"After an asked look, only the tabs where an error of cmux, of ps or of the launch said nothing are tried again, at later full looks, for at most ten minutes, and what a person typed there is kept","A failed look used up the one request and a person's restore was lost. Keeping the whole request would ask again for tabs that already answered, and could take one where a person now types"
  2026-12-25,"A watch reads the restore request again right before it decides about a tab, inside the projection that is already running","Under load one projection takes many seconds; a request that came while it ran waited for a whole second one and missed restore's wait"
  2026-12-25,"The fake ssh puts the install folders that a remote command adds to PATH inside the machine's directory","A machine without herdr found the Homebrew herdr of the test host through /opt/homebrew/bin; production keeps that lookup, real remote Macs need it"
  2026-12-24,"With the divider sync off (--no-cmux-ratios) the layout sync reads the tree on its own schedule; with both on, only the divider schedule drives the shared read","gating the shared read on the divider sync alone silently disabled all of two-way layout sync under the flag, while gating it on either schedule doubled the rest read rate once the two clocks drifted out of phase"
  2026-12-24,"A pane created for a split adoption that stops halfway is closed again; a lost close is not repeated and unidentifiable new panes are left alone","nothing in cmux showed the pane, so the projection would bring it up as a viewer the person never asked for; closing somebody else's pane is worse than one pane too many"
  2026-12-24,"A new viewer has no tab_index; only a sort that cmux carried out records one","The sort waits while the workspace is hidden. A position noted at creation made the next run believe it was done"
  2026-12-24,"A writer keeps its lease alive while one cmux command runs; only a stopped or dead process loses it","A slow cmux answer on a loaded host outlived the 3 s test lease, so a waiting watch took over from one that was still working. A stopped process stops the heartbeat thread too, and a hung cmux command ends at its 15 s timeout"
  2026-12-24,"Inside .beads/ only the tracked config and hooks are allowed, JSONL and NDJSON exports are ignored everywhere, backups stay off and the tracked prepare-commit-msg is a no-op","The repo is public: a manual export or a backup destination could publish issue data, and bd's own hook writes an Executed-By trailer when BD_ACTOR is set; a tracked no-op wins over a reinstall, which then shows as a diff"
  2026-12-24,"Tasks live in Beads on the Homelab Dolt server, database cmux_herdr, prefix cmux-herdr; only .beads/ config is tracked","The fleet tracks every owned repo with bd in server mode; the beads user cannot create databases, so an admin created it and granted beads per the Homelab beads runbook"
  2026-12-24,"Every viewer gets a short PATH with the directory of herdr, not only one of another machine","cmux gives its tabs the PATH it was opened with; from the Finder that is the one of the system, without Homebrew. The whole PATH is too long for cmux 0.65.2"
  2026-12-23,"cmux has no Herdr layout mirror, closed-tab recovery or custom surface-title flag; watch remembers hand-closed viewers as hidden, moves reordered tabs with tab.move, adopts idle shell splits only with --cmux-splits, and leaves cmux tab renames one-way","ssh-tmux needs tmux control mode, layout.open makes a new workspace, recover is for cmux agent sessions, and surface.list gives one title for both user renames and terminal escape sequences"
  2026-12-23,"The layout look rides on the divider look and reads the same tree answer; open work (a split or reorder whose answer is missing) reads on its own","two pollers out of phase ask cmux twice a second at rest, and a settled watch may cost one read a second, exactly as before layout sync existed"
  2026-12-17,Only the usual prompts count as an empty shell; with any other last line the tab stays and restore is named,"cmux 0.65.2 and its main branch take the shell state (report_shell_state) but give it out nowhere: sidebar-state and debug.terminals show nothing while a heredoc is open, so we read surface.read_text ourselves"
  2026-12-17,A stored short workspace id is never used and never replaces a known UUID,"cmux keeps the UUID over a restart and gives new short ids; we use its UUID. In 0.65.2 an old id answered not found, so pills were lost"
  2026-12-17,Who carries out a restore request deletes its file,"cmux has no such request. A watch that takes over must find an open one, and must not repeat a finished one"
  2026-12-18,"A write whose answer never came is looked up before any repeat, and a repeat only matches what it looks up","An uncertain Herdr write or cmux resize sent twice moves the divider twice; a repeat after the person moved on would undo their drag"
  2026-12-18,"A failed live read aborts the resize instead of reusing the ratio from the snapshot","The snapshot can be a drag the mouse has left behind; a write on it would put the divider back"
  2026-12-18,"Every position a chain of fast drags left behind counts as a drag position for ten seconds, not only the first one","cmux reports old geometry for a while and a middle position of two fast drags is neither the start nor the end"
  2026-12-18,"A difference inside the 0.01 tolerance plans no cmux resize, however many points it rounds to","On a wide pane six points of noise became a visible move and an answer in the other direction"
  2026-12-17,"cmux cannot link split sizes to Herdr by itself; we use its tree and resize-pane and build the comparison and the Herdr call","cmux ssh-tmux links dividers both ways but only over tmux control mode, which Herdr does not speak; local-tmux hands a terminal to tmux; CmuxHerdrResume on cmux main only starts herdr again; pane.resized comes only for a resize by command, and device.workspace.layout.changed goes only to a paired Mac, not to cmux events"
  2026-12-17,Only the projection moves cmux dividers and only DividerSync moves Herdr dividers,Two writers on one side would answer each other
  2026-12-17,The last agreed ratio lives with the viewer in the association file,The projection already kept one there; mirror and watch and a second watch share it
  2026-12-17,A divider without the same panes on both sides still follows Herdr but never goes back,Not setting it at all would take away sizes that mirror and watch set today
  2026-12-17,"After a move by the plugin an old cmux position is unknown for up to 10 seconds, and any position for 1 second","cmux showed old values for up to 0.9 s, once for more than 5 s"
  2026-12-17,"The way back is on by default, with --no-cmux-ratios to turn it off",watch already promised equal ratios
  2026-12-17,Group viewers wait for an exact machine profile id and session at startup,A missing catalog or reassigned session must neither end the cmux workspace nor send keys to a different session
  2026-12-17,"Other machines use the workspace groups of cmux (create, icon, ungroup) and its workspaces, pills and workspace.select; we build only the part that knows Herdr","cmux ssh opens one workspace with one remote shell, installs its own daemon there, forwards no Unix socket and keeps typed keys for later; cmux cloud is for rented machines of cmux; cmux remotes lists paired iOS devices; none of them lists Herdr workspaces, panes or agents"
  2026-12-17,The offline state of a machine is the icon of its group and a pill; not workspace.remote.status,That one and workspace.remote.reconnect act only on workspaces that cmux ssh made
  2026-12-17,A machine group has the profile id and the session of the machine in external_id,Names change and two machines have the same pane ids
  2026-12-17,"A workspace or group that a person closed, renamed or pinned is left alone; only machines open brings a closed one back",The sidebar belongs to the person
  2026-12-17,An empty or failed answer of a machine closes nothing,Only a list with other workspaces proves that one is gone
  2026-12-17,Keep a machine viewer open and discard input when its pane is gone,cmux closes a workspace when its last terminal exits before watch can retarget it
  2026-12-17,What was typed without an answer of Herdr for 2 seconds is dropped; the time between two requests counts,A frozen link or a viewer that stood still holds the keys and would run them later
  2026-12-17,The reason of a lost link is a file next to its sockets and all processes wait for the same next try,Every viewer is a process of its own and only one of them has the ssh
  2026-12-17,A viewer of another machine gets a short PATH with the directories of herdr and ssh,cmux 0.65.2 closes the connection on about every second request of more than 1 to 2 KB
  2026-12-17,Older cmux gets one message and no group,Without external_id a second run could not recognise its own groups
  2026-12-17,"cmux restores its tabs and their UUIDs and we use that; we only start our viewers in them again","restore-session gives plain shells; session restore covers only its own agent sessions; surface resume set runs a command by itself only after the person approved it in a cmux dialog, for one folder; restore --surface replaces the program that calls it, so it reaches no other tab; cmux pull request 20293 (not in 0.65.2) reattaches programs named herdr, not our viewers"
  2026-12-17,A tab where cmux has an initial_command or resume_binding is never replaced,cmux or a person started that program on purpose
  2026-12-17,A run that cannot read the whole cmux workspace ends with an error,"The old fallback saw no tabs, took no lease and opened second viewers"
  2026-12-17,A missing answer about the start of cmux never counts as a restart,Only two different ids prove that nobody ended the viewer
  2026-12-17,The two minutes count only looks that found a program,Sleep or a closed cmux or a cmux without an answer says nothing about a person
  2026-12-17,"Records of other cmux tabs for the same Herdr socket and workspace are read, not merged into one file",Old records stay valid and no run has to migrate them
  2026-12-17,restore asks a running watch through a file instead of writing next to it,One writer stays one writer
  2026-12-17,A state guard held for 5 seconds is replaced,A stopped process kept every other one waiting for good
  2026-12-16,A viewer replaces a shell after a cmux restart only with proof that it idles,What cannot be proven may be the work of a person
  2026-12-16,The tty that cmux prints is only a first guess; controlling_tty decides,cmux shows the one from before the restart until a shell reports again
  2026-12-16,watch stops trying for a used tab after it watched a program there for two minutes; restore always tries,After that a person has made the tab theirs
  2026-12-16,Address cmux workspaces and tabs by UUID and keep the short refs beside them,Refs change with every start of cmux; older state files have only refs
  2026-12-16,"One lease per Herdr endpoint and cmux workspace, beside the lease of the host",Two watches in different cmux tabs have different hosts and still write to the same place
  2026-12-16,A pill counts as unchanged only while cmux still shows it,cmux forgets its pills in a restart
  2026-12-16,A viewer ends only when Herdr lists other panes but not its own,cmux closes the tab of a viewer that ends; a lost link proves nothing about the pane
  2026-12-16,Keys typed while Herdr is away are dropped and never kept for later,A command that was typed blind can hit a new program
  2026-12-16,A viewer looks up terminal_id before every send,"Herdr restarts in about 0.1 s, between two polls, and reuses pane ids after a crash; the price is a second round trip per send"
  2026-12-16,watch asks with ping before each turn instead of handling every failed call,One place decides that Herdr is away and nothing is projected from half an answer
  2026-12-16,The ssh of a machine belongs to all commands that use it and ends with the last one,If it ended with the command that started it the others would lose their answer
  2026-12-16,A shell next to ssh waits for closed pipes and cleans up,macOS cannot end a child with its parent and kill -9 runs no cleanup
  2026-12-16,--machine is an allow-list; mirror and attach and restore and rail are refused,What they open would lose its server when the command ends
  2026-12-16,The remote command is a constant and the session is picked from its JSON here,No text of the saved list reaches a remote shell
  2026-12-16,"Viewers close after a read without panes only when Herdr also lists no tabs and no workspaces, and a later run finds the same","Every Herdr tab has a pane, so tabs without panes are a failed read; one wrong read would close every viewer"
  2026-12-16,No fallback for pane.focus and key arrays and format ansi,The API schemas of Herdr 0.8.0 and 0.8.2 have all three and every method the plugin may call
  2026-12-16,No extra probe for resize-pane and reorder-surface and focus-panel and list-panels,All checked cmux releases from 0.62.0 to 0.65.2 have them and older ones already fail the existing probe
  2026-12-16,The cmux focus follows Herdr only while the person is in a viewer,Moving it away from a terminal in use sends keys to the wrong program
  2026-12-16,Close a cmux tab only when cmux started it as the viewer of that pane; look before the first call,Another program or shell in the tab belongs to the person and cmux closes an idle shell without asking
  2026-12-16,A command that changes Herdr needs a named server; a read may still use the default one (this narrows the older row on the default server),A wrong read shows the wrong list; a wrong write lands in live work
  2026-12-16,A viewer gets its socket through env and not through --socket,The cmux-herdr on PATH can be older than the one that opens the viewer
  2026-12-16,A write with an unknown outcome is never sent again by any path,Typing a command twice is worse than saying that it is uncertain
  2026-12-16,The viewer does not resize the Herdr pane,"herdr terminal session control resizes the pane under an open Herdr window, confirms no input and is missing in older Herdr"
  2026-12-16,The viewer waits with poll and leaves O_NONBLOCK alone,The flag has another value on macOS and also hits the output of the same terminal
  2026-12-16,Tab order is the order of Herdr's tab list,A moved tab keeps its number
  2026-12-16,No fallback for cmux commands that no release ever had,No release tag from 0.23.0 to 0.65.2 has them
  2026-12-16,Build only on calls stock cmux and Herdr already have,"The plugin should feel built in; no cmux fork and no imitation controls"
  2026-12-16,"Keep existing viewers and commands; restart in place only a viewer that names no server while its server is not the default one",Released software; current users must not break
  2026-12-16,Compatibility fixes ship before the four features,The event stream and divider calls did not work against real versions
  2026-12-16,Poll cmux system.tree for divider moves,cmux publishes no event for a mouse drag
  2026-12-16,Herdr wins when both sides move the same divider,Herdr owns the panes
  2026-12-16,Divider identity is the pane ids on each side,Split ids are positional on both sides and change
  2026-12-16,One ssh socket forward per machine,herdr --machine refuses events and attach
  2026-12-16,Never fall back to the default Herdr server,A wrong target could type into live work
  2026-12-16,Draft the cmux drag-event request; do not post it without the maintainer's go,It is a public post
```
