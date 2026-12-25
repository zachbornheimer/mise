//! Configuration history: automatic checkpoints of tracked files, the
//! operations that change them, and the recovery they make possible.
//!
//! - [`store`] — the on-disk layout, the checkpoint record, and the index.
//! - [`shadow`] — the bare repository mise owns.
//! - [`tracked`] — what a capture covers and under which policies.
//! - [`checkpoint`] — the one entry point every capture goes through.
//! - [`scope`] — the operation a mutating command records into.
//! - [`journal`] — the write-ahead journal of what an operation changed.

pub mod checkpoint;
pub mod config;
pub(crate) mod convert;
pub(crate) mod describe_command;
pub(crate) mod enrollment;
pub mod health;
pub mod held;
pub mod home_root;
pub mod journal;
pub mod local;
pub mod manifest;
pub mod notices;
pub mod notify;
pub mod purge;
pub(crate) mod recovery;
pub mod replay;
pub mod scope;
pub mod select;
pub mod shadow;
pub mod store;
pub mod sync;
pub mod tracked;
pub mod watch;

pub use scope::OperationScope;

use std::path::Path;

use eyre::Result;

use checkpoint::Store;
use store::Entry;
use tracked::TrackedSet;

/// Opens the store and lists its checkpoints, oldest first. Reading never
/// changes the store: an operation that died is closed by the next one
/// that takes the operation lock (a save, a bootstrap, the watcher).
pub async fn open() -> Result<(Store, TrackedSet, Vec<Entry>)> {
    let (store, tracked) = open_store().await?;
    let entries = store.list()?;
    Ok((store, tracked, entries))
}

/// [`open`] without listing the checkpoints. Listing reads one record per
/// checkpoint, so it costs more as the history grows; a command that needs
/// none of them, or only the newest ([`Store::latest`]), opens this way.
pub async fn open_store() -> Result<(Store, TrackedSet)> {
    let store = Store::open()?;
    let tracked = TrackedSet::effective().await?;
    Ok((store, tracked))
}

/// Resolves a checkpoint reference. With a path scope, `latest[~N]` counts
/// only the checkpoints where that path changed.
pub fn resolve(spec: &str, entries: &[Entry], path: Option<&str>) -> Result<Entry> {
    let scoped: Vec<Entry> = match path {
        Some(path) => entries
            .iter()
            .filter(|entry| entry.checkpoint.changes.touches(path))
            .cloned()
            .collect(),
        None => entries.to_vec(),
    };
    let id = if spec.starts_with("latest") {
        store::resolve_ref(spec, &scoped)?
    } else {
        store::resolve_ref(spec, entries)?
    };
    entries
        .iter()
        .find(|entry| entry.id == id)
        .cloned()
        .ok_or_else(|| eyre::eyre!("no history checkpoint {id}"))
}

pub fn short(oid: &str) -> String {
    oid.chars().take(7).collect()
}

/// Reads cached checkpoint records newest first, one at a time.
///
/// Missing cached records are skipped with the warning a full listing gives,
/// and `visit` returns `false` to stop before the next record is read.
fn newest_records_in(state_dir: &Path, mut visit: impl FnMut(Entry) -> bool) -> Result<()> {
    let index = store::load_index_in(state_dir)?;
    for line in index.entries.iter().rev() {
        let Some(checkpoint) = store::read_meta_cache_in(state_dir, &line.uuid)? else {
            warn!(
                "history: checkpoint {} ({}) has no cached record; run any history command with a usable git to rebuild the index",
                line.id, line.uuid
            );
            continue;
        };
        let entry = Entry {
            id: line.id,
            commit: line.commit.clone(),
            checkpoint,
        };
        if !visit(entry) {
            break;
        }
    }
    Ok(())
}

/// Lists checkpoints newest first, reading one metadata record at a time.
///
/// `keep` selects the records a command accepts, and `limit` (0 for all) is
/// how many matching records are returned. A caller with a limit reads no
/// older record than the last one it returns.
pub fn list_newest_in(
    state_dir: &Path,
    limit: usize,
    mut keep: impl FnMut(&Entry) -> bool,
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    newest_records_in(state_dir, |entry| {
        if keep(&entry) {
            entries.push(entry);
        }
        limit == 0 || entries.len() < limit
    })?;
    Ok(entries)
}

