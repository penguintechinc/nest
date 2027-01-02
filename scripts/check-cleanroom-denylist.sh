#!/usr/bin/env bash
# Clean-room denylist gate: fails if any tracked non-binary file contains the
# prohibited third-party AGPL S3 vendor identifier (hex-decoded at runtime).
set -euo pipefail

python3 - <<'PY'
import pathlib
import re
import subprocess
import sys

needle = bytes.fromhex("6d696e696f").decode("ascii")
pattern = re.compile(re.escape(needle), re.IGNORECASE)

out = subprocess.check_output(["git", "ls-files", "-z"], text=False)
paths = [pathlib.Path(p.decode("utf-8")) for p in out.split(b"\x00") if p]
if not paths:
    sys.stderr.write("CLEANROOM GATE FAIL: 0 tracked files examined\n")
    sys.exit(1)

hits = []
examined = 0
for path in paths:
    if not path.is_file():
        continue
    raw = path.read_bytes()
    if b"\x00" in raw[:4096]:
        continue
    examined += 1
    text = raw.decode("utf-8", errors="replace")
    for lineno, line in enumerate(text.splitlines(), start=1):
        if pattern.search(line):
            hits.append(f"{path}:{lineno}")

if examined == 0:
    sys.stderr.write("CLEANROOM GATE FAIL: 0 text files examined\n")
    sys.exit(1)
if hits:
    sys.stderr.write(
        f"CLEANROOM GATE FAIL: denylisted vendor token found in {len(hits)} "
        f"location(s) across {examined} files:\n"
    )
    for hit in hits:
        sys.stderr.write(f"  - {hit}\n")
    sys.exit(1)

print(f"CLEANROOM GATE PASS: 0 hits across {examined} text files examined")
PY
