//! The history half of `mise dot status`: what is tracked,
//! the latest checkpoint, unfinished operations, and whether edits are
//! being saved automatically.

use eyre::Result;
use serde::Serialize;

use super::history::local_time;

#[derive(Serialize)]
pub(crate) struct HistoryReport {
    pub enabled: bool,
    pub tracked_entries: usize,
    pub tracked_files: u64,
    /// Entries kept in this machine's local-only history instead.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub local_entries: usize,
    /// Files under a tracked entry that every save leaves out, with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<crate::system::history::store::PathReason>,
    /// Nested repositories under a tracked entry, saved as a commit pointer
    /// without their files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested: Vec<crate::system::history::store::PathReason>,
    pub checkpoints: usize,
    pub latest: Option<LatestReport>,
    /// Tracked paths edited since the latest checkpoint; `None` when they
    /// could not be determined.
    pub unsaved: Option<Vec<String>>,
    /// Tracked entries another machine saved while they were not selected
    /// here: saves leave them alone until a pull applies them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_applied: Vec<String>,
    pub pending_operations: usize,
    /// Why saves are refused after `~` moved, until `mise dot save --rehome`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_move: Option<String>,
    pub watcher: super::capture_health::Watcher,
    pub unavailable: Option<String>,
    /// What the watcher last persisted, if anything.
    pub health: Option<crate::system::history::health::Health>,
    /// The setup repository, when one is connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncReport>,
    /// The bare Git repository holding the local checkpoints, which is the
    /// one to push when the origin's history is unrelated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_repo: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct SyncReport {
    pub origin: String,
    pub branch: String,
    pub mode: String,
    pub last_publish: Option<String>,
    /// Why the latest sync did not publish; a skip is not an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_skipped: Option<crate::system::history::sync::publish_skip_reason::PublishSkip>,
    pub last_fetch: Option<String>,
    pub last_apply: Option<String>,
    pub pending_applications: Vec<String>,
    pub conflicts: Vec<(String, String)>,
    pub declarations_changed: bool,
    pub last_error: Option<String>,
    /// When the current run of failed syncs began, and how many so far.
    pub failing_since: Option<String>,
    pub consecutive_failures: u32,
    pub application_failure: Option<String>,
    pub validation_error: Option<String>,
    /// Paths sync neither applies nor removes, with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<(String, String)>,
    /// Whether sync-conflict notifications can reach the user.
    pub notifications: String,
}

pub(crate) fn sync_report(
    store: &crate::system::history::checkpoint::Store,
) -> Result<Option<SyncReport>> {
    use crate::system::history::sync::{SyncMode, apply, run};
    let Some(origin) = crate::system::history::config::origin()?
        .map(|(_, origin)| origin)
        .or_else(|| run::origin().ok())
    else {
        return Ok(None);
    };
    let status = run::read_status(store.state_dir())?;
    let roots = crate::system::history::sync::layout::Roots::current();
    Ok(Some(SyncReport {
        origin: origin.url,
        branch: origin.branch,
        mode: SyncMode::current()?.as_str().to_string(),
        last_publish: status.last_publish.clone(),
        publish_skipped: status.publish_skipped.clone(),
        last_fetch: status.last_fetch.clone(),
        last_apply: status.last_apply.clone(),
        pending_applications: status
            .pending_applications
            .iter()
            .filter_map(|pending| {
                roots
                    .locate(&pending.branch_path)
                    .path()
                    .map(crate::file::display_path)
            })
            .chain(
                status
                    .pending_repository
                    .then(|| "repository enrollment or inactive files".to_string()),
            )
            .collect(),
        conflicts: apply::describe_conflicts(&status.conflicts),
        declarations_changed: status.declarations_changed,
        last_error: status.last_error.clone(),
        failing_since: status.failing_since.clone(),
        consecutive_failures: status.consecutive_failures,
        application_failure: status.application_failure.clone(),
        validation_error: status.validation_error.clone(),
        skipped: status
            .skipped
            .iter()
            .filter_map(|skipped| {
                roots
                    .locate(&skipped.branch_path)
                    .path()
                    .map(|path| (crate::file::display_path(path), skipped.reason.clone()))
            })
            .collect(),
        notifications: crate::system::history::notify::summary(),
    }))
}

