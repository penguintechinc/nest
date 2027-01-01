"""Contract tests for the clean-room denylist gate (scripts/check-cleanroom-denylist.sh)."""

import os
import pathlib
import re
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
GATE_SCRIPT = ROOT / "scripts" / "check-cleanroom-denylist.sh"


def _isolated_git_env() -> dict[str, str]:
    """Strip inherited GIT_DIR/GIT_WORK_TREE so temp git repos stay isolated."""
    return {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(
            ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR")
        )
    }


def _init_git_repo(repo_dir: pathlib.Path, files: dict[str, bytes]) -> None:
    env = _isolated_git_env()
    subprocess.run(["git", "init", "-q"], cwd=repo_dir, env=env, check=True)
    for rel_path, content in files.items():
        target = repo_dir / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
    if files:
        subprocess.run(["git", "add", "."], cwd=repo_dir, env=env, check=True)


def test_cleanroom_gate_rejects_denylisted_token(tmp_path: pathlib.Path) -> None:
    """Injecting the hex-decoded denylisted token must exit non-zero and flag the line."""
    token = bytes.fromhex("6d696e696f")
    _init_git_repo(
        tmp_path,
        {
            "clean.md": b"Rook-Ceph RGW and nest-objects\n",
            "tainted.txt": b"endpoint = https://" + token + b".internal\n",
        },
    )
    proc = subprocess.run(
        [str(GATE_SCRIPT)],
        cwd=tmp_path,
        env=_isolated_git_env(),
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode != 0
    assert "CLEANROOM GATE FAIL" in proc.stderr
    assert "tainted.txt:1" in proc.stderr


def test_cleanroom_gate_passes_clean_corpus_with_nonzero_examined(
    tmp_path: pathlib.Path,
) -> None:
    """A clean tracked corpus must exit 0 and print an examined file count >= 1."""
    _init_git_repo(
        tmp_path,
        {
            "docs/storage.md": b"Rook-Ceph RGW with nest-objects PQC envelope and s3-compat.\n",
            "src/lib.rs": b"pub fn ok() -> bool { true }\n",
        },
    )
    proc = subprocess.run(
        [str(GATE_SCRIPT)],
        cwd=tmp_path,
        env=_isolated_git_env(),
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    match = re.search(r"0 hits across (\d+) text files examined", proc.stdout)
    assert match is not None, f"unexpected output: {proc.stdout}"
    assert int(match.group(1)) >= 2


def test_cleanroom_gate_fails_on_zero_tracked_files(tmp_path: pathlib.Path) -> None:
    """Zero tracked files must fail loudly rather than silently passing."""
    _init_git_repo(tmp_path, {})
    proc = subprocess.run(
        [str(GATE_SCRIPT)],
        cwd=tmp_path,
        env=_isolated_git_env(),
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode != 0
    assert "0 tracked files examined" in proc.stderr


def test_repo_cleanroom_gate_passes() -> None:
    """The repository working tree must pass the clean-room gate over > 200 files."""
    proc = subprocess.run(
        [str(GATE_SCRIPT)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    match = re.search(r"0 hits across (\d+) text files examined", proc.stdout)
    assert match is not None, f"unexpected output: {proc.stdout}"
    assert int(match.group(1)) > 200