/// The checkpoint with this uuid, reading only its record.
pub fn entry_by_uuid_in(state_dir: &Path, uuid: &str) -> Result<Option<Entry>> {
    let Some(line) = store::load_index_in(state_dir)?
        .entries
        .into_iter()
        .find(|line| line.uuid == uuid)
    else {
        return Ok(None);
    };
    Ok(
        store::read_meta_cache_in(state_dir, &line.uuid)?.map(|checkpoint| Entry {
            id: line.id,
            commit: line.commit,
            checkpoint,
        }),
    )
}

/// The newest checkpoint older than `before_id` that holds a content snapshot.
pub fn latest_snapshot_before_in(state_dir: &Path, before_id: u64) -> Result<Option<Entry>> {
    let index = store::load_index_in(state_dir)?;
    for line in index.entries.iter().rev() {
        if line.id >= before_id {
            continue;
        }
        if let Some(checkpoint) = store::read_meta_cache_in(state_dir, &line.uuid)?
            && checkpoint.tree.snapshot.is_some()
        {
            return Ok(Some(Entry {
                id: line.id,
                commit: line.commit.clone(),
                checkpoint,
            }));
        }
    }
    Ok(None)
}

/// The newest recorded operation, reading only until one is found.
pub fn latest_operation_in(state_dir: &Path) -> Result<Option<Entry>> {
    let index = store::load_index_in(state_dir)?;
    for line in index.entries.iter().rev() {
        if let Some(checkpoint) = store::read_meta_cache_in(state_dir, &line.uuid)?
            && checkpoint.operation.is_some()
        {
            return Ok(Some(Entry {
                id: line.id,
                commit: line.commit.clone(),
                checkpoint,
            }));
        }
    }
    Ok(None)
}

/// Resolves `ID`, `latest`, `latest~N`, or `commit:<sha>` like [`resolve`],
/// reading only the records the reference selects.
pub fn resolve_in(state_dir: &Path, spec: &str, path: Option<&str>) -> Result<Entry> {
    if let Some(rest) = spec.strip_prefix("latest") {
        let back: usize = match rest {
            "" => 0,
            _ => rest
                .strip_prefix('~')
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| eyre::eyre!("invalid checkpoint reference {spec:?}"))?,
        };
        let touches =
            |entry: &Entry| path.is_none_or(|path| entry.checkpoint.changes.touches(path));
        if let Some(entry) = list_newest_in(state_dir, back + 1, |entry| touches(entry))?
            .into_iter()
            .nth(back)
        {
            return Ok(entry);
        }
        let recorded = list_newest_in(state_dir, 0, |entry| touches(entry))?.len();
        return Err(eyre::eyre!(
            "no history checkpoint {spec} (only {recorded} recorded)"
        ));
    }
    let index = store::load_index_in(state_dir)?;
    if !spec.is_empty() && spec.bytes().all(|byte| byte.is_ascii_digit()) {
        let id = spec.parse::<u64>().map_err(|_| {
            eyre::eyre!(
                "invalid checkpoint ID {spec:?}; use commit:<sha> for a numeric commit hash"
            )
        })?;
        for line in &index.entries {
            if line.id == id
                && let Some(checkpoint) = store::read_meta_cache_in(state_dir, &line.uuid)?
            {
                return Ok(Entry {
                    id: line.id,
                    commit: line.commit.clone(),
                    checkpoint,
                });
            }
        }
        return Err(eyre::eyre!("no history checkpoint matches {spec:?}"));
    }
    let prefix = spec.strip_prefix("commit:").unwrap_or(spec);
    if prefix.is_empty() {
        return Err(eyre::eyre!("invalid checkpoint reference {spec:?}"));
    }
    let mut matches = Vec::new();
    for line in &index.entries {
        if line.uuid.starts_with(prefix)
            && let Some(checkpoint) = store::read_meta_cache_in(state_dir, &line.uuid)?
        {
            matches.push(Entry {
                id: line.id,
                commit: line.commit.clone(),
                checkpoint,
            });
            if matches.len() > 1 {
                break;
            }
        }
    }
    match matches.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(eyre::eyre!("no history checkpoint matches {spec:?}")),
        _ => Err(eyre::eyre!(
            "{spec:?} matches more than one checkpoint; use a longer prefix"
        )),
    }
}

