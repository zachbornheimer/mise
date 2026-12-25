//! The per-path transition table. For every setup-branch path the inputs
//! are **S** (the local saved version), **T** (the fetched upstream
//! version), and the recorded **A** (acknowledged), **U** (reconciled), and
//! **L** (applied) versions:
//!
//! | # | condition             | publication          | application                 |
//! |---|-----------------------|----------------------|-----------------------------|
//! | 1 | S == A, T == U        | none                 | none                        |
//! | 2 | S != A, T == U        | publish S            | none (live already holds S) |
//! | 3 | S == A, T != U        | none                 | write T                     |
//! | 4 | S != A, T != U, clean | publish merge(A,S,T) | write the merge             |
//! | 5 | S != A, T != U, clash | none                 | none: a conflict to decide  |
//!
//! Publication always merges relative to A, never relative to L, so a stale
//! local file is never published as a reversal, and repeating a sync
//! changes nothing. A path never reconciled before is adopted: one side
//! present becomes the base; both present and different need a decision.

use std::collections::{BTreeMap, BTreeSet};

use eyre::Result;
use serde::{Deserialize, Serialize};

use super::state::{SyncRecord, SyncState};
use crate::history::manifest::Manifest;
use crate::history::shadow::HistoryRepo;

/// A blob with its mode.
pub type Object = (String, String);

/// The fetched upstream head, by setup-branch path.
#[derive(Debug, Default)]
pub(crate) struct Upstream {
    pub commit: Option<String>,
    pub files: BTreeMap<String, Object>,
    /// Encrypt-declared paths whose origin version is not an encrypted
    /// envelope, with that version and the commit that introduced it. They
    /// are never applied or merged here: each is its own conflict.
    pub plaintext: BTreeMap<String, (Object, String)>,
}

pub(crate) fn upstream(repo: &HistoryRepo, commit: Option<&str>) -> Result<Upstream> {
    upstream_with_interaction(repo, commit, false)
}

