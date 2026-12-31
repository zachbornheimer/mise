//! `[history.check]`: commands a file must pass before it is published.
//!
//! A line merge can succeed and still produce a file nothing can load, such as
//! two identical additions that declare the same name twice. The check runs on
//! the version about to be published, so no other machine receives it.

use eyre::{Result, bail};
use indexmap::IndexMap;

use super::files;
use super::layout::Roots;
use crate::history::replay::{reload_glob, reload_path};
use crate::history::shadow::HistoryRepo;

/// Fails when a file that `commit` would publish over `upstream` does not pass
/// every check whose glob matches it. Only changed files are read, so a file
/// another machine already published never holds this one.
pub(super) fn verify(
    repo: &HistoryRepo,
    upstream: Option<&str>,
    commit: &str,
    checks: &IndexMap<String, String>,
) -> Result<()> {
    if checks.is_empty() {
        return Ok(());
    }
    let matchers = checks
        .iter()
        .map(|(glob, command)| match reload_glob(glob) {
            Some(matcher) => Ok((matcher, command)),
            // a check that cannot run must not pass for one that did
            None => bail!("invalid [history.check] glob {glob:?}"),
        })
        .collect::<Result<Vec<_>>>()?;
    let from = upstream
        .map(|upstream| repo.output_tree_of(upstream))
        .transpose()?;
    let to = repo.output_tree_of(commit)?;
    let roots = Roots::current();
    let mut failures = vec![];
    for change in repo.changes(from.as_deref(), &to)? {
        let located = roots.locate(&change.path);
        let Some(local) = located.path().map(reload_path) else {
            continue;
        };
        let mut commands = matchers
            .iter()
            .filter(|(matcher, _)| matcher.is_match(&local))
            .peekable();
        if commands.peek().is_none() {
            continue;
        }
        // a deleted path has no object left to check
        let Some(mut object) = repo.object_at(&to, &change.path)? else {
            continue;
        };
        if files::is_envelope(repo, &object)? {
            object = files::decrypt(repo, &change.path, &object, false)?;
        }
        if !matches!(object.0.as_str(), "100644" | "100755") {
            continue;
        }
        let Some(name) = local.file_name() else {
            continue;
        };
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(name);
        std::fs::write(&file, repo.cat_object(&object.1)?)?;
        for (_, command) in commands {
            let (shell, flag) = if cfg!(windows) {
                ("cmd", "/C")
            } else {
                ("sh", "-c")
            };
            let output = std::process::Command::new(shell)
                .args([flag, command.as_str()])
                .env("MISE_CHECK_FILE", &file)
                .stdin(std::process::Stdio::null())
                .output()?;
            if !output.status.success() {
                // linters and type checkers report on either stream
                let report = [output.stdout, output.stderr].concat();
                failures.push(format!(
                    "{} fails `{command}` ({}):\n{}",
                    change.path,
                    output.status,
                    String::from_utf8_lossy(&report).trim()
                ));
            }
        }
    }
    if !failures.is_empty() {
        bail!(
            "not publishing: fix these files, then sync again\n{}",
            failures.join("\n")
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::files::encrypt;
    use super::*;
    use crate::history::shadow::Overlay;
    use age::secrecy::ExposeSecret;

    const PATH: &str = "home/hooks/transcript.ts";

    fn commit_of(repo: &HistoryRepo, object: (String, String), parents: Vec<&str>) -> String {
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: PATH.into(),
                    object: Some(object),
                }],
            )
            .unwrap();
        repo.commit_tree(&tree, parents, "version").unwrap()
    }

    #[test]
    fn a_published_file_must_pass_its_check_even_when_encrypted() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let key = age::pq::Identity::generate();
        let mut environment = mise_util::testing::EnvVarGuard::new();
        environment.set("MISE_AGE_KEY", key.to_string().expose_secret());
        let recipients: Vec<Box<dyn age::Recipient + Send>> = vec![Box::new(key.to_public())];
        let sealed = |content: &str| {
            let plain = (
                "100644".to_string(),
                repo.transient_blob_id(content.as_bytes()).unwrap(),
            );
            encrypt(&repo, PATH, &plain, "scheme", &recipients).unwrap()
        };
        let checks: IndexMap<String, String> = [(
            "~/**/*.ts".to_string(),
            r#"! grep -q TWICE "$MISE_CHECK_FILE" || { echo declared twice >&2; printf 'on %s\n' stdout; false; }"#
                .to_string(),
        )]
        .into();

        let base = commit_of(&repo, sealed("once\n"), vec![]);
        let broken = commit_of(&repo, sealed("TWICE\n"), vec![&base]);
        let error = verify(&repo, Some(&base), &broken, &checks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("transcript.ts"), "{error}");
        assert!(error.contains("declared twice"), "{error}");
        // many linters and type checkers report on stdout
        assert!(error.contains("on stdout"), "{error}");
        // a first publication has no upstream and checks every file
        assert!(verify(&repo, None, &broken, &checks).is_err());

        let repaired = commit_of(&repo, sealed("once again\n"), vec![&broken]);
        verify(&repo, Some(&broken), &repaired, &checks).unwrap();
        // what another machine already published does not hold this one
        verify(&repo, Some(&broken), &broken, &checks).unwrap();
        let unmatched: IndexMap<String, String> =
            [("~/**/*.py".to_string(), "false".to_string())].into();
        verify(&repo, Some(&base), &broken, &unmatched).unwrap();
    }
}
