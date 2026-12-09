#!/usr/bin/env python3
"""Build an isolated encrypted history fixture without changing git identity or signing.

The archive layout matches dot_health/realsize_ab.sh. Creation is explicit and
refuses an existing root or archive; the live home and store are never targets.
"""
import argparse
import json
import os
import random
import subprocess
import tarfile
import tempfile
from pathlib import Path


def checked(argv, cwd, env, seconds=180):
    result = subprocess.run(argv, cwd=cwd, env=env, capture_output=True,
                            text=True, timeout=seconds)
    if result.returncode:
        raise RuntimeError(f"{argv!r} exited {result.returncode}:\n"
                           f"{result.stdout}\n{result.stderr}")
    return result


def hook_path():
    # Resolve scanners before HOME changes. Preserve the real pre-push hook;
    # mise shims cannot resolve tools from the fixture's empty configuration.
    directories = []
    for scanner in ("betterleaks", "gitleaks"):
        found = subprocess.run(["mise", "which", scanner], capture_output=True,
                               text=True, timeout=30)
        if found.returncode == 0:
            executable = Path(found.stdout.strip())
            if executable.is_file():
                directories.append(str(executable.parent))
    return os.pathsep.join([*directories, os.environ.get("PATH", "")])


def isolated_env(home, git_config):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("MISE_", "XDG_"))}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"),
               XDG_DATA_HOME=str(home / ".local/share"),
               XDG_STATE_HOME=str(home / ".local/state"),
               XDG_CACHE_HOME=str(home / ".cache"),
               MISE_CONFIG_DIR=str(home / ".config/mise"),
               MISE_DATA_DIR=str(home / ".local/share/mise"),
               MISE_STATE_DIR=str(home / ".local/state/mise"),
               MISE_CACHE_DIR=str(home / ".cache/mise"),
               MISE_YES="1", MISE_EXPERIMENTAL="1", MISE_HISTORY_NOTIFY="false",
               MISE_LOG_LEVEL="error", NO_COLOR="1")
    env["PATH"] = hook_path()
    # Use the user's existing configuration, including its signing policy.
    # HOME isolation must not silently discard that configuration.
    if git_config:
        env["GIT_CONFIG_GLOBAL"] = str(git_config)
    return env


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--age-keygen", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--files", type=int, default=3800)
    parser.add_argument("--commits", type=int, default=400)
    parser.add_argument("--encrypted-percent", type=int, default=98)
    args = parser.parse_args()
    if args.files < 120 or args.commits < 1 or not 0 <= args.encrypted_percent <= 100:
        parser.error("files must be >=120, commits >=1, encrypted-percent 0..100")
    if args.archive.exists():
        parser.error(f"archive already exists: {args.archive}")
    binary, keygen = args.binary.resolve(strict=True), args.age_keygen.resolve(strict=True)
    original_home = Path.home()
    git_config = Path(os.environ.get("GIT_CONFIG_GLOBAL", original_home / ".gitconfig"))
    git_config = git_config.resolve() if git_config.exists() else None
    root = Path(tempfile.mkdtemp(prefix="mise-dotfiles-fixture-"))
    print(f"fixture_root={root}", flush=True)
    home = root / "home"
    config = home / ".config/mise"
    config.mkdir(parents=True)
    env = isolated_env(home, git_config)
    generated = checked([str(keygen), "-o", str(config / "age.txt")], root, env)
    recipient = next(line.split(": ", 1)[1] for line in generated.stderr.splitlines()
                     if line.startswith("Public key: "))
    (config / "age.txt").chmod(0o600)
    (config / "config.toml").write_text(
        '[history.encryption]\nrecipients = [' + json.dumps(recipient) + ']\n'
        '[dotfiles]\n"~/.config/bench" = { mode = "track", encrypt = true }\n'
        '"~/.config/plain" = { mode = "track" }\n')
    rng = random.Random(380040098)
    encrypted = args.files * args.encrypted_percent // 100
    files = []
    for index in range(args.files):
        directory, slot = index % 120 + 1, index // 120 + 1
        tree = "bench" if index < encrypted else "plain"
        path = home / f".config/{tree}/d{directory}/f{slot}.conf"
        path.parent.mkdir(parents=True, exist_ok=True)
        words = [f"word{rng.randrange(1000)}" for _ in range(rng.randrange(70, 1000))]
        path.write_text(f"# fixture {index}\n" + " ".join(words) + "\n")
        files.append(path)
    files[0].chmod(0o755)
    checked(["git", "init", "--bare", "--initial-branch=main", str(root / "origin.git")], root, env)
    def mise(*parts):
        return checked([str(binary), "dot", *parts], root, env, 600)
    mise("save", "--description", "fixture-seed")
    mise("origin", "set", (root / "origin.git").as_uri(), "--sync", "manual", "--yes")
    mise("sync")
    for commit in range(1, args.commits + 1):
        for path in rng.sample(files, rng.randrange(5, min(40, len(files)))):
            with path.open("a") as output:
                output.write(f"checkpoint {commit}\n")
        mise("save", "--description", f"fixture-{commit}")
        if commit % 10 == 0:
            mise("sync")
        if commit % 50 == 0 or commit == args.commits:
            print(f"fixture_progress={commit}/{args.commits}", flush=True)
    mise("sync")
    mise("history", "diff", "--exit-code")
    args.archive.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(args.archive, "x:gz") as archive:
        archive.add(home, arcname="home")
        archive.add(root / "origin.git", arcname="origin.git")
    print(json.dumps({"archive": str(args.archive), "root": str(root),
                      "files": args.files, "checkpoints_added": args.commits,
                      "encrypted_percent": args.encrypted_percent}), flush=True)


if __name__ == "__main__":
    main()