pub(crate) fn upstream_with_interaction(
    repo: &HistoryRepo,
    commit: Option<&str>,
    interactive: bool,
) -> Result<Upstream> {
    let mut files = BTreeMap::new();
    // Opened once for the listing: opening it scans every pack index, so
    // doing it per encrypted file is most of a sync's cost.
    let objects = repo.gix()?;
    let encrypted = super::files::encrypted_paths_in(repo, &objects, commit)?;
    // every file this machine cannot unlock is named at once, so a stale
    // recipient list is fixed in one pass rather than one file per retry.
    // Each is tried as the caller asked, prompting included: a hardware
    // identity loads only when it may prompt, and a file it would open must
    // not be listed as locked.
    let mut locked: Vec<String> = vec![];
    let mut first_locked = None;
    let mut plaintext = BTreeMap::new();
    if let Some(commit) = commit {
        // the listing already holds each entry's mode and object: looking
        // every path up again cost a tree walk per file
        for entry in repo.ls_tree_in(&objects, commit)? {
            let listed = (entry.mode, entry.oid);
            let object = if encrypted.contains(&entry.path) {
                match super::files::decrypt_in(repo, &objects, &entry.path, &listed, interactive) {
                    Ok(object) => object,
                    Err(err) if err.downcast_ref::<super::files::Locked>().is_some() => {
                        locked.push(entry.path);
                        first_locked.get_or_insert(err);
                        continue;
                    }
                    // A plaintext version of an encrypted path is one path's
                    // problem, not the setup repository's: it becomes a conflict
                    // this machine resolves with `--take-remote` or
                    // `--keep-local` for that path, instead of failing every
                    // sync and pull on it.
                    Err(err)
                        if err
                            .downcast_ref::<super::files::PlaintextInEncryptedPath>()
                            .is_some() =>
                    {
                        let introduced = super::files::plaintext_commit(repo, commit, &entry.path)?
                            .unwrap_or_else(|| commit.to_string());
                        plaintext.insert(entry.path.clone(), (listed.clone(), introduced));
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                listed
            };
            files.insert(entry.path, object);
        }
    }
    if let Some(err) = first_locked {
        if locked.len() == 1 {
            return Err(err);
        }
        return Err(err.wrap_err(format!(
            "cannot unlock {} encrypted files: {}",
            locked.len(),
            locked.join(", ")
        )));
    }
    Ok(Upstream {
        commit: commit.map(str::to_string),
        files,
        plaintext,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictKind {
    Repository,
    /// Both sides changed the same content and the merge is not clean.
    SameHunk,
    /// Upstream deleted a file this machine changed.
    DeleteModify,
    /// This machine deleted a file upstream changed.
    ModifyDelete,
    /// A file became a symlink (or the reverse) on one side while the
    /// other side changed it.
    TypeChange,
    /// Both sides changed a symlink to different targets.
    LinkTarget,
    /// Both sides have the file, with no common base, and they differ.
    NeedsAdoption,
    /// Both sides changed a file that is not text.
    Binary,
    /// A manual-save entry has live edits that are not saved.
    UnsavedEdits,
    /// The incoming configuration cannot be applied safely.
    InvalidIncoming,
    /// The origin holds a plaintext version of a path this profile encrypts.
    /// Taking it writes that version here (the next save re-encrypts it);
    /// keeping this machine's version publishes the encrypted one.
    PlaintextUpstream,
    /// A user checkout has staged changes that must not be overwritten.
    StagedEdits,
    /// The path on this machine cannot stand in for a shared file at all:
    /// a directory or other non-file sits there, or it cannot be read.
    /// Neither side of the repository is at fault, so neither resolution
    /// applies until the path itself is fixed.
    UnusableLive,
}

impl ConflictKind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Repository => "repository metadata or inactive files require Git reconciliation",
            Self::SameHunk => "both sides changed the same lines",
            Self::DeleteModify => "deleted upstream, changed here",
            Self::ModifyDelete => "deleted here, changed upstream",
            Self::TypeChange => "changed type on one side and content on the other",
            Self::LinkTarget => "both sides changed the symlink target",
            Self::NeedsAdoption => "needs adoption: both sides have a version and no common base",
            Self::Binary => "both sides changed a binary file",
            Self::UnsavedEdits => "unsaved edits: save or discard them first",
            Self::InvalidIncoming => "incoming configuration is invalid; correct it upstream",
            Self::PlaintextUpstream => {
                "the origin holds a plaintext version of a path this profile encrypts"
            }
            Self::StagedEdits => "staged git changes: commit or unstage them first",
            Self::UnusableLive => {
                "a directory or unreadable path stands where the repository has a file"
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conflict {
    pub branch_path: String,
    pub kind: ConflictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<Object>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Object>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<Object>,
    /// The reason in this conflict's own terms: what the origin holds and
    /// the one command that decides it. Absent when `kind` says it all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Why sync neither applies nor removes a nested repository: the pointer
/// travels with the published tree, but the objects it names live in
/// another repository.
pub(crate) const NESTED_NOT_SHARED: &str = "a separate Git repository; a pointer from an older mise, skipped — track it directly to capture its working files";
/// What one path needs after reconciliation.
#[derive(Clone, Debug, Default)]
pub(crate) struct PathPlan {
    pub branch_path: String,
    /// `Some(None)` publishes a deletion.
    pub publish: Option<Option<Object>>,
    /// `Some(None)` applies a deletion.
    pub apply: Option<Option<Object>>,
    pub conflict: Option<Conflict>,
    /// Why the path is neither applied nor removed here, when it is not.
    pub skipped: Option<String>,
    /// The record after publication succeeds (application updates
    /// `applied` and `acknowledged` when it is written).
    pub next: SyncRecord,
}

impl PathPlan {
    pub(crate) fn is_noop(&self) -> bool {
        self.publish.is_none() && self.apply.is_none() && self.conflict.is_none()
    }
}

fn version(object: Option<&Object>) -> Option<Object> {
    object.cloned()
}

fn kind(object: Option<&Object>) -> Option<&str> {
    object.map(|(mode, _)| match mode.as_str() {
        "120000" => "link",
        "160000" => "repository",
        _ => "file",
    })
}

/// A nested repository pointer, or nothing at all: the two sides a pointer
/// can be compared with without content being at stake.
fn pointer_or_absent(object: Option<&Object>) -> bool {
    object.is_none() || is_gitlink(object)
}

/// A commit pointer to a nested repository rather than content.
pub(crate) fn is_gitlink(object: Option<&Object>) -> bool {
    object.is_some_and(|(mode, _)| mode == "160000")
}

/// Runs the table for every path of `shared` (S), `upstream` (T), and the
/// recorded state. `unsaved` names manual-save paths whose live file
/// differs from S: an application there is held.
pub(crate) fn reconcile(
    repo: &HistoryRepo,
    shared: &BTreeMap<String, Object>,
    upstream: &Upstream,
    state: &SyncState,
    unsaved: &BTreeSet<String>,
    manifest: &Manifest,
) -> Result<Vec<PathPlan>> {
    let mut paths: BTreeSet<&String> = BTreeSet::new();
    paths.extend(shared.keys());
    paths.extend(upstream.files.keys());
    paths.extend(upstream.plaintext.keys());
    paths.extend(state.keys());
    let mut plans = vec![];
    for branch_path in paths {
        if branch_path == super::layout::MARKER_PATH || branch_path.starts_with(".mise-history/") {
            continue;
        }
        let s = shared.get(branch_path);
        let t = upstream.files.get(branch_path);
        let record = state.get(branch_path).cloned().unwrap_or_default();
        let mut plan = PathPlan {
            branch_path: branch_path.clone(),
            next: record.clone(),
            ..Default::default()
        };
        plan.next.upstream_commit = upstream.commit.clone();
        let (s_version, t_version) = (version(s), version(t));
        let a = record.acknowledged.clone();
        let u = record.reconciled.clone();

        // An origin version of an encrypted path that is not an envelope is
        // neither ciphertext this machine can write nor text it can merge.
        // It is one path's decision, so every sync reports it and no other
        // path waits on it; the commit that introduced it is named, and one
        // command per path decides it.
        if let Some((raw, introduced)) = upstream.plaintext.get(branch_path) {
            let path = crate::history::tracked::tree_path_to_display(branch_path);
            plan.conflict = Some(Conflict {
                branch_path: branch_path.clone(),
                kind: ConflictKind::PlaintextUpstream,
                local: s_version,
                remote: Some(raw.clone()),
                base: a,
                detail: Some(format!(
                    "origin commit {commit} holds a plaintext version of {path}, a path this profile encrypts; take it with `mise dot pull --take-remote {path}` (the next save re-encrypts it), or publish this machine's encrypted version with `mise dot pull --keep-local {path}`",
                    commit = crate::history::short(introduced),
                    path = path,
                )),
            });
            plans.push(plan);
            continue;
        }

        if s_version == t_version {
            plan.next.acknowledged = s_version.clone();
            plan.next.reconciled = s_version.clone();
            plan.next.applied = s_version;
            plans.push(plan);
            continue;
        }

        // A nested repository is a commit pointer, not content: writing it
        // would need objects this repository does not have, and removing
        // it would delete a repository. Against another pointer or nothing
        // it is never applied, never removed, and never a conflict; the
        // pointer is published with the tree. Against content it is a type
        // change, decided like any other.
        if (is_gitlink(s) || is_gitlink(t)) && pointer_or_absent(s) && pointer_or_absent(t) {
            plan.skipped = Some(NESTED_NOT_SHARED.into());
            // Skipping does not change this machine's content. Keep its
            // actual version as the base for later incoming files.
            plan.next.acknowledged = s_version.clone();
            plan.next.reconciled = s_version.clone();
            plan.next.applied = s_version;
            plans.push(plan);
            continue;
        }

        if record.is_new() {
            match (s, t) {
                (Some(_), None) => {
                    plan.publish = Some(s.cloned());
                    plan.next.acknowledged = s_version.clone();
                    plan.next.reconciled = s_version.clone();
                    plan.next.applied = s_version;
                }
                (None, Some(_)) => {
                    plan.apply = Some(t.cloned());
                    plan.next.reconciled = t_version;
                }
                (Some(_), Some(_)) if s_version == t_version => {
                    plan.next.acknowledged = s_version.clone();
                    plan.next.reconciled = s_version.clone();
                    plan.next.applied = s_version;
                }
                (Some(_), Some(_)) => {
                    plan.conflict = Some(Conflict {
                        branch_path: branch_path.clone(),
                        kind: ConflictKind::NeedsAdoption,
                        local: s_version,
                        remote: t_version,
                        base: None,
                        detail: None,
                    });
                }
                (None, None) => {}
            }
            if !plan.is_noop() || plan.next != record {
                plans.push(plan);
            }
            continue;
        }

        let local_changed = s_version != a;
        // an upstream version reconciled but never written here (the merge
        // this machine published, or a version recorded while applying
        // waited) is still incoming: a local change made meanwhile merges
        // with it instead of publishing over it
        let pending = record.reconciled != record.applied && t_version != s_version;
        let remote_changed = t_version != u || pending;
        match (local_changed, remote_changed) {
            (false, false) => {
                // reconciled but never written here: the merge this
                // machine published, or an upstream version recorded while
                // applying waited; it stays pending until it is applied
                if t.is_some() && record.reconciled != record.applied {
                    if unsaved.contains(branch_path) {
                        plan.conflict = Some(Conflict {
                            branch_path: branch_path.clone(),
                            kind: ConflictKind::UnsavedEdits,
                            local: s_version,
                            remote: t_version,
                            base: a,
                            detail: None,
                        });
                    } else {
                        plan.apply = Some(t.cloned());
                    }
                }
            }
            (true, false) => {
                plan.publish = Some(s.cloned());
                plan.next.acknowledged = s_version.clone();
                plan.next.reconciled = s_version.clone();
                plan.next.applied = s_version;
            }
            (false, true) => {
                if unsaved.contains(branch_path) {
                    plan.conflict = Some(Conflict {
                        branch_path: branch_path.clone(),
                        kind: ConflictKind::UnsavedEdits,
                        local: s_version,
                        remote: t_version,
                        base: a,
                        detail: None,
                    });
                } else {
                    plan.apply = Some(t.cloned());
                    plan.next.reconciled = t_version;
                }
            }
            (true, true) => {
                // The objects here are already decrypted. A line ending,
                // trailing ASCII whitespace, or one final newline is this
                // machine's saved version, and nothing is published or
                // applied. `merge` still refuses a raw envelope, so this
                // comparison is the one that sees the text.
                if let (Some(saved), Some(remote)) = (s, t)
                    && saved.0 == remote.0
                    && super::files::normalized_equal(repo, branch_path, saved, remote, false)?
                {
                    plan.next.acknowledged = s_version.clone();
                    plan.next.reconciled = s_version.clone();
                    plan.next.applied = s_version;
                    if !plan.is_noop() || plan.next != record {
                        plans.push(plan);
                    }
                    continue;
                }
                let union = manifest.union_merges(branch_path);
                let merged = structured_or_line_merge(repo, branch_path, a.as_ref(), s, t, union)?;
                match merged {
                    Merged::Clean(object) => {
                        let object_version = version(object.as_ref());
                        if object_version != t_version {
                            plan.publish = Some(object.clone());
                        }
                        if unsaved.contains(branch_path) {
                            plan.conflict = Some(Conflict {
                                branch_path: branch_path.clone(),
                                kind: ConflictKind::UnsavedEdits,
                                local: s_version.clone(),
                                remote: t_version,
                                base: a,
                                detail: None,
                            });
                            plan.publish = None;
                        } else if object_version == s_version {
                            // the merge is what is saved here already
                            // (upstream's change was a subset): nothing to
                            // write
                            plan.next.acknowledged = s_version.clone();
                            plan.next.reconciled = s_version.clone();
                            plan.next.applied = s_version;
                        } else {
                            plan.apply = Some(object);
                            plan.next.acknowledged = s_version;
                            plan.next.reconciled = object_version;
                        }
                    }
                    Merged::Conflict(kind) => {
                        plan.conflict = Some(Conflict {
                            branch_path: branch_path.clone(),
                            kind,
                            local: s_version,
                            remote: t_version,
                            base: a,
                            detail: None,
                        });
                    }
                }
            }
        }
        if !plan.is_noop() || plan.next != record {
            plans.push(plan);
        }
    }
    skip_pointer_applications(&mut plans, shared);
    Ok(plans)
}

/// An application that would write a pointer (content here became a
/// repository elsewhere, or a decision took the remote side of such a
/// conflict) is never performed. Retain the local content as the merge
/// base, so a later file update does not merge against an unapplied pointer.
pub(crate) fn skip_pointer_applications(plans: &mut [PathPlan], shared: &BTreeMap<String, Object>) {
    for plan in plans {
        if plan.conflict.is_none()
            && plan
                .apply
                .as_ref()
                .is_some_and(|object| is_gitlink(object.as_ref()))
        {
            plan.apply = None;
            let version = shared.get(&plan.branch_path).cloned();
            plan.skipped = Some(NESTED_NOT_SHARED.into());
            plan.next.acknowledged = version.clone();
            plan.next.reconciled = version.clone();
            plan.next.applied = version;
        }
    }
}

/// An encrypted envelope is text, so a line merge would commit conflict
/// markers inside the ciphertext. It is never a candidate for `merge3`.
fn is_encrypted_blob(repo: &HistoryRepo, oid: &str) -> Result<bool> {
    repo.blob_starts_with(oid, super::files::MAGIC)
}

enum Merged {
    Clean(Option<Object>),
    Conflict(ConflictKind),
}

/// Three-way merge of two changed sides against the acknowledged base.
fn structured_or_line_merge(
    repo: &HistoryRepo,
    path: &str,
    base: Option<&Object>,
    ours: Option<&Object>,
    theirs: Option<&Object>,
    union: bool,
) -> Result<Merged> {
    // An explicit union policy keeps lines even in structured files.
    if union {
        return merge(repo, base, ours, theirs, true);
    }
    if let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) {
        if is_encrypted_blob(repo, &base.1)?
            || is_encrypted_blob(repo, &ours.1)?
            || is_encrypted_blob(repo, &theirs.1)?
        {
            return merge(repo, Some(base), Some(ours), Some(theirs), false);
        }
        match super::files::merge_by_key(repo, path, base, ours, theirs, false)? {
            super::files::KeyMerge::KeepLocal => {
                return Ok(Merged::Clean(Some(ours.clone())));
            }
            super::files::KeyMerge::Merged { mode, text } => {
                let oid = repo.transient_blob_id(&text)?;
                return Ok(Merged::Clean(Some((mode, oid))));
            }
            super::files::KeyMerge::Clash => {
                return Ok(Merged::Conflict(ConflictKind::SameHunk));
            }
            super::files::KeyMerge::Inapplicable => {}
        }
    }
    merge(repo, base, ours, theirs, false)
}
fn merge(
    repo: &HistoryRepo,
    base: Option<&Object>,
    ours: Option<&Object>,
    theirs: Option<&Object>,
    union: bool,
) -> Result<Merged> {
    Ok(match (ours, theirs) {
        (None, None) => Merged::Clean(None),
        (Some(_), None) => Merged::Conflict(ConflictKind::DeleteModify),
        (None, Some(_)) => Merged::Conflict(ConflictKind::ModifyDelete),
        (Some(o), Some(t)) => {
            if o.1 == t.1 && o.0 == t.0 {
                return Ok(Merged::Clean(Some(o.clone())));
            }
            if kind(ours) != kind(theirs) {
                return Ok(Merged::Conflict(ConflictKind::TypeChange));
            }
            if o.0 == "120000" {
                return Ok(Merged::Conflict(ConflictKind::LinkTarget));
            }
            let Some(base) = base else {
                return Ok(Merged::Conflict(ConflictKind::NeedsAdoption));
            };
            // An envelope here is still ciphertext. The listing that calls
            // this has already decrypted a real one, so this guard is for a
            // raw or damaged envelope: it stays a binary conflict and is
            // never decrypted as if it were text.
            if is_encrypted_blob(repo, &base.1)?
                || is_encrypted_blob(repo, &o.1)?
                || is_encrypted_blob(repo, &t.1)?
            {
                return Ok(Merged::Conflict(ConflictKind::Binary));
            }

            let base_bytes = repo.cat_object(&base.1)?;
            let ours_bytes = repo.cat_object(&o.1)?;
            let theirs_bytes = repo.cat_object(&t.1)?;
            match repo.merge3(&base_bytes, &ours_bytes, &theirs_bytes, union)? {
                Some(merged) => {
                    let oid = repo.transient_blob_id(&merged)?;
                    // Merge the executable bit relative to the base too. OR-ing
                    // the sides would silently undo an intentional chmod -x.
                    let mode = if o.0 == base.0 { &t.0 } else { &o.0 };
                    Merged::Clean(Some((mode.clone(), oid)))
                }
                None => {
                    let binary = [&base_bytes, &ours_bytes, &theirs_bytes]
                        .iter()
                        .any(|bytes| bytes.contains(&0));
                    Merged::Conflict(if binary {
                        ConflictKind::Binary
                    } else {
                        ConflictKind::SameHunk
                    })
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(oid: &str) -> Object {
        ("100644".to_string(), oid.to_string())
    }

    /// An origin version of an encrypted path that is not an envelope must
    /// not fail the whole sync: it is that path's own conflict, and the
    /// commit that introduced it plus one command decide it.
    #[test]
    fn plaintext_origin_version_of_an_encrypted_path_is_a_per_path_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let plain = repo.hash_blob(b"secret contents").unwrap();
        let tree = repo
            .write_tree(&[("100644".into(), plain.clone(), "home/secret".into())])
            .unwrap();
        let introduced = repo
            .commit_tree(&tree, vec![], "saved without encryption")
            .unwrap();
        let mut shared = BTreeMap::new();
        shared.insert(
            "home/secret".to_string(),
            (
                "100644".into(),
                repo.hash_blob(b"mise-encrypted-file-v1\n..").unwrap(),
            ),
        );
        let mut plaintext = BTreeMap::new();
        plaintext.insert(
            "home/secret".to_string(),
            (("100644".into(), plain), introduced.clone()),
        );
        let upstream = Upstream {
            commit: Some(introduced.clone()),
            files: BTreeMap::new(),
            plaintext,
        };
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &SyncState::default(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        let conflict = plans
            .iter()
            .find_map(|plan| plan.conflict.clone())
            .expect("the plaintext origin version is a conflict");
        assert_eq!(conflict.kind, ConflictKind::PlaintextUpstream);
        let detail = conflict
            .detail
            .expect("detail names the commit and the fix");
        assert!(
            detail.contains(&crate::history::short(&introduced)),
            "{detail}"
        );
        assert!(detail.contains("mise dot pull --take-remote"), "{detail}");
        assert!(detail.contains("mise dot pull --keep-local"), "{detail}");
    }

    /// A plaintext version of an encrypted path on the origin is collected
    /// per path with the commit that introduced it, instead of aborting the
    /// read of every other incoming path.
    #[test]
    fn upstream_collects_a_plaintext_encrypted_path_instead_of_failing() {
        use crate::history::manifest::{Enrollment, Manifest};
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let plain = repo.hash_blob(b"secret contents").unwrap();
        let tree = repo
            .write_tree(&[("100644".into(), plain, "home/secret".into())])
            .unwrap();
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: "home/secret".into(),
                autosave: true,
                encrypt: true,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = manifest.write(&repo, &tree).unwrap();
        let commit = repo.commit_tree(&tree, vec![], "plaintext origin").unwrap();
        let upstream = upstream_with_interaction(&repo, Some(&commit), false).unwrap();
        let (_, introduced) = upstream
            .plaintext
            .get("home/secret")
            .expect("the plaintext version is reported, not an error");
        assert_eq!(*introduced, commit);
        assert!(!upstream.files.contains_key("home/secret"));
    }

    #[test]
    fn a_file_against_a_symlink_is_still_a_type_change() {
        // The live side being unusable is a separate kind; a side that
        // really did change type keeps this one.
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let ours = ("120000".into(), repo.hash_blob(b"local-target").unwrap());
        let theirs = ("100644".into(), repo.hash_blob(b"remote contents").unwrap());
        assert!(matches!(
            merge(&repo, None, Some(&ours), Some(&theirs), false).unwrap(),
            Merged::Conflict(ConflictKind::TypeChange)
        ));
    }

    #[test]
    fn divergent_symlink_targets_are_not_type_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let ours = ("120000".into(), repo.hash_blob(b"local-target").unwrap());
        let theirs = ("120000".into(), repo.hash_blob(b"remote-target").unwrap());
        assert!(matches!(
            merge(&repo, None, Some(&ours), Some(&theirs), false).unwrap(),
            Merged::Conflict(ConflictKind::LinkTarget)
        ));
        let file = ("100644".into(), theirs.1.clone());
        assert!(matches!(
            merge(&repo, None, Some(&ours), Some(&file), false).unwrap(),
            Merged::Conflict(ConflictKind::TypeChange)
        ));
    }

    /// Two envelopes that share the header and differ below it are a conflict,
    /// so `merge` never calls `merge3` on them.
    #[test]
    fn divergent_encrypted_envelopes_are_a_binary_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let envelope = |body: &[u8]| {
            let mut bytes = b"mise-encrypted-file-v1\n".to_vec();
            bytes.extend_from_slice(body);
            repo.hash_blob(&bytes).unwrap()
        };
        let base = ("100644".into(), envelope(b"base-envelope"));
        let ours = ("100644".into(), envelope(b"local-envelope-aaaa"));
        let theirs = ("100644".into(), envelope(b"remote-envelope-bbbb"));
        assert!(matches!(
            merge(&repo, Some(&base), Some(&ours), Some(&theirs), false).unwrap(),
            Merged::Conflict(ConflictKind::Binary)
        ));
    }

    #[test]
    fn explicit_union_overrides_structured_clashes_but_never_merges_envelopes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        for (base, ours, theirs, encrypted) in [
            ("key = 0\n", "key = 1\n", "key = 2\n", false),
            (
                "mise-encrypted-file-v1\nbase",
                "mise-encrypted-file-v1\nours",
                "mise-encrypted-file-v1\ntheirs",
                true,
            ),
        ] {
            let object = |text: &str| ("100644".into(), repo.hash_blob(text.as_bytes()).unwrap());
            let (base, ours, theirs) = (object(base), object(ours), object(theirs));
            let result = structured_or_line_merge(
                &repo,
                "home/notes.toml",
                Some(&base),
                Some(&ours),
                Some(&theirs),
                true,
            )
            .unwrap();
            if encrypted {
                assert!(matches!(result, Merged::Conflict(ConflictKind::Binary)));
            } else {
                let Merged::Clean(Some(object)) = result else {
                    panic!("explicit union was not honored")
                };
                assert_eq!(repo.cat_object(&object.1).unwrap(), b"key = 1\nkey = 2\n");
            }
        }
    }
    /// A plaintext file changed on both sides still merges.
    #[test]
    fn plaintext_changed_on_both_sides_still_merges() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let base = (
            "100644".into(),
            repo.hash_blob(b"first\nmiddle\nlast\n").unwrap(),
        );
        let ours = (
            "100644".into(),
            repo.hash_blob(b"local\nmiddle\nlast\n").unwrap(),
        );
        let theirs = (
            "100644".into(),
            repo.hash_blob(b"first\nmiddle\nremote\n").unwrap(),
        );
        let Merged::Clean(Some(object)) =
            merge(&repo, Some(&base), Some(&ours), Some(&theirs), false).unwrap()
        else {
            panic!("plaintext merge was not clean");
        };
        assert_eq!(
            repo.cat_object(&object.1).unwrap(),
            b"local\nmiddle\nremote\n"
        );
    }

    fn rec(a: Option<&str>, u: Option<&str>, l: Option<&str>) -> SyncRecord {
        SyncRecord {
            acknowledged: a.map(obj),
            reconciled: u.map(obj),
            applied: l.map(obj),
            upstream_commit: None,
        }
    }

    #[test]
    fn clean_merges_preserve_executable_changes_in_both_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let base_blob = repo.hash_blob(b"first\nmiddle\nlast\n").unwrap();
        let ours_blob = repo.hash_blob(b"local\nmiddle\nlast\n").unwrap();
        let theirs_blob = repo.hash_blob(b"first\nmiddle\nremote\n").unwrap();
        for (base_mode, changed_mode) in [("100644", "100755"), ("100755", "100644")] {
            for change_here in [true, false] {
                let base = (base_mode.to_string(), base_blob.clone());
                let ours = (
                    if change_here { changed_mode } else { base_mode }.to_string(),
                    ours_blob.clone(),
                );
                let theirs = (
                    if change_here { base_mode } else { changed_mode }.to_string(),
                    theirs_blob.clone(),
                );
                let state = SyncRecord {
                    acknowledged: Some(base.clone()),
                    reconciled: Some(base.clone()),
                    applied: Some(base),
                    upstream_commit: None,
                };
                let plans = reconcile(
                    &repo,
                    &[("tracked/home/script".into(), ours)].into(),
                    &Upstream {
                        files: [("tracked/home/script".into(), theirs)].into(),
                        commit: None,
                        ..Default::default()
                    },
                    &[("tracked/home/script".into(), state)].into(),
                    &BTreeSet::new(),
                    &Manifest::default(),
                )
                .unwrap();
                let merged = plans[0].publish.as_ref().unwrap().as_ref().unwrap();
                assert_eq!(merged.0, changed_mode);
                assert_eq!(
                    repo.cat_object(&merged.1).unwrap(),
                    b"local\nmiddle\nremote\n"
                );
                assert_eq!(plans[0].apply, Some(Some(merged.clone())));
            }
        }
    }

    #[test]
    fn files_arriving_after_a_skipped_pointer_use_the_local_base() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let path = "home/plugin".to_string();
        let pointer = ("160000".to_string(), "unavailable-commit".to_string());
        let incoming = Upstream {
            files: [(path.clone(), pointer)].into(),
            commit: Some("pointer-head".into()),
            ..Default::default()
        };
        // Cover both an absent path and a file that remains unchanged while
        // the upstream version temporarily becomes an unsupported gitlink.
        for local in [None, Some(obj("local"))] {
            let shared = local
                .clone()
                .map(|o| (path.clone(), o))
                .into_iter()
                .collect();
            let state = [(
                path.clone(),
                SyncRecord {
                    acknowledged: local.clone(),
                    reconciled: local.clone(),
                    applied: local.clone(),
                    upstream_commit: Some("previous-head".into()),
                },
            )]
            .into();
            let first = reconcile(
                &repo,
                &shared,
                &incoming,
                &state,
                &BTreeSet::new(),
                &Manifest::default(),
            )
            .unwrap();
            assert!(first[0].is_noop());
            assert_eq!(first[0].next.acknowledged, local);
            let state = [(path.clone(), first[0].next.clone())].into();
            let repeated = reconcile(
                &repo,
                &shared,
                &incoming,
                &state,
                &BTreeSet::new(),
                &Manifest::default(),
            )
            .unwrap();
            assert!(repeated.iter().all(PathPlan::is_noop));
            let files = Upstream {
                files: [(path.clone(), obj("new-file"))].into(),
                commit: Some("files-head".into()),
                ..Default::default()
            };
            let next = reconcile(
                &repo,
                &shared,
                &files,
                &state,
                &BTreeSet::new(),
                &Manifest::default(),
            )
            .unwrap();
            assert!(next[0].conflict.is_none());
            assert!(next[0].publish.is_none());
            assert_eq!(next[0].apply, Some(Some(obj("new-file"))));
        }
    }

    #[test]
    fn a_nested_repository_pointer_is_skipped_not_applied_or_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let path = || "home/.hammerspoon/Spoons/Sky.spoon".to_string();
        let pointer = |sha: &str| ("160000".to_string(), sha.to_string());
        // a fresh machine without the directory: never a creation
        let upstream = Upstream {
            files: [(path(), pointer("aaaa"))].into(),
            commit: Some("upstream".into()),
            ..Default::default()
        };
        let plans = reconcile(
            &repo,
            &BTreeMap::new(),
            &upstream,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert!(plans[0].apply.is_none());
        assert!(plans[0].publish.is_none());
        assert!(plans[0].conflict.is_none());
        assert_eq!(plans[0].skipped.as_deref(), Some(NESTED_NOT_SHARED));
        assert_eq!(plans[0].next.applied, None);
        // a machine whose nested repository is at another commit: never a
        // conflict that pauses the setup, never a removal
        let shared = [(path(), pointer("bbbb"))].into();
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert!(plans[0].conflict.is_none());
        assert!(plans[0].apply.is_none());
        assert_eq!(plans[0].skipped.as_deref(), Some(NESTED_NOT_SHARED));
        // the pointer disappearing upstream never deletes the repository here
        let upstream = Upstream {
            files: BTreeMap::new(),
            commit: Some("upstream".into()),
            ..Default::default()
        };
        let state = [(
            path(),
            SyncRecord {
                acknowledged: Some(pointer("aaaa")),
                reconciled: Some(pointer("aaaa")),
                applied: Some(pointer("aaaa")),
                upstream_commit: None,
            },
        )]
        .into();
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &state,
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert!(plans[0].apply.is_none());
        assert_eq!(plans[0].skipped.as_deref(), Some(NESTED_NOT_SHARED));
        // content acknowledged here that became a repository upstream: the
        // pointer is never written, the plan is skipped and acknowledged so
        // publication is not held up by an application that cannot happen
        let plain = [(path(), obj("plain"))].into();
        let upstream = Upstream {
            files: [(path(), pointer("aaaa"))].into(),
            commit: Some("upstream".into()),
            ..Default::default()
        };
        let state = [(path(), rec(Some("plain"), Some("plain"), Some("plain")))].into();
        let plans = reconcile(
            &repo,
            &plain,
            &upstream,
            &state,
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert!(plans[0].apply.is_none());
        assert!(plans[0].conflict.is_none());
        assert_eq!(plans[0].skipped.as_deref(), Some(NESTED_NOT_SHARED));
        assert_eq!(plans[0].next.applied, Some(obj("plain")));
        // a decision that takes the remote pointer over local content is
        // never written either: the same skip applies after resolutions
        let mut decided = vec![PathPlan {
            branch_path: path(),
            apply: Some(Some(pointer("aaaa"))),
            ..Default::default()
        }];
        skip_pointer_applications(&mut decided, &plain);
        assert!(decided[0].apply.is_none());
        assert_eq!(decided[0].skipped.as_deref(), Some(NESTED_NOT_SHARED));
        assert_eq!(decided[0].next.applied, Some(obj("plain")));
        // a file against a pointer is a type change, never a silent skip
        let plain = [(path(), obj("plain"))].into();
        let upstream = Upstream {
            files: [(path(), pointer("aaaa"))].into(),
            commit: Some("upstream".into()),
            ..Default::default()
        };
        let plans = reconcile(
            &repo,
            &plain,
            &upstream,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert!(plans[0].skipped.is_none());
        assert!(plans[0].conflict.is_some());
        assert!(plans[0].apply.is_none());
        // an identical pointer on both sides is simply in sync
        let upstream = Upstream {
            files: [(path(), pointer("bbbb"))].into(),
            commit: Some("upstream".into()),
            ..Default::default()
        };
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert!(plans[0].is_noop());
        assert!(plans[0].skipped.is_none());
    }

    #[test]
    fn permission_only_changes_are_versions_not_noops() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let base = obj("same-bytes");
        let changed = ("100755".into(), base.1.clone());
        let upstream = Upstream {
            files: [("tracked/home/script".into(), base)].into(),
            commit: None,
            ..Default::default()
        };
        let state = [(
            "tracked/home/script".into(),
            rec(Some("same-bytes"), Some("same-bytes"), Some("same-bytes")),
        )]
        .into();
        let shared = [("tracked/home/script".into(), changed.clone())].into();
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &state,
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert_eq!(plans[0].publish, Some(Some(changed)));
        assert!(plans[0].apply.is_none());
        // Without a baseline, differing modes need adoption even with identical bytes.
        let plans = reconcile(
            &repo,
            &shared,
            &upstream,
            &SyncState::new(),
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap();
        assert_eq!(
            plans[0].conflict.as_ref().unwrap().kind,
            ConflictKind::NeedsAdoption
        );
    }

    fn run(
        shared: &[(&str, &str)],
        upstream: &[(&str, &str)],
        state: &[(&str, SyncRecord)],
    ) -> Vec<PathPlan> {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        run_in(&repo, shared, upstream, state)
    }

    fn run_in(
        repo: &HistoryRepo,
        shared: &[(&str, &str)],
        upstream: &[(&str, &str)],
        state: &[(&str, SyncRecord)],
    ) -> Vec<PathPlan> {
        let shared: BTreeMap<String, Object> = shared
            .iter()
            .map(|(p, o)| (p.to_string(), obj(o)))
            .collect();
        let upstream = Upstream {
            commit: Some("c".into()),
            files: upstream
                .iter()
                .map(|(p, o)| (p.to_string(), obj(o)))
                .collect(),
            ..Default::default()
        };
        let state: SyncState = state
            .iter()
            .map(|(p, r)| (p.to_string(), r.clone()))
            .collect();
        reconcile(
            repo,
            &shared,
            &upstream,
            &state,
            &BTreeSet::new(),
            &Manifest::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_local_edit_over_a_pending_merge_merges_again() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let base = repo.hash_blob(b"a\nb\nc\n").unwrap();
        let local = repo.hash_blob(b"a\nb\nc\nlocal\n").unwrap();
        let merged = repo.hash_blob(b"remote\na\nb\nc\nlocal\n").unwrap();
        let edited = repo.hash_blob(b"a\nb\nc\nlocal\nmore\n").unwrap();
        // this machine published the merge of its edit with the other
        // side's; the merge waits to be pulled (applied is still the base)
        let record = rec(Some(&local), Some(&merged), Some(&base));
        // a further local edit meanwhile: the other side's line must reach
        // the branch again, not be published over
        let plans = run_in(
            &repo,
            &[("tracked/home/.zshrc", &edited)],
            &[("tracked/home/.zshrc", &merged)],
            &[("tracked/home/.zshrc", record.clone())],
        );
        let plan = &plans[0];
        assert!(plan.conflict.is_none(), "{:?}", plan.conflict);
        let published = plan.publish.clone().flatten().expect("published");
        let bytes = repo.cat_object(&published.1).unwrap();
        assert_eq!(bytes, b"remote\na\nb\nc\nlocal\nmore\n");
        assert_eq!(plan.apply, Some(Some(published.clone())));
        assert_eq!(plan.next.acknowledged, Some(obj(&edited)));
        assert_eq!(plan.next.reconciled, Some(published.clone()));

        // an upstream deletion waiting to be pulled, edited meanwhile: a
        // decision, not a resurrection
        let plans = run_in(
            &repo,
            &[("tracked/home/.zshrc", &edited)],
            &[],
            &[("tracked/home/.zshrc", rec(Some(&local), None, Some(&local)))],
        );
        assert_eq!(
            plans[0].conflict.as_ref().map(|c| c.kind),
            Some(ConflictKind::DeleteModify)
        );
    }

    #[test]
    fn rows_one_two_three() {
        // row 1: nothing changed on either side
        let plans = run(
            &[("config.toml", "x")],
            &[("config.toml", "x")],
            &[("config.toml", rec(Some("x"), Some("x"), Some("x")))],
        );
        assert!(plans.iter().all(|p| p.is_noop()));

        // row 2: local change publishes
        let plans = run(
            &[("config.toml", "y")],
            &[("config.toml", "x")],
            &[("config.toml", rec(Some("x"), Some("x"), Some("x")))],
        );
        let plan = &plans[0];
        assert_eq!(plan.publish, Some(Some(obj("y"))));
        assert!(plan.apply.is_none());
        assert_eq!(plan.next.acknowledged, Some(obj("y")));
        assert_eq!(plan.next.reconciled, Some(obj("y")));

        // row 3: upstream change applies
        let plans = run(
            &[("config.toml", "x")],
            &[("config.toml", "z")],
            &[("config.toml", rec(Some("x"), Some("x"), Some("x")))],
        );
        let plan = &plans[0];
        assert!(plan.publish.is_none());
        assert_eq!(plan.apply, Some(Some(obj("z"))));
        assert_eq!(plan.next.reconciled, Some(obj("z")));
    }

    #[test]
    fn adoption_and_deletions() {
        // local only: published and adopted
        let plans = run(&[("tracked/home/.zshrc", "s")], &[], &[]);
        assert_eq!(plans[0].publish, Some(Some(obj("s"))));
        assert_eq!(plans[0].next.acknowledged, Some(obj("s")));

        // remote only: applied
        let plans = run(&[], &[("tracked/home/.vimrc", "t")], &[]);
        assert_eq!(plans[0].apply, Some(Some(obj("t"))));

        // both, different, no base: needs adoption
        let plans = run(&[("config.toml", "a")], &[("config.toml", "b")], &[]);
        assert_eq!(
            plans[0].conflict.as_ref().map(|c| c.kind),
            Some(ConflictKind::NeedsAdoption)
        );

        // local deletion of an unchanged upstream file publishes the deletion
        let plans = run(
            &[],
            &[("config.toml", "x")],
            &[("config.toml", rec(Some("x"), Some("x"), Some("x")))],
        );
        assert_eq!(plans[0].publish, Some(None));

        // upstream deletion while local changed: delete/modify
        let plans = run(
            &[("config.toml", "y")],
            &[],
            &[("config.toml", rec(Some("x"), Some("x"), Some("x")))],
        );
        assert_eq!(
            plans[0].conflict.as_ref().map(|c| c.kind),
            Some(ConflictKind::DeleteModify)
        );
    }
    use crate::history::manifest::{Enrollment, Manifest};
    use crate::history::sync::files::{self, decrypt};

    const ENCRYPTED_FILES: usize = 40;

    /// A history of encrypted files, each sealed to one identity this
    /// process holds, plus the commit that records them.
    fn encrypted_history() -> (
        tempfile::TempDir,
        HistoryRepo,
        age::x25519::Identity,
        String,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let key = age::x25519::Identity::generate();
        let recipients: Vec<Box<dyn age::Recipient + Send>> = vec![Box::new(key.to_public())];
        let entries: Vec<(String, String, String)> = (0..ENCRYPTED_FILES)
            .map(|index| {
                let path = format!("home/files/file-{index}"); // portable-home-ok
                let encoded = files::encode(
                    &path,
                    "100644",
                    format!("contents {index}").as_bytes(),
                    "test",
                    &recipients,
                )
                .unwrap();
                ("100644".into(), repo.hash_blob(&encoded).unwrap(), path)
            })
            .collect();
        let tree = repo.write_tree(&entries).unwrap();
        let tree = Manifest {
            enrollment: vec![Enrollment {
                path: "home/files".into(), // portable-home-ok
                autosave: true,
                encrypt: true,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            recipients: vec![key.to_public().to_string()],
            ..Default::default()
        }
        .write(&repo, &tree)
        .unwrap();
        let commit = repo.commit_tree(&tree, vec![], "encrypted files").unwrap();
        (tmp, repo, key, commit)
    }

    /// Reading one upstream listing opens the repository a handful of times,
    /// not once per encrypted file, and a second read of the same head
    /// decrypts nothing again.
    #[test]
    fn upstream_read_opens_the_repository_once() {
        use age::secrecy::ExposeSecret;
        let (_tmp, repo, key, commit) = encrypted_history();
        let mut environment = mise_util::testing::EnvVarGuard::new();
        environment.set("MISE_AGE_KEY", key.to_string().expose_secret());

        crate::history::shadow::reset_gix_opens();
        let first = upstream(&repo, Some(&commit)).unwrap();
        let first_opens = crate::history::shadow::gix_opens();
        assert_eq!(
            first
                .files
                .keys()
                .filter(|path| path.starts_with("home/files/"))
                .count(),
            ENCRYPTED_FILES,
            "{first:?}"
        );
        assert!(
            first_opens <= 4,
            "one listing of {ENCRYPTED_FILES} encrypted files opened the repository {first_opens} times"
        );

        crate::history::shadow::reset_gix_opens();
        let second = upstream(&repo, Some(&commit)).unwrap();
        let second_opens = crate::history::shadow::gix_opens();
        assert_eq!(second.files, first.files);
        assert!(
            second_opens <= 4,
            "a second listing opened the repository {second_opens} times and decrypted again"
        );
    }

    /// A cached decryption answers only the path it was opened for. The
    /// same ciphertext under another path is still read, and refused.
    #[test]
    fn a_cached_decryption_is_refused_under_another_path() {
        use age::secrecy::ExposeSecret;
        let (_tmp, repo, key, commit) = encrypted_history();
        let mut environment = mise_util::testing::EnvVarGuard::new();
        environment.set("MISE_AGE_KEY", key.to_string().expose_secret());
        let listing = upstream(&repo, Some(&commit)).unwrap();
        let (path, decrypted) = listing
            .files
            .iter()
            .find(|(path, _)| path.starts_with("home/files/")) // portable-home-ok
            .unwrap();
        let sealed = repo.object_at(&commit, path).unwrap().unwrap();
        assert_eq!(&decrypt(&repo, path, &sealed, false).unwrap(), decrypted);
        let err = decrypt(&repo, "home/files/other", &sealed, false).unwrap_err(); // portable-home-ok
        assert!(
            err.to_string().contains("does not match its path"),
            "{err:#}"
        );
    }
}
