//! The process behind an operation marker.
//!
//! A marker records the process that holds the history operation lock. A
//! waiter uses that identity to tell a live owner from a crashed one, and to
//! recognize its own process tree: waiting on itself can never end.

#[cfg(not(target_os = "linux"))]
use std::process::Command;

use crate::history::store::OperationMarker;

/// Who owns the operation a marker records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Owner {
    /// The waiter itself, or a process it descends from. That process is
    /// blocked on this one, so waiting can never end.
    SelfTree,
    /// No live process has the recorded pid and start time.
    Dead,
    /// A live process outside this process tree wrote the marker.
    Live,
}

/// Classifies the marker's recorded owner. A marker written before markers
/// carried a pid is [`Owner::Dead`]: it cannot prove a live owner, and the
/// caller only clears it while holding the operation lock.
pub fn classify(marker: &OperationMarker) -> Owner {
    let Some(pid) = marker.pid else {
        return Owner::Dead;
    };
    if !alive(pid, marker.process_start.as_deref()) {
        return Owner::Dead;
    }
    if pid == std::process::id() || ancestors().contains(&pid) {
        return Owner::SelfTree;
    }
    Owner::Live
}

/// Whether `pid` is still the process that wrote `start`, so a recycled pid
/// whose new process began at another time does not read as the owner.
pub fn alive(pid: u32, start: Option<&str>) -> bool {
    match (start_of(pid), start) {
        (Some(now), Some(then)) => now == then,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The start marker of this process, for the record this process writes.
pub fn current_start() -> Option<String> {
    start_of(std::process::id())
}

/// A process identity that survives pid reuse: its start time, in a form
/// comparable only with [`start_of`] on the same boot.
pub fn start_of(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        linux_field(pid, 19).map(|ticks| format!("linux:{ticks}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        ps(pid, "lstart").map(|text| format!("ps:{text}"))
    }
}

/// This process's parent chain, nearest first.
pub fn ancestors() -> Vec<u32> {
    let mut chain = Vec::new();
    let mut pid = std::process::id();
    while let Some(parent) = parent_of(pid) {
        if parent == 0 || parent == pid || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        pid = parent;
    }
    chain
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    linux_field(pid, 1)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn parent_of(pid: u32) -> Option<u32> {
    ps(pid, "ppid")?.parse().ok()
}

/// A field of `/proc/<pid>/stat` counted from the state field (3), so the
/// parent pid is 1 and the start time is 19. The command name may contain
/// spaces and parentheses, so fields start after the last `)`.
#[cfg(target_os = "linux")]
fn linux_field(pid: u32, index: usize) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    rest.split_whitespace().nth(index).map(str::to_owned)
}

#[cfg(not(target_os = "linux"))]
fn ps(pid: u32, field: &str) -> Option<String> {
    let key = format!("{field}=");
    let name = pid.to_string();
    let output = Command::new("ps")
        .args(["-o", &key, "-p", &name])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::store::OperationKind;

    fn marker(pid: Option<u32>, start: Option<String>) -> OperationMarker {
        OperationMarker {
            uuid: "01a23e19-0000-7000-8000-000000000000".into(),
            kind: OperationKind::Bootstrap,
            started_at: "2026-01-01T00:00:00Z".into(),
            command: "dot apply --yes".into(),
            pid,
            process_start: start,
        }
    }

    #[test]
    fn this_process_is_its_own_tree() {
        let marker = marker(Some(std::process::id()), current_start());
        assert_eq!(classify(&marker), Owner::SelfTree);
    }

    #[test]
    fn a_pid_that_cannot_exist_is_dead() {
        // Above Linux's default pid_max and macOS's maximum pid.
        let marker = marker(Some(4_194_304), Some("linux:0".into()));
        assert_eq!(classify(&marker), Owner::Dead);
    }

    #[test]
    fn a_reused_pid_does_not_read_as_the_owner() {
        let pid = std::process::id();
        let wrong = current_start().map(|start| format!("{start}-other"));
        assert!(!alive(pid, wrong.as_deref()));
    }

    #[test]
    fn a_marker_without_an_owner_is_dead() {
        assert_eq!(classify(&marker(None, None)), Owner::Dead);
    }
}
