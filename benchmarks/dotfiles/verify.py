#!/usr/bin/env python3
"""Prove save/sync/adopt correctness and report timings for one real fixture.

Run only after compilation finishes. An archive is restored into a disposable
home; the remote is local, never the user's dotfiles repository. All tracked
bytes, executable modes and concurrent edits must survive remote adoption.
"""
import argparse
import hashlib
import json
import math
import os
import shutil
import statistics
import subprocess
import tarfile
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from fixture import checked, isolated_env


def contents(home):
    result = {}
    for tree in ("bench", "plain"):
        root = home / ".config" / tree
        for path in root.rglob("*"):
            if path.is_file():
                result[str(path.relative_to(home))] = (
                    hashlib.sha256(path.read_bytes()).hexdigest(),
                    bool(path.stat().st_mode & 0o111))
    return result


def remote_head(remote, cwd, env):
    return checked(["git", "--git-dir", str(remote), "rev-parse", "refs/heads/main"],
                   cwd, env).stdout.strip()


def checkpoint(home, cwd, env):
    gitdir = home / ".local/state/mise/history/repo.git"
    return checked(["git", "--git-dir", str(gitdir), "rev-parse", "refs/heads/main"],
                   cwd, env).stdout.strip()


def adopt(binary, root, source, remote, git_config):
    home = root / "receiver"
    config = home / ".config/mise"
    config.mkdir(parents=True)
    shutil.copy2(source / ".config/mise/age.txt", config / "age.txt")
    # The receiver starts empty and has no preexisting conflicts to override.
    env = isolated_env(home, git_config)
    checked([str(binary), "bootstrap", "--adopt", remote.as_uri(), "--yes"],
            home, env, 300)
    return home, env


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--concurrent-limit", type=float)
    parser.add_argument("--cold-limit", type=float)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("rounds must be positive")
    for name in ("concurrent_limit", "cold_limit"):
        value = getattr(args, name)
        if value is not None and (not math.isfinite(value) or value <= 0):
            parser.error(f"{name.replace('_', '-')} must be finite and positive")
    binary, archive_path = args.binary.resolve(strict=True), args.archive.resolve(strict=True)
    actual_home = Path.home()
    git_config = Path(os.environ.get("GIT_CONFIG_GLOBAL", actual_home / ".gitconfig"))
    git_config = git_config.resolve() if git_config.exists() else None
    root = Path(tempfile.mkdtemp(prefix="mise-dotfiles-proof-"))
    print(f"proof_root={root}", flush=True)
    with tarfile.open(archive_path, "r:gz") as archive:
        prefixes = ("home/.config/", "home/.local/state/mise/history/", "origin.git/")
        members = [member for member in archive.getmembers()
                   if member.name in ("home", "home/.config", "home/.local",
                                      "home/.local/state", "home/.local/state/mise",
                                      "home/.local/state/mise/history", "origin.git")
                   or member.name.startswith(prefixes)]
        archive.extractall(root, members=members, filter="data")
    home, remote = root / "home", root / "origin.git"
    local_config = home / ".config/mise/config.local.toml"
    text = local_config.read_text()
    import re
    text, changed = re.subn(r'url\s*=\s*"file://[^"\n]+/origin\.git"',
                           'url = ' + json.dumps(remote.as_uri()), text)
    if changed != 1:
        raise RuntimeError(f"expected one isolated origin URL, found {changed}")
    local_config.write_text(text)
    env = isolated_env(home, git_config)
    measurements = {}

    def mise(*parts, timeout=300, expect=0):
        started = time.monotonic()
        result = subprocess.run([str(binary), "dot", *parts], cwd=root, env=env,
                                capture_output=True, text=True, timeout=timeout)
        duration = time.monotonic() - started
        if expect is not None and result.returncode != expect:
            raise RuntimeError(f"dot {' '.join(parts)} returned {result.returncode}:\n"
                               f"{result.stdout}\n{result.stderr}")
        return duration, result

    target = home / ".config/bench/d1/f1.conf"
    if not target.is_file():
        raise RuntimeError("fixture has no encrypted target")
    # Preserve pre-push hooks and report first-publication setup separately.
    with target.open("a") as output:
        output.write("proof relocation warmup\n")
    mise("save", "--description", "proof-warmup")
    measurements["first_publish_s"], _ = mise("sync")
    print(json.dumps({"stage": "first_publish", "seconds": measurements["first_publish_s"]}), flush=True)
    # Relocation invalidates repository-bound proofs; warm before timing a
    # proof-loss recovery. Losing only the ancestry proof must retain verdicts.
    mise("sync")
    proof = home / ".local/state/mise/history/mise-audit/verified-ancestry"
    if not proof.is_file():
        raise RuntimeError("warm sync produced no ancestry proof; cold recovery cannot be measured")
    proof.unlink()
    measurements["cold_sync_s"], _ = mise("sync")
    if not proof.is_file():
        raise RuntimeError("cold sync did not recreate the ancestry proof")
    print(json.dumps({"stage": "cold_sync", "seconds": measurements["cold_sync_s"]}), flush=True)
    noop, save, publish = [], [], []
    for index in range(args.rounds):
        elapsed, _ = mise("sync")
        noop.append(elapsed)
        with target.open("a") as output:
            output.write(f"proof single edit {index}\n")
        elapsed, _ = mise("save", "--description", f"proof-edit-{index}")
        save.append(elapsed)
        elapsed, _ = mise("sync")
        publish.append(elapsed)
        mise("history", "diff", "--exit-code")
        if checkpoint(home, root, env) != remote_head(remote, root, env):
            raise RuntimeError("successful sync did not publish latest checkpoint")
    measurements.update(noop_sync_s=statistics.median(noop),
                        edit_save_s=statistics.median(save),
                        edit_sync_s=statistics.median(publish),
                        edit_total_s=statistics.median([a + b for a, b in zip(save, publish)]))
    # Each caller writes before invoking save, independently. A final capture
    # is NOT allowed to repair lost edits before the history comparison.
    def concurrent_save(index):
        path = home / f".config/bench/d{index}/f1.conf"
        with path.open("a") as output:
            output.write(f"proof concurrent edit {index}\n")
        return mise("save", "--description", f"proof-concurrent-{index}")[1].returncode

    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=10) as pool:
        codes = list(pool.map(concurrent_save, range(1, 11)))
    measurements["concurrent_saves_s"] = time.monotonic() - started
    if codes != [0] * 10:
        raise RuntimeError(f"concurrent saves failed: {codes}")
    mise("history", "diff", "--exit-code")
    mise("sync")
    expected = contents(home)
    receiver, receiver_env = adopt(binary, root, home, remote, git_config)
    observed = contents(receiver)
    if observed != expected:
        different = sorted(path for path in expected.keys() | observed.keys()
                           if expected.get(path) != observed.get(path))
        raise RuntimeError(f"remote adoption lost or changed content/mode: {different[:20]}")
    print(json.dumps({"stage": "adopted", "measurements": measurements,
                      "files_verified": len(expected), "concurrent_exit_codes": codes}), flush=True)
    # A rejected push must not claim success or zero pending publications.
    hook = remote / "hooks/pre-receive"
    hook.write_text("#!/bin/sh\necho deliberate-proof-rejection >&2\nexit 1\n")
    hook.chmod(0o700)
    before = remote_head(remote, root, env)
    with target.open("a") as output:
        output.write("proof reject and retry\n")
    mise("save", "--description", "proof-rejected")
    _, rejected = mise("sync", expect=None)
    if rejected.returncode == 0:
        raise RuntimeError("rejected publication returned success")
    rejection_output = rejected.stdout + rejected.stderr
    if "deliberate-proof-rejection" not in rejection_output:
        raise RuntimeError(f"sync failed without reaching rejecting hook: {rejection_output}")
    if remote_head(remote, root, env) != before:
        raise RuntimeError("rejecting remote advanced")
    _, status = mise("status", "--json")
    history = json.loads(status.stdout)["history"]
    if checkpoint(home, root, env) == remote_head(remote, root, env):
        raise RuntimeError("rejected publication left no unpublished checkpoint")
    failure = history["sync"]
    if not failure.get("last_error") or failure.get("consecutive_failures", 0) < 1 or not failure.get("failing_since"):
        raise RuntimeError(f"rejected publication did not record its failure: {failure}")
    hook.unlink()
    mise("sync")
    mise("history", "diff", "--exit-code")
    if checkpoint(home, root, env) != remote_head(remote, root, env):
        raise RuntimeError("retry did not publish latest checkpoint")
    # Each CLI call is a fresh process: the final no-op also proves restart
    # recovery and repeatability, not only a warm in-process cache.
    mise("sync")
    checked([str(binary), "dot", "sync"], receiver, receiver_env, 300)
    checked([str(binary), "dot", "pull"], root, receiver_env, 300)
    if contents(receiver) != contents(home):
        raise RuntimeError("retry did not reach receiver")
    if args.concurrent_limit is not None and measurements["concurrent_saves_s"] > args.concurrent_limit:
        raise RuntimeError(f"concurrent saves exceed {args.concurrent_limit}s: {measurements}")
    if args.cold_limit is not None and measurements["cold_sync_s"] > args.cold_limit:
        raise RuntimeError(f"cold sync exceeds {args.cold_limit}s: {measurements}")
    result = {"binary": str(binary), "version": checked([str(binary), "--version"], root, env).stdout.strip(),
              "fixture": str(archive_path), "files": len(expected), "rounds": args.rounds,
              "measurements": measurements, "concurrent_exit_codes": codes,
              "remote_head": remote_head(remote, root, env),
              "rejected_publish_exit": rejected.returncode, "rejected_publish_output": rejection_output,
              "timing_gates": {"cold_limit": args.cold_limit, "concurrent_limit": args.concurrent_limit},
              "proof_root": str(root),
              "content_adoption": "identical", "retry_adoption": "identical"}
    if args.output:
        args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2), flush=True)


if __name__ == "__main__":
    main()
