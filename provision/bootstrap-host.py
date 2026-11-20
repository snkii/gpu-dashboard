#!/usr/bin/env python3
# Copyright (c) 2026 Seonuk Kim, Human Interface Laboratory, Seoul National University
# SPDX-License-Identifier: MIT
"""First contact with a server that has no monitoring key yet.

    python provision/bootstrap-host.py sukim@61.107.202.142 sukim@61.107.202.143

install-stream.py cannot do this: it repoints a key that is already in
authorized_keys, which is a different job from putting the first one there. A
brand new host has only password login, so this is the one step that needs a
human at the keyboard.

It never sees the password. ssh asks for it on the terminal and reads it from
there directly, so nothing is passed through this script, stored, or logged --
run it in a real terminal, not through a pipe.

What it does on each host, all inside $HOME and with no sudo:
  * writes ~/.hil-stream (mode 700) -- the contents of provision/hil-stream.sh
    from this checkout, checked by sha256 on the far side
  * appends the monitoring key to ~/.ssh/authorized_keys, pinned to that one
    script with command="..." and restrict: no shell, no forwarding, no file
    transfer, and nothing else that key can ever run
  * prints the first GPU block, which is the proof it works

Already done? Say so and change nothing: the key is matched by its body, and
the script is only rewritten when the bytes differ.
"""
import argparse
import io
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, ROOT)
import ratelimit                                       # noqa: E402

STREAM_SH = os.path.join(ROOT, "provision", "hil-stream.sh")
MONITOR_PUB = os.path.join(os.path.expanduser("~"), ".ssh", "hil_monitor.pub")

# A delimiter that cannot occur in a POSIX shell script we wrote ourselves.
EOF = "HIL_STREAM_PAYLOAD_EOF"


def payload(script, pub):
    """The script the far side runs, with the collector embedded in it.

    The bytes travel down the ssh session rather than being fetched from
    GitHub: one less thing to be reachable, and the far side still proves what
    it received by hashing it.
    """
    import hashlib

    want = hashlib.sha256(script.encode("utf-8")).hexdigest()
    body = pub.split()[1]                      # the key itself, minus type/comment
    return (
        "set -e\n"
        "umask 077\n"
        "mkdir -p \"$HOME/.ssh\"\n"
        "chmod 700 \"$HOME/.ssh\"\n"
        "cat > \"$HOME/.hil-stream.new\" <<'" + EOF + "'\n"
        + script
        + EOF + "\n"
        "got=$(sha256sum < \"$HOME/.hil-stream.new\" | cut -d' ' -f1)\n"
        "if [ \"$got\" != \"" + want + "\" ]; then\n"
        "  echo \"  !! sha256 mismatch: got $got\" >&2\n"
        "  rm -f \"$HOME/.hil-stream.new\"\n"
        "  exit 1\n"
        "fi\n"
        "sh -n \"$HOME/.hil-stream.new\"\n"
        "chmod 700 \"$HOME/.hil-stream.new\"\n"
        "if [ -f \"$HOME/.hil-stream\" ] && cmp -s \"$HOME/.hil-stream.new\" \"$HOME/.hil-stream\"; then\n"
        "  rm -f \"$HOME/.hil-stream.new\"\n"
        "  echo \"  collector: already current\"\n"
        "else\n"
        "  mv \"$HOME/.hil-stream.new\" \"$HOME/.hil-stream\"\n"
        "  echo \"  collector: written to ~/.hil-stream\"\n"
        "fi\n"
        "AK=\"$HOME/.ssh/authorized_keys\"\n"
        "touch \"$AK\"\n"
        "chmod 600 \"$AK\"\n"
        "if grep -qF '" + body + "' \"$AK\"; then\n"
        "  echo \"  key: already present\"\n"
        "else\n"
        "  printf 'command=\"%s/.hil-stream\",restrict %s\\n' \"$HOME\" '" + pub.strip() + "' >> \"$AK\"\n"
        "  echo \"  key: appended, pinned to ~/.hil-stream\"\n"
        "fi\n"
        "echo \"  authorized_keys: $(wc -l < \"$AK\") key(s), $(grep -c '^command=' \"$AK\") restricted\"\n"
        "echo \"  --- first block ---\"\n"
        # head closes the pipe, which the stream sees as a signal rather than a
        # failure; without this `set -e` would call a successful run an error.
        "\"$HOME/.hil-stream\" | head -14 || true\n"
    )


def bootstrap(target, text, gate, dry_run=False):
    cmd = [
        "ssh",
        # Nothing is installed yet, so offering keys can only produce failed
        # attempts -- and failed attempts are what gets a host banned.
        "-o", "PubkeyAuthentication=no",
        "-o", "PreferredAuthentications=password,keyboard-interactive",
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", "ConnectTimeout=10",
        target, "bash -s",
    ]
    print("=== %s ===" % target)
    if dry_run:
        print("  would run: %s" % " ".join(cmd))
        return True
    print("  (비밀번호를 물어보면 직접 입력하세요)")
    gate.acquire()
    try:
        r = subprocess.run(cmd, input=text.encode("utf-8"))
    except FileNotFoundError:
        print("  !! ssh 명령을 찾을 수 없습니다", file=sys.stderr)
        return False
    if r.returncode != 0:
        print("  !! 실패 (exit %d)" % r.returncode, file=sys.stderr)
        return False
    return True


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("targets", nargs="+", metavar="USER@HOST")
    ap.add_argument("--dry-run", action="store_true",
                    help="show what would run, connect to nothing")
    a = ap.parse_args()

    for p in (STREAM_SH, MONITOR_PUB):
        if not os.path.exists(p):
            sys.exit("missing %s" % p)
    script = io.open(STREAM_SH, encoding="utf-8", newline="\n").read()
    if EOF in script:
        sys.exit("heredoc delimiter appears in the script; pick another")
    pub = io.open(MONITOR_PUB, encoding="utf-8").read().strip()
    text = payload(script, pub)

    gate = ratelimit.ConnectionGate(label="bootstrap-host")
    ok = 0
    for t in a.targets:
        if bootstrap(t, text, gate, a.dry_run):
            ok += 1
        print()
    print("%d/%d 호스트 완료" % (ok, len(a.targets)))
    if ok != len(a.targets):
        sys.exit(1)


if __name__ == "__main__":
    main()
