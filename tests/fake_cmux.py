#!/usr/bin/env python3
"""A stateful cmux 0.65.2 command line for tests.

It knows only the commands and flags the plugin may use and refuses the rest
with the text and exit code of the real tool. Shapes and resize arithmetic
follow the cmux v0.65.2 source. State: $FAKE_CMUX_STATE (JSON), calls:
$FAKE_CMUX_LOG. A state with "old": true plays a cmux before 0.64.23: its tree
has no layout and it closes a surface without asking. "dock": true opens a Dock.
"fail" lists commands that exist but fail, "shown": false puts another workspace
in front, "slow": true serves the geometry from before a resize once more, as
the real app does for up to some 100 ms, and "slow_ms" serves it for that long. "down": true plays a closed app.
"unlisted": true leaves a surface out of debug.terminals, as for a terminal
cmux does not list yet.
"shell" of a surface is the pid of the process group leader in it, "ready":
false says that it never started a process, "screen" is the text in it, "view" is
what a person sees of it after scrolling up,
"initial" and "resume" are what cmux itself starts there. "fail_times" counts how
often a command still times out, "sleep" holds one up for some seconds, "late" is
the time before which only the host tab is back. "other" is a second workspace,
"extra" are those made over rpc, "groups" their groups, "selected" is the last one
that a program selected.
Only tests call "fake-restart": the app ends and comes back with its session, like
the real one after a quit. "fake-drag" <Herdr pane> <ratio> is the mouse on the
divider in front of that viewer; like the real app it sends no event.
"fake-switch" sets one key of the state, "fake-restart-with" <ratio> restarts with an
older ratio of the outermost divider.
"""
import fcntl
import json
import os
import sys
import time

HELP = {
    "new-split": "Usage: cmux new-split <left|right|up|down> [--surface <id|ref>]",
    "new-surface": "Usage: cmux new-surface [--pane <id|ref>]",
    "respawn-pane": "Usage: cmux respawn-pane --surface <id|ref> --command <cmd>",
    "rename-tab": "Usage: cmux rename-tab [--surface <id|ref>] [--title <title>]",
}


class CmuxError(Exception):
    def __init__(self, message, code=1):
        super().__init__(message)
        self.code = code


def new_state():
    return {
        "old": False,
        "next": 2,
        "container": [1200.0, 800.0],
        "workspace": "workspace:1",
        "surfaces": {"surface:1": {"title": "host", "command": None}},
        "panes": {"pane:1": {"surfaces": ["surface:1"], "selected": "surface:1"}},
        "tree": "pane:1",
        "focused": "surface:1",
        "shown": True,
        "status": {},
        "boot": 0,
        "uuids": {},
        "extra": [],
        "groups": [],
        "selected": None,
    }


BOOT = 0
UUIDS = {}


def uuid(ref):
    """A UUID survives a restart. A ref does not, and names something else then."""
    if ref in UUIDS:
        return UUIDS[ref]
    kind, number = ref.split(":")
    prefix = {"window": "0", "workspace": "1", "pane": "2", "surface": "3", "workspace_group": "4"}[kind]
    return "%s0000000-0000-4000-8%03d-%012d" % (prefix, BOOT, int(number))


def restart(state):
    """Windows, workspaces and surfaces keep their UUID, panes do not. Every
    program is gone; a surface that a person sees has a new shell."""
    old = {kind: list(state[kind + "s"]) for kind in ("surface", "pane")}
    new = {ref: "%s:%d" % (kind, index + 1) for kind in old for index, ref in enumerate(reversed(old[kind]))}
    uuids = {new[ref]: uuid(ref) for ref in old["surface"]}
    workspace = "workspace:%d" % (int(state["workspace"].split(":")[1]) + 1)
    uuids[workspace] = uuid(state["workspace"])

    def rename(node):
        return new[node] if isinstance(node, str) else dict(node, children=[rename(child) for child in node["children"]])

    for space in state["extra"]:
        later = {ref: "%s:%d" % (ref.split(":")[0], int(ref.split(":")[1]) + 1000)
                 for ref in [space["workspace"], *space["surfaces"], *space["panes"]]}
        uuids.update({new: uuid(old) for old, new in later.items() if not old.startswith("pane")})
        space.update(
            workspace=later[space["workspace"]],
            focused=later[space["focused"]],
            tree=later[space["tree"]],
            status={},
            panes={later[ref]: {"surfaces": [later[x] for x in pane["surfaces"]], "selected": later[pane["selected"]]}
                   for ref, pane in space["panes"].items()},
            surfaces={later[ref]: {"title": surface["title"], "command": None, "ready": False}
                      for ref, surface in space["surfaces"].items()},
        )
    state.update(
        boot=state["boot"] + 1,
        uuids=uuids,
        workspace=workspace,
        next=max(len(refs) for refs in old.values()) + 1,
        focused=new[state["focused"]],
        tree=rename(state["tree"]),
        panes={new[ref]: {"surfaces": [new[x] for x in pane["surfaces"]], "selected": new[pane["selected"]]}
               for ref, pane in state["panes"].items()},
        surfaces={new[ref]: {"title": surface["title"], "command": None, "ready": state["shown"]}
                  for ref, surface in state["surfaces"].items()},
        status={},
    )


