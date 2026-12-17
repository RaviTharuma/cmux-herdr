#!/usr/bin/env python3
"""The `herdr` command for tests: it asks the server at $HERDR_SOCKET_PATH.

Unlike the plugin it follows a symbolic link and does not look at the mode of the
socket. Calls: $0.log.
"""
import json
import os
import socket
import sys

argv = sys.argv[1:]
with open(sys.argv[0] + ".log", "a") as log:
    log.write(" ".join(argv) + "\n")
method, params = {
    "api snapshot": ("session.snapshot", {}),
    "workspace list": ("workspace.list", {}),
    "tab list": ("tab.list", {}),
    "pane list": ("pane.list", {}),
    "pane get": ("pane.get", {"pane_id": argv[2] if len(argv) > 2 else ""}),
    "pane read": ("pane.read", {"pane_id": argv[2] if len(argv) > 2 else "", "source": "recent_unwrapped"}),
    "pane send-text": ("pane.send_text", {"pane_id": argv[2] if len(argv) > 2 else "", "text": argv[-1]}),
}.get(" ".join(argv[:2]), (None, None))
if method is None:
    sys.exit("unexpected herdr command: " + " ".join(argv))
client = socket.socket(socket.AF_UNIX)
client.connect(os.environ["HERDR_SOCKET_PATH"])
client.sendall((json.dumps({"id": "cli", "method": method, "params": params}) + "\n").encode())
reply = json.loads(client.makefile().readline())
if "error" in reply:
    sys.exit(json.dumps(reply))
if method == "pane.read":
    print(reply["result"]["read"]["text"], end="")
else:
    print(json.dumps(reply))
