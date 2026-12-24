"""The checks of e2e/live.sh. Run that script, not this file.

Two Herdr servers start in a private directory. Both have a pane with the same
id. cmux is the strict fake of the test suite, so no cmux app is touched.
"""
import atexit
import fcntl
import json
import os
import platform
import pty
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HERDR = shutil.which("herdr")
# The watch reads everything again after 30 s. What shows up before came by event.
WATCH_INTERVAL, RESYNC, SOON = "3", 30, 12


def default_socket():
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return os.path.join(config, "herdr", "herdr.sock")


# Sockets of servers that people work in. Read before the environment changes.
FOREIGN = [path for path in (default_socket(), os.environ.get("HERDR_SOCKET_PATH")) if path]


def wait_for(condition, limit=SOON):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        found = condition()
        if found:
            return found
        time.sleep(0.1)
    return condition()


def expect(condition, message):
    if not condition:
        raise AssertionError(message)


class Server:
    """A Herdr session of its own, without any window."""

    def __init__(self, home, name):
        self.name, self.process, self.env = name, None, home.env()
        status = json.loads(self.cli("status", "server", "--json"))
        self.socket = status["socket"]
        inside = os.path.realpath(self.socket).startswith(os.path.realpath(home.path) + os.sep)
        is_foreign = any(os.path.realpath(self.socket) == os.path.realpath(path) for path in FOREIGN)
        if is_foreign or not inside or status["running"]:
            raise SystemExit("REFUSED: Herdr would use a server that this check did not create. Nothing was started.")

    def cli(self, *args):
        command = [HERDR, "--session", self.name, *args]
        return subprocess.run(command, env=self.env, capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL).stdout

    def start(self):
        quiet = subprocess.DEVNULL
        self.process = subprocess.Popen([HERDR, "--session", self.name, "server"], env=self.env, stdin=quiet, stdout=quiet, stderr=quiet)
        expect(wait_for(self.answers), "the Herdr server did not start")

    def answers(self):
        try:
            return self.call("ping") is not None
        except OSError:
            return False

    def stop(self):
        self.cli("session", "stop", self.name, "--json")
        if self.process:
            try:
                self.process.wait(15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        self.process = None

    def kill(self):
        """End without a word, and leave the socket file behind."""
        self.process.kill()
        self.process.wait()

    def call(self, method, **params):
        reply = json.loads(exchange(self.socket, json.dumps({"id": "e2e", "method": method, "params": params}).encode() + b"\n"))
        if "error" in reply:
            raise AssertionError("%s: %s" % (method, reply["error"]["message"]))
        return reply["result"]

    def text(self, pane):
        return self.call("pane.read", pane_id=pane, source="recent", lines=200, format="text")["read"]["text"]


def exchange(path, request):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(20)
        client.connect(path)
        client.sendall(request)
        reply = b""
        while not reply.endswith(b"\n"):
            part = client.recv(1 << 20)
            if not part:
                break
            reply += part
        return reply


class LossyProxy:
    """Passes requests on to Herdr, but loses the answer to pane.send_text."""

    def __init__(self, path, target):
        self.path, self.target, self.sent = path, target, []
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(path)
        os.chmod(path, 0o600)
        self.listener.listen(16)
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            client, _ = self.listener.accept()
            with client:
                request = client.makefile("rb").readline()
                if not request:
                    continue
                reply = exchange(self.target, request)
                message = json.loads(request)
                if message["method"] == "pane.send_text":
                    self.sent.append(message["params"]["text"])
                else:
                    client.sendall(reply)


class Viewer:
    """A command in a terminal of its own, as a cmux surface runs it."""

    def __init__(self, command, env, greeting=b"attach-pane"):
        self.shown = b""
        self.pid, self.keyboard = pty.fork()
        if self.pid == 0:
            os.execvpe("/bin/sh", ["/bin/sh", "-c", "exec " + command], dict(env, TERM="xterm-256color"))
        fcntl.ioctl(self.keyboard, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        threading.Thread(target=self.read, daemon=True).start()
        expect(wait_for(lambda: greeting in self.shown), "the terminal shows %r" % self.shown)

    def read(self):
        while True:
            try:
                part = os.read(self.keyboard, 65536)
            except OSError:
                return
            if not part:
                return
            self.shown += part

    def type(self, text):
        os.write(self.keyboard, text.encode())

    def close(self):
        os.write(self.keyboard, b"\x03")
        ended = wait_for(lambda: os.waitpid(self.pid, os.WNOHANG)[0], 5)
        if not ended:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
        return bool(ended)


class Home:
    """Everything the check writes lives here. Unix sockets need a short path."""

    def __init__(self, plugin):
        self.path = tempfile.mkdtemp(prefix="chx.", dir="/tmp")
        atexit.register(shutil.rmtree, self.path, ignore_errors=True)
        for name in ("bin", "config/herdr", "state", "home"):
            os.makedirs(self.file(name))
        os.symlink(os.path.abspath(plugin), self.file("bin/cmux-herdr"))
        shutil.copy(os.path.join(ROOT, "tests/fake_cmux.py"), self.file("bin/cmux"))
        os.chmod(self.file("bin/cmux"), 0o755)
        with open(self.file("config/herdr/config.toml"), "w") as config:
            config.write(
                'onboarding = false\n[terminal]\ndefault_shell = "/bin/sh"\nshell_mode = "non_login"\n'
                "[update]\nversion_check = false\nmanifest_check = false\n"
                "[server]\nheadless_cols = 200\nheadless_rows = 50\n"
            )

    def file(self, name):
        return os.path.join(self.path, name)

    def env(self, **more):
        kept = {key: value for key, value in os.environ.items() if not key.startswith(("HERDR_", "CMUX_", "XDG_"))}
        own = dict(
            kept,
            HOME=self.file("home"),
            PATH=self.file("bin") + os.pathsep + kept.get("PATH", ""),
            XDG_CONFIG_HOME=self.file("config"),
            XDG_STATE_HOME=self.file("state"),
            CMUX_HERDR_NATIVE_STATE_DIR=self.file("native"),
            CMUX_SURFACE_ID="surface-host",
            FAKE_CMUX_LOG=self.file("cmux.log"),
            FAKE_CMUX_STATE=self.file("cmux.json"),
        )
        return dict(own, **more)


class Check:
    def __init__(self, plugin):
        self.home = Home(plugin)
        self.rows, self.watch, self.viewers = [], None, []
        names = ["cmuxherdr-test-live-%d-%s" % (os.getpid(), side) for side in "ab"]
        self.herdr, self.other = self.servers = [Server(self.home, name) for name in names]

    def run(self, title, check):
        try:
            detail = check() or ""
            self.rows.append(("PASS", title, detail))
        except Exception as error:  # every check gets its row
            self.rows.append(("FAIL", title, "%s: %s" % (type(error).__name__, error)))
        print("%s  %s" % self.rows[-1][:2], flush=True)

    def plugin(self, *args, **more):
        command = [self.home.file("bin/cmux-herdr"), *args]
        return subprocess.run(command, env=self.home.env(**more), capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)

    def cmux(self):
        try:
            with open(self.home.file("cmux.json")) as file:
                return json.load(file)
        except FileNotFoundError:
            return {"surfaces": {}}

    def cmux_calls(self):
        try:
            with open(self.home.file("cmux.log")) as file:
                return file.read().splitlines()
        except FileNotFoundError:
            return []

    def change_cmux(self, change):
        path = self.home.file("cmux.json")
        with open(path + ".lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            cmux = self.cmux()
            change(cmux)
            with open(path + ".test", "w") as file:
                json.dump(cmux, file)
            os.replace(path + ".test", path)

    def ask_cmux(self, *args):
        """Use the fake cmux without a trace in its log."""
        env = dict(self.home.env(), FAKE_CMUX_LOG=os.devnull)
        return subprocess.run([self.home.file("bin/cmux"), *args], env=env, capture_output=True, text=True, timeout=20, check=True).stdout

    def tabs(self):
        """UUID of a cmux tab -> the command that cmux started there."""
        rows = json.loads(self.ask_cmux("list-panels", "--id-format", "both"))["surfaces"]
        return {row["id"]: row["tmux_start_command"] for row in rows}

    def viewer_panes(self):
        """UUID of a cmux tab -> the Herdr pane its viewer shows, or None.

        What matters after a cmux restart is that each tab again shows the viewer
        of its pane. The command line that starts it is not compared: it carries
        the PATH of the spawning process, which changes inside this check itself
        (the multi-machine step installs a fake ssh on the PATH the fake cmux
        inherits, so a viewer respawned after that step reads a different PATH
        than the one it replaces)."""
        panes = {}
        for uuid, command in self.tabs().items():
            found = re.search(r"attach-pane' '([^']+)'$", command or "")
            panes[uuid] = found and found.group(1)
        return panes

    def count_new_tabs(self):
        return sum(call.startswith(("new-surface", "new-split")) and "--help" not in call for call in self.cmux_calls())

    def viewer_commands(self):
        """Herdr pane id -> command of its cmux surface."""
        commands = [surface["command"] for surface in self.cmux()["surfaces"].values()]
        return {command.split("'")[-2]: command for command in commands if command}

    def view(self, command):
        # A cmux surface knows nothing about Herdr.
        viewer = Viewer(command, self.home.env())
        self.viewers.append(viewer)
        return viewer

    def stream(self, name="event_stream"):
        output = self.plugin("doctor", "--json", HERDR_SOCKET_PATH=self.herdr.socket).stdout
        checks = json.loads(output[output.index("{\n"):])["checks"]
        return next(check for check in checks if check["name"] == name)

    # --- checks, in this order ---
    def refuses_unknown_session(self):
        before = self.herdr.call("session.snapshot")
        result = self.plugin("--socket", self.herdr.socket, "attach", "--session", "nowhere")
        expect(result.returncode == 1 and "session not found" in result.stderr, "attach said: %s%s" % (result.stdout, result.stderr))
        expect(self.herdr.call("session.snapshot") == before, "Herdr changed")
        expect(not os.listdir(self.home.file("state")) and not self.cmux_calls(), "something was written")
        return "attach --session nowhere: exit 1, no state, no cmux call"

    def refuses_unnamed_server(self):
        for args in (["send", "w1:p1", "x"], ["close-pane", "w1:p1", "--force"], ["mirror", "--all", "--workspace", "workspace:1"], ["attach-pane", "w1:p1"]):
            result = self.plugin(*args)
            expect(result.returncode == 1 and "--socket" in result.stderr, "%s said: %s%s" % (args, result.stdout, result.stderr))
        expect(not self.viewer_commands(), "a viewer was created")
        return "send, close-pane, mirror and attach-pane: exit 1"

    def start_watch(self, host, workspace):
        path = self.home.file("watch-%s.log" % host)
        env = dict(self.home.env(HERDR_SOCKET_PATH=self.herdr.socket), CMUX_SURFACE_ID=host)
        with open(path, "w") as log:
            process = subprocess.Popen(
                [self.home.file("bin/cmux-herdr"), "watch", "--interval", WATCH_INTERVAL, "--workspace", workspace],
                env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
            )

        def said():
            with open(path) as log:
                return log.read()

        return process, said

    def subscribes(self):
        self.watch, self.watch_said = self.start_watch("surface-host", "workspace:1")
        panes = {pane["pane_id"] for pane in self.herdr.call("pane.list")["panes"]}
        expect(wait_for(lambda: set(self.viewer_commands()) == panes), "not every pane has a viewer: %s" % self.viewer_commands())
        expect(wait_for(lambda: self.stream()["mode"] == "stream"), "doctor: %s" % self.stream())
        return "doctor reports the event stream for %d panes" % self.stream()["status_panes"]

    def seen_once(self, change, happened, is_call, expected=1):
        before = len(self.cmux_calls())
        start = time.monotonic()
        change()
        expect(wait_for(happened), "nothing happened in cmux within %d s" % SOON)
        delay = time.monotonic() - start
        # Past the next full read, so that a second report would show up.
        time.sleep(RESYNC + 3)
        calls = [call for call in self.cmux_calls()[before:] if is_call(call)]
        expect(len(calls) == len(set(calls)) == expected, "cmux calls: %s" % calls)
        return "shown after %.1f s, %d cmux call(s), none repeated in %d s" % (delay, expected, RESYNC + 3)

    def sees_rename_once(self):
        shown = lambda: any("renamed-live" in surface["title"] for surface in self.cmux()["surfaces"].values())
        rename = lambda: self.herdr.call("tab.rename", tab_id=self.tab, label="renamed-live")
        # Both panes of the tab carry its name.
        return self.seen_once(rename, shown, lambda call: call.startswith("rename-tab") and "renamed-live" in call, expected=2)

    def sees_split_once(self):
        def split():
            self.extra = self.herdr.call("pane.split", target_pane_id=self.pane, direction="down")["pane"]["pane_id"]

        return self.seen_once(split, lambda: self.extra in self.viewer_commands(), lambda call: call.startswith("new-split") and "--help" not in call)

    def sees_close_once(self):
        close = lambda: self.herdr.call("pane.close", pane_id=self.extra)
        # cmux asks back for a running viewer, so only the call with --force closes it.
        return self.seen_once(close, lambda: self.extra not in self.viewer_commands(), lambda call: call.startswith("close-surface") and "--force" in call)

    def notices_restart(self):
        self.herdr.stop()
        expect(wait_for(lambda: self.stream()["mode"] != "stream"), "doctor still reports a stream after Herdr stopped")
        self.herdr.start()
        expect(wait_for(lambda: self.stream()["mode"] == "stream", 40), "no new stream: %s" % self.stream())
        panes = {pane["pane_id"] for pane in self.herdr.call("pane.list")["panes"]}
        expect({self.pane, self.second} <= panes, "Herdr came back with %s" % panes)
        expect(wait_for(lambda: set(self.viewer_commands()) == panes, 40), "viewers: %s, panes: %s" % (set(self.viewer_commands()), panes))
        return "doctor: no stream while Herdr is down, a new one after the start"

    def delivers_one_marker(self):
        self.viewer = self.view(self.viewer_commands()[self.pane])
        self.viewer.type("echo MARK-$((40+2))\r")
        expect(wait_for(lambda: "MARK-42" in self.herdr.text(self.pane)), "the marker is not in the pane: %r" % self.viewer.shown[-300:])
        time.sleep(1)
        count = [self.herdr.text(self.pane).count("MARK-42"), self.herdr.text(self.second).count("MARK-"), self.other.text(self.pane).count("MARK-")]
        expect(count == [1, 0, 0], "selected pane, second pane, same pane id on the second server: %s" % count)
        return "1 in the pane, 0 in its neighbour, 0 in pane %s of the second server" % self.pane

    def shows_idle_output(self):
        self.herdr.call("pane.send_text", pane_id=self.pane, text="echo IDLE-$((50+5))\r")
        expect(wait_for(lambda: b"IDLE-55" in self.viewer.shown, 5), "the output waits for a key")
        return "output arrived without a key press"

    def pastes_emoji(self):
        path, text = self.home.file("paste"), "a" * 63 + "\U0001F600 é 世界 \U0001F469‍\U0001F4BB"
        self.viewer.type("cat > %s\r" % path)
        expect(wait_for(lambda: os.path.exists(path)), "the pane does not run cat")
        self.viewer.type(text + "\r")
        self.viewer.type("\x04")
        read = lambda: open(path, encoding="utf-8", errors="replace").read()
        expect(wait_for(lambda: read() == text + "\n", 5), "the pane got %r" % read())
        return "%d bytes are equal, with an emoji across byte 64" % len(text.encode())

    def outlives(self, stop, start, limit=SOON):
        """Type into a viewer while its server is away, and again after that."""
        closed = lambda: sum("close-" in call and "--force" in call for call in self.cmux_calls())
        blind, seen = self.home.file("typed-blind"), self.home.file("typed-after")
        before, shown = closed(), len(self.viewer.shown)
        stop()
        try:
            expect(wait_for(lambda: b"Typing is ignored" in self.viewer.shown[shown:]), "no offline line: %r" % self.viewer.shown[shown:])
            # What was painted just before the outage is no sign of the return.
            shown = self.viewer.shown.index(b"Typing is ignored", shown)
            for _ in range(10):
                self.viewer.type("touch %s\r" % blind)
                time.sleep(0.2)
            expect(wait_for(lambda: self.stream()["mode"] == "offline", 30), "doctor: %s" % self.stream())
        finally:
            back = time.monotonic()
            start()
        expect(wait_for(lambda: b"\x1b[H" in self.viewer.shown[shown:], limit), "the viewer did not come back: %r" % self.viewer.shown[shown:])
        delay = time.monotonic() - back
        told = self.viewer.shown[shown:]
        self.viewer.type("touch %s\r" % seen)
        expect(wait_for(lambda: os.path.exists(seen)), "keys typed after the return do not arrive: %r" % told)
        expect(not os.path.exists(blind), "a command that was typed offline ran")
        os.remove(seen)
        expect(wait_for(lambda: self.stream()["mode"] == "stream", 40), "doctor: %s" % self.stream())
        expect(closed() == before, "cmux tabs were closed")
        return told, "back after %.1f s; 10 commands typed offline, none ran; no tab closed" % delay

    def outlives_stop(self):
        told, detail = self.outlives(self.herdr.stop, self.herdr.start)
        expect(b"a new program runs in this pane" in told, "the viewer does not say that the program is new: %r" % told)
        return detail

    def outlives_kill(self):
        # Herdr saves its session every few seconds.
        time.sleep(7)
        told, detail = self.outlives(self.herdr.kill, self.herdr.start)
        expect(b"a new program runs in this pane" in told, "the viewer does not say that the program is new: %r" % told)
        return detail

    def outlives_freeze(self):
        process = self.herdr.process
        told, detail = self.outlives(lambda: process.send_signal(signal.SIGSTOP), lambda: process.send_signal(signal.SIGCONT))
        expect(b"answers again" in told and b"new program" not in told, "the viewer said %r" % told)
        return detail

    def ends_with_its_pane(self):
        pane = self.herdr.call("pane.split", target_pane_id=self.pane, direction="down")["pane"]["pane_id"]
        expect(wait_for(lambda: pane in self.viewer_commands()), "the new pane has no viewer")
        viewer = self.view(self.viewer_commands()[pane])
        self.herdr.call("pane.close", pane_id=pane)
        ended = wait_for(lambda: os.waitpid(viewer.pid, os.WNOHANG)[0])
        expect(ended, "the viewer still runs: %r" % viewer.shown[-300:])
        self.viewers.remove(viewer)
        expect(wait_for(lambda: pane not in self.viewer_commands()), "the tab is still there")
        self.viewer.type("echo STILL-$((60+6))\r")
        expect(wait_for(lambda: b"STILL-66" in self.viewer.shown), "the other viewer stopped too")
        return "the viewer of the closed pane ended, the other one goes on"

    def sends_a_lost_one_once(self):
        path = self.home.file("lost")
        proxy = LossyProxy(self.home.file("proxy.sock"), self.herdr.socket)
        viewer = self.view("cmux-herdr --socket %s attach-pane %s" % (proxy.path, self.pane))
        viewer.type("echo once >> %s\r" % path)
        expect(wait_for(lambda: b"delivery uncertain" in viewer.shown), "the viewer shows %r" % viewer.shown[-300:])
        time.sleep(2)
        expect(len(proxy.sent) == 1, "requests: %s" % proxy.sent)
        with open(path) as file:
            ran = file.read()
        expect(ran == "once\n", "the command ran like this: %r" % ran)
        return "1 request, ran once, the viewer says: delivery uncertain"

    def follows_a_link(self):
        # The plugin refuses such a socket file itself, and the herdr command takes it.
        link = self.home.file("link.sock")
        os.symlink(self.herdr.socket, link)
        pane = self.herdr.call("pane.split", target_pane_id=self.pane, direction="down")["pane"]["pane_id"]
        viewer = self.view("cmux-herdr --socket %s attach-pane %s" % (link, pane))
        viewer.type("echo LINK-$((70+7))\r")
        expect(wait_for(lambda: "LINK-77" in self.herdr.text(pane) and b"LINK-77" in viewer.shown), "the viewer shows %r" % viewer.shown[-300:])
        expect(b"offline" not in viewer.shown, "the viewer says that Herdr is away")
        self.herdr.call("pane.close", pane_id=pane)
        expect(wait_for(lambda: os.waitpid(viewer.pid, os.WNOHANG)[0]), "the viewer still runs: %r" % viewer.shown[-300:])
        self.viewers.remove(viewer)
        expect(wait_for(lambda: pane not in self.viewer_commands()), "the tab is still there")
        return "a viewer behind a symbolic link shows its pane, sends keys with Enter and ends with the pane"

    def renames_agent(self):
        self.herdr.call("pane.report_agent", pane_id=self.second, source="e2e", agent="codex", state="idle")
        result = self.plugin("rename-agent", self.second, "reviewer", HERDR_SOCKET_PATH=self.herdr.socket)
        name = self.herdr.call("agent.get", target=self.second)["agent"].get("name")
        expect(result.returncode == 0 and name == "reviewer", "Herdr has %r: %s" % (name, result.stderr))
        return "agent.get returns the new name"

    def reaches_a_machine(self):
        """The second server stands for another computer. Only the ssh is a fake."""
        there = self.home.file("ssh/devbox")
        for path in (there + "/.local/bin", self.home.file("run"), self.home.file("state/herdr/client")):
            os.makedirs(path, exist_ok=True)
        shutil.copy(os.path.join(ROOT, "tests/fake_ssh.py"), self.home.file("bin/ssh"))
        with open(there + "/.local/bin/herdr", "w") as script:
            script.write('#!/bin/sh\nXDG_CONFIG_HOME=%s exec %s "$@"\n' % (self.home.file("config"), HERDR))
        for path in (self.home.file("bin/ssh"), there + "/.local/bin/herdr"):
            os.chmod(path, 0o755)
        names = {"devbox": self.other.name, "empty": self.other.name + "-none"}
        saved = [{"id": str(index) * 32, "label": label, "target": "devbox", "session": session, "enabled": True} for index, (label, session) in enumerate(names.items())]
        with open(self.home.file("state/herdr/client/endpoints.json"), "w") as catalog:
            json.dump({"version": 1, "ssh": saved}, catalog)
        os.chmod(catalog.name, 0o600)
        env = {"HERDR_SOCKET_PATH": self.herdr.socket, "FAKE_SSH_ROOT": self.home.file("ssh"), "XDG_RUNTIME_DIR": self.home.file("run")}

        self.other.call("workspace.create", cwd="/tmp", label="over-there")
        result = self.plugin("machines", "--json", **env)
        rows = {row["name"]: row for row in json.loads(result.stdout)}
        states = [(rows[name]["state"], rows[name]["workspaces"] is None) for name in names]
        expect(states == [("online", False), ("server stopped", True)], "machines: %s" % rows)
        labels = [row["label"] for row in rows["devbox"]["workspaces"]]
        expect("over-there" in labels, "workspaces: %s" % labels)

        count = lambda marker: [server.text(self.pane).count(marker) for server in (self.other, self.herdr)]
        send = lambda marker: self.plugin("--machine", "devbox", "send", self.pane, "echo %s$((30+3))\r" % marker, **env)
        sent = send("VIA-")
        expect(sent.returncode == 0 and wait_for(lambda: count("VIA-33") == [1, 0]), "%s %s" % (count("VIA-33"), sent.stderr))
        with open(there + "/mode", "w") as mode:
            mode.write("offline")
        refused = send("LOST-")
        expect(refused.returncode == 1 and "offline" in refused.stderr, "offline: %s" % refused.stderr)
        expect(count("LOST-") == [0, 0], "a refused text arrived: %s" % count("LOST-"))
        left = [file for _, _, files in os.walk(self.home.file("run")) for file in files if file not in ("lock", "failure")]
        expect(not left, "still there: %s" % left)
        return "marker in pane %s of the machine only; offline: exit 1 and nothing sent" % self.pane

    def machine_group(self):
        """Title -> (status, command) of the workspaces in the group of the machine."""
        cmux = self.cmux()
        group = next((group for group in cmux["groups"] if group["name"] == "devbox"), None)
        spaces = [space for space in cmux["extra"] if group and space["group"] == group["id"] and space["title"] != "devbox"]
        commands = {space["title"]: next(iter(space["surfaces"].values()))["command"] for space in spaces}
        return group and group["icon"], commands

    def shows_a_machine_as_a_group(self):
        """The same simulated ssh. Both servers have a pane with the id of this viewer."""
        mode = self.home.file("ssh/devbox/mode")
        env = {"HERDR_SOCKET_PATH": self.herdr.socket, "FAKE_SSH_ROOT": self.home.file("ssh"), "XDG_RUNTIME_DIR": self.home.file("run")}

        def set_mode(name):
            with open(mode + ".new", "w") as file:
                file.write(name)
            os.replace(mode + ".new", mode)

        set_mode("online")
        opened = self.plugin("machines", "open", "devbox", **env)
        icon, before = self.machine_group()
        expect(opened.returncode == 0 and icon == "server.rack" and {"live", "over-there"} <= set(before), "%s %s%s" % (before, opened.stdout, opened.stderr))
        command = [self.home.file("bin/cmux-herdr"), "machines", "watch", "--interval", "1"]
        with open(self.home.file("machines.log"), "w") as said:
            watch = subprocess.Popen(command, env=self.home.env(**env), stdin=subprocess.DEVNULL, stdout=said, stderr=said)
        viewer = Viewer(before["live"], self.home.env(FAKE_SSH_ROOT=self.home.file("ssh")))
        self.viewers.append(viewer)
        count = lambda marker: [server.text(self.pane).count(marker) for server in (self.other, self.herdr)]
        try:
            self.other.call("workspace.create", cwd="/tmp", label="later")
            expect(wait_for(lambda: "later" in self.machine_group()[1]), "no new workspace: %s" % self.machine_group()[1])
            viewer.type("echo GROUP-$((30+3))\r")
            expect(wait_for(lambda: count("GROUP-33") == [1, 0]), "marker: %s" % count("GROUP-33"))
            set_mode("frozen")
            for _ in range(30):
                viewer.type("echo BLIND-$((30+3))\r")
                time.sleep(0.1)
            expect(wait_for(lambda: self.machine_group()[0] == "wifi.slash", 2 * SOON), "the machine still looks online")
            expect(set(before) <= set(self.machine_group()[1]), "workspaces are gone: %s" % self.machine_group()[1])
            viewer.type("echo BLIND-$((30+3))\r")
            set_mode("online")
            expect(wait_for(lambda: self.machine_group()[0] == "server.rack", 4 * SOON), "the machine did not come back")
            expect(wait_for(lambda: b"answers again" in viewer.shown, 2 * SOON), "the viewer did not come back")
            time.sleep(1)
            viewer.type("echo AGAIN-$((30+3))\r")
            expect(wait_for(lambda: count("AGAIN-33") == [1, 0]), "after the outage: %s" % count("AGAIN-33"))
            expect(count("BLIND") == [0, 0], "keys of the outage ran: %s" % count("BLIND"))
        finally:
            watch.terminate()
            watch.wait(20)
        closed = self.plugin("machines", "close", "devbox", **env)
        expect(closed.returncode == 0 and self.machine_group() == (None, {}), "close: %s%s %s" % (closed.stdout, closed.stderr, self.machine_group()))
        return "a new workspace appeared; group, workspaces and viewer outlived a frozen link; keys typed meanwhile never ran"

    def gives_terminal_back(self):
        mode = lambda: termios.tcgetattr(self.viewer.keyboard)[3] & (termios.ICANON | termios.ECHO)
        expect(mode() == 0, "the viewer did not take the keys")
        expect(self.viewer.close(), "Ctrl-C did not end the viewer")
        self.viewers.remove(self.viewer)
        # macOS forgets the mode with the last program of the terminal.
        if platform.system() != "Darwin":
            expect(mode() == termios.ICANON | termios.ECHO, "the terminal stayed in the mode of the viewer")
        return "Ctrl-C ended the viewer"

    def drag_in_herdr(self, columns):
        """Drag the divider in a window of Herdr, as a person does. Returns the steps."""
        client = Viewer("%s --session %s" % (HERDR, self.herdr.name), self.herdr.env, b"\x1b[")
        try:
            layout = lambda: next(tab for tab in self.herdr.call("session.snapshot")["snapshot"]["layouts"] if tab["tab_id"] == self.tab)
            # The window is 100 wide, the list of workspaces takes the rest.
            expect(wait_for(lambda: layout()["area"]["width"] < 100), "Herdr did not take the size of its window")
            time.sleep(1)
            now = layout()
            before = [(pane["rect"]["width"], pane["rect"]["height"]) for pane in now["panes"]]
            x = 100 - now["area"]["width"] + now["panes"][0]["rect"]["width"] + 1
            client.type("\x1b[<0;%d;15M" % x)
            for step in range(1, abs(columns) + 1):
                client.type("\x1b[<32;%d;15M" % (x + (step if columns > 0 else -step)))
                time.sleep(0.03)
            client.type("\x1b[<0;%d;15m" % (x + columns))
            time.sleep(0.5)
            after = [(pane["rect"]["width"], pane["rect"]["height"]) for pane in layout()["panes"]]
            expect(len(before) == len(after) == 2 and before[0][0] + columns == after[0][0]
                   and before[1][0] - columns == after[1][0]
                   and all(old[1] == new[1] for old, new in zip(before, after)),
                   "Herdr pane dimensions before and after drag: %s -> %s" % (before, after))
        finally:
            os.kill(client.pid, signal.SIGKILL)
            os.waitpid(client.pid, 0)
        return abs(columns), before, after

    def count_layout_events(self, seconds):
        """Herdr sends one for every write, also for an unchanged ratio. The last one is our own, as a proof."""
        ratio = self.herdr.call("layout.export", tab_id=self.tab)["layout"]["root"]["ratio"]
        frames, rest = [], b""
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(self.herdr.socket)
            stream.settimeout(0.5)
            request = {"id": "e2e", "method": "events.subscribe", "params": {"subscriptions": [{"type": "layout.updated"}]}}
            stream.sendall(json.dumps(request).encode() + b"\n")
            time.sleep(seconds)
            self.herdr.call("layout.set_split_ratio", tab_id=self.tab, path=[], ratio=ratio)
            # One recv is not one frame and need not hold them all: read
            # complete lines until the socket has been quiet for a moment,
            # which means the echo of the own write is in.
            quiet = time.monotonic() + 1
            end = time.monotonic() + 6
            while time.monotonic() < end:
                try:
                    chunk = stream.recv(1 << 16)
                except socket.timeout:
                    if time.monotonic() >= quiet:
                        break
                    continue
                if not chunk:
                    break
                quiet = time.monotonic() + 1
                lines = (rest + chunk).split(b"\n")
                rest = lines.pop()
                frames.extend(line for line in lines if line.strip())
        events = sum(b'"layout_updated"' in frame for frame in frames)
        expect(events, "Herdr did not report a write: %r" % frames[:2])
        return events - 1

    def moves_dividers_both_ways(self):
        ratio = lambda: self.herdr.call("layout.export", tab_id=self.tab)["layout"]["root"]["ratio"]
        split = lambda: self.cmux()["tree"]["split"]
        resizes = lambda: sum(call.startswith("resize-pane") for call in self.cmux_calls())
        before = resizes()
        # As a drag does it: the divider is still moving when the watch looks.
        for step in ("0.58", "0.62", "0.66", "0.7"):
            self.ask_cmux("fake-drag", self.second, step)
            time.sleep(0.7)
        start = time.monotonic()
        expect(wait_for(lambda: abs(ratio() - 0.7) < 0.001), "Herdr has %s, the watch said %s" % (ratio(), self.watch_said()[-500:]))
        delay = time.monotonic() - start
        time.sleep(2)
        expect(resizes() == before, "the echo moved the cmux divider")
        steps, dimensions_before, dimensions_after = self.drag_in_herdr(-20)
        moved = ratio()
        expect(moved < 0.6, "the drag did not move the Herdr divider: %s" % moved)
        expect(wait_for(lambda: abs(split() - moved) < 0.002), "cmux has %s, Herdr %s" % (split(), moved))
        time.sleep(2)
        calls = resizes()
        events = self.count_layout_events(10)
        expect((events, resizes()) == (0, calls), "still writing: %d events, %d calls" % (events, resizes() - calls))
        doctor = self.stream("dividers")
        expect((doctor["state"], doctor.get("both_ways")) == ("both_ways", 1), "doctor: %s" % doctor)
        expect(abs(split() - ratio()) < 0.002 and abs(ratio() - moved) < 0.001, "cmux has %s, Herdr %s" % (split(), ratio()))
        return "cmux to Herdr after %.1f s; %d drag steps changed Herdr pane sizes %s -> %s; %d cmux call(s), same end; then 10 s without a write" % (delay, steps, dimensions_before, dimensions_after, calls - before)

    def start_shells(self):
        """A real shell for each of the two viewer tabs, as cmux starts them."""
        tabs = [uuid for uuid, command in self.tabs().items() if command]
        options = {"bash": "--norc --noprofile -i", "zsh": "-f -i"}
        shells = [Viewer("env PS1='$ ' %s %s" % (name, options[name]), self.home.env(), b"$ ") for name in ("bash", "zsh" if shutil.which("zsh") else "bash")]
        self.viewers += shells
        return dict(zip(tabs, shells))

    def restart_cmux(self, owner, screens):
        """Quit cmux and open it again with these shells in its tabs."""
        self.change_cmux(lambda cmux: cmux.update(down=True))
        expect(wait_for(lambda: self.stream()["mode"] == "cmux_away", RESYNC + SOON), "doctor: %s" % self.stream())
        self.change_cmux(lambda cmux: cmux.update(down=False))
        self.ask_cmux("fake-restart")

        def put_shells(cmux):
            for ref, uuid in cmux["uuids"].items():
                if uuid in owner:
                    cmux["surfaces"][ref].update(shell=owner[uuid].pid, screen=screens.get(uuid, "$ "))

        self.change_cmux(put_shells)

    def survives_cmux_restart(self):
        before, created = self.viewer_panes(), self.count_new_tabs()
        owner = self.start_shells()
        (idle_tab, _), (busy_tab, busy) = owner.items()
        time.sleep(0.5)
        busy.type("sleep 600\r")
        self.restart_cmux(owner, {})
        expect(wait_for(lambda: self.viewer_panes()[idle_tab] == before[idle_tab], 40), "the tab with an idle shell got no viewer: %s" % self.tabs())
        time.sleep(2 * 3 + 2)
        expect(self.tabs()[busy_tab] is None, "a running program was replaced")
        busy.type("\x03")
        expect(wait_for(lambda: self.viewer_panes() == before, 40), "tabs: %s, before: %s" % (self.viewer_panes(), before))
        expect(self.count_new_tabs() == created, "more tabs were opened")
        return "the idle shell became a viewer again, the running program stayed until it ended, no new tab"

    def keeps_a_typed_line(self):
        before, created = self.viewer_panes(), self.count_new_tabs()
        owner = self.start_shells()
        (idle_tab, _), (typed_tab, typed) = owner.items()
        # What a shell asks the terminal right after its start does not count.
        time.sleep(20)
        typed.type("cat > notes <<EOF\r")
        waiting = "heredoc> " if shutil.which("zsh") else "> "
        expect(wait_for(lambda: waiting.encode() in typed.shown.split(b"<<EOF")[-1]), "the shell shows %r" % typed.shown[-200:])
        self.restart_cmux(owner, {typed_tab: "$ cat > notes <<EOF\n" + waiting})
        expect(wait_for(lambda: self.viewer_panes()[idle_tab] == before[idle_tab], 40), "the empty prompt got no viewer: %s" % self.tabs())
        expect(wait_for(lambda: "wait there for Enter" in self.watch_said()), "the watch said: %s" % self.watch_said()[-500:])
        time.sleep(2 * 3 + 2)
        expect(self.tabs()[typed_tab] is None, "the open heredoc is gone")
        # Another cmux tab asks, and the watch does it.
        result = self.plugin("restore", HERDR_SOCKET_PATH=self.herdr.socket, CMUX_SURFACE_ID="surface-other")
        expect(result.returncode == 0 and str(self.watch.pid) in result.stdout, "restore said: %s%s" % (result.stdout, result.stderr))
        expect(wait_for(lambda: self.viewer_panes() == before, 40), "tabs: %s, before: %s" % (self.viewer_panes(), before))
        expect(self.count_new_tabs() == created, "more tabs were opened")
        return "the watch left a shell with an open heredoc alone and said so; restore in another tab brought the viewer back"

    def rereads_after_a_pause(self):
        time.sleep(2)
        self.watch.send_signal(signal.SIGSTOP)
        try:
            pane = self.herdr.call("pane.split", target_pane_id=self.pane, direction="down")["pane"]["pane_id"]
            time.sleep(10)
        finally:
            self.watch.send_signal(signal.SIGCONT)
        start = time.monotonic()
        expect(wait_for(lambda: pane in self.viewer_commands()), "the new pane is not shown")
        delay = time.monotonic() - start
        time.sleep(5)
        expect(self.watch_said().count("slept") == 1, "the watch said: %s" % self.watch_said()[-500:])
        self.herdr.call("pane.close", pane_id=pane)
        expect(wait_for(lambda: pane not in self.viewer_commands()), "the closed pane is still shown")
        return "stopped for 10 s; what changed meanwhile was shown %.1f s later, one full read" % delay

    def yields_to_one_writer(self):
        first = self.watch
        workspace = json.loads(self.ask_cmux("list-panels", "--id-format", "both"))["workspace_id"]
        second, said = self.start_watch("surface-other", workspace)
        try:
            expect(wait_for(lambda: "another cmux-herdr" in said()), "the second watch said: %s" % said())
            for writer in ("first", "second"):
                created = self.count_new_tabs()
                pane = self.herdr.call("pane.split", target_pane_id=self.pane, direction="down")["pane"]["pane_id"]
                expect(wait_for(lambda: pane in self.viewer_commands(), 2 * SOON), "the %s watch does not show the new pane" % writer)
                time.sleep(2 * 3 + 2)
                expect(self.count_new_tabs() == created + 1, "%d new tabs for one pane" % (self.count_new_tabs() - created))
                if writer == "first":
                    first.kill()
                    first.wait()
                    self.watch, self.watch_said = second, said
        finally:
            if self.watch is first:
                second.kill()
                second.wait()
        shown = [command for command in self.tabs().values() if command]
        expect(len(shown) == len(set(shown)), "a pane has two tabs: %s" % shown)
        return "one tab per pane with two watches; the second one took over after a kill -9 of the first"

    def all(self):
        for server in self.servers:
            server.start()
            created = server.call("workspace.create", cwd="/tmp", label="live")
        self.pane, self.tab = created["root_pane"]["pane_id"], created["tab"]["tab_id"]
        self.second = self.herdr.call("pane.split", target_pane_id=self.pane, direction="right")["pane"]["pane_id"]
        self.run("unknown session is refused", self.refuses_unknown_session)
        self.run("write without a named server is refused", self.refuses_unnamed_server)
        self.run("event subscription is acknowledged", self.subscribes)
        self.run("tab rename is seen once", self.sees_rename_once)
        self.run("pane split is seen once", self.sees_split_once)
        self.run("pane close is seen once", self.sees_close_once)
        self.run("Herdr restart is noticed", self.notices_restart)
        self.run("one marker reaches the selected pane only", self.delivers_one_marker)
        self.run("output flows while nobody types", self.shows_idle_output)
        self.run("pasted emoji stays intact", self.pastes_emoji)
        self.run("viewer outlives a Herdr stop", self.outlives_stop)
        self.run("viewer outlives a Herdr kill", self.outlives_kill)
        self.run("viewer outlives a frozen Herdr", self.outlives_freeze)
        self.run("viewer ends with its pane", self.ends_with_its_pane)
        self.run("lost acknowledgement is not sent again", self.sends_a_lost_one_once)
        self.run("a link to the socket works", self.follows_a_link)
        self.run("agent rename reads back", self.renames_agent)
        self.run("a saved machine is reached by name", self.reaches_a_machine)
        self.run("a machine is a group that outlives its link", self.shows_a_machine_as_a_group)
        self.run("terminal mode comes back", self.gives_terminal_back)
        self.run("dividers move both ways and come to rest", self.moves_dividers_both_ways)
        self.run("viewers return after a cmux restart", self.survives_cmux_restart)
        self.run("a typed line stays until restore", self.keeps_a_typed_line)
        self.run("paused watch reads everything again", self.rereads_after_a_pause)
        self.run("of two watches one writes", self.yields_to_one_writer)

    def clean_up(self):
        for viewer in self.viewers:
            viewer.close()
        if self.watch:
            self.watch.terminate()
            self.watch.wait(20)
        for server in self.servers:
            if server.process:
                server.stop()
            server.cli("session", "delete", server.name)
        left = [server.name for server in self.servers if os.path.exists(server.socket) or server.name in server.cli("session", "list", "--json")]
        expect(not left, "still there: %s" % left)
        return "both servers, the watch and all viewers are gone"

    def report(self, path):
        version = lambda command: subprocess.run([command, "--version"], env=self.home.env(), capture_output=True, text=True, timeout=20).stdout.strip()
        width = max(len(title) for _, title, _ in self.rows)
        lines = ["%s, %s, %s %s" % (version(self.home.file("bin/cmux-herdr")), version(HERDR), platform.system(), platform.machine()), ""]
        lines += ["%s  %s  %s" % (result, title.ljust(width), " ".join(detail.split())) for result, title, detail in self.rows]
        failed = sum(result != "PASS" for result, _, _ in self.rows)
        lines += ["", "%d passed, %d failed" % (len(self.rows) - failed, failed)]
        # The report may go into a pull request: no path of this machine.
        text = "\n".join(lines).replace(self.home.path, "<temp>") + "\n"
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        with open(path, "w") as file:
            file.write(text)
        print("\n" + text + "\nWritten to " + path)
        return failed


def main(plugin, report):
    def interrupt(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupt)
    check = Check(plugin)
    try:
        check.all()
    except Exception as error:
        check.rows.append(("FAIL", "set-up", "%s: %s" % (type(error).__name__, error)))
    finally:
        check.run("everything is cleaned up", check.clean_up)
    return 1 if check.report(report) else 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