def both(kind, ref):
    return {kind + "_id": ref and uuid(ref), kind + "_ref": ref}


def format_ids(value, mode):
    if isinstance(value, list):
        return [format_ids(item, mode) for item in value]
    if not isinstance(value, dict):
        return value
    out = {key: format_ids(item, mode) for key, item in value.items()}
    drop, keep = ("id", "ref") if mode == "refs" else ("ref", "id")
    if mode != "both":
        if drop in out and keep in out:
            del out[drop]
        for key in list(out):
            for suffix in ("", "s"):
                end = "_" + drop + suffix
                if key.endswith(end) and key[: -len(end)] + "_" + keep + suffix in out:
                    out.pop(key, None)
    return out


class Cmux:
    def __init__(self, state):
        self.state = state

    # --- lookups ---
    def resolve(self, kind, raw):
        known = {
            "workspace": [self.state["workspace"]],
            "pane": list(self.state["panes"]),
            "surface": list(self.state["surfaces"]),
        }[kind]
        first = self.state.get("index", 0) if kind == "workspace" else 0
        for index, ref in enumerate(known, first):
            if raw in (ref, uuid(ref), str(index)):
                return ref
        raise CmuxError("not_found: %s not found" % kind.capitalize())

    def pane_of(self, surface):
        return next(p for p, v in self.state["panes"].items() if surface in v["surfaces"])

    def options(self, args, values, flags=()):
        found, rest, index = {}, [], 0
        while index < len(args):
            name, _, inline = args[index].partition("=")
            if name in values and inline:
                found[name] = inline
            elif name in values and index + 1 < len(args):
                index += 1
                found[name] = args[index]
            elif name in flags:
                found[name] = True
            elif name.startswith("--"):
                raise CmuxError("unknown flag '%s'" % name)
            else:
                rest.append(args[index])
            index += 1
        if "--workspace" in found:
            self.resolve("workspace", found["--workspace"])
        return found, rest

    # --- geometry: the first child gets ratio * axis ---
    def frames(self, node=None, box=None, out=None):
        node = self.state["tree"] if node is None else node
        box = box or [0.0, 0.0] + self.state["container"]
        out = {} if out is None else out
        if isinstance(node, str):
            out[node] = box
            return out
        x, y, w, h = box
        if node["direction"] == "horizontal":
            first, second = [x, y, w * node["split"], h], [x + w * node["split"], y, w * (1 - node["split"]), h]
        else:
            first, second = [x, y, w, h * node["split"]], [x, y + h * node["split"], w, h * (1 - node["split"])]
        self.frames(node["children"][0], first, out)
        self.frames(node["children"][1], second, out)
        return out

    def ancestors(self, pane):
        """(split, pane is in the first child, axis pixels), nearest first."""
        found = []

        def walk(node):
            if isinstance(node, str):
                return node == pane, [node]
            first, left = walk(node["children"][0])
            second, right = walk(node["children"][1])
            if first or second:
                frames = [self.frames()[leaf] for leaf in left + right]
                side = 0 if node["direction"] == "horizontal" else 1
                axis = max(f[side] + f[side + 2] for f in frames) - min(f[side] for f in frames)
                found.append((node, first, max(axis, 1.0)))
            return first or second, left + right

        walk(self.state["tree"])
        return found

    def replace(self, node, pane, new):
        if node is None:
            return None
        if isinstance(node, str):
            return new if node == pane else node
        node["children"] = [self.replace(child, pane, new) for child in node["children"]]
        kept = [child for child in node["children"] if child is not None]
        return node if len(kept) == 2 else (kept[0] if kept else None)

    def layout(self, node):
        if node is None:
            return None
        if isinstance(node, str):
            return {"pane": {"id": uuid(node), "ref": node}}
        return {"direction": node["direction"], "split": node["split"], "children": [self.layout(c) for c in node["children"]]}

    # --- commands ---
    def new_surface(self, pane):
        ref = "surface:%d" % self.state["next"]
        self.state["next"] += 1
        self.state["surfaces"][ref] = {"title": "Terminal", "command": None}
        tabs = self.state["panes"][pane]
        # The real cmux puts a new tab next to the selected one and shows it,
        # except in the pane that has the focus.
        place = tabs["surfaces"].index(tabs["selected"]) + 1 if tabs["selected"] else 0
        is_focused = self.state["focused"] in tabs["surfaces"]
        tabs["surfaces"].insert(place, ref)
        if not is_focused:
            tabs["selected"] = ref
        return dict(both("surface", ref), **both("pane", pane), **both("workspace", self.state["workspace"]))

    def run(self, command, args):
        s = self.state
        if command in s.get("fail", []):
            raise CmuxError("internal_error: %s failed" % command)
        if command == "new-surface":
            opts, rest = self.options(args, ["--type", "--pane", "--workspace", "--focus"])
            if rest:
                raise CmuxError("new-surface: unexpected argument")
            # The real cmux takes the focused pane without --pane or for an old ref.
            pane = next((p for p in s["panes"] if opts.get("--pane") in (p, uuid(p))), None)
            return self.new_surface(pane or self.pane_of(s["focused"]))
        if command == "new-split":
            opts, rest = self.options(args, ["--surface", "--workspace", "--focus"])
            if len(rest) != 1 or rest[0] not in ("left", "right", "up", "down"):
                raise CmuxError("new-split requires a direction")
            source = self.pane_of(self.resolve("surface", opts["--surface"]))
            pane = "pane:%d" % s["next"]
            s["panes"][pane] = {"surfaces": [], "selected": None}
            order = [source, pane] if rest[0] in ("right", "down") else [pane, source]
            direction = "horizontal" if rest[0] in ("left", "right") else "vertical"
            s["tree"] = self.replace(s["tree"], source, {"direction": direction, "split": 0.5, "children": order})
            return self.new_surface(pane)
        if command == "respawn-pane":
            opts, _ = self.options(args, ["--surface", "--command", "--workspace"])
            surface = self.resolve("surface", opts["--surface"])
            s["surfaces"][surface].update(command=opts["--command"], ready=True, shell=None)
            # The real cmux moves the focus to a respawned surface that its pane shows.
            if s["panes"][self.pane_of(surface)]["selected"] == surface:
                self.select(surface)
            return {"ok": True}
        if command == "rename-tab":
            opts, rest = self.options(args, ["--surface", "--title", "--workspace"])
            s["surfaces"][self.resolve("surface", opts["--surface"])]["title"] = opts.get("--title") or " ".join(rest)
            return {"ok": True}
        if command == "close-surface":
            opts, _ = self.options(args, ["--surface", "--workspace"], [] if s["old"] else ["--force"])
            surface = self.resolve("surface", opts["--surface"])
            pane = self.pane_of(surface)
            if s["surfaces"][surface]["command"] and "--force" not in opts and not s["old"]:
                raise CmuxError("confirmation_required: Surface has a running process; retry with force=true")
            s["panes"][pane]["surfaces"].remove(surface)
            del s["surfaces"][surface]
            left = s["panes"][pane]["surfaces"]
            if left:
                s["panes"][pane]["selected"] = left[-1]
            else:
                del s["panes"][pane]
                s["tree"] = self.replace(s["tree"], pane, None)
            owner = next((space for space in s["extra"] if uuid(space["workspace"]) == uuid(s["workspace"])), None)
            if not s["panes"]:
                # cmux closes a workspace with its last surface. The state of an
                # extra workspace stands in the main keys while it is in use.
                if owner:
                    # Hand the empty keys back, then drop the workspace itself.
                    swap(s, owner)
                    self.close_workspace(s, owner)
                    if s["extra"]:
                        swap(s, s["extra"][0])
                s["focused"] = "surface:1"
            else:
                # Where the keys belong to an extra workspace, take the empty
                # pane out of its own copy too, or its tree keeps a dead pane.
                if owner and not left:
                    swap(s, owner)
                    owner["panes"].pop(pane, None)
                    owner["tree"] = self.replace(owner["tree"], pane, None)
                    swap(s, owner)
                if s["focused"] == surface:
                    s["focused"] = s["panes"][next(iter(s["panes"])) if not left else pane]["selected"]
            return {"ok": True}
        if command == "reorder-surface":
            opts, _ = self.options(args, ["--surface", "--index", "--before", "--after", "--workspace", "--focus"])
            surface = self.resolve("surface", opts["--surface"])
            siblings = s["panes"][self.pane_of(surface)]["surfaces"]
            if "--index" in opts:
                siblings.remove(surface)
                siblings.insert(int(opts["--index"]), surface)
            else:
                side = "--after" if "--after" in opts else "--before"
                anchor = self.resolve("surface", opts[side])
                if anchor not in siblings:
                    raise CmuxError("invalid_params: Anchor surface must be in the same pane")
                siblings.remove(surface)
                siblings.insert(siblings.index(anchor) + (side == "--after"), surface)
            # The real cmux selects the moved tab, whatever --focus says.
            self.select(surface)
            return both("surface", surface)
        if command == "focus-panel":
            opts, _ = self.options(args, ["--panel", "--workspace"])
            surface = self.resolve("surface", opts["--panel"])
            s["shown"] = True
            self.select(surface)
            return both("surface", surface)
        if command == "list-panels":
            self.options(args, ["--workspace"])
            surfaces = [
                dict(id=uuid(ref), ref=ref, title=surface["title"], type="terminal", tmux_start_command=surface["command"],
                     initial_command=surface.get("initial"), resume_binding=surface.get("resume"))
                for ref, surface in s["surfaces"].items()
                if self.is_back(ref)
            ]
            return dict(both("workspace", s["workspace"]), surfaces=surfaces)
        if command == "tree":
            opts, _ = self.options(args, ["--workspace", "--window"], ["--all"])
            active, nodes = self.focus_path(), [self.workspace_node()]
            for space in self.state["extra"] if "--all" in opts else []:
                swap(self.state, space)
                nodes.append(self.workspace_node())
                swap(self.state, space)
            windows = [{"id": uuid("window:1"), "ref": "window:1", "workspaces": nodes}]
            if s.get("second_window"):
                windows.append({"id": uuid("window:2"), "ref": "window:2", "workspaces": []})
            return {"active": active, "caller": None, "windows": windows}
        if command == "list-panes":
            self.options(args, ["--workspace"])
            frames = self.frames(self.visible_tree("list-panes"))
            panes = [
                dict(id=uuid(ref), ref=ref, surface_ids=[uuid(x) for x in pane["surfaces"]], surface_refs=pane["surfaces"],
                     pixel_frame=dict(zip(("x", "y", "width", "height"), frames[ref])))
                for ref, pane in s["panes"].items()
            ]
            if s.get("dock"):
                # A Dock pane comes without a frame.
                panes.insert(0, dict(both("selected_surface", "surface:98"), id=uuid("pane:98"), ref="pane:98", dock_scope="window",
                                     surface_ids=[uuid("surface:98")], surface_refs=["surface:98"]))
            return dict(both("workspace", s["workspace"]), panes=panes, container_frame=dict(zip(("width", "height"), s["container"])))
        if command == "resize-pane":
            opts, rest = self.options(args, ["--pane", "--amount", "--workspace"])
            direction = {"-L": "left", "-R": "right", "-U": "up", "-D": "down"}[rest[0]]
            return self.resize({"pane_id": opts["--pane"], "direction": direction, "amount": int(opts["--amount"])})
        if command == "rpc":
            try:
                params = json.loads(" ".join(args[1:]) or "{}")
            except ValueError as error:
                raise CmuxError("rpc params must be valid JSON: %s" % error)
            if args[0] in GROUP_METHODS and args[0] not in s.get("fail", []):
                return self.run_group_method(args[0], params)
            if args[0] in s.get("fail", []) or args[0] not in ("pane.resize", "debug.terminals", "agent.resolve_delivery_target", "surface.read_text"):
                raise CmuxError("method_not_found: Unknown method")
            if args[0] == "pane.resize":
                return self.resize(params)
            if args[0] == "debug.terminals":
                return {"terminals": [
                    dict(both("surface", ref), **both("workspace", space["workspace"]), tty=surface.get("tty"),
                         runtime_surface_ready=surface.get("ready", True), tmux_start_command=surface["command"])
                    for space in [s, *s["extra"]]
                    for ref, surface in space["surfaces"].items()
                    # "unlisted": true is a terminal that cmux does not list yet.
                    if not surface.get("unlisted")
                ]}
            if args[0] == "surface.read_text":
                surface = self.resolve("surface", params["surface_id"])
                return dict(both("surface", surface), text=self.read_text(s["surfaces"][surface], params))
            if params.get("pid_resolution") != "controlling_tty":
                raise CmuxError("invalid_params: pid_resolution")
            found = [ref for ref, surface in s["surfaces"].items() if surface.get("shell") == params["pid"]]
            if not found:
                raise CmuxError("not_found: No live delivery target")
            return dict(both("surface", found[0]), **both("workspace", s["workspace"]), source="pid")
        if command == "fake-switch":
            s[args[0]] = json.loads(args[1])
            return None
        if command == "fake-drag":
            shows = lambda surface: (surface["command"] or "").split("'")[-2:-1] == [args[0]]
            pane = self.pane_of(next(ref for ref, surface in s["surfaces"].items() if shows(surface)))
            self.divider_before(s["tree"], pane)["split"] = float(args[1])
            return None
        if command == "capabilities":
            return {"protocol": "cmux-socket", "version": 2, "methods": sorted(set(GROUP_METHODS) - set(s.get("fail", [])))}

        if command == "ping":
            return "PONG"
        if command == "events":
            if args != ["--snapshot"]:
                raise CmuxError("unknown flag '%s'" % args)
            if s.get("no_boot_id"):
                return {"type": "ack", "protocol": "cmux-events"}
            return {"type": "ack", "protocol": "cmux-events", "boot_id": "boot-%d" % s["boot"]}
        if command == "identify":
            self.options(args, ["--surface", "--workspace"], ["--no-caller"])
            caller = dict(both("surface", "surface:1"), **both("workspace", s["workspace"]))
            return {"caller": caller, "focused": self.focus_path()}
        if command == "set-status":
            opts, rest = self.options(args, ["--workspace", "--icon", "--color", "--priority"])
            s["status"][rest[0]] = " ".join(rest[1:])
            return None
        if command == "clear-status":
            _, rest = self.options(args, ["--workspace"])
            s["status"].pop(rest[0], None)
            return None
        if command == "list-status":
            self.options(args, ["--workspace"])
            return "\n".join("%s=%s" % item for item in s["status"].items())
        if command in ("log", "set-progress", "clear-progress"):
            self.options(args, ["--workspace", "--level", "--source", "--label"])
            return None
        raise AssertionError(command)

    def read_text(self, surface, params):
        """Without "lines" it is what the person sees, also after scrolling up."""
        screen = surface.get("screen", "bash-5.2$ ")
        return screen if "lines" in params else surface.get("view", screen)
    # --- workspaces and their groups, as of 0.64.23 ---
    def run_group_method(self, method, params):
        s = self.state
        unknown = set(params) - GROUP_METHODS[method]
        if unknown:
            raise CmuxError("fake: %s would ignore %s" % (method, sorted(unknown)))
        if method == "workspace.group.list":
            active = uuid("window:2") if s.get("second_window") else uuid("window:1")
            window = params.get("window_id", active)
            if window == uuid("window:1"):
                return {"window_id": window, "groups": [self.group_node(group) for group in s["groups"]]}
            if s.get("second_window") and window == uuid("window:2"):
                return {"window_id": window, "groups": []}
            raise CmuxError("unavailable: TabManager not available")
        if params.get("window_id", uuid("window:1")) != uuid("window:1"):
            raise CmuxError("unavailable: TabManager not available")
        if method == "workspace.group.create":
            for group in s["groups"]:
                if group["external_id"] == params["external_id"]:
                    return {"group": self.group_node(group), "created": False}
            ref = "workspace_group:%d" % s["next"]
            anchor = self.add_space(params["name"], uuid(ref))
            s["groups"].append({"id": uuid(ref), "external_id": params["external_id"], "name": params["name"], "icon": None,
                                "anchor": uuid(anchor["workspace"]), "pinned": False})
            return {"group": self.group_node(s["groups"][-1]), "created": True}
        if method.startswith("workspace.group."):
            group = next((g for g in s["groups"] if g["id"] == params["group_id"]), None)
            if not group:
                raise CmuxError("not_found: Group not found")
            if method == "workspace.group.set_icon":
                group["icon"] = params["symbol"]
                return {"group_id": group["id"], "icon_symbol": group["icon"]}
            if not params.get("remove_generated_anchor"):
                raise CmuxError("fake: this would leave the header workspace behind")
            if len(self.members(group["id"])) > 1:
                raise CmuxError("invalid_state: Generated-anchor cleanup requires an anchor-only group")
            self.remove_group(group)
            return {"group_id": group["id"], "operation": "dissolved", "kept_workspace_count": 0, "removed_anchor_workspace_id": group["anchor"]}
        if method == "workspace.create":
            if params.get("focus") is not False:
                raise CmuxError("fake: this would take the focus")
            if not any(group["id"] == params["group_id"] for group in s["groups"]):
                raise CmuxError("not_found: Group not found")
            group = None if s.get("create_outside_group") else params["group_id"]
            space = self.add_space(params["title"], group)
            surface = next(iter(space["surfaces"]))
            return dict(both("workspace", space["workspace"]), **both("surface", surface), group_id=space["group"], window_id=uuid("window:1"))
        known = {uuid(space["workspace"]): space for space in [s, *s["extra"]]}
        space = known.get(params["workspace_id"])
        if not space:
            raise CmuxError("not_found: Workspace not found")
        if method == "workspace.select":
            s["selected"] = params["workspace_id"]
        elif method == "workspace.rename":
            space["title"] = params["title"]
        else:
            if space.get("pinned"):
                raise CmuxError("protected: Pinned workspace")
            if any(surface["command"] for surface in space["surfaces"].values()) and not params.get("force"):
                raise CmuxError("confirmation_required: Workspace has a running process; retry with --force")
            self.close_workspace(s, space)
        return {"workspace_id": params["workspace_id"], "window_id": uuid("window:1")}

    def close_workspace(self, s, space):
        s["extra"].remove(space)
        # cmux takes the untouched header away with the last member.
        group = next((g for g in s["groups"] if g["id"] == space["group"]), None)
        if group and self.members(group["id"]) == [group["anchor"]]:
            anchor = next((x for x in s["extra"] if uuid(x["workspace"]) == group["anchor"]), None)
            if anchor and not any(surface["command"] for surface in anchor["surfaces"].values()):
                self.remove_group(group)

    def add_space(self, title, group):
        s = self.state
        number = s["next"]
        s["next"] += 1
        surface, pane = "surface:%d" % number, "pane:%d" % number
        space = {"workspace": "workspace:%d" % (number + 100), "index": number + 100, "title": title, "group": group, "status": {},
                 "surfaces": {surface: {"title": "Terminal", "command": None}},
                 "panes": {pane: {"surfaces": [surface], "selected": surface}}, "tree": pane, "focused": surface}
        s["extra"].append(space)
        return space

    def members(self, group):
        return [uuid(space["workspace"]) for space in self.state["extra"] if space["group"] == group]

    def remove_group(self, group):
        self.state["groups"].remove(group)
        self.state["extra"] = [space for space in self.state["extra"] if uuid(space["workspace"]) != group["anchor"]]

    def group_node(self, group):
        return {"id": group["id"], "name": group["name"], "external_id": group["external_id"], "icon_symbol": group["icon"],
                "anchor_workspace_id": group["anchor"], "anchor_workspace_is_generated": True, "is_pinned": group["pinned"],
                "member_workspace_ids": self.members(group["id"])}

    def is_back(self, surface):
        return time.time() >= self.state.get("late", 0) or surface == next(iter(self.state["surfaces"]))

    def select(self, surface):
        """Also in the background: the person finds the focus there on return."""
        self.state["panes"][self.pane_of(surface)]["selected"] = surface
        self.state["focused"] = surface

    def focus_path(self):
        if not self.state["shown"]:
            return dict(both("surface", "surface:99"), **both("workspace", "workspace:99"))
        return dict(both("surface", self.state["focused"]), **both("workspace", self.state["workspace"]))

    def divider_before(self, node, pane):
        """The split whose second child starts with this pane."""
        if isinstance(node, str):
            return None
        first = node["children"][1]
        while not isinstance(first, str):
            first = first["children"][0]
        if first == pane:
            return node
        return self.divider_before(node["children"][0], pane) or self.divider_before(node["children"][1], pane)

    def visible_tree(self, command):
        def visit(node):
            if node is None or isinstance(node, str):
                return node
            split = node["split"]
            if command in node.get("stale_for", []):
                node["stale_for"].remove(command)
                split = node["split_before"]
            if node.get("stale_until", 0) > time.time():
                split = node["split_before"]
            return dict(node, split=split, children=[visit(child) for child in node["children"]])

        return visit(self.state["tree"])

    def workspace_node(self):
        s = self.state
        node = {"id": uuid(s["workspace"]), "ref": s["workspace"], "title": s.get("title", "test"), "selected": s["shown"]}
        if not s["old"]:
            node["layout"] = None if s.get("dock") else self.layout(self.visible_tree("tree"))
        def pane_node(ref, pane):
            node = {"id": uuid(ref), "ref": ref}
            # cmux can answer without the surfaces of a pane; the fake does not
            # invent them either.
            if "surfaces" in pane:
                node["surfaces"] = [
                    dict(id=uuid(x), ref=x, title=s["surfaces"][x]["title"], type="terminal",
                         selected=x == pane["selected"], **both("pane", ref))
                    for x in pane["surfaces"]
                    if self.is_back(x)
                ]
            return node

        node["panes"] = [pane_node(ref, pane) for ref, pane in s["panes"].items()]
        return node

    def resize(self, params):
        # Real cmux applies the resize before it answers; an empty reply is the
        # answer that got lost, never a resize that did not happen. A number
        # counts down: that many replies in a row are lost.
        empty_reply = self.state.pop("empty_resize_reply", False)
        if isinstance(empty_reply, (int, float)) and not isinstance(empty_reply, bool):
            if empty_reply > 0:
                self.state["empty_resize_reply"] = empty_reply - 1
                empty_reply = True
            else:
                empty_reply = False
        self.resolve("workspace", params.get("workspace_id", self.state["workspace"]))
        pane = self.resolve("pane", params.get("pane_id"))
        ancestors = self.ancestors(pane)
        if "absolute_axis" in params:
            target = params["target_pixels"]
            if not target > 0:
                raise CmuxError("invalid_params: target_pixels must be > 0")
            found = [a for a in ancestors if a[0]["direction"] == params["absolute_axis"]]
            if not found:
                raise CmuxError("invalid_state: No split ancestor for absolute pane resize")
            split, in_first, axis = found[0]
            wanted = target / axis if in_first else 1 - target / axis
        else:
            direction = params["direction"]
            orientation = "horizontal" if direction in ("left", "right") else "vertical"
            in_first = direction in ("right", "down")
            found = [a for a in ancestors if a[0]["direction"] == orientation and a[1] == in_first]
            if not found:
                raise CmuxError("invalid_state: Pane has no adjacent border in direction %s" % direction)
            split, _, axis = found[0]
            wanted = split["split"] + (1 if in_first else -1) * params["amount"] / axis
        if self.state.get("slow"):
            split.update(split_before=split["split"], stale_for=["tree", "list-panes"])
        if self.state.get("slow_ms"):
            # A move that lands before cmux caught up with the one before keeps
            # the older picture: the tree never shows the position in between.
            if split.get("stale_until", 0) <= time.time():
                split["split_before"] = split["split"]
            split["stale_until"] = time.time() + self.state["slow_ms"] / 1000
        old, split["split"] = split["split"], min(max(wanted, 0.1), 0.9)
        if empty_reply:
            return {}
        return dict(both("pane", pane), old_divider_position=old, new_divider_position=split["split"])


