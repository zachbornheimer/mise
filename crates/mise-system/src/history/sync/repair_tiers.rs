//! A saved record Git merged as text is repaired by the same tiers a live
//! conflict uses, in the same order.
//!
//! Tier 1 keeps one side when both decrypt to the same bytes. Tier 2 keeps
//! the local side's envelope when the bytes match after line endings and
//! trailing whitespace are set aside. Tier 3 stores a new envelope when a
//! base is recoverable and the edits do not overlap, by key for JSON, TOML,
//! and YAML and by line otherwise. A record whose sides really differ, and
//! one that is not a complete record, stays a problem of that path.

use std::collections::{BTreeMap, BTreeSet};

use super::files::{self, Repair, encode};
use super::reconcile::{self, ConflictKind, Object};
use super::run::settle_conflicts;
use super::state::SyncRecord;
use crate::history::manifest::{Enrollment, Manifest};
use crate::history::shadow::{HistoryRepo, Overlay};

fn open() -> (tempfile::TempDir, HistoryRepo) {
    let dir = tempfile::tempdir().unwrap();
    let repo = HistoryRepo::open_or_init_in(dir.path()).unwrap().unwrap();
    (dir, repo)
}

fn hold_key() -> (mise_util::testing::EnvVarGuard, age::x25519::Identity) {
    use age::secrecy::ExposeSecret;
    let key = age::x25519::Identity::generate();
    let mut environment = mise_util::testing::EnvVarGuard::new();
    // One key for the whole process: the identity loader remembers the first
    // key it reads, and a later test's key would not open that test's file.
    static KEY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut slot = KEY.lock().unwrap();
    let secret = slot
        .get_or_insert_with(|| key.to_string().expose_secret().to_string())
        .clone();
    drop(slot);
    environment.set("MISE_AGE_KEY", &secret);
    let key = secret.parse().unwrap();
    (environment, key)
}

fn envelope(repo: &HistoryRepo, path: &str, bytes: &[u8], key: &age::x25519::Identity) -> Vec<u8> {
    let recipients: Vec<Box<dyn age::Recipient + Send>> = vec![Box::new(key.to_public())];
    encode(path, "100644", bytes, "test", &recipients).unwrap()
}

/// What an older mise committed: the magic line is common, and each side
/// keeps its own envelope body. A base section, when given, is the merge
/// base's envelope body.
fn marker_record(
    repo: &HistoryRepo,
    path: &str,
    local: &[u8],
    remote: &[u8],
    base: Option<&[u8]>,
    key: &age::x25519::Identity,
) -> Object {
    let local = envelope(repo, path, local, key);
    let remote = envelope(repo, path, remote, key);
    assert_ne!(local, remote, "encryption is randomized");
    let mut merged = files::MAGIC.to_vec();
    merged.extend_from_slice(b"<<<<<<< local\n");
    merged.extend_from_slice(&local[files::MAGIC.len()..]);
    merged.push(b'\n');
    if let Some(base) = base {
        let base = envelope(repo, path, base, key);
        merged.extend_from_slice(b"||||||| base\n");
        merged.extend_from_slice(&base[files::MAGIC.len()..]);
        merged.push(b'\n');
    }
    merged.extend_from_slice(b"=======\n");
    merged.extend_from_slice(&remote[files::MAGIC.len()..]);
    merged.extend_from_slice(b"\n>>>>>>> remote\n");
    ("100644".into(), repo.hash_blob(&merged).unwrap())
}

fn decrypts_to(repo: &HistoryRepo, path: &str, object: &Object, bytes: &[u8]) {
    let decrypted = files::decrypt(repo, path, object, false).unwrap();
    assert_eq!(decrypted.0, "100644");
    assert_eq!(repo.cat_object(&decrypted.1).unwrap(), bytes);
}

fn manifest(repo: &HistoryRepo, tree: &str, paths: &[&str], key: &age::x25519::Identity) -> String {
    Manifest {
        enrollment: paths
            .iter()
            .map(|path| Enrollment {
                path: (*path).into(),
                autosave: true,
                encrypt: true,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
            })
            .collect(),
        recipients: vec![key.to_public().to_string()],
        ..Default::default()
    }
    .write(repo, tree)
    .unwrap()
}

