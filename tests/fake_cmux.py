#!/usr/bin/env python3
"""A stateful cmux 0.65.2 command line for tests.

It knows only the commands and flags the plugin may use and refuses the rest
with the text and exit code of the real tool. Shapes and resize arithmetic
follow the cmux v0.65.2 source. State: $FAKE_CMUX_STATE (JSON), calls:
$FAKE_CMUX_LOG. A state with "old": true plays a cmux without rpc pane.resize,
reorder-surface and focus-panel, but with the commands the plugin used before.
"fail" lists commands that exist but fail.
"""
import fcntl
import json
import os
import sys

HELP = {
    "new-split": "Usage: cmux new-split <left|right|up|down> [--surface <id|ref>]",
    "new-surface": "Usage: cmux new-surface [--pane <id|ref>]",
    "respawn-pane": "Usage: cmux respawn-pane --surface <id|ref> --command <cmd>",
    "rename-tab": "Usage: cmux rename-tab [--surface <id|ref>] [--title <title>]",
}
OLD = {"set-ratio", "move-tab", "focus-surface"}
NEW = {"reorder-surface", "focus-panel", "resize-pane", "list-panes", "rpc"}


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
        "status": {},
    }


def uuid(ref):
    kind, number = ref.split(":")
    prefix = {"window": "0", "workspace": "1", "pane": "2", "surface": "3"}[kind]
    return "%s0000000-0000-4000-8000-%012d" % (prefix, int(number))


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
        for ref in known:
            if raw in (ref, uuid(ref)):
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
        if isinstance(node, str):
            return new if node == pane else node
        node["children"] = [self.replace(child, pane, new) for child in node["children"]]
        kept = [child for child in node["children"] if child is not None]
        return node if len(kept) == 2 else (kept[0] if kept else None)

    def layout(self, node):
        if isinstance(node, str):
            return {"pane": {"id": uuid(node), "ref": node}}
        return {"direction": node["direction"], "split": node["split"], "children": [self.layout(c) for c in node["children"]]}

    # --- commands ---
    def new_surface(self, pane):
        ref = "surface:%d" % self.state["next"]
        self.state["next"] += 1
        self.state["surfaces"][ref] = {"title": "Terminal", "command": None}
        self.state["panes"][pane]["surfaces"].append(ref)
        return dict(both("surface", ref), **both("pane", pane), **both("workspace", self.state["workspace"]))

    def run(self, command, args):
        s = self.state
        if command in s.get("fail", []):
            raise CmuxError("internal_error: %s failed" % command)
        if command == "new-surface":
            opts, rest = self.options(args, ["--type", "--pane", "--workspace", "--focus"])
            if rest:
                raise CmuxError("new-surface: unexpected argument")
            return self.new_surface(self.resolve("pane", opts["--pane"]) if "--pane" in opts else "pane:1")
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
            s["surfaces"][self.resolve("surface", opts["--surface"])]["command"] = opts["--command"]
            return {"ok": True}
        if command == "rename-tab":
            opts, rest = self.options(args, ["--surface", "--title", "--workspace"])
            s["surfaces"][self.resolve("surface", opts["--surface"])]["title"] = opts.get("--title") or " ".join(rest)
            return {"ok": True}
        if command == "close-surface":
            opts, _ = self.options(args, ["--surface", "--workspace"])
            surface = self.resolve("surface", opts["--surface"])
            pane = self.pane_of(surface)
            s["panes"][pane]["surfaces"].remove(surface)
            del s["surfaces"][surface]
            if not s["panes"][pane]["surfaces"]:
                del s["panes"][pane]
                s["tree"] = self.replace(s["tree"], pane, None)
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
            return both("surface", surface)
        if command == "focus-panel":
            opts, _ = self.options(args, ["--panel", "--workspace"])
            s["focused"] = self.resolve("surface", opts["--panel"])
            return both("surface", s["focused"])
        if command == "tree":
            self.options(args, ["--workspace", "--window"], ["--all"])
            path = dict(both("surface", s["focused"]), **both("workspace", s["workspace"]))
            return {"active": path, "caller": None, "windows": [{"id": uuid("window:1"), "ref": "window:1", "workspaces": [self.workspace_node()]}]}
        if command == "list-panes":
            self.options(args, ["--workspace"])
            frames = self.frames()
            panes = [
                dict(id=uuid(ref), ref=ref, surface_ids=[uuid(x) for x in pane["surfaces"]], surface_refs=pane["surfaces"],
                     pixel_frame=dict(zip(("x", "y", "width", "height"), frames[ref])))
                for ref, pane in s["panes"].items()
            ]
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
            if args[0] != "pane.resize":
                raise CmuxError("method_not_found: Unknown method")
            return self.resize(params)
        if command == "identify":
            self.options(args, ["--surface", "--workspace"], ["--no-caller"])
            caller = dict(both("surface", "surface:1"), **both("workspace", s["workspace"]))
            focused = dict(both("surface", s["focused"]), **both("workspace", s["workspace"]))
            return {"caller": caller, "focused": focused}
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
        if command == "set-ratio":
            opts, _ = self.options(args, ["--pane", "--ratio", "--workspace"])
            self.ancestors(self.pane_of(self.resolve("surface", opts["--pane"])))[0][0]["split"] = float(opts["--ratio"])
            return {"ok": True}
        if command == "move-tab":
            opts, _ = self.options(args, ["--surface", "--index", "--workspace"])
            return self.run("reorder-surface", args)
        _, rest = self.options(args, ["--workspace"])  # focus-surface
        s["focused"] = self.resolve("surface", rest[0])
        return {"ok": True}

    def workspace_node(self):
        s = self.state
        node = {"id": uuid(s["workspace"]), "ref": s["workspace"], "title": "test"}
        if not s["old"]:
            node["layout"] = None if s.get("dock") else self.layout(s["tree"])
        node["panes"] = [
            {
                "id": uuid(ref),
                "ref": ref,
                "surfaces": [
                    dict(id=uuid(x), ref=x, title=s["surfaces"][x]["title"], type="terminal", **both("pane", ref))
                    for x in pane["surfaces"]
                ],
            }
            for ref, pane in s["panes"].items()
        ]
        return node

    def resize(self, params):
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
        old, split["split"] = split["split"], min(max(wanted, 0.1), 0.9)
        return dict(both("pane", pane), old_divider_position=old, new_divider_position=split["split"])


def main(argv):
    with open(os.environ["FAKE_CMUX_LOG"], "a") as log:
        log.write(" ".join(argv) + "\n")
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
        command = args[0] if args else ""
        known = {"tree", "identify", "close-surface", "log", "set-status", "clear-status", "list-status",
                 "set-progress", "clear-progress"} | set(HELP) | (OLD if state["old"] else NEW)
        if command not in known:
            raise CmuxError("Unknown command '%s'. Run 'cmux --help' for the full command list." % command, 2)
        if "--help" in args:
            print(HELP.get(command, "Usage: cmux %s" % command))
            return
        result = Cmux(state).run(command, args[1:])
        with open(path + ".new", "w") as file:
            json.dump(state, file, indent=1)
        os.replace(path + ".new", path)
    if isinstance(result, dict):
        print(json.dumps(format_ids(result, mode)))
    elif result:
        print(result)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except CmuxError as error:
        print("Error: %s" % error, file=sys.stderr)
        sys.exit(error.code)
