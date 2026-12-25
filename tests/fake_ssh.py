#!/usr/bin/env python3
"""An ssh for the tests. Every machine is a directory of this computer.

It knows only the options that the plugin may use and copies what OpenSSH was
seen doing: a forward also accepts when nothing listens behind it, a frozen link
holds what it got and ends after ServerAliveInterval x ServerAliveCountMax, and the socket files stay
when ssh is stopped.

FAKE_SSH_ROOT/<target>/mode is online (or missing), offline, auth or frozen.
FAKE_SSH_ROOT/ssh.log gets one JSON line per start.
"""
import json
import os
import re
import select
import socket
import subprocess
import sys
import threading
import time

ROOT = os.environ["FAKE_SSH_ROOT"]
FAILURES = {
    "offline": "ssh: connect to host example port 22: Connection refused",
    "auth": "user@example: Permission denied (publickey).",
}


def fail(text):
    print(text, file=sys.stderr, flush=True)
    os._exit(255)


def read_arguments(words):
    options, forwards = {}, []
    while words and words[0] != "--":
        word = words.pop(0)
        if word == "-o":
            name, value = words.pop(0).split("=", 1)
            options.setdefault(name, value)
        elif word == "-L":
            local, remote = re.split(r"(?<!\\):", words.pop(0))
            forwards.append((local, remote))
        elif word in ("-N", "-T", "-a", "-x"):
            options[word] = True
        else:
            fail("unknown option -- " + word)
    if not words:
        fail("the target may be read as an option")
    return options, forwards, words[1], words[2:]


def read_mode(target):
    try:
        with open(os.path.join(ROOT, target, "mode")) as file:
            return file.read().strip()
    except FileNotFoundError:
        return "online"


def carry(client, remote, is_frozen):
    """Pass one connection on. A server that is away looks like an empty answer."""
    with client, socket.socket(socket.AF_UNIX) as server:
        try:
            server.connect(remote)
        except OSError:
            return
        while True:
            for source in select.select([client, server], [], [], 0.05)[0]:
                while is_frozen():
                    time.sleep(0.02)
                try:
                    part = source.recv(65536)
                    if not part:
                        return
                    (server if source is client else client).sendall(part)
                except OSError:
                    return


def listen(local, remote, options, is_frozen):
    if options.get("StreamLocalBindUnlink") == "yes" and os.path.exists(local):
        os.unlink(local)
    listener = socket.socket(socket.AF_UNIX)
    os.umask(int(options.get("StreamLocalBindMask", "0177"), 8))
    try:
        listener.bind(local)
    except OSError as error:
        print("unix_listener: cannot bind to path %s: %s" % (local, error), file=sys.stderr)
        if options.get("ExitOnForwardFailure") == "yes":
            fail("Could not request local forwarding.")
        return
    listener.listen(16)

    def accept():
        while True:
            client = listener.accept()[0]
            threading.Thread(target=carry, args=(client, remote, is_frozen), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()


def main():
    options, forwards, target, command = read_arguments(sys.argv[1:])
    with open(os.path.join(ROOT, "ssh.log"), "a") as log:
        log.write(json.dumps({"pid": os.getpid(), "target": target, "options": options, "command": command}) + "\n")
    if options.get("BatchMode") != "yes":
        fail("this ssh would ask for a password")
    if options.get("StrictHostKeyChecking") != "yes":
        fail("this ssh could accept a changed host key")
    if options.get("ControlMaster") != "no" or options.get("ControlPath") != "none":
        fail("this ssh could reuse a shared connection")
    mode = read_mode(target)
    if mode == "frozen":
        time.sleep(float(options.get("ConnectTimeout", 600)))
        fail("ssh: connect to host example port 22: Operation timed out")
    if mode in FAILURES:
        fail(FAILURES[mode])
    if "-N" not in options:
        home = os.path.join(ROOT, target)
        # The machine is a directory: the install folders that the command adds to
        # PATH (/opt/homebrew/bin and the like) are inside it, not on this computer,
        # or a machine without herdr would find the one installed here.
        script = re.sub(r'PATH="[^"]*"', lambda found: re.sub(r":(/)", ":" + home + r"\1", found[0]), " ".join(command))
        run = subprocess.run(["/bin/sh", "-c", script], env={"HOME": home, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL)
        sys.stdout.flush()
        os._exit(run.returncode)
    for local, remote in forwards:
        listen(local, remote, options, lambda: read_mode(target) == "frozen")
    limit = float(options.get("ServerAliveInterval", 600)) * float(options.get("ServerAliveCountMax", 3))
    heard = time.monotonic()
    while True:
        time.sleep(0.05)
        mode = read_mode(target)
        if mode != "frozen":
            heard = time.monotonic()
        elif time.monotonic() - heard > limit:
            fail("Timeout, server example not responding.")
        if mode in FAILURES:
            fail("client_loop: send disconnect: Broken pipe")


main()
