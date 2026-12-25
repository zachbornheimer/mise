//! Sharing configuration through one setup repository: the origin
//! (`origin`), the versioned marker (`format`), the portable branch layout
//! (`layout`), network commands with the user's git configuration
//! (`network`), what is shareable now (`share`), the per-path transition
//! table (`reconcile`), publication from mise's bare repository
//! (`publish`), shared-file encryption (`files`), explicit application (`apply`),
//! operational sync state (`state`), and the orchestrating `sync`
//! run.

use eyre::{Result, bail};

pub mod apply;
mod directories;
<<<<<<< 4b6d238d5176fe822e94c4aee71c25e067280219
<<<<<<< 70977f98fd0d9f5e9ccd54eddd7dbd9ff5cf58e8
pub mod files;
||||||| b64be56d2
pub(crate) mod files;
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
pub mod files;
||||||||| b64be56d2
pub(crate) mod files;
=========
=======
>>>>>>> origin/fix/audit-pinned-publish-bounded
mod envelope_verdicts;
<<<<<<< 4b6d238d5176fe822e94c4aee71c25e067280219
pub(crate) mod files;
>>>>>>> origin/perf/dotfiles-envelope-verdict-cache
||||||| merged common ancestors
pub(crate) mod files;
>>>>>>>>> Temporary merge branch 2
=======
pub mod files;
>>>>>>> origin/fix/audit-pinned-publish-bounded
pub(crate) mod format;
pub(crate) mod graph;
mod key_merge;
pub mod layout;
#[cfg(test)]
mod merge_by_key;
pub mod network;
#[cfg(test)]
mod normalized_equal;
pub mod onboard;
pub mod origin;
mod preflight;
pub(crate) mod publish;
pub mod publish_skip_reason;
pub mod reconcile;
pub mod run;
pub(crate) mod secrets;
pub(crate) mod share;
pub(crate) mod state;

/// `settings.history.sync`: what the watcher does on its own. Explicit
/// commands (`sync`, `pull`) work the same in every mode except that
/// `fetch-only` never publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// The watcher publishes after saves, fetches periodically, and applies
    /// incoming changes once the complete setup is free of conflicts.
    Sync,
    /// The watcher fetches periodically; nothing is ever published and no
    /// live file changes without `pull`.
    FetchOnly,
    /// No automatic network activity: `sync` and `pull` on request only.
    Manual,
}

/// What a mode does in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Automatic {
    pub publish: bool,
    pub fetch: bool,
    pub apply: bool,
}

impl SyncMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "sync" => Ok(Self::Sync),
            "fetch-only" => Ok(Self::FetchOnly),
            "manual" => Ok(Self::Manual),
            other => bail!("unknown history.sync mode {other:?}; use sync, fetch-only, or manual"),
        }
    }

    pub fn current() -> Result<Self> {
        Self::parse(&mise_settings::Settings::get().history.sync)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::FetchOnly => "fetch-only",
            Self::Manual => "manual",
        }
    }

    pub(crate) fn publishes(self) -> bool {
        self != Self::FetchOnly
    }

    pub(crate) fn automatic(self) -> Automatic {
        match self {
            Self::Sync => Automatic {
                publish: true,
                fetch: true,
                apply: true,
            },
            Self::FetchOnly => Automatic {
                publish: false,
                fetch: true,
                apply: false,
            },
            Self::Manual => Automatic {
                publish: false,
                fetch: false,
                apply: false,
            },
        }
    }

    /// What the mode does and does not do, disclosed when connecting.
    pub(crate) fn disclosure(self) -> &'static str {
        match self {
            Self::Sync => {
                "sync: the watcher publishes saved commits and fetches periodically. Any conflict pauses publication and incoming application for the entire setup; local commits and fetching continue. Incoming changes are preflighted together and applied with a protective checkpoint and recovery journal. Applying never runs `mise bootstrap` or renders templates. Run `mise bootstrap` when the new declarations need to be applied."
            }
            Self::FetchOnly => {
                "fetch-only: the watcher only fetches the origin branch. Nothing is ever published, and no live file changes unless you run `mise dot pull`."
            }
            Self::Manual => {
                "manual: no automatic network activity. `mise dot sync` publishes and fetches, and `mise dot pull` applies, when you run them."
            }
        }
    }
}
