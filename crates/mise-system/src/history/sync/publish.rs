//! Publish the ordinary local branch, never a filtered publication history.

use eyre::{Result, bail};
use std::collections::BTreeSet;

use super::graph::Heads;
use super::network::{PushOutcome, Remote};
use crate::history::shadow::HistoryRepo;
use crate::history::store::Trigger;

/// Reconciliation and complete live application must precede publication.
/// A merge that still changes this machine's saved tree needs another pull.
pub(crate) fn build(
    repo: &HistoryRepo,
    upstream: Option<&str>,
    expected_local: Option<&str>,
    accepted: &BTreeSet<String>,
    allow_plaintext_history: bool,
) -> Result<Option<String>> {
    let heads = Heads::read(repo)?;
    if heads.local.as_deref() != expected_local {
        bail!("local saved history changed while planning; reconcile again");
    }
    if heads.remote.as_deref() != upstream {
        bail!("origin changed while preparing publication; reconcile again");
    }
    let Some(local) = &heads.local else {
        return Ok(None);
    };
    if heads.remote.as_ref() == Some(local) {
        return Ok(None);
    }
    let tree = repo.output_tree_of(local)?;
    if let Some(remote) = &heads.remote {
        if !publication_adds_a_change(repo, local, remote)? {
            return Ok(None);
        }
        if heads.base.as_ref() == Some(remote)
            && let Some(tip) = publishable_tip(repo, local, remote)?
            && tip != *local
        {
            // Only local bookkeeping checkpoints follow the tip; publish it
            // without moving local history or inventing another commit.
            audit(repo, &tip, upstream, allow_plaintext_history)?;
            return Ok(Some(tip));
        }
    }
    if let Some(remote) = &heads.remote
        && heads.base.as_ref() != Some(remote)
    {
        let (mut merged, mut conflicts) = repo.merge_tree(local, remote)?;
        // Enrollment is a keyed inventory, not arbitrary JSON text. Git's
        // line merge can conflict on independent additions or combine policy
        // changes into invalid metadata. Validate its structured merge first.
        if let Some(base) = &heads.base {
            use crate::history::manifest::Manifest;
            if let (Some(base), Some(ours), Some(theirs)) = (
                Manifest::read(repo, base)?,
                Manifest::read(repo, local)?,
                Manifest::read(repo, remote)?,
            ) {
                merged = Manifest::merge(&base, &ours, &theirs)?.write(repo, &merged)?;
                conflicts.retain(|path| path != crate::history::manifest::PATH);
            }
        }
        let unresolved: Vec<_> = conflicts
            .iter()
            .filter(|path| !accepted.contains(*path))
            .collect();
        if !unresolved.is_empty() {
            bail!(
                "sync paused: resolve conflicts across the complete repository before publication: {}",
                unresolved
                    .into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // Accepted choices were validated against saved, live, and remote
        // versions. Carry their already-encrypted saved objects, not a new
        // plaintext publication representation.
        let overlays = conflicts
            .into_iter()
            .map(|path| {
                Ok(crate::history::shadow::Overlay {
                    object: repo.object_at(local, &path)?,
                    path,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let merged = repo.compose(&merged, &overlays)?;
        if merged != tree {
            bail!(
                "incoming setup has not been completely applied; run `mise dot pull` before publishing"
            );
        }
    }
    let Some(candidate) = heads.candidate(repo, &tree)? else {
        return Ok(None);
    };
    audit(repo, &candidate.commit, upstream, allow_plaintext_history)?;
    candidate.adopt(repo)?;
    Ok(Some(candidate.commit))
}

fn audit(
    repo: &HistoryRepo,
    commit: &str,
    upstream: Option<&str>,
    allow_plaintext_history: bool,
) -> Result<()> {
    if !allow_plaintext_history {
        super::files::audit_history(repo, commit, &Default::default())?;
        super::secrets::audit_unpublished(
            repo,
            commit,
            upstream,
            &mise_settings::Settings::get().history.allow_secret_values,
        )?;
    }
    Ok(())
}

/// Whether publication would add anything the origin should receive. A chain
/// of local bookkeeping commits ending at the origin's tree adds nothing.
fn publication_adds_a_change(repo: &HistoryRepo, local: &str, remote: &str) -> Result<bool> {
    if repo.output_tree_of(local)? != repo.output_tree_of(remote)? {
        return Ok(true);
    }
    for commit in repo.rev_list_after(local, remote)? {
        if !is_bookkeeping(repo, &commit)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A commit that changed no file against one of its parents (including a merge
/// that only adopts one side). An agent's save is never bookkeeping: it records
/// who did the work, and its caller waits for that record to be published.
fn is_bookkeeping(repo: &HistoryRepo, commit: &str) -> Result<bool> {
    let tree = repo.output_tree_of(commit)?;
    for parent in repo.parents_of(commit)? {
        if repo.output_tree_of(&parent)? == tree {
            return Ok(repo.read_meta(commit)?.trigger != Trigger::Agent);
        }
    }
    Ok(false)
}
/// The newest local commit after `remote` that is not bookkeeping or
/// carries a merge. Commits after it are single-parent checkpoints whose tree
/// matches their parent, so the origin already holds their bytes. `None` means
/// every local commit after `remote` is one of those checkpoints.
fn publishable_tip(repo: &HistoryRepo, local: &str, remote: &str) -> Result<Option<String>> {
    let mut cursor = local.to_string();
    while cursor != remote {
        let parents = repo.parents_of(&cursor)?;
        if parents.len() != 1 || !is_bookkeeping(repo, &cursor)? {
            return Ok(Some(cursor));
        }
        cursor = parents[0].clone();
    }
    Ok(None)
}

pub(crate) fn push(
    remote: &Remote<'_>,
    branch: &str,
    commit: &str,
    upstream_commit: Option<&str>,
) -> Result<PushOutcome> {
    remote.push(
        &[format!("{commit}:refs/heads/{branch}")],
        Some((branch, upstream_commit)),
    )
}

#[cfg(test)]
mod tests {
    use super::super::network::UPSTREAM_REF;
    use super::*;
    use crate::history::shadow::Overlay;

    #[test]
    fn publication_reuses_the_whole_local_history() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: "README.md".into(),
                    object: Some((
                        "100644".into(),
                        repo.hash_blob(b"manually maintained").unwrap(),
                    )),
                }],
            )
            .unwrap();
        let before = repo.commit_tree(&tree, vec![], "before").unwrap();
        let after = repo.commit_tree(&tree, vec![&before], "after").unwrap();
        repo.update_history_head(&after, None).unwrap();
        assert_eq!(
            build(&repo, None, Some(&after), &Default::default(), false).unwrap(),
            Some(after.clone())
        );
        assert_eq!(
            repo.rev_list(&after, usize::MAX).unwrap(),
            vec![after.clone(), before]
        );
        assert!(repo.list_refs("refs/setup/").unwrap().is_empty());
        repo.update_ref(UPSTREAM_REF, &after, None).unwrap();
        assert_eq!(
            build(
                &repo,
                Some(&after),
                Some(&after),
                &Default::default(),
                false
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn complete_tree_merge_blocks_unapplied_repository_files() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let tree = repo.empty_object("tree").unwrap();
        let base = repo.commit_tree(&tree, vec![], "base").unwrap();
        let local = repo
            .commit_tree(&tree, vec![&base], "local boundary")
            .unwrap();
        let incoming = repo
            .compose(
                &tree,
                &[Overlay {
                    path: "README.md".into(),
                    object: Some(("100644".into(), repo.hash_blob(b"incoming").unwrap())),
                }],
            )
            .unwrap();
        let remote = repo.commit_tree(&incoming, vec![&base], "remote").unwrap();
        repo.update_history_head(&local, None).unwrap();
        repo.update_ref(UPSTREAM_REF, &remote, None).unwrap();
        for allow_plaintext_history in [false, true] {
            assert!(
                build(
                    &repo,
                    Some(&remote),
                    Some(&local),
                    &Default::default(),
                    allow_plaintext_history,
                )
                .unwrap_err()
                .to_string()
                .contains("completely applied")
            );
        }
        assert_eq!(repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap(), Some(local));
        assert_eq!(repo.ref_oid(UPSTREAM_REF).unwrap(), Some(remote));
    }
}