#[cfg(test)]
mod newest_tests {
    use super::*;
    use crate::history::checkpoint::test_checkpoint;
    use crate::history::store::Checkpoint;

    fn write_fixture(state_dir: &Path, records: &[Checkpoint]) {
        store::ensure_store_dir_in(state_dir).unwrap();
        for checkpoint in records {
            store::write_meta_cache_in(state_dir, checkpoint).unwrap();
        }
        let index = store::Index {
            next_id: records.len() as u64 + 1,
            entries: (1..)
                .zip(records)
                .map(|(id, checkpoint)| store::IndexEntry {
                    id,
                    uuid: checkpoint.uuid.clone(),
                    commit: checkpoint.uuid.clone(),
                    created_at: checkpoint.created_at.clone(),
                    trigger: checkpoint.trigger,
                })
                .collect(),
        };
        store::write_index_in(state_dir, &index).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, Vec<Checkpoint>) {
        let temp = tempfile::tempdir().unwrap();
        let mut first = test_checkpoint("aaaa", Some("tree-1"));
        first.changes.modified.push("~/.config/a".into());
        let second = test_checkpoint("bbbb", None);
        let mut third = test_checkpoint("cccc", Some("tree-3"));
        third.changes.added.push("~/.config/b".into());
        third.operation = Some(
            serde_json::from_value(serde_json::json!({
                "id": "op",
                "kind": "capture",
                "status": "completed",
                "command": "test",
                "argv": [],
                "cwd": ""
            }))
            .unwrap(),
        );
        let records = vec![first, second, third];
        write_fixture(temp.path(), &records);
        (temp, records)
    }

    #[test]
    fn newest_listing_orders_filters_and_stops() {
        let (temp, _) = fixture();
        let dir = temp.path();
        let ids = |entries: Vec<Entry>| entries.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(list_newest_in(dir, 0, |_| true).unwrap()),
            vec![3, 2, 1]
        );
        assert_eq!(ids(list_newest_in(dir, 2, |_| true).unwrap()), vec![3, 2]);
        assert_eq!(
            ids(list_newest_in(dir, 0, |e| e.checkpoint.changes.touches("~/.config/a")).unwrap()),
            vec![1]
        );
        assert_eq!(latest_snapshot_before_in(dir, 3).unwrap().unwrap().id, 1);
        assert!(latest_snapshot_before_in(dir, 1).unwrap().is_none());
        assert_eq!(latest_operation_in(dir).unwrap().unwrap().id, 3);
    }

    #[test]
    fn newest_listing_reads_only_the_records_it_returns() {
        let (temp, _) = fixture();
        let dir = temp.path();
        std::fs::write(store::meta_cache_path_in(dir, "aaaa"), b"not JSON").unwrap();
        assert_eq!(list_newest_in(dir, 1, |_| true).unwrap()[0].id, 3);
        assert!(list_newest_in(dir, 0, |_| true).is_err());
    }

    #[test]
    fn lazy_resolution_matches_full_resolution() {
        let (temp, _) = fixture();
        let dir = temp.path();
        let all = store::list_in(dir).unwrap();
        for (spec, path) in [
            ("latest", None),
            ("latest~1", None),
            ("latest~2", None),
            ("2", None),
            ("commit:aaa", None),
            ("commit:ccc", None),
            ("latest", Some("~/.config/a")),
            ("latest", Some("~/.config/b")),
            ("latest", Some("~/.config/none")),
            ("latest~9", None),
            ("bogus", None),
            ("9999", None),
            ("commit:zzz", None),
            ("", None),
        ] {
            let full = resolve(spec, &all, path);
            let lazy = resolve_in(dir, spec, path);
            match (full, lazy) {
                (Ok(full), Ok(lazy)) => assert_eq!(
                    (full.id, full.checkpoint.uuid),
                    (lazy.id, lazy.checkpoint.uuid),
                    "{spec} {path:?}"
                ),
                (Err(full), Err(lazy)) => {
                    assert_eq!(full.to_string(), lazy.to_string(), "{spec} {path:?}")
                }
                (full, lazy) => panic!("{spec} {path:?}: {full:?} != {lazy:?}"),
            }
        }
    }
}