GROUP_METHODS = {
    "workspace.group.list": {"window_id"},
    "workspace.group.create": {"name", "external_id", "window_id"},
    "workspace.group.set_icon": {"group_id", "symbol"},
    "workspace.group.ungroup": {"group_id", "remove_generated_anchor"},
    "workspace.create": {"title", "group_id", "group_placement", "focus", "eager_load_terminal"},
    "workspace.select": {"workspace_id"},
    "workspace.rename": {"workspace_id", "title"},
    "workspace.close": {"workspace_id", "force"},
}


def swap(state, other):
    """Put another workspace in the place of the first one, or back."""
    own = [key for key in ("title", "status", "group") if key in other]
    for key in ["workspace", "index", "surfaces", "panes", "tree", "focused", *own]:
        state[key], other[key] = other[key], state.get(key, {"title": "test"}.get(key, 0))


def main(argv):
    # An option of cmux itself can stand before the command; the log has it at the end.
    is_first = argv[:1] == ["--id-format"]
    with open(os.environ["FAKE_CMUX_LOG"], "a") as log:
        log.write(" ".join(argv[2:] + argv[:2] if is_first else argv) + "\n")
    mode, args = "refs", []
    index = 0
    while index < len(argv):
        if argv[index] == "--id-format":
            index += 1
            mode = argv[index]
        elif argv[index] != "--json":
            args.append(argv[index])
        index += 1
    path = os.environ["FAKE_CMUX_STATE"]
    with open(path + ".lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = new_state()
        if os.path.exists(path):
            with open(path) as file:
                state.update(json.load(file))
        # "sleep" holds a command up for some seconds: a plain number on every
        # call, [seconds, times] only the first that many.
        hold = state.get("sleep", {}).get(args[0] if args else "", 0)
        # The help text of the real app comes at once, also when the command is slow.
        hold = 0 if "--help" in args else hold
        if isinstance(hold, list):
            seconds, times = hold
            spent = state.setdefault("sleep_spent", {})
            key = args[0] if args else ""
            if spent.get(key, 0) < times:
                spent[key] = spent.get(key, 0) + 1
                hold = seconds
            else:
                hold = 0
            if os.path.exists(path):
                with open(path, "w") as file:
                    json.dump(state, file)
        # "gate" is a one-shot barrier for one command, for tests that order a
        # slow write against another act without racing wall clocks. The gate is
        # consumed here and opened again at the end, so the command after it
        # passes freely. <name>.entered appears when the command is in flight,
        # it waits for <name>.release, and <name>.done appears once it ran.
        gate = state.get("gate", {}).get(args[0] if args else "", "")
        if gate:
            if os.path.exists(path):
                with open(path) as file:
                    state.update(json.load(file))
            state.get("gate", {}).pop(args[0] if args else "", None)
            with open(path, "w") as file:
                json.dump(state, file)
        if hold:
            time.sleep(hold)
        if gate:
            base = os.path.join(os.path.dirname(path), gate)
            open(base + ".entered", "w").close()
            deadline = time.time() + 30
            while not os.path.exists(base + ".release") and time.time() < deadline:
                time.sleep(0.02)
        global BOOT
        BOOT = state["boot"]
        UUIDS.update(state["uuids"])
        command = args[0] if args else ""
        if state["old"] and "--id-format" in argv and not is_first:
            # Before 0.64.5 the commands themselves did not know this option.
            if command == "tree":
                raise CmuxError("tree: unknown flag '--id-format'. Known flags: --all --workspace <id|ref|index> --json")
            mode = "refs"
        if state["old"] and command == "events":
            command = "events of a later version"
        known = {"tree", "identify", "close-surface", "log", "set-status", "clear-status", "list-status",
                 "set-progress", "clear-progress", "reorder-surface", "focus-panel", "resize-pane",
                 "list-panes", "list-panels", "rpc", "ping", "capabilities", "events", "fake-restart", "fake-restart-with", "fake-drag", "fake-switch"} | set(HELP)
        if command not in known:
            raise CmuxError("Unknown command '%s'. Run 'cmux --help' for the full command list." % command, 2)
        if "--help" in args:
            print(HELP.get(command, "Usage: cmux %s" % command))
            return
        # cmux 0.65.2 loses about every second request from somewhere between 1 and 2 KB on.
        if sum(map(len, args)) > 1400:
            raise CmuxError("Socket closed before reply")
        if state.get("down"):
            raise CmuxError("Failed to connect to socket at /tmp/cmux.sock (Connection refused, errno 61)")
        is_late = state.get("fail_times", {}).get(command, 0) > 0 and "FAKE_CMUX_NEVER_LATE" not in os.environ
        wanted = args[args.index("--workspace") + 1] if "--workspace" in args else None
        spaces = ([state["other"]] if state.get("other") else []) + state["extra"]
        other = next((space for space in spaces if wanted in (space["workspace"], uuid(space["workspace"]), str(space["index"]))), None)
        if is_late:
            state["fail_times"][command] -= 1
            result = None
        elif command in ("fake-restart", "fake-restart-with"):
            result = restart(state)
            if len(args) > 1:
                state["tree"]["split"] = float(args[1])
        else:
            if other:
                swap(state, other)
            result = Cmux(state).run(command, args[1:])
            if other:
                swap(state, other)
        with open(path + ".new", "w") as file:
            json.dump(state, file, indent=1)
        os.replace(path + ".new", path)
        if gate:
            open(os.path.join(os.path.dirname(path), gate) + ".done", "w").close()
    if is_late:
        raise CmuxError("Command timed out")
    if isinstance(result, dict):
        # rpc prints the reply of the app as it is.
        print(json.dumps(format_ids(result, "both" if command == "rpc" else mode)))
    elif result:
        print(result)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except CmuxError as error:
        print("Error: %s" % error, file=sys.stderr)
        sys.exit(error.code)
