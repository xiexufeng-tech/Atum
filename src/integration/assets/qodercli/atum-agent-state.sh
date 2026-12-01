#!/bin/sh
# managed by atum; reinstalling the integration replaces this file.
# ATUM_INTEGRATION_ID=qodercli
# ATUM_INTEGRATION_VERSION=4

[ "${1:-}" = "session" ] || exit 0
[ "${ATUM_ENV:-}" = "1" ] || exit 0
[ -n "${ATUM_SOCKET_PATH:-}" ] || exit 0
[ -n "${ATUM_PANE_ID:-}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

python3 -c '
import json
import os
import subprocess
import sys
import time

try:
    payload = json.load(sys.stdin)
    session_id = payload.get("session_id")
    if not isinstance(session_id, str) or not session_id:
        raise ValueError
    subprocess.run(
        [
            os.environ.get("ATUM_BIN_PATH") or "atum",
            "pane", "report-agent-session", os.environ["ATUM_PANE_ID"],
            "--source", "atum:qodercli", "--agent", "qodercli",
            "--agent-session-id", session_id, "--seq", str(time.time_ns()),
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=1,
        check=False,
    )
except Exception:
    pass
' 2>/dev/null || true
