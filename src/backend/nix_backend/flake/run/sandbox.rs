//! Bubblewrap runs the app in a new session. Interrupting its monitor
//! instead would kill the sandbox before the app can clean up.
use super::runtime::Lease;
use crate::cmd::RunningPidGuard;
use eyre::Result;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

pub(super) fn run(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let result = wait(lease, spawn);
    if mise_util::cancel::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    result
}

fn wait(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let running = lease.before_launch()?;
    if mise_util::cancel::is_cancelled() {
        running.finish()?;
        return Err(crate::request_exit(130));
    }
    let mut child = match spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err);
        }
    };
    // Keep the collection blocker on an uncertain wait, as for host apps.
    let mut shutdown = None;
    let status =
        RunningPidGuard::wait_supervised(&mut child, Duration::from_millis(500), |monitor| {
            // Include interrupt delivery, escalation and reaping in the CLI's
            // one second budget. Retries must not extend it.
            let (start, pinned) = shutdown.get_or_insert_with(|| (Instant::now(), None));
            interrupt(monitor, pinned, *start + Duration::from_millis(450))
        })?;
    // Killing the monitor initiates namespace teardown but does not wait
    // for it. Keep the blocker on uncertainty without changing exit status.
    let confirmed = match shutdown {
        Some((start, Some(pair))) => exited(&pair, start + Duration::from_millis(900)),
        _ => status.signal() != Some(nix::libc::SIGKILL),
    };
    if confirmed {
        running.finish()?;
    } else {
        warn!("Could not confirm sandbox exit, keeping the running marker");
    }
    Ok(status)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Process {
    pid: u32,
    parent: u32,
    group: u32,
    session: u32,
}

impl Process {
    fn read(pid: u32) -> Option<Self> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // comm may contain arbitrary bytes, spaces and closing parentheses.
        let tail = &stat[stat.iter().rposition(|&c| c == b')')? + 1..];
        let mut fields = std::str::from_utf8(tail).ok()?.split_ascii_whitespace();
        fields.next()?; // state
        Some(Self {
            pid,
            parent: fields.next()?.parse().ok()?,
            group: fields.next()?.parse().ok()?,
            session: fields.next()?.parse().ok()?,
        })
    }

    fn pin(self) -> Option<OwnedFd> {
        let fd = pidfd_open(Pid::from_raw(self.pid as i32)?, PidfdFlags::empty()).ok()?;
        (Self::read(self.pid)? == self).then_some(fd)
    }
}

// Read proc stat even on kernels built without CONFIG_PROC_CHILDREN.
// Bubblewrap's --new-session init is the only session leader directly below
// our unreaped monitor. The app and foreground commands share a private group.
fn interrupt(monitor: u32, pinned: &mut Option<[OwnedFd; 2]>, deadline: Instant) -> bool {
    let Some(processes) = processes(deadline) else {
        return false;
    };
    let Some(init) = processes
        .iter()
        .find(|p| p.parent == monitor && p.session == p.pid)
    else {
        return false;
    };
    let mut apps = processes
        .iter()
        .filter(|p| p.parent == init.pid && p.session == init.pid);
    let (Some(app), None) = (apps.next(), apps.next()) else {
        return false;
    };
    // Pin members first and revalidate back to the monitor last. A stale
    // snapshot must never authorize a numeric kill or a host group signal.
    let commands: Vec<_> = processes
        .iter()
        .filter(|p| {
            p.session == init.pid && p.group == app.group && p.pid != init.pid && p.pid != app.pid
        })
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|p| p.pin())
        .collect();
    let Some(app) = app.pin() else { return false };
    let Some(init) = init.pin() else { return false };
    let delivered = pidfd_send_signal(&app, Signal::INT).is_ok();
    for command in commands {
        let _ = pidfd_send_signal(command, Signal::INT);
    }
    *pinned = Some([init, app]);
    delivered
}

fn processes(deadline: Instant) -> Option<Vec<Process>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            entries.extend(Process::read(pid));
        }
    }
    Some(entries)
}

// Pidfds stay readable after exit. Stop polling completed descriptors to
// avoid spinning while the other process is still shutting down.
fn exited(pair: &[OwnedFd; 2], deadline: Instant) -> bool {
    use nix::libc;
    let mut fds = pair.each_ref().map(|fd| libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        // SAFETY: both descriptors remain open and fds is a writable array.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            && Instant::now() < deadline
        {
            continue;
        }
        if ready <= 0 {
            return false;
        }
        for fd in &mut fds {
            if fd.revents & libc::POLLIN != 0 {
                fd.fd = -1;
            } else if fd.revents != 0 {
                return false;
            }
        }
        if fds.iter().all(|fd| fd.fd < 0) {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn killed_monitor_without_pinned_payload_keeps_blocker() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cache = super::super::runtime::Runtime::open(root.path(), "test")?;
        let status = run(&cache.lease, || {
            Ok(std::process::Command::new("/bin/sh")
                .args(["-c", "kill -KILL $$"])
                .spawn()?)
        })?;
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
        assert!(std::fs::read_dir(&cache.store)?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".mise-running-")
        }));
        Ok(())
    }

    #[test]
    fn stale_process_group_cannot_authorize_delivery() {
        let mut process = Process::read(std::process::id()).unwrap();
        assert!(process.pin().is_some());
        process.group = 0;
        assert!(process.pin().is_none());
    }

    #[test]
    fn wait_for_both_exits_with_one_deadline() -> Result<()> {
        use std::process::{Command, Stdio};
        let spawn = || {
            Command::new("/bin/sh")
                .args(["-c", "read -r line"])
                .stdin(Stdio::piped())
                .spawn()
        };
        let mut init = spawn()?;
        let mut app = spawn()?;
        let pin = |child: &Child| {
            pidfd_open(
                Pid::from_raw(child.id() as i32).unwrap(),
                PidfdFlags::empty(),
            )
        };
        let pair = [pin(&init)?, pin(&app)?];
        init.kill()?;
        init.wait()?;
        assert!(!exited(&pair, Instant::now()));
        let release = app.stdin.take().unwrap();
        let delayed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            drop(release);
        });
        let done = exited(&pair, Instant::now() + Duration::from_millis(800));
        delayed.join().unwrap();
        app.wait()?;
        assert!(done);
        assert!(exited(&pair, Instant::now()));
        Ok(())
    }
}
