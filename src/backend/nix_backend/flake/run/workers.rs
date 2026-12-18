//! A terminal can interrupt the entire group and orphan a worker before
//! the first descendant scan. Keep a private pipe alive across exec so we
//! can recognize surviving members without targeting the rest of the job.
use nix::libc;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::io::{self, PipeReader};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

pub(super) struct Workers {
    reader: PipeReader,
    fd: RawFd,
}

impl Workers {
    pub(super) fn track(command: &mut Command) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        let fd = writer.as_raw_fd();
        // SAFETY: only clear CLOEXEC in the child, using the async-signal-safe
        // fcntl. The closure owns the writer until the command is dropped.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self { reader, fd })
    }

    pub(super) fn finish(self) -> io::Result<()> {
        // The normal waiter already handled the leader and any workers it
        // saw. Only scan /proc if a writer survived an interrupt.
        if self.closed(100)? {
            return Ok(());
        }
        // A launcher can exit successfully while a background worker still
        // needs the prefix. Never signal it on an ordinary exit.
        if !mise_util::cancel::is_cancelled() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let pipe = std::fs::read_link(format!("/proc/self/fd/{}", self.reader.as_raw_fd()))?;
        for entry in std::fs::read_dir("/proc")? {
            let Ok(raw) = entry?.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if raw == std::process::id() as i32 {
                continue;
            }
            if !self.inherited_writer(raw, &pipe) {
                continue;
            }
            let Some(pid) = Pid::from_raw(raw) else {
                continue;
            };
            // Pin before checking again. Never signal by a recycled PID or
            // signal a different process group that inherited the writer.
            if let Ok(handle) = pidfd_open(pid, PidfdFlags::empty())
                && nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(raw)))
                    == Ok(nix::unistd::getpgrp())
                && self.inherited_writer(raw, &pipe)
            {
                let _ = pidfd_send_signal(&handle, Signal::KILL);
            }
        }
        if !self.closed(100)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    // Between fork and exec, a concurrent spawn can temporarily share
    // the parent's writer. Only the flake child cleared close-on-exec.
    // If /proc cannot establish ownership, keep the running marker.
    fn inherited_writer(&self, pid: i32, pipe: &std::path::Path) -> bool {
        let fd = self.fd;
        if !std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).is_ok_and(|p| p == pipe) {
            return false;
        }
        let Ok(info) = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")) else {
            return false;
        };
        info.lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .and_then(|flags| i32::from_str_radix(flags.trim(), 8).ok())
            .is_some_and(|flags| flags & (libc::O_ACCMODE | libc::O_CLOEXEC) == libc::O_WRONLY)
    }

    fn closed(&self, timeout: i32) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.reader.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: fd is a writable pollfd and self owns the reader for this call.
        if unsafe { libc::poll(&mut fd, 1, timeout) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(fd.revents & libc::POLLHUP != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn only_the_launched_writer_survives_exec() -> io::Result<()> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read -r line || exit 0"])
            .stdin(Stdio::piped());
        let workers = Workers::track(&mut command)?;
        let pipe = std::fs::read_link(format!("/proc/self/fd/{}", workers.fd))?;
        assert!(!workers.inherited_writer(std::process::id() as i32, &pipe));
        let mut child = command.spawn()?;
        drop(command);
        let inherited = workers.inherited_writer(child.id() as i32, &pipe);
        assert!(child.wait()?.success());
        assert!(inherited);
        assert!(workers.closed(100)?);
        Ok(())
    }
}