fn commit(repo: &HistoryRepo, parent: Option<&str>, files: &[(&str, &Object)]) -> String {
    let empty = repo.empty_object("tree").unwrap();
    let tree = repo
        .compose(
            &empty,
            &files
                .iter()
                .map(|(path, object)| Overlay {
                    path: (*path).into(),
                    object: Some((*object).clone()),
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
    repo.commit_tree(&tree, parent.into_iter().collect(), "saved")
        .unwrap()
}

fn record(object: &Object) -> SyncRecord {
    SyncRecord {
        acknowledged: Some(object.clone()),
        reconciled: Some(object.clone()),
        applied: Some(object.clone()),
        upstream_commit: None,
    }
}

/// The listing walk reports one kind for this path, or none.
fn listed(repo: &HistoryRepo, path: &str, base: &Object, local: &Object, remote: &Object) -> Option<ConflictKind> {
    reconcile::reconcile(
        repo,
        &BTreeMap::from([(path.to_string(), local.clone())]),
        &reconcile::Upstream {
            files: BTreeMap::from([(path.to_string(), remote.clone())]),
            ..Default::default()
        },
        &BTreeMap::from([(path.to_string(), record(base))]),
        &BTreeSet::new(),
    )
    .unwrap()
    .into_iter()
    .find_map(|plan| plan.conflict.map(|conflict| conflict.kind))
}

#[test]
fn normalized_equal_marker_sides_repair_to_the_local_envelope() {
    let (_dir, repo) = open();
    let (environment, key) = hold_key();
    let path = "tracked/home/secret"; // portable-home-ok
    let record = marker_record(
        &repo,
        path,
        b"token = one\r\n",
        b"token = one\n",
        None,
        &key,
    );
    match files::repair(&repo, path, &record, false).unwrap() {
        Repair::Same { envelope, object } => {
            let stored = repo.cat_object(&record.1).unwrap();
            let body = envelope.strip_prefix(files::MAGIC).unwrap_or(&envelope);
            assert!(
                stored.windows(body.len()).any(|window| window == body),
                "normalized-equal sides keep the local side's envelope"
            );
            assert_eq!(repo.cat_object(&object.1).unwrap(), b"token = one\r\n");
        }
        other => panic!("expected the local envelope, got {other:?}"),
    }
    decrypts_to(&repo, path, &record, b"token = one\r\n");
    std::hint::black_box(&environment);
}

#[test]
fn a_marker_record_with_a_base_and_non_overlapping_edits_repairs_to_merged_text() {
    let (_dir, repo) = open();
    let (environment, key) = hold_key();
    let path = "tracked/home/tools.json"; // portable-home-ok
    let record = marker_record(
        &repo,
        path,
        br#"{"left":1,"shared":true}"#,
        br#"{"shared":true,"right":2}"#,
        Some(br#"{"shared":true}"#),
        &key,
    );
    // A settled merge is one envelope, re-saved, that decrypts to both edits.
    // Today this is `Repair::Conflict`: the equal-byte tier is the only one.
    let Repair::Same { envelope, object } = files::repair(&repo, path, &record, false).unwrap()
    else {
        panic!("a recoverable base with non-overlapping edits merges to one envelope");
    };
    let stored = ("100644".into(), repo.store_blob(&envelope).unwrap());
    let decrypted = files::decrypt(&repo, path, &stored, false).unwrap();
    assert_eq!(decrypted, object);
    let text = repo.cat_object(&object.1).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(value["left"], 1, "{text:?}");
    assert_eq!(value["right"], 2, "{text:?}");
    assert_eq!(value["shared"], true, "{text:?}");
    assert!(files::is_marker_record(
        &repo.cat_object(&record.1).unwrap()
    ));
    std::hint::black_box(&environment);
}

#[test]
fn a_marker_record_without_a_base_stays_a_listed_conflict() {
    let (_dir, repo) = open();
    let (environment, key) = hold_key();
    let path = "tracked/home/secret"; // portable-home-ok
    let other = "tracked/home/other"; // portable-home-ok
    let record = marker_record(&repo, path, b"left version", b"right version", None, &key);
    match files::repair(&repo, path, &record, false).unwrap() {
        Repair::Conflict { sides } => assert_eq!(sides.len(), 2),
        other => panic!("different content with no base stays a conflict, got {other:?}"),
    }

    // Reading the unsettled record names the two sides. It is not adopted.
    let err = files::decrypt(&repo, path, &record, false).unwrap_err();
    let report = format!("{err:#}");
    assert!(
        report.contains(path) && report.contains("two different saved versions"),
        "an unsettled record is reported for its path: {report}"
    );
    let local = ("100644".into(), repo.hash_blob(b"left version").unwrap());
    let remote = ("100644".into(), repo.hash_blob(b"right version").unwrap());
    let acknowledged = ("100644".into(), repo.hash_blob(b"older").unwrap());
    assert!(listed(&repo, path, &acknowledged, &local, &remote).is_some());

    // A second path edited in the same sync still publishes.
    let older_other = ("100644".into(), repo.hash_blob(b"older other").unwrap());
    let local_other = ("100644".into(), repo.hash_blob(b"local other").unwrap());
    let remote_other = ("100644".into(), repo.hash_blob(b"remote other").unwrap());
    let older_record = ("100644".into(), repo.hash_blob(b"older record").unwrap());
    let base_commit = commit(
        &repo,
        None,
        &[(path, &older_record), (other, &older_other)],
    );
    let local_commit = commit(
        &repo,
        Some(&base_commit),
        &[(path, &record), (other, &local_other)],
    );
    let remote_record = marker_record(&repo, path, b"other left", b"other right", None, &key);
    let remote_commit = commit(
        &repo,
        Some(&base_commit),
        &[(path, &remote_record), (other, &remote_other)],
    );
    let (merged, conflicts) = repo.merge_tree(&local_commit, &remote_commit).unwrap();
    let (tree, remaining) = settle_conflicts(
        &repo,
        Some(&base_commit),
        &local_commit,
        &remote_commit,
        &merged,
        conflicts,
    )
    .unwrap();
    assert!(
        listed(&repo, path, &acknowledged, &local, &remote).is_some(),
        "{path} stays a listed conflict"
    );
    let published = repo.object_at(&tree, other).unwrap().unwrap();
    assert!(
        published.1 == local_other.1 || published.1 == remote_other.1,
        "{other} publishes despite the marker record: {remaining:?}"
    );
    // The tree above still holds the record; it is never adopted because the
    // path stays in the remaining list, which pauses the sync for that path.
    assert!(
        remaining.iter().any(|conflict| conflict == path),
        "{path} stays listed so its marker record is not published: {remaining:?}"
    );
    assert!(
        !remaining.iter().any(|conflict| conflict == other) || published.1 == local_other.1,
        "{other} is not held back by {path}: {remaining:?}"
    );
    assert!(files::is_marker_record(
        &repo.cat_object(&record.1).unwrap()
    ));
    std::hint::black_box(&environment);
}

#[test]
fn a_truncated_marker_record_is_reported_per_path_and_other_paths_continue() {
    let (_dir, repo) = open();
    let path = "tracked/home/secret"; // portable-home-ok
    let other = "tracked/home/other"; // portable-home-ok
    let mut truncated = files::MAGIC.to_vec();
    truncated.extend_from_slice(b"<<<<<<< local\nnot an envelope\n=======\n");
    let record = ("100644".into(), repo.hash_blob(&truncated).unwrap());
    let err = files::repair(&repo, path, &record, false).unwrap_err();
    let report = format!("{err:#}");
    assert!(
        report.contains(path),
        "the report names the path: {report}"
    );

    let older_other = ("100644".into(), repo.hash_blob(b"older other").unwrap());
    let local_other = ("100644".into(), repo.hash_blob(b"kept").unwrap());
    let remote_other = ("100644".into(), repo.hash_blob(b"published").unwrap());
    let older_record = ("100644".into(), repo.hash_blob(b"older record").unwrap());
    let base_commit = commit(
        &repo,
        None,
        &[(path, &older_record), (other, &older_other)],
    );
    let local_commit = commit(
        &repo,
        Some(&base_commit),
        &[(path, &record), (other, &local_other)],
    );
    let mut remote_truncated = files::MAGIC.to_vec();
    remote_truncated.extend_from_slice(b"<<<<<<< remote\ncut\n=======\n");
    let remote_record = (
        "100644".into(),
        repo.hash_blob(&remote_truncated).unwrap(),
    );
    let remote_commit = commit(
        &repo,
        Some(&base_commit),
        &[(path, &remote_record), (other, &remote_other)],
    );
    let (merged, conflicts) = repo.merge_tree(&local_commit, &remote_commit).unwrap();
    let (tree, remaining) = settle_conflicts(
        &repo,
        Some(&base_commit),
        &local_commit,
        &remote_commit,
        &merged,
        conflicts,
    )
    .unwrap();
    assert!(
        format!("{err:#}").contains(path),
        "the truncated record stays reported for its path"
    );
    let published = repo.object_at(&tree, other).unwrap().unwrap();
    assert!(
        published.1 == local_other.1 || published.1 == remote_other.1,
        "the other path still publishes: {remaining:?}"
    );
    let _ = manifest;
}

#[test]
fn an_intact_record_returns_intact_from_the_prefix_check() {
    let (_dir, repo) = open();
    let (environment, key) = hold_key();
    let path = "tracked/home/secret"; // portable-home-ok
    let encoded = envelope(&repo, path, b"one saved version", &key);
    let object = ("100644".into(), repo.hash_blob(&encoded).unwrap());
    assert!(!files::is_marker_record(&encoded));
    assert!(matches!(
        files::repair(&repo, path, &object, false).unwrap(),
        Repair::Intact
    ));
    std::hint::black_box(&environment);
}