#[derive(Serialize)]
pub(crate) struct LatestReport {
    pub id: u64,
    pub created_at: String,
    pub trigger: String,
    pub description: String,
}

pub(crate) async fn report() -> Result<HistoryReport> {
    let settings = crate::config::Settings::get();
    let enabled = settings.history.enabled;
    if !enabled {
        return Ok(HistoryReport {
            enabled: false,
            tracked_entries: 0,
            tracked_files: 0,
            local_entries: 0,
            omitted: vec![],
            nested: vec![],
            checkpoints: 0,
            latest: None,
            unsaved: None,
            not_applied: vec![],
            pending_operations: 0,
            home_move: None,
            watcher: super::capture_health::Watcher::NotDeclared,
            unavailable: None,
            health: None,
            sync: None,
            history_repo: None,
        });
    }
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< d1835f40762b2e46baf6f4d110b1e2e55a88ae05
    let (store, tracked) = super::history::open_store().await?;
||||||| bd520bc1e
    let (store, tracked, entries) = super::history::open().await?;
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
    let (store, tracked) = super::history::open_store().await?;
||||||||| bd520bc1e
    let (store, tracked, entries) = super::history::open().await?;
=========
=======
>>>>>>> origin/local/assembly-api-repair
    let store = crate::system::history::checkpoint::Store::open()?;
    let tracked = crate::system::history::tracked::TrackedSet::effective().await?;
    let summary = crate::system::history::store::status_summary_in(store.state_dir())?;
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/perf/bounded-dot-status
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
    let walk = tracked.walk()?;
    walk.report_warnings();
    let tracked_files = walk.roots.iter().map(|root| root.files.len() as u64).sum();
    // an operation still running, or one that crashed: its record is in
    // the index only once it is closed
    let pending_operations =
        crate::system::history::store::peek_pending_in(store.state_dir())?.len();
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< d1835f40762b2e46baf6f4d110b1e2e55a88ae05
    let latest = store.latest()?.map(|entry| LatestReport {
        id: entry.id,
        created_at: entry.checkpoint.created_at.clone(),
        trigger: entry.checkpoint.trigger.as_str().to_string(),
        description: entry.checkpoint.description.clone(),
    });
||||||| bd520bc1e
    let latest = entries.last().map(|entry| LatestReport {
        id: entry.id,
        created_at: entry.checkpoint.created_at.clone(),
        trigger: entry.checkpoint.trigger.as_str().to_string(),
        description: entry.checkpoint.description.clone(),
    });
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
    let latest = store.latest()?.map(|entry| LatestReport {
        id: entry.id,
        created_at: entry.checkpoint.created_at.clone(),
        trigger: entry.checkpoint.trigger.as_str().to_string(),
        description: entry.checkpoint.description.clone(),
    });
||||||||| bd520bc1e
    let latest = entries.last().map(|entry| LatestReport {
        id: entry.id,
        created_at: entry.checkpoint.created_at.clone(),
        trigger: entry.checkpoint.trigger.as_str().to_string(),
        description: entry.checkpoint.description.clone(),
    });
=========
=======
>>>>>>> origin/local/assembly-api-repair
    let latest = summary
        .latest
        .as_ref()
        .map(|(id, checkpoint)| LatestReport {
            id: *id,
            created_at: checkpoint.created_at.clone(),
            trigger: checkpoint.trigger.as_str().to_string(),
            description: checkpoint.description.clone(),
        });
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/perf/bounded-dot-status
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
    // edits nothing has saved yet, which a stopped watcher or a manual-save
    // entry leaves behind; worked out like `mise dot history diff`
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< d1835f40762b2e46baf6f4d110b1e2e55a88ae05
    let snapshot_entry = store.latest_with_snapshot()?;
    let snapshot = snapshot_entry
        .as_ref()
        .and_then(|entry| entry.checkpoint.tree.snapshot.as_deref());
||||||| bd520bc1e
    let snapshot = entries
        .iter()
        .rev()
        .find_map(|entry| entry.checkpoint.tree.snapshot.as_deref());
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
    let snapshot_entry = store.latest_with_snapshot()?;
    let snapshot = snapshot_entry
        .as_ref()
        .and_then(|entry| entry.checkpoint.tree.snapshot.as_deref());
||||||||| bd520bc1e
    let snapshot = entries
        .iter()
        .rev()
        .find_map(|entry| entry.checkpoint.tree.snapshot.as_deref());
=========
=======
>>>>>>> origin/local/assembly-api-repair
    let snapshot = summary.snapshot.as_deref();
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/perf/bounded-dot-status
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
    let not_applied = match (store.repo(), snapshot) {
        (Some(repo), Some(snapshot)) => {
            match crate::system::history::held::unheld_entries(repo, snapshot, &walk) {
                Ok(entries) => entries.into_iter().map(|(_, display)| display).collect(),
                Err(err) => {
                    debug!("history: could not compare the working tree: {err:#}");
                    vec![]
                }
            }
        }
        _ => vec![],
    };
    let unsaved = match (store.repo(), snapshot) {
        (Some(repo), Some(snapshot)) => {
            match crate::system::history::replay::unsaved_paths(repo, &tracked, &walk, snapshot) {
                Ok(unsaved) => unsaved,
                Err(err) => {
                    debug!("history: could not compare the working tree: {err:#}");
                    None
                }
            }
        }
        _ => None,
    };
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
    let health = permission_health(store.state_dir(), &walk);
||||||||| abb46aeb8
=========
=======
>>>>>>> origin/local/assembly-api-repair
    let home_move = match store.repo() {
        Some(repo) => {
            let published = |uuid: &str| summary.contains(uuid);
            crate::system::history::home_root::pending_move(repo, &published, &walk)?
        }
        None => None,
    };
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
||||||| 834d2f640
=======
    let health = permission_health(store.state_dir(), &walk);
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
    let health = permission_health(store.state_dir(), &walk);
>>>>>>> origin/local/assembly-api-repair
    Ok(HistoryReport {
        enabled,
        tracked_entries: tracked.entries.len(),
        tracked_files,
        local_entries: tracked.local.len(),
        omitted: walk.omitted,
        nested: walk.nested,
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< d1835f40762b2e46baf6f4d110b1e2e55a88ae05
        checkpoints: store.checkpoint_count()?,
||||||| bd520bc1e
        checkpoints: entries.len(),
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
        checkpoints: store.checkpoint_count()?,
||||||||| bd520bc1e
        checkpoints: entries.len(),
=========
=======
>>>>>>> origin/local/assembly-api-repair
        checkpoints: summary.checkpoint_count(),
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/perf/bounded-dot-status
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
        latest,
        unsaved,
        not_applied,
        pending_operations,
        home_move,
        watcher: super::capture_health::watcher().await?,
        unavailable: store.unavailable().map(str::to_string),
        health,
        sync: sync_report(&store)?,
        history_repo: store.repo().map(|_| {
            crate::file::display_path(crate::system::history::shadow::HistoryRepo::path_in(
                store.state_dir(),
            ))
        }),
    })
}

