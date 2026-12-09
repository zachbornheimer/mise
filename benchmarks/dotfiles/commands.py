"""Bound isolated proof subprocesses, including hook and git descendants."""
import contextlib
import os
import signal
import subprocess


def capture(argv, cwd, env, seconds):
    process = subprocess.Popen(argv, cwd=cwd, env=env, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=True)
    try:
        stdout, stderr = process.communicate(timeout=seconds)
    except subprocess.TimeoutExpired as error:
        # Only this helper's new session is signalled; live watchers and other
        # workers can never be members of this proof process group.
        with contextlib.suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGTERM)
        try:
            stdout, stderr = process.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            stdout, stderr = process.communicate()
        raise RuntimeError(f"{argv!r} exceeded {seconds}s in {cwd}:\n"
                           f"{stdout}\n{stderr}") from error
    return subprocess.CompletedProcess(argv, process.returncode, stdout, stderr)


def checked(argv, cwd, env, seconds=180):
    result = capture(argv, cwd, env, seconds)
    if result.returncode:
        raise RuntimeError(f"{argv!r} exited {result.returncode} in {cwd}:\n"
                           f"{result.stdout}\n{result.stderr}")
    return result