/// The stored health with this run's permission denials in place of the
/// previous ones. A regular file whose metadata is readable but whose open
/// is refused is included; a symlink is never opened. Text and `--json`
/// both read this value. A second denied path is kept even when its name
/// starts with another denied path.
fn permission_health(
    state_dir: &std::path::Path,
    walk: &crate::system::history::tracked::Walk,
) -> Option<crate::system::history::health::Health> {
    use crate::system::history::health::{self, permission_denial, permission_report};
    let stored = health::read(state_dir);
    let mut lines: Vec<String> = walk
        .permission_denied
        .iter()
        .map(|denial| permission_report(&denial.path, &denial.reason))
        .collect();
    let named = |lines: &[String], path: &str| {
        lines
            .iter()
            .any(|line| health::permission_report_path(line) == Some(path))
    };
    for path in walk.files.keys() {
        if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let display = crate::file::display_path(path);
        if named(&lines, &display) {
            continue;
        }
        if let Err(error) = std::fs::File::open(path)
            && health::is_permission_denied(&error)
        {
            lines.push(permission_denial(&display, &error));
        }
    }
    if stored.is_none() && lines.is_empty() {
        return None;
    }
    let mut health = stored.unwrap_or_default();
    health::replace_permission_denials(&mut health.watcher.degraded, &lines);
    Some(health)
}

fn plural(count: impl Into<u64>, noun: &str) -> String {
    let count = count.into();
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

fn push_step(next: &mut Vec<String>, step: &str) {
    if !next.iter().any(|existing| existing == step) {
        next.push(step.to_string());
    }
}

const OK: &str = "✓";
const WARN: &str = "⚠";
const BAD: &str = "✗";

/// Prints the history half of `mise dot status` as sections, each led by its
/// state, ending with the commands that would clear what needs attention.
pub(crate) fn print(report: &HistoryReport) -> Result<()> {
    if !report.enabled {
        miseprintln!("History: disabled (history.enabled = false).");
        return Ok(());
    }
    let mut next: Vec<String> = vec![];
    print_tracking(report, &mut next)?;
    if let Some(sync) = &report.sync {
        print_repository(sync, report.history_repo.as_deref(), &mut next)?;
        print_conflicts(sync, &mut next)?;
    } else {
        miseprintln!();
        miseprintln!("Repository");
        miseprintln!("  none (`mise dot origin set <url>` synchronizes committed history).");
        if let Some(path) = &report.history_repo {
            miseprintln!("  Local history: {path}");
        }
    }
    print_capture(report, &mut next)?;
    if let Some(sync) = &report.sync
        && sync.declarations_changed
    {
        miseprintln!();
        miseprintln!("Bootstrap {WARN}");
        miseprintln!("  declarations changed: run `mise bootstrap` (dry-run available)");
        push_step(&mut next, "mise bootstrap");
    }
    if !next.is_empty() {
        miseprintln!();
        miseprintln!("Next steps");
        for step in &next {
            miseprintln!("  → {step}");
        }
    }
    Ok(())
}

fn print_tracking(report: &HistoryReport, next: &mut Vec<String>) -> Result<()> {
    miseprintln!();
    miseprintln!("Tracking");
    if let Some(reason) = &report.unavailable {
        miseprintln!("  {BAD} capture is unavailable: {reason}");
    }
    if let Some(refusal) = &report.home_move {
        miseprintln!("  {BAD} saves are refused: {refusal}");
        push_step(next, "mise dot save --rehome");
    }
    let omitted = report.omitted.len();
    miseprintln!(
        "  {OK} {} · {}{}",
        if report.tracked_entries == 1 {
            "1 entry".to_string()
        } else {
            format!("{} entries", report.tracked_entries)
        },
        plural(report.tracked_files, "file"),
        if omitted > 0 {
            format!(" · {omitted} omitted")
        } else {
            String::new()
        }
    );
    if report.local_entries > 0 {
        miseprintln!(
            "  local-only: {} entries kept on this machine (`mise dot --local status`)",
            report.local_entries
        );
    }
    match &report.latest {
        Some(latest) => miseprintln!(
            "  {OK} {} · latest {} ({}, {}): {}",
            plural(report.checkpoints as u64, "checkpoint"),
            latest.id,
            latest.trigger,
            local_time(&latest.created_at),
            latest.description
        ),
        None => {
            miseprintln!("  {WARN} no checkpoint recorded yet");
            if report.tracked_entries > 0 {
                push_step(next, "mise dot save");
            }
        }
    }
    if let Some(unsaved) = report
        .unsaved
        .as_ref()
        .filter(|unsaved| !unsaved.is_empty())
    {
        const SHOWN: usize = 5;
        let mut listed = unsaved.iter().take(SHOWN).cloned().collect::<Vec<_>>();
        if unsaved.len() > SHOWN {
            listed.push(format!("and {} more", unsaved.len() - SHOWN));
        }
        miseprintln!(
            "  {WARN} unsaved changes: {} path(s) since the latest checkpoint ({}); `mise dot history diff` shows them",
            unsaved.len(),
            listed.join(", ")
        );
        push_step(next, "mise dot save");
    }
    if !report.not_applied.is_empty() {
        miseprintln!(
            "  {WARN} not applied here: {} (saved by another machine while not selected here); saves resume after a pull applies them",
            report.not_applied.join(", ")
        );
        push_step(next, "mise dot pull");
    }
    if omitted > 0 || !report.nested.is_empty() {
        miseprintln!(
            "  {}.",
            crate::system::history::tracked::omission_summary(&report.omitted, &report.nested)
        );
    }
    if report.pending_operations > 0 {
        miseprintln!(
            "  {WARN} {} operation(s) did not finish; `mise dot history --pending` lists them",
            report.pending_operations
        );
        push_step(next, "mise dot recover");
    }
    Ok(())
}

fn print_repository(
    sync: &SyncReport,
    history_repo: Option<&str>,
    next: &mut Vec<String>,
) -> Result<()> {
    let when = |at: &Option<String>| {
        at.as_deref()
            .map(local_time)
            .unwrap_or_else(|| "never".into())
    };
    miseprintln!();
    miseprintln!("Repository");
    miseprintln!("  {}", sync.origin);
    miseprintln!("  Branch: {} · Mode: {}", sync.branch, sync.mode);
    if let Some(path) = history_repo {
        miseprintln!("  Local history: {path}");
    }
    miseprintln!("  ↑ Last published: {}", when(&sync.last_publish));
    miseprintln!("  ↓ Last fetched: {}", when(&sync.last_fetch));
    miseprintln!("  ↓ Last pulled: {}", when(&sync.last_apply));
    miseprintln!("  notifications: {}", sync.notifications);
    if !sync.pending_applications.is_empty() {
        miseprintln!(
            "  {WARN} {} incoming change(s) pending ({})",
            sync.pending_applications.len(),
            sync.pending_applications.join(", ")
        );
        push_step(next, "mise dot pull");
    }
    if let Some(skip) = &sync.publish_skipped {
        miseprintln!("  {WARN} {}", skip.sentence());
    }
    if let Some(error) = &sync.last_error {
        match &sync.failing_since {
            Some(since) => miseprintln!(
                "  {BAD} last error: {error} (failing since {}, {} attempt(s))",
                local_time(since),
                sync.consecutive_failures
            ),
            None => miseprintln!("  {BAD} last error: {error}"),
        }
    }
    if let Some(error) = &sync.application_failure {
        miseprintln!("  {BAD} sync paused: {error}");
    }
    if let Some(error) = &sync.validation_error {
        miseprintln!("  {BAD} incoming setup is invalid: {error}");
    }
    for (path, reason) in &sync.skipped {
        miseprintln!("  not shared: {path} ({reason})");
    }
    Ok(())
}

fn print_conflicts(sync: &SyncReport, next: &mut Vec<String>) -> Result<()> {
    if sync.conflicts.is_empty() {
        return Ok(());
    }
    miseprintln!();
    miseprintln!("Conflicts ({}) {BAD}", sync.conflicts.len());
    for (path, reason) in &sync.conflicts {
        let advice = crate::system::history::sync::apply::resolution_advice(path, reason);
        miseprintln!("  {BAD} {path}");
        miseprintln!("    {reason}");
        miseprintln!("    {advice}");
    }
    miseprintln!("  Sharing is paused for the entire setup; local history continues.");
    miseprintln!(
        "  Once every conflict is decided, a pull applies all incoming changes, not only the paths you named; add `--dry-run` to preview them."
    );
    next.insert(
        0,
        format!(
            "Resolve {} conflict(s) as described under Conflicts",
            sync.conflicts.len()
        ),
    );
    Ok(())
}

fn print_capture(report: &HistoryReport, next: &mut Vec<String>) -> Result<()> {
    use super::capture_health::Watcher;
    let failing = report
        .health
        .as_ref()
        .is_some_and(|health| health.failing_capture().is_some());
    miseprintln!();
    if failing && report.watcher == Watcher::Running {
        miseprintln!("Automatic capture {BAD}");
        miseprintln!(
            "  {}, but failing (edits are not being saved until a capture succeeds).",
            report.watcher.as_str()
        );
    } else if report.watcher == Watcher::Running {
        miseprintln!("Automatic capture {OK}");
        miseprintln!(
            "  {} ({}).",
            report.watcher.as_str(),
            super::capture_health::advice(report.watcher)
        );
    } else if report.watcher == Watcher::NotDeclared {
        // saving by hand is a supported workflow, not a fault: no mark and
        // no next step
        miseprintln!("Automatic capture");
        miseprintln!(
            "  manual: {}.",
            super::capture_health::advice(report.watcher)
        );
    } else {
        miseprintln!("Automatic capture {WARN}");
        miseprintln!(
            "  {} ({}).",
            report.watcher.as_str(),
            super::capture_health::advice(report.watcher)
        );
        next.push("mise bootstrap services apply".to_string());
    }
    if let Some(health) = &report.health {
        use crate::system::history::health::age_secs;
        use crate::system::history::watch::runtime::humantime;
        let age = age_secs(health)
            .map(|secs| format!("{} ago", humantime(std::time::Duration::from_secs(secs))))
            .unwrap_or_else(|| "at an unknown time".into());
        let w = &health.watcher;
        miseprintln!(
            "  watcher health (updated {age}): last capture {}, last reconcile {}{}",
            w.last_capture
                .as_deref()
                .map(local_time)
                .unwrap_or_else(|| "never".into()),
            w.last_reconcile
                .as_deref()
                .map(local_time)
                .unwrap_or_else(|| "never".into()),
            if report.watcher == Watcher::Running {
                ""
            } else {
                "; the watcher is not running now, so this is what it last reported"
            }
        );
        let running = report.watcher == Watcher::Running;
        // a running watcher starts from its predecessor's record: an error
        // dated before this run is not its failure
        let error = if running {
            health.failing_capture()
        } else {
            w.last_error.as_deref()
        };
        if let Some(error) = error {
            miseprintln!(
                "  last capture failure: {error} ({} consecutive; at {}). Edits since then are not protected.",
                w.consecutive_failures,
                w.last_error_at
                    .as_deref()
                    .map(local_time)
                    .unwrap_or_else(|| "unknown".into())
            );
            if running && crate::system::history::health::is_stale_watcher_schema_error(error) {
                miseprintln!(
                    "  outdated: {}.",
                    crate::system::history::health::STALE_WATCHER_SCHEMA_ADVICE
                );
            }
        }
        if running && w.executable_gone {
            miseprintln!(
                "  outdated: {}.",
                crate::system::history::health::EXECUTABLE_GONE_ADVICE
            );
        }
        for degraded in &w.degraded {
            miseprintln!("  degraded: {degraded}");
        }
        for throttled in &health.throttled {
            miseprintln!(
                "  throttled: {} changes constantly; saved every {} ({} unsaved change(s), last saved {}). Not a failure: `mise dot exclude '{}'` if it is a log, cache, or database, or track it with --no-autosave and save explicitly.",
                throttled.path,
                humantime(std::time::Duration::from_secs(throttled.interval_secs)),
                throttled.pending_changes,
                throttled
                    .last_saved
                    .as_deref()
                    .map(local_time)
                    .unwrap_or_else(|| "never".into()),
                throttled.path
            );
        }
    }
    Ok(())
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Restore(std::path::PathBuf, u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    fn walk_of(path: &std::path::Path) -> crate::system::history::tracked::Walk {
        let policy =
            crate::system::files::FilePolicy::for_mode(crate::system::files::FileMode::Track);
        let entry =
            crate::system::history::tracked::TrackedEntry::new(path.to_path_buf(), "track", policy);
        let mut walk = crate::system::history::tracked::Walk::default();
        walk.files.insert(path.to_path_buf(), (0, entry.policy));
        walk.entries.push(entry);
        walk
    }

    #[test]
    fn status_names_an_unreadable_file_and_clears_it_once_readable() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        // portable-home-ok: history maps paths under the real home
        let live = tempfile::tempdir_in(*crate::dirs::HOME).unwrap();
        let file = live.path().join("notes.toml");
        let prefixed = live.path().join("notes.toml-other");
        std::fs::write(&file, "saved").unwrap();
        std::fs::write(&prefixed, "other").unwrap();
        let mode = std::fs::symlink_metadata(&file)
            .unwrap()
            .permissions()
            .mode();
        let other_mode = std::fs::symlink_metadata(&prefixed)
            .unwrap()
            .permissions()
            .mode();
        let restore = Restore(file.clone(), mode);
        let restore_other = Restore(prefixed.clone(), other_mode);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&prefixed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut walk = walk_of(&file);
        walk.files.insert(
            prefixed.clone(),
            (
                0,
                crate::system::files::FilePolicy::for_mode(crate::system::files::FileMode::Track),
            ),
        );
        let health = permission_health(state.path(), &walk).unwrap();
        let named = |path: &std::path::Path| {
            health.watcher.degraded.iter().find(|line| {
                crate::system::history::health::permission_report_path(line)
                    == Some(crate::file::display_path(path).as_str())
            })
        };
        let file_line = named(&file).expect("the denied file is missing");
        let other_line = named(&prefixed).expect("a prefix-named denial was hidden");
        assert!(file_line.contains("Privacy & Security"), "{file_line}");
        assert!(other_line.contains("Privacy & Security"), "{other_line}");
        let report = HistoryReport {
            enabled: true,
            tracked_entries: 1,
            tracked_files: 2,
            local_entries: 0,
            omitted: vec![],
            nested: vec![],
            checkpoints: 0,
            latest: None,
            unsaved: None,
            not_applied: vec![],
            pending_operations: 0,
            watcher: super::super::capture_health::Watcher::NotDeclared,
            unavailable: None,
            health: Some(health.clone()),
            sync: None,
            history_repo: None,
        };
        let json = serde_json::to_value(&report).unwrap();
        let degraded = json["health"]["watcher"]["degraded"].as_array().unwrap();
        assert!(degraded.iter().any(|line| line == file_line));
        assert!(degraded.iter().any(|line| line == other_line));
        drop(restore);
        drop(restore_other);
        assert!(
            permission_health(state.path(), &walk_of(&file)).is_none(),
            "a readable tree with no stored health invented a watcher report"
        );
    }

    #[test]
    fn status_names_an_unreadable_directory_without_opening_a_symlink() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        // portable-home-ok: history maps paths under the real home
        let live = tempfile::tempdir_in(*crate::dirs::HOME).unwrap();
        let dir = live.path().join("folder");
        std::fs::create_dir(&dir).unwrap();
        let child = dir.join("settings.toml");
        std::fs::write(&child, "saved").unwrap();
        let link = live.path().join("link.toml");
        std::os::unix::fs::symlink(&child, &link).unwrap();
        let mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode();
        let restore = Restore(dir.clone(), mode);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut walk = walk_of(&child);
        walk.permission_denied
            .push(crate::system::history::store::PathReason {
                path: crate::file::display_path(&dir),
                reason: "Operation not permitted".into(),
            });
        walk.files.insert(
            link.clone(),
            (
                0,
                crate::system::files::FilePolicy::for_mode(crate::system::files::FileMode::Track),
            ),
        );
        let health = permission_health(state.path(), &walk).unwrap();
        assert!(
            health.watcher.degraded.iter().any(|line| {
                crate::system::history::health::permission_report_path(line)
                    == Some(crate::file::display_path(&dir).as_str())
                    && line.contains("Operation not permitted")
                    && line.contains("Privacy & Security")
            }),
            "{health:?}"
        );
        assert!(
            health.watcher.degraded.iter().all(|line| {
                crate::system::history::health::permission_report_path(line)
                    != Some(crate::file::display_path(&link).as_str())
            }),
            "a symlink was opened: {health:?}"
        );
        drop(restore);
    }
}
