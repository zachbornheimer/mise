//! The bare repository mise owns under `$MISE_STATE_DIR/history/repo.git`.
//!
//! Tracked-file versions form ordinary parented commits on the local branch.
//! The files are the commit tree itself, not a snapshot wrapper. Boundary
//! metadata is recorded in a commit-message trailer, never a recovery tree.
//!
//! Files are captured as raw blobs under a scratch index from literal
//! pathspecs mise's own walker produced: the root's `.gitignore` is bypassed
//! on purpose (an ignored file is often exactly the secret a rollback must
//! restore), git never indexes a `.git` component so the user's own
//! repositories are untouched, and nested repositories become gitlinks
//! rather than content. The user's checkouts and indexes are never touched.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};

use eyre::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use super::store::{Checkpoint, RootRecord, repo_dir_in};
use mise_util::file::display_path;
use mise_util::git::{GitPlumbing, PlumbingCall};

/// Regular files above this size are left out of a snapshot.
pub(crate) const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// An entry with more files than this is cut short.
pub(crate) const MAX_FILES: u64 = 100_000;
/// An entry with more bytes than this is cut short.
pub(crate) const MAX_BYTES: u64 = 1024 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static READ_META_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static GIX_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CAPTURE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATS_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOB_HEADER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_read_meta_calls() {
    READ_META_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn read_meta_calls() -> usize {
    READ_META_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_gix_opens() {
    GIX_OPENS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn gix_opens() -> usize {
    GIX_OPENS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_capture_reads() {
    CAPTURE_READS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn capture_reads() -> usize {
    CAPTURE_READS.with(std::cell::Cell::get)
}
#[cfg(test)]
pub(crate) fn reset_stats_writes() {
    STATS_WRITES.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn stats_writes() -> usize {
    STATS_WRITES.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_blob_header_reads() {
    BLOB_HEADER_READS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn blob_header_reads() -> usize {
    BLOB_HEADER_READS.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static MANIFEST_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many distinct manifests a metadata walk has resolved: the work
/// [`ManifestCache`] exists to do once, not once per checkpoint.
#[cfg(test)]
pub(crate) fn reset_manifest_resolutions() {
    MANIFEST_RESOLUTIONS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn manifest_resolutions() -> usize {
    MANIFEST_RESOLUTIONS.with(std::cell::Cell::get)
}

/// One top-level root of a snapshot tree and the files to add under it,
/// relative to `path`.
#[derive(Clone, Debug)]
pub struct CaptureRoot {
    pub label: String,
    pub path: PathBuf,
    pub files: Vec<PathBuf>,
    pub bytes: u64,
}

#[derive(Debug)]
pub(crate) struct CaptureResult {
    /// The snapshot tree (empty tree when nothing was captured).
    pub tree: String,
    pub roots: Vec<RootRecord>,
    pub warnings: Vec<String>,
    /// Files which were discovered but could not be read. They are not deletions.
    pub omitted: Vec<super::store::PathReason>,
    /// Content reads the operating system refused. A subset of `omitted`.
    pub permission_denied: Vec<super::store::PathReason>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub oid: String,
    pub size: Option<u64>,
    pub path: String,
}

#[derive(Debug, Default)]
pub struct DiffOpts {
    /// Full patch instead of a per-file summary.
    pub patch: bool,
    /// Write the diff to the terminal as git produces it instead of
    /// returning it: `output` comes back empty.
    pub stream: bool,
    pub color: bool,
    /// Restrict the comparison to a path inside each tree.
    pub paths: Option<(String, String)>,
    /// What the two trees are, such as `checkpoint 2`, to say which one could
    /// not be decrypted.
    pub sides: Option<(String, String)>,
}

#[derive(Debug)]
pub struct DiffResult {
    pub output: Vec<u8>,
    pub changed: bool,
}

/// One path replaced inside a composed tree.
#[derive(Clone, Debug)]
pub(crate) struct Overlay {
    /// Path inside the tree (`home/.config/app/state.json`).
    pub path: String,
    /// `(mode, oid)` to put there, or `None` to leave the path absent.
    pub object: Option<(String, String)>,
}

/// One changed path between two snapshot trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    /// `A`, `M`, `D`, or `T`.
    pub status: char,
    /// Path inside the snapshot tree (`home/.zshrc`).
    pub path: String,
}

#[derive(Debug)]
pub struct HistoryRepo {
    git: GitPlumbing,
    /// Comparison and decrypted bytes live only for this process. They must
    /// never become objects merely because a preflight or diff read them.
    transient: std::sync::Mutex<TransientObjects>,
    /// Learned on the first open and reused: a blob id computed from bytes
    /// does not need the object database open again.
    object_hash: std::sync::Mutex<Option<gix::hash::Kind>>,
}

#[derive(Default)]
struct TransientObjects {
    blobs: BTreeMap<String, Vec<u8>>,
<<<<<<< 478931d8361d31c656eedad0951a11afeef97df5
    /// Ciphertext object -> the path it was opened for, and what it opened to.
    /// The path is part of the key: the same blob under another path is not a hit.
    decrypted: BTreeMap<String, (String, (String, String))>,
||||||| acb8a1f34
    decrypted: BTreeMap<String, (String, String)>,
=======
    decrypted: BTreeMap<String, (String, String)>,
    /// Parsed manifests by the full object id they were read at. An id names
    /// its content for good, so a hit never goes stale; a sync plan reads the
    /// same head's manifest once per path, and each read would otherwise
    /// reopen the repository.
    manifests: BTreeMap<String, super::manifest::Manifest>,
>>>>>>> origin/perf/dot-watch-single-open
}

impl std::fmt::Debug for TransientObjects {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransientObjects")
            .field("blob_count", &self.blobs.len())
            .field("decrypted_count", &self.decrypted.len())
            .finish_non_exhaustive()
    }
}

/// A replaceable index, not history: enough to reuse randomized ciphertext
/// when a live file and its recipients have not changed. Never published.
#[derive(Deserialize, Serialize)]
struct EncryptionCacheEntry {
    fingerprint: String,
    mode: String,
    scheme: String,
    oid: String,
}

/// A replaceable index, not history: the size, mode and modification time
/// every tracked file had when this history last captured it, so a file that
/// has not changed is not read, hashed and compressed again. It lives beside
/// `encryption.json` in this machine's own `index/`, and is never published.
#[derive(Default, Deserialize, Serialize)]
struct CaptureStats {
    /// The second this cache was written. `git`'s racy-timestamp rule: a file
    /// whose recorded time is at or after this moment can have changed since
    /// without its time moving, so it is read again rather than reused.
    #[serde(default)]
    written: i64,
    #[serde(default)]
    files: BTreeMap<String, CaptureStat>,
    /// Whether anything above changed since the load: a capture that changed
    /// nothing must not rewrite and fsync this file.
    #[serde(skip)]
    dirty: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct CaptureStat {
    size: u64,
    mtime_ns: i64,
    /// The inode and status-change time: a copy that keeps a file's size and
    /// modification time still gets a new inode, and writing it (or setting
    /// its time back) moves the status-change time. Zero where the platform
    /// does not report them, and then not compared.
    #[serde(default)]
    ino: u64,
    #[serde(default)]
    ctime_ns: i64,
    mode: String,
    oid: String,
    /// The recipient set an encrypted entry's `oid` was made for; empty for a
    /// plain file.
    #[serde(default)]
    scheme: String,
    /// Whether `oid` is a ciphertext. A path whose policy changed is never
    /// reused across that change: a plaintext blob must not stand in for an
    /// envelope, nor the reverse.
    #[serde(default)]
    encrypted: bool,
}

/// The modification time of `meta` in nanoseconds since the epoch, or -1 when
/// the platform cannot say: a file whose time is unknown is always read.
fn modification_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(-1)
}

/// The inode and status-change time of `meta`, or zero where the platform
/// cannot say them (they are then not compared).
#[cfg(unix)]
fn identity_of(meta: &std::fs::Metadata) -> (u64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        meta.ino(),
        meta.ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.ctime_nsec()),
    )
}

#[cfg(not(unix))]
fn identity_of(_meta: &std::fs::Metadata) -> (u64, i64) {
    (0, 0)
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}

/// The tree mode of `meta`: a symlink, or a file with its executable bit.
/// `None` for anything a capture must ask git about instead (a submodule).
fn tree_mode(meta: &std::fs::Metadata) -> Option<&'static str> {
    if meta.file_type().is_symlink() {
        return Some("120000");
    }
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(if meta.permissions().mode() & 0o100 != 0 {
            "100755"
        } else {
            "100644"
        })
    }
    #[cfg(not(unix))]
    {
        Some("100644")
    }
}

impl CaptureStats {
    /// The entry recorded for `live`, when its size, mode and time say its
    /// content has not changed since this history last captured it.
    fn recorded(
        &self,
        live: &Path,
        meta: &std::fs::Metadata,
        mode: &str,
        scheme: &str,
        encrypted: bool,
    ) -> Option<&CaptureStat> {
        let entry = self.files.get(live.to_str()?)?;
        if entry.encrypted != encrypted
            || entry.mode != mode
            || entry.scheme != scheme
            || entry.size != meta.len()
            || entry.mtime_ns != modification_ns(meta)
        {
            return None;
        }
        let (ino, ctime_ns) = identity_of(meta);
        if (ino != 0 || ctime_ns != 0) && (entry.ino != ino || entry.ctime_ns != ctime_ns) {
            return None;
        }
        if self.written <= 0
            || entry.mtime_ns < 0
            || entry.mtime_ns / 1_000_000_000 + 2 > self.written
        {
            return None;
        }
        Some(entry)
    }

    fn remember(
        &mut self,
        live: &Path,
        meta: &std::fs::Metadata,
        mode: &str,
        scheme: &str,
        encrypted: bool,
        oid: &str,
    ) {
        let Some(key) = live.to_str() else {
            return;
        };
        let mtime_ns = modification_ns(meta);
        if mtime_ns < 0 {
            return;
        }
        let (ino, ctime_ns) = identity_of(meta);
        let entry = CaptureStat {
            size: meta.len(),
            mtime_ns,
            ino,
            ctime_ns,
            mode: mode.into(),
            oid: oid.into(),
            scheme: scheme.into(),
            encrypted,
        };
        // An entry that already says this needs no write: rewriting and
        // fsyncing this file for a capture that changed nothing cost the
        // concurrent case, ten saves took 8.80 s against 6.08 s without this
        // cache (2026-11-20).
        if self.files.get(key) != Some(&entry) {
            self.files.insert(key.to_string(), entry);
            self.dirty = true;
        }
    }
}

/// A scratch git index belonging to one call, removed when that call ends.
///
/// Compositions run concurrently inside a single process: the dotfiles
/// watcher saves a checkpoint on its own thread while the synchronization
/// it started plans on another. Naming the scratch index after the process
/// alone let those share one file, and a composition that reset the index
/// under another discarded every entry the other had inserted so far. The
/// tree written from what was left dropped a sorted prefix of its paths,
/// which a checkpoint then recorded as deliberate deletions and published
/// to every other machine.
#[cfg(test)]
struct ScratchIndex {
    path: PathBuf,
    owner: PathBuf,
    /// Held for as long as this composition runs, so another process can
    /// tell it apart from one whose process is gone. Taken before the
    /// index is used and released in [`Drop`].
    lock: Option<fslock::LockFile>,
}

/// Distinguishes this process's scratch indexes from every other
/// process's, for as long as this process runs. A process id would not:
/// the system reuses them, so a name built from one can collide with a
/// name an earlier process is still using.
#[cfg(test)]
fn scratch_nonce() -> &'static str {
    static NONCE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("{:032x}", rand::random::<u128>()));
    &NONCE
}

#[cfg(test)]
impl ScratchIndex {
    /// A scratch index in `dir`, distinct from every other live one.
    fn new(dir: &Path, purpose: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        sweep_scratch_indexes(dir);
        let path = dir.join(format!(
            "mise-index-{}-{purpose}-{}",
            scratch_nonce(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut owner = path.clone().into_os_string();
        owner.push(".owner");
        let owner = PathBuf::from(owner);
        let _ = std::fs::remove_file(&path);
        let lock = mise_util::lock_file::LockFile::at(&owner)
            .try_lock()
            .ok()
            .flatten();
        if lock.is_none() {
            // never leave behind an owner file this composition does not
            // hold: a sweep would lock it, read the composition as ended,
            // and remove the index out from under it. Without one the
            // index cannot be judged, so it is kept instead.
            let _ = std::fs::remove_file(&owner);
        }
        Self { path, owner, lock }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        // release before removing: Windows refuses to remove a file whose
        // lock handle is still open
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.owner);
    }
}

/// Removes scratch indexes, and the `.owner` and git `.lock` files beside
/// them, that were left behind by a process killed mid-composition.
///
/// Runs once per directory, before that directory has handed out a scratch
/// index of this process's own.
///
/// The owner file decides. A composition takes its lock before git writes
/// the index and holds it until the composition ends; the kernel releases
/// it when the process dies, and keeps holding it while the process is
/// merely stopped or its machine suspended. So a lock this process can
/// take means the owner is gone. Anything that cannot be judged is left
/// alone: no owner file, an owner still locked, or no index written yet.
/// Guessing from age instead would eventually delete the index of a
/// composition suspended midway and truncate the very snapshot this all
/// exists to protect.
#[cfg(test)]
fn sweep_scratch_indexes(dir: &Path) {
    use std::sync::{LazyLock, Mutex};

    static SWEPT: LazyLock<Mutex<BTreeSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(BTreeSet::new()));

    let Ok(mut swept) = SWEPT.lock() else { return };
    if !swept.insert(dir.to_path_buf()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut indexes: BTreeSet<String> = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("mise-index-") {
            continue;
        }
        // an index and its adjuncts belong to one composition
        let index = name
            .strip_suffix(".owner")
            .or_else(|| name.strip_suffix(".lock"))
            .unwrap_or(&name);
        indexes.insert(index.to_string());
    }
    for index in indexes {
        let path = dir.join(&index);
        let owner = dir.join(format!("{index}.owner"));
        if !path.exists() || !owner.exists() {
            continue;
        }
        let Ok(Some(reclaimed)) = mise_util::lock_file::LockFile::at(&owner).try_lock() else {
            continue;
        };
        // removed while the owner file stays locked, so nothing can take
        // this index back in between and lose the composition its own
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(dir.join(format!("{index}.lock")));
        // released first: Windows refuses to remove a file whose lock
        // handle is still open, and an owner file left with no index
        // beside it is one no later sweep looks at again
        drop(reclaimed);
        let _ = std::fs::remove_file(&owner);
    }
}

/// Keep content fingerprints useful for cache lookup without publishing a
/// dictionary-testable hash of a secret in the disposable cache.
fn encryption_cache_key(dir: &Path) -> Result<[u8; 32]> {
    use std::io::Write;

    super::store::create_private_dir(dir)?;
    let path = dir.join("encryption-cache.key");
    match std::fs::read(&path) {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| eyre::eyre!("invalid encryption cache key: {}", display_path(&path))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key: [u8; 32] = rand::random();
            let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
            temporary.write_all(&key)?;
            temporary.as_file().sync_all()?;
            match temporary.persist_noclobber(&path) {
                Ok(_) => Ok(key),
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    encryption_cache_key(dir)
                }
                Err(error) => Err(error.error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// One manifest, resolved against this machine's layout: the directory modes
/// its own governing streams own here, and the coverage its enrollment
/// declares before a checkpoint's own record is folded in.
///
/// **A manifest hardly ever changes, so a history holds a handful of them** —
/// 182 of 11,340 checkpoints on the store this was measured against.
/// Resolving one per checkpoint instead ran the enrollment's ownership search
/// for each of 1,462 saved permissions against 124 enrollments, once for every
/// commit in the history.
struct LocalManifest {
    /// The non-default permissions the manifest saved, by portable path.
    permissions: BTreeMap<String, u32>,
    /// Directory modes by the display path a checkpoint records.
    modes: BTreeMap<String, u32>,
    coverage: super::store::Coverage,
}

impl LocalManifest {
    fn of(manifest: super::manifest::Manifest) -> Result<Self> {
        let tracked = manifest.saved_tracking()?;
        let layout = super::sync::layout::Roots::current();
        let mut modes = BTreeMap::new();
        // only the record under the key that governs the path on this machine
        // counts, the same key the pull planner applies: another stream's
        // record for a directory whose governing stream has none (the default)
        // is not this checkpoint's mode
        for (portable, bits) in &manifest.permissions {
            if let Some(path) = layout.locate(portable).path()
                && super::tracked::governing_key(&layout, &tracked.entries, path).as_deref()
                    == Some(portable)
            {
                modes.insert(mise_util::file::display_path(path), *bits);
            }
        }
        let coverage = tracked.coverage(&super::tracked::Walk {
            entries: tracked.entries.clone(),
            ..Default::default()
        });
        Ok(Self {
            permissions: manifest.permissions,
            modes,
            coverage,
        })
    }
}

/// The manifests one walk over a history has resolved, by the blob that holds
/// them, so reading many checkpoints derives each distinct manifest once.
///
/// **The blob is the whole key.** What a manifest resolves to also depends on
/// this machine's roots, environments and machine name, but those are fixed
/// for the life of the process, so a cache that lives for one walk can key on
/// the manifest alone and still never hand a checkpoint another machine's
/// reading of it.
#[derive(Default)]
pub(crate) struct ManifestCache {
    resolved: BTreeMap<gix::ObjectId, Rc<LocalManifest>>,
}

impl ManifestCache {
    /// The tree's manifest, resolved — read and derived only the first time
    /// this walk meets the blob that holds it.
    fn resolve(&mut self, tree: &gix::Tree<'_>) -> Result<Option<Rc<LocalManifest>>> {
        let Some(entry) = super::manifest::Manifest::entry(tree)? else {
            return Ok(None);
        };
        let id = entry.object_id();
        if let Some(resolved) = self.resolved.get(&id) {
            return Ok(Some(resolved.clone()));
        }
        #[cfg(test)]
        MANIFEST_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let resolved = Rc::new(LocalManifest::of(super::manifest::Manifest::read_entry(
            &entry,
        )?)?);
        self.resolved.insert(id, resolved.clone());
        Ok(Some(resolved))
    }
}

impl HistoryRepo {
    pub const HISTORY_REF: &'static str = "refs/heads/main";
    /// A protective snapshot taken during a fresh adoption. It is this
    /// machine's recovery record, not a checkpoint of the shared setup:
    /// fetch and push name `main` only, so this ref never leaves the machine.
    pub(crate) const RECOVERY_REF: &'static str = "refs/mise-history/recovery";

    /// Keeps `commit` reachable without dropping an earlier recovery snapshot.
    /// Each adoption gets its own ref; undo names the commit, and a rebuilt
    /// index walks every ref under the prefix.
    pub(crate) fn retain_recovery(&self, commit: &str) -> Result<()> {
        let name = format!("{}/{}", Self::RECOVERY_REF, &commit[..12]);
        if self.ref_oid(&name)?.as_deref() == Some(commit) {
            return Ok(());
        }
        self.update_ref(&name, commit, None)
    }

    /// Drops the private ref of one recovery snapshot. Other adoptions keep
    /// theirs.
    pub(crate) fn release_recovery(&self, commit: &str) -> Result<()> {
        self.delete_ref(&format!("{}/{}", Self::RECOVERY_REF, &commit[..12]))
    }

    /// Every private adoption recovery tip. Its parent is published history,
    /// which the index already lists, so the remote ancestry is not walked.
    pub(crate) fn recovery_commits(&self) -> Result<Vec<(String, String)>> {
        let mut messages = vec![];
        let prefix = format!("{}/", Self::RECOVERY_REF);
        let repo = self.gix()?;
        for (name, oid) in self.list_refs(&prefix)? {
            if !name.starts_with(&prefix) {
                continue;
            }
            let object = repo.find_commit(gix::ObjectId::from_hex(oid.as_bytes())?)?;
            let message = String::from_utf8_lossy(object.message_raw()?.as_ref())
                .trim()
                .to_string();
            messages.push((oid, message));
        }
        Ok(messages)
    }

    const MATCHER_TRAILER: &'static str = "Mise-History-Matcher: ";
    pub(crate) const RECORD_TRAILER: &'static str = "Mise-History: ";
    /// Nothing mise stores is merged by Git's text merge: an encrypted path
    /// holds an envelope whose two sides are ciphertext, and the setup
    /// manifest is a keyed inventory. Git keeps one side of a conflicting path
    /// instead of writing markers into it, and mise resolves every such path
    /// from decrypted content before anything is committed.
    fn write_no_text_merge(git: &GitPlumbing) -> Result<()> {
        const LINE: &str = "* -merge";
        let dir = git.git_dir().join("info");
        let path = dir.join("attributes");
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if existing.lines().any(|line| line.trim() == LINE) {
            return Ok(());
        }
        super::store::create_private_dir(&dir)?;
        let mut content = existing;
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(LINE);
        content.push('\n');
        use std::io::Write;
        let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
        temporary.write_all(content.as_bytes())?;
        temporary.persist(&path).map_err(|err| err.error)?;
        Ok(())
    }

    pub fn path_in(state_dir: &Path) -> PathBuf {
        repo_dir_in(state_dir)
    }

    /// Opens the repository, creating it on first use. `Ok(None)` means no
    /// git binary mise is willing to run is available.
    pub(crate) fn open_or_init_in(state_dir: &Path) -> Result<Option<Self>> {
        Self::open_with(state_dir, true)
    }

    /// Opens the repository only if it exists; `Ok(None)` when it does not,
    /// or when git is unavailable.
    pub(crate) fn open_existing_in(state_dir: &Path) -> Result<Option<Self>> {
        Self::open_with(state_dir, false)
    }

    fn open_with(state_dir: &Path, create: bool) -> Result<Option<Self>> {
        if mise_util::git::plumbing_binary().is_none() {
            return Ok(None);
        }
        let git = GitPlumbing::new(Self::path_in(state_dir));
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
        let created = create && !git.exists();
        if create {
            git.init_bare()
                .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
        } else if !git.exists() {
            return Ok(None);
        }
||||||| 834d2f640
        git.init_bare()
            .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
=======
        git.init_bare()
            .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
        git.init_bare()
            .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
=======
        let created = create && !git.exists();
        if create {
            git.init_bare()
                .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
        } else if !git.exists() {
            return Ok(None);
        }
>>>>>>> origin/local/assembly-api-repair
        // Written before anything reads or merges this history: a repository
        // created before this existed gains it on its next open here.
        Self::write_no_text_merge(&git).wrap_err_with(|| {
            format!(
                "recording merge attributes in {}",
                display_path(git.git_dir())
            )
        })?;
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
||||||| merged common ancestors
||||||||| abb46aeb8
        git.init_bare()
            .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
=========
        let created = create && !git.exists();
        if create {
            git.init_bare()
                .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
        } else if !git.exists() {
            return Ok(None);
        }
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
        // the binary may exist and still be unusable (a stub, a broken
        // install): probe it once so callers can say capture is unavailable
        git.run(PlumbingCall::new(["rev-parse", "--is-bare-repository"]))
            .wrap_err_with(|| format!("opening {}", display_path(git.git_dir())))?;
        let repo = Self {
            git,
            transient: Default::default(),
            object_hash: Default::default(),
        };
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< 22a7cd69240fc90059bcdaca846a154218644edf
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
        repo.disable_text_merges()?;
||||||||| abb46aeb8
=========
=======
>>>>>>> origin/local/assembly-api-repair
        if created {
            // whatever reaches `home/` from now on, by a capture or a pull,
            // is in this `~`: see `super::home_root`
            super::home_root::record(&repo, &Default::default())?;
        }
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
||||||| af6f6e57c
=======
        repo.disable_text_merges()?;
>>>>>>> origin/fix/dot-encrypted-merge
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
        // this private history is mise's alone: its attributes file holds the
        // no-text-merge line and nothing else
        repo.disable_text_merges()?;
>>>>>>> origin/local/assembly-api-repair
        if !repo.list_refs("refs/checkpoints/")?.is_empty() {
            bail!(
                "this store uses the old unreleased checkpoint format; use a separate MISE_STATE_DIR for the new history format; existing data has not been changed"
            );
        }
        Ok(Some(repo))
    }

    /// Saved objects are ciphertext or exact file bytes, never text Git may
    /// combine. A conflicted path keeps the local object; reconciliation
    /// decides it per file from the decrypted versions.
    fn disable_text_merges(&self) -> Result<()> {
        let path = self.dir().join("info").join("attributes");
        if std::fs::read(&path).is_ok_and(|bytes| bytes == b"* -merge\n") {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, b"* -merge\n")
            .wrap_err_with(|| format!("writing {}", display_path(&path)))
    }

    pub fn dir(&self) -> &Path {
        self.git.git_dir()
    }

    /// `sha1` or `sha256`.
    pub(crate) fn object_format(&self) -> Result<String> {
        self.git.object_format()
    }

    /// Rewrites this history in `format`, moving the original to `backup`,
    /// and returns each object's new id. Callers hold the store lock and
    /// move the bookkeeping that names objects ([`super::convert`]).
    pub(crate) fn convert(
        &self,
        format: &str,
        backup: &Path,
        before_swap: impl FnOnce(&mise_util::git::ObjectMap) -> Result<()>,
    ) -> Result<mise_util::git::ObjectMap> {
        let map =
            self.git
                .convert_bare(format, backup, super::convert::rewrite_message, before_swap)?;
        // remembered ids name objects of the old format
        *self
            .transient
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Default::default();
        Ok(map)
    }

    /// The tracked set as a tree to commit: a local-only path keeps what
    /// this history already held for it ([`Self::carry_local`]).
    pub(crate) fn capture_tracked(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
    ) -> Result<CaptureResult> {
        self.capture_walk(walk, recipient_strings, interactive, true, true)
    }

    /// The tracked set as it is on disk, to compare against. A local-only
    /// path is absent here like any other excluded file, so a rollback or
    /// diff of a directory around it never sees, nor restores, it.
    pub(crate) fn capture_live(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
    ) -> Result<CaptureResult> {
        self.capture_walk(walk, recipient_strings, interactive, false, false)
    }

    fn capture_walk(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
        carry_local: bool,
        write_stats: bool,
    ) -> Result<CaptureResult> {
        let mut manifest = walk.manifest.clone();
        manifest.recipients = recipient_strings.to_vec();
        if manifest.recipients.is_empty()
            && manifest.enrollment.iter().any(|entry| entry.encrypt)
            && let Some(head) = self.ref_oid(Self::HISTORY_REF)?
            && let Some(previous) = super::manifest::Manifest::read(self, &head)?
        {
            manifest.recipients = previous.recipients;
        }
        manifest.recipients.sort();
        manifest.recipients.dedup();
        let mut stats = self.load_capture_stats();
        let mut result =
            self.capture_tracked_files(walk, &manifest.recipients, interactive, &mut stats)?;
        result.tree = manifest.preserve_other_files(self, &result.tree)?;
        if carry_local {
            result.tree = self.carry_local(walk, &result.tree)?;
        }
        result.tree = manifest.write(self, &result.tree)?;
        if write_stats {
            self.save_capture_stats(&mut stats)?;
        }
        Ok(result)
    }

    /// **A local-only path keeps whatever this history already held for
    /// it.** It is never captured here, so without this a commit would read
    /// its absence as a deletion, and publishing it would remove a file
    /// another machine shares at that path.
    fn carry_local(&self, walk: &super::tracked::Walk, tree: &str) -> Result<String> {
        if walk.local.is_empty() {
            return Ok(tree.to_string());
        }
        let Some(head) = self.ref_oid(Self::HISTORY_REF)? else {
            return Ok(tree.to_string());
        };
        let roots = super::sync::layout::Roots::current();
        let mut overlays = vec![];
        // The owning declaration may have been dropped by keep_local_out.
        // Preserve every previously saved stream, including selected variants.
        for entry in self.ls_tree(&head)? {
            if roots
                .locate(&entry.path)
                .path()
                .is_some_and(|path| walk.local.iter().any(|local| path.starts_with(local)))
            {
                overlays.push(Overlay {
                    object: Some((entry.mode, entry.oid)),
                    path: entry.path,
                });
            }
        }
        self.compose(tree, &overlays)
    }

    /// Where this machine's capture-time file stats live: beside
    /// `encryption.json` in the store's own `index/`, never inside the
    /// history, and never published.
    fn capture_stats_path(&self) -> PathBuf {
        self.dir()
            .parent()
            .map(|store| store.join("index/capture-stats.json"))
            .unwrap_or_else(|| PathBuf::from("capture-stats.json"))
    }

    fn load_capture_stats(&self) -> CaptureStats {
        std::fs::read(self.capture_stats_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the stats back, stamped with now, so the racy rule above can
    /// tell a file that changed in this same second from one that did not.
    fn save_capture_stats(&self, stats: &mut CaptureStats) -> Result<()> {
        if stats.files.is_empty() || !stats.dirty {
            return Ok(());
        }
        #[cfg(test)]
        STATS_WRITES.with(|count| count.set(count.get() + 1));
        stats.written = now_seconds();
        // this load is done, and the write below carries what changed
        stats.dirty = false;
        let path = self.capture_stats_path();
        let Some(dir) = path.parent() else {
            return Ok(());
        };
        super::store::create_private_dir(dir)?;
        // `NamedTempFile` starts private, and a half-written cache must never
        // be read back as a capture's evidence.
        let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(temporary.as_file_mut(), stats)?;
        temporary.as_file().sync_all()?;
        mise_util::file::persist_atomic(temporary, &path)?;
        Ok(())
    }

    /// The blob a live file already has, when this machine's own stats say its
    /// content has not changed since the last capture. The object must still be
    /// in this store: a cache outliving a pruned object would otherwise make a
    /// capture fail.
    #[allow(clippy::too_many_arguments)]
    fn reused_blob(
        &self,
        gix: &gix::Repository,
        live: &Path,
        meta: &std::fs::Metadata,
        mode: &str,
        scheme: &str,
        encrypted: bool,
        stats: &CaptureStats,
    ) -> Option<String> {
        let entry = stats.recorded(live, meta, mode, scheme, encrypted)?;
        if !self.holds_blob(gix, &entry.oid) {
            return None;
        }
        Some(entry.oid.clone())
    }

    fn capture_tracked_files(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
        stats: &mut CaptureStats,
    ) -> Result<CaptureResult> {
        if !walk.files.values().any(|(_, policy)| policy.encrypt) {
            return self.capture_with(&walk.roots, stats);
        }
        if recipient_strings.is_empty() {
            bail!(
                "encrypted tracked files require [history.encryption].recipients; nothing was committed"
            );
        }
        let mut normalized = recipient_strings.to_vec();
        normalized.sort();
        normalized.dedup();
        let scheme = mise_util::hash::hash_sha256_to_str(&normalized.join("\n"));
        let cache_path = self.dir().parent().unwrap().join("index/encryption.json");
        let cache_key = encryption_cache_key(self.dir().parent().unwrap())?;
        let mut cache: BTreeMap<String, EncryptionCacheEntry> = std::fs::read(&cache_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let head = self.ref_oid(Self::HISTORY_REF)?;
        let mut roots = walk.roots.clone();
        let mut overlays = vec![];
        let mut recipients = None;
        // a set, not a Vec: the retain below asks membership for every tracked
        // file of the root, and a linear scan per file made one save compare
        // 3,817 paths against 3,700 others — 14 million comparisons on the
        // real store, and the reason `mise dot status` never finished
        let encrypted_by_root: Vec<std::collections::BTreeSet<PathBuf>> = roots
            .iter()
            .map(|root| {
                root.files
                    .iter()
                    .filter(|rel| {
                        walk.files
                            .get(&root.path.join(rel))
                            .is_some_and(|(_, policy)| policy.encrypt)
                    })
                    .cloned()
                    .collect()
            })
            .collect();
        let history_path = |label: &str, rel: &Path| -> Result<String> {
            Ok(format!(
                "{label}/{}",
                rel.to_str()
                    .ok_or_else(|| eyre::eyre!("non-UTF-8 tracked path"))?
                    .replace('\\', "/")
            ))
        };
        // one lookup for every encrypted path rather than a git process each
        let mut in_history = match &head {
            Some(head) => {
                let paths = roots
                    .iter()
                    .zip(&encrypted_by_root)
                    .flat_map(|(root, encrypted)| {
                        encrypted.iter().map(|rel| history_path(&root.label, rel))
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.objects_at(head, &paths)?
            }
            None => BTreeMap::new(),
        };
        // opened once: every cached entry below asks whether its blob is an
        // encrypted envelope, and opening a repository scans every pack index
        let gix = self.gix()?;
        let mut denied = vec![];
        for (root, encrypted) in roots.iter_mut().zip(encrypted_by_root) {
            root.files.retain(|rel| !encrypted.contains(rel));
            for rel in encrypted {
                let live = root.path.join(&rel);
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
                let metadata = std::fs::symlink_metadata(&live)?;
                let (mode, bytes) = if metadata.file_type().is_symlink() {
                    (
                        "120000",
                        path_bytes(&std::fs::read_link(&live)?).into_owned(),
                    )
                } else if metadata.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = match in_history.get(&history_path(&root.label, &rel)?) {
                        Some(previous) => self.previous_executable(previous)?,
                        None => false,
                    };
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (if executable { "100755" } else { "100644" }, bytes)
                } else {
                    bail!("cannot encrypt non-file {}", display_path(&live));
||||||| 834d2f640
                let metadata = std::fs::symlink_metadata(&live)?;
                let (mode, bytes) = if metadata.file_type().is_symlink() {
                    (
                        "120000",
                        path_bytes(&std::fs::read_link(&live)?).into_owned(),
                    )
                } else if metadata.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (if executable { "100755" } else { "100644" }, bytes)
                } else {
                    bail!("cannot encrypt non-file {}", display_path(&live));
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
                let metadata = match std::fs::symlink_metadata(&live) {
                    Ok(metadata) => metadata,
                    Err(error) if super::health::is_permission_denied(&error) => {
                        Self::push_denial(&mut denied, &live, &error);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
||||||||| b7b167606
                let metadata = std::fs::symlink_metadata(&live)?;
                let (mode, bytes) = if metadata.file_type().is_symlink() {
                    (
                        "120000",
                        path_bytes(&std::fs::read_link(&live)?).into_owned(),
                    )
                } else if metadata.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (if executable { "100755" } else { "100644" }, bytes)
                } else {
                    bail!("cannot encrypt non-file {}", display_path(&live));
=========
                let metadata = std::fs::symlink_metadata(&live)?;
                let (mode, bytes) = if metadata.file_type().is_symlink() {
                    (
                        "120000",
                        path_bytes(&std::fs::read_link(&live)?).into_owned(),
                    )
                } else if metadata.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = match in_history.get(&history_path(&root.label, &rel)?) {
                        Some(previous) => self.previous_executable(previous)?,
                        None => false,
                    };
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (if executable { "100755" } else { "100644" }, bytes)
                } else {
                    bail!("cannot encrypt non-file {}", display_path(&live));
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
                let metadata = match std::fs::symlink_metadata(&live) {
                    Ok(metadata) => metadata,
                    Err(error) if super::health::is_permission_denied(&error) => {
                        Self::push_denial(&mut denied, &live, &error);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let path = history_path(&root.label, &rel)?;
                let previous = in_history.remove(&path);
                // Unchanged since the last capture: reuse the ciphertext this
                // machine already made for it, without reading the file, let
                // alone decrypting it. The head must still hold that
                // ciphertext: a merge that took another machine's envelope for
                // the same plaintext must not be replaced by ours.
                if let Some(mode) = tree_mode(&metadata)
                    && let Some(oid) =
                        self.reused_blob(&gix, &live, &metadata, mode, &scheme, true, stats)
                    && previous.as_ref().is_some_and(|(_, head)| *head == oid)
                {
                    overlays.push(Overlay {
                        path,
                        object: Some(("100644".into(), oid)),
                    });
                    continue;
                }
                #[cfg(test)]
                CAPTURE_READS.with(|count| count.set(count.get() + 1));
                let read = self.read_encrypted(&live, &metadata, previous.as_ref());
                let (mode, bytes) = match read {
                    Ok(read) => read,
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(super::health::is_permission_denied) =>
                    {
                        Self::push_denial(
                            &mut denied,
                            &live,
                            error.downcast_ref::<std::io::Error>().unwrap(),
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
                };
                let fingerprint = blake3::keyed_hash(&cache_key, &bytes).to_hex().to_string();
                let cached = cache
                    .get(&path)
                    .filter(|entry| {
                        entry.fingerprint == fingerprint
                            && entry.mode == mode
                            && entry.scheme == scheme
                    })
                    .filter(|entry| {
                        self.blob_starts_with_in(&gix, &entry.oid, b"mise-encrypted-file-v1\n")
                            .unwrap_or(false)
                    });
                let oid = match cached {
                    Some(entry) if previous.as_ref().is_none_or(|(_, oid)| *oid == entry.oid) => {
                        entry.oid.clone()
                    }
                    _ => {
                        // keep what history already encrypts for this content:
                        // a fresh cache (a machine that just adopted the setup)
                        // or a merge that took another machine's envelope would
                        // otherwise publish a new envelope for the same plaintext
                        let previous = previous.filter(|previous| {
                            super::sync::files::holds(self, &path, previous, mode, &bytes, &scheme)
                        });
                        let oid = match (previous, cached) {
                            (Some((_, oid)), _) => oid,
                            (None, Some(entry)) => entry.oid.clone(),
                            (None, None) => {
                                let recipients = match &recipients {
                                    Some(recipients) => recipients,
                                    None => recipients.insert(
                                        normalized
                                            .iter()
                                            .map(|recipient| {
                                                mise_util::agecrypt::parse_recipient_mode(
                                                    recipient,
                                                    interactive,
                                                )?
                                                .ok_or_else(|| {
                                                    eyre::eyre!("invalid encrypted-file recipient")
                                                })
                                            })
                                            .collect::<Result<Vec<_>>>()?,
                                    ),
                                };
                                let encoded = super::sync::files::encode(
                                    &path, mode, &bytes, &scheme, recipients,
                                )?;
                                self.hash_blob_in(&gix, &encoded)?
                            }
                        };
                        cache.insert(
                            path.clone(),
                            EncryptionCacheEntry {
                                fingerprint,
                                mode: mode.into(),
                                scheme: scheme.clone(),
                                oid: oid.clone(),
                            },
                        );
                        oid
                    }
                };
                stats.remember(&live, &metadata, mode, &scheme, true, &oid);
                overlays.push(Overlay {
                    path,
                    object: Some(("100644".into(), oid)),
                });
            }
        }
        // No encrypted input is ever handed to git add or hash-object.
        let mut captured = self.capture_with(&roots, stats)?;
        for denial in denied {
            if !captured
                .permission_denied
                .iter()
                .any(|found| found.path == denial.path)
            {
                captured.omitted.push(denial.clone());
                captured.permission_denied.push(denial);
            }
        }
        captured.tree = self.compose(&captured.tree, &overlays)?;
        captured.roots = walk
            .roots
            .iter()
            .map(|root| RootRecord {
                label: root.label.clone(),
                path: root.path.clone(),
                files: root.files.len() as u64,
                bytes: root.bytes,
            })
            .collect();
        super::store::create_private_dir(cache_path.parent().unwrap())?;
        // NamedTempFile starts private, including when replacing an older cache
        // with broader permissions. Never expose fingerprints during the write.
        let mut temporary = tempfile::NamedTempFile::new_in(cache_path.parent().unwrap())?;
        serde_json::to_writer(temporary.as_file_mut(), &cache)?;
        temporary.as_file().sync_all()?;
        mise_util::file::persist_atomic(temporary, &cache_path)?;
        Ok(captured)
    }

    /// Builds the snapshot tree for `roots`: one subtree per root holding
    /// exactly the listed files.
    /// The snapshot tree for `roots` with a fresh cache: the entry point tests
    /// use, where a capture has no earlier capture to reuse from.
    #[cfg(test)]
    pub(crate) fn capture(&self, roots: &[CaptureRoot]) -> Result<CaptureResult> {
        self.capture_with(roots, &mut CaptureStats::default())
    }

    /// Builds the snapshot tree for `roots`, reusing the blob every file whose
    /// recorded stat says it has not changed already has.
    fn capture_with(
        &self,
        roots: &[CaptureRoot],
        stats: &mut CaptureStats,
    ) -> Result<CaptureResult> {
        let mut omitted = vec![];
        let mut denied = vec![];
        let mut entries: Vec<(String, String)> = vec![]; // (oid, name)
        let mut records = vec![];
        for root in roots {
            let record = RootRecord {
                label: root.label.clone(),
                path: root.path.clone(),
                files: root.files.len() as u64,
                bytes: root.bytes,
            };
            if root.files.is_empty() {
                records.push(record);
                continue;
            }
            let tree = self
                .tree_for_root(root, &mut omitted, &mut denied, stats)
                .wrap_err_with(|| format!("snapshotting {}", display_path(&root.path)))?;
            entries.push((tree, root.label.clone()));
            records.push(record);
        }
        entries.sort_by(|a, b| a.1.cmp(&b.1));
        let listing = entries
            .iter()
            .map(|(oid, name)| format!("040000 tree {oid}\t{name}\n"))
            .collect::<String>();
        let tree = self.mktree(&listing)?;
        Ok(CaptureResult {
            tree,
            roots: records,
            warnings: omitted
                .iter()
                .map(|failure| format!("{} was not captured: {}", failure.path, failure.reason))
                .collect(),
            omitted,
            permission_denied: denied,
        })
    }

    /// Adds a root's files under a scratch index and returns the tree id.
    fn tree_for_root(
        &self,
        root: &CaptureRoot,
        omitted: &mut Vec<super::store::PathReason>,
        denied: &mut Vec<super::store::PathReason>,
        stats: &mut CaptureStats,
    ) -> Result<String> {
        // opening a repository scans every pack index: one open serves every
        // file of the root, not one per file
        let gix = self.gix()?;
        let mut overlays = vec![];
        #[cfg(not(unix))]
        let head = self.ref_oid(Self::HISTORY_REF)?;
        for rel in &root.files {
            let live = root.path.join(rel);
            let captured = (|| -> Result<Overlay> {
                let meta = std::fs::symlink_metadata(&live)?;
                let overlay_path = rel
                    .to_str()
                    .ok_or_else(|| eyre::eyre!("non-UTF-8 tracked path"))?
                    .replace('\\', "/");
                if let Some(mode) = tree_mode(&meta)
                    && let Some(oid) = self.reused_blob(&gix, &live, &meta, mode, "", false, stats)
                {
                    return Ok(Overlay {
                        path: overlay_path,
                        object: Some((mode.into(), oid)),
                    });
                }
                #[cfg(test)]
                CAPTURE_READS.with(|count| count.set(count.get() + 1));
                let (mode, oid) = if meta.file_type().is_symlink() {
                    (
                        "120000",
                        self.hash_blob_in(&gix, path_bytes(&std::fs::read_link(&live)?).as_ref())?,
                    )
                } else if meta.is_dir() {
                    // a nested repository may use the other object format
                    (
                        "160000",
                        mise_util::git::gitlink_id(
                            &mise_util::git::Git::new(&live).current_sha()?,
                            self.gix()?.object_hash().to_string().as_str(),
                        ),
                    )
                } else if meta.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = self.recorded_executable(
                        head.as_deref(),
                        &format!(
                            "{}/{}",
                            root.label,
                            rel.to_string_lossy().replace('\\', "/")
                        ),
                    )?;
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (
                        if executable { "100755" } else { "100644" },
                        self.hash_blob_in(&gix, &bytes)?,
                    )
                } else {
                    bail!("cannot capture non-file {}", display_path(&live));
                };
                if let Some(mode) = tree_mode(&meta) {
                    stats.remember(&live, &meta, mode, "", false, &oid);
                }
                Ok(Overlay {
                    path: overlay_path,
                    object: Some((mode.into(), oid)),
                })
            })();
            match captured {
                Ok(overlay) => overlays.push(overlay),
                Err(error) => {
                    let path = display_path(&live);
                    if let Some(io) = error.downcast_ref::<std::io::Error>()
                        && super::health::is_permission_denied(io)
                        && !denied.iter().any(|found| found.path == path)
                    {
                        denied.push(super::store::PathReason {
                            path: path.clone(),
                            reason: format!("unreadable: {io}"),
                        });
                    }
                    omitted.push(super::store::PathReason {
                        path,
                        reason: format!("unreadable: {error:#}"),
                    });
                }
            }
        }
        self.compose(&self.empty_object("tree")?, &overlays)
    }

<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
    /// Whether history already records `path` as executable. NTFS has no
    /// executable bit, so a save from there keeps the recorded mode, like
    /// Git's `core.fileMode = false`, instead of committing the bit's removal.
    #[cfg(any(not(unix), test))]
    fn recorded_executable(&self, head: Option<&str>, path: &str) -> Result<bool> {
        let Some(head) = head else {
            return Ok(false);
        };
        match self.object_at(head, path)? {
            Some(previous) => self.previous_executable(&previous),
            None => Ok(false),
        }
    }

    /// Whether a previously saved object of an encrypted path was executable:
    /// an envelope records the real mode (its tree entry is always `100644`),
    /// while a file saved before encryption was enabled is a plain entry.
    #[cfg(any(not(unix), test))]
    fn previous_executable(&self, previous: &(String, String)) -> Result<bool> {
        // a directory or symlink there holds no file mode, and its object is
        // not a blob an envelope could be read from
        if !matches!(previous.0.as_str(), "100644" | "100755") {
            return Ok(false);
        }
        // an unparsable envelope marker is plaintext that merely starts like
        // one, so it only falls back to the entry's own mode
        Ok(
            match super::sync::files::envelope_mode(self, previous)
                .ok()
                .flatten()
            {
                Some(mode) => mode == "100755",
                None => previous.0 == "100755",
            },
        )
||||||| 834d2f640
=======
    /// The bytes of an encrypted file, or why they could not be read.
    /// A permission denial is omitted by the caller; every other error fails
    /// the snapshot, as an encrypted read did before.
    fn read_encrypted(
        live: &Path,
        metadata: &std::fs::Metadata,
    ) -> Result<(&'static str, Vec<u8>)> {
        if metadata.file_type().is_symlink() {
            return Ok((
                "120000",
                path_bytes(&std::fs::read_link(live)?).into_owned(),
            ));
        }
        if metadata.is_file() {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o100 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            let bytes = mise_util::agecrypt::read_bounded(
                std::fs::File::open(live)?,
                mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
            )?;
            return Ok((if executable { "100755" } else { "100644" }, bytes));
        }
        bail!("cannot encrypt non-file {}", display_path(live))
    }

    /// Names a permission denial once. The reason keeps the operating-system
    /// error and nothing else, so a report can render it without parsing.
    fn push_denial(
        denied: &mut Vec<super::store::PathReason>,
        path: &Path,
        error: &std::io::Error,
    ) {
        let path = display_path(path);
        if denied.iter().any(|found| found.path == path) {
            return;
        }
        denied.push(super::store::PathReason {
            path,
            reason: error.to_string(),
        });
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
    /// The bytes of an encrypted file, or why they could not be read.
    /// A permission denial is omitted by the caller; every other error fails
    /// the snapshot, as an encrypted read did before.
    fn read_encrypted(
        live: &Path,
        metadata: &std::fs::Metadata,
    ) -> Result<(&'static str, Vec<u8>)> {
        if metadata.file_type().is_symlink() {
            return Ok((
                "120000",
                path_bytes(&std::fs::read_link(live)?).into_owned(),
            ));
        }
        if metadata.is_file() {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o100 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            let bytes = mise_util::agecrypt::read_bounded(
                std::fs::File::open(live)?,
                mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
            )?;
            return Ok((if executable { "100755" } else { "100644" }, bytes));
        }
        bail!("cannot encrypt non-file {}", display_path(live))
    }

    /// Names a permission denial once. The reason keeps the operating-system
    /// error and nothing else, so a report can render it without parsing.
    fn push_denial(
        denied: &mut Vec<super::store::PathReason>,
        path: &Path,
        error: &std::io::Error,
    ) {
        let path = display_path(path);
        if denied.iter().any(|found| found.path == path) {
            return;
        }
        denied.push(super::store::PathReason {
            path,
            reason: error.to_string(),
        });
||||||||| b7b167606
=========
    /// Whether history already records `path` as executable. NTFS has no
    /// executable bit, so a save from there keeps the recorded mode, like
    /// Git's `core.fileMode = false`, instead of committing the bit's removal.
    #[cfg(any(not(unix), test))]
    fn recorded_executable(&self, head: Option<&str>, path: &str) -> Result<bool> {
        let Some(head) = head else {
            return Ok(false);
        };
        match self.object_at(head, path)? {
            Some(previous) => self.previous_executable(&previous),
            None => Ok(false),
        }
    }

    /// Whether a previously saved object of an encrypted path was executable:
    /// an envelope records the real mode (its tree entry is always `100644`),
    /// while a file saved before encryption was enabled is a plain entry.
    #[cfg(any(not(unix), test))]
    fn previous_executable(&self, previous: &(String, String)) -> Result<bool> {
        // a directory or symlink there holds no file mode, and its object is
        // not a blob an envelope could be read from
        if !matches!(previous.0.as_str(), "100644" | "100755") {
            return Ok(false);
        }
        // an unparsable envelope marker is plaintext that merely starts like
        // one, so it only falls back to the entry's own mode
        Ok(
            match super::sync::files::envelope_mode(self, previous)
                .ok()
                .flatten()
            {
                Some(mode) => mode == "100755",
                None => previous.0 == "100755",
            },
        )
>>>>>>>>> Temporary merge branch 2
=======
    /// Whether history already records `path` as executable. NTFS has no
    /// executable bit, so a save from there keeps the recorded mode, like
    /// Git's `core.fileMode = false`, instead of committing the bit's removal.
    #[cfg(any(not(unix), test))]
    fn recorded_executable(&self, head: Option<&str>, path: &str) -> Result<bool> {
        let Some(head) = head else {
            return Ok(false);
        };
        match self.object_at(head, path)? {
            Some(previous) => self.previous_executable(&previous),
            None => Ok(false),
        }
    }

    /// Whether a previously saved object of an encrypted path was executable:
    /// an envelope records the real mode (its tree entry is always `100644`),
    /// while a file saved before encryption was enabled is a plain entry.
    #[cfg(any(not(unix), test))]
    fn previous_executable(&self, previous: &(String, String)) -> Result<bool> {
        // a directory or symlink there holds no file mode, and its object is
        // not a blob an envelope could be read from
        if !matches!(previous.0.as_str(), "100644" | "100755") {
            return Ok(false);
        }
        // an unparsable envelope marker is plaintext that merely starts like
        // one, so it only falls back to the entry's own mode
        Ok(
            match super::sync::files::envelope_mode(self, previous)
                .ok()
                .flatten()
            {
                Some(mode) => mode == "100755",
                None => previous.0 == "100755",
            },
        )
    }

    /// The bytes of an encrypted file, or why they could not be read.
    /// A permission denial is omitted by the caller; every other error fails
    /// the snapshot, as an encrypted read did before. `previous` is the
    /// version history already holds: where the file system has no
    /// executable bit, its recorded mode is kept.
    #[cfg_attr(unix, allow(unused_variables))]
    fn read_encrypted(
        &self,
        live: &Path,
        metadata: &std::fs::Metadata,
        previous: Option<&(String, String)>,
    ) -> Result<(&'static str, Vec<u8>)> {
        if metadata.file_type().is_symlink() {
            return Ok((
                "120000",
                path_bytes(&std::fs::read_link(live)?).into_owned(),
            ));
        }
        if metadata.is_file() {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o100 != 0
            };
            #[cfg(not(unix))]
            let executable = match previous {
                Some(previous) => self.previous_executable(previous)?,
                None => false,
            };
            let bytes = mise_util::agecrypt::read_bounded(
                std::fs::File::open(live)?,
                mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
            )?;
            return Ok((if executable { "100755" } else { "100644" }, bytes));
        }
        bail!("cannot encrypt non-file {}", display_path(live))
    }

    /// Names a permission denial once. The reason keeps the operating-system
    /// error and nothing else, so a report can render it without parsing.
    fn push_denial(
        denied: &mut Vec<super::store::PathReason>,
        path: &Path,
        error: &std::io::Error,
    ) {
        let path = display_path(path);
        if denied.iter().any(|found| found.path == path) {
            return;
        }
        denied.push(super::store::PathReason {
            path,
            reason: error.to_string(),
        });
>>>>>>> origin/local/assembly-api-repair
    }

    /// One level of tree from an `ls-tree`-style listing.
    pub(crate) fn mktree(&self, listing: &str) -> Result<String> {
        self.output_str(PlumbingCall::new(["mktree"]).stdin(listing.as_bytes()))
    }

    /// A tree holding exactly `entries` (`(mode, oid, path)`, paths nested
    /// as deep as they like), built in a scratch index so the repository's
    /// own index is never touched. Objects need not exist for gitlinks
    /// (`160000`), as in any tree git writes.
    #[cfg(test)]
    pub(crate) fn write_tree(&self, entries: &[(String, String, String)]) -> Result<String> {
        if entries.is_empty() {
            return self.empty_object("tree");
        }
        let scratch = ScratchIndex::new(self.dir(), "write-tree");
        let index = scratch.path();
        let mut info: Vec<u8> = vec![];
        for (mode, oid, path) in entries {
            info.extend_from_slice(format!("{mode} {oid}\t{path}").as_bytes());
            info.push(0);
        }
        // index-only operations; git still insists on a work tree
        self.git.run(
            PlumbingCall::new(["update-index", "-z", "--index-info"])
                .work_tree(self.dir())
                .index_file(index)
                .stdin(&info),
        )?;
        self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
    }

    /// Commit the tracked-file tree and minimal metadata to ordinary history.
    #[cfg(test)]
    pub(crate) fn write_checkpoint(
        &self,
        snapshot_tree: Option<&str>,
        checkpoint: &Checkpoint,
    ) -> Result<String> {
        let commit = self.write_checkpoint_commit(snapshot_tree, checkpoint)?;
        self.advance_head(&commit)?;
        Ok(commit)
    }

    /// The trailer that records which matcher version captured a commit,
    /// on a line of its own after the message.
    pub(crate) fn matcher_trailer(matcher: u32) -> String {
        format!("\n{}{matcher}", Self::MATCHER_TRAILER)
    }

    /// Create an ordinary child commit. The caller advances the branch with
    /// an expected-head check; recovery blobs never enter this tree.
    pub(crate) fn write_checkpoint_commit(
        &self,
        snapshot_tree: Option<&str>,
        checkpoint: &Checkpoint,
    ) -> Result<String> {
        let tree = match snapshot_tree {
            Some(tree) => tree.to_owned(),
            None => match self.ref_oid(Self::HISTORY_REF)? {
                Some(head) => self.output_tree_of(&head)?,
                None => self.empty_object("tree")?,
            },
        };
        let record = checkpoint.for_commit();
        let mut message = format!(
            "{}\n\n{}{}",
            checkpoint.description,
            Self::RECORD_TRAILER,
            serde_json::to_string(&record)?
        );
        // A separate trailer preserves compatibility with older clients,
        // whose Mise-History JSON record rejects unknown fields.
        if let Some(matcher) = checkpoint.tree.coverage.matcher {
            message.push_str(&Self::matcher_trailer(matcher));
        }
        let parent = self.ref_oid(Self::HISTORY_REF)?;
        self.commit_tree(&tree, parent.as_deref().into_iter().collect(), &message)
    }

    /// Like [`Self::write_checkpoint_commit`], replacing the head commit
    /// `folded` instead of following it: the new commit takes its parents
    /// and its author date, so it still says when the change began.
    pub(crate) fn write_folded_checkpoint_commit(
        &self,
        snapshot_tree: &str,
        checkpoint: &Checkpoint,
        folded: &str,
    ) -> Result<String> {
        let record = checkpoint.for_commit();
        let mut message = format!(
            "{}\n\n{}{}",
            checkpoint.description,
            Self::RECORD_TRAILER,
            serde_json::to_string(&record)?
        );
        if let Some(matcher) = checkpoint.tree.coverage.matcher {
            message.push_str(&format!("\n{}{matcher}", Self::MATCHER_TRAILER));
        }
        let parents = self.parents_of(folded)?;
        let author_date = self.author_date(folded)?;
        self.commit_tree_dated(
            snapshot_tree,
            parents.iter().map(String::as_str).collect(),
            &message,
            Some(&author_date),
        )
    }

    /// A commit's author date in Git's raw form (`<seconds> <offset>`).
    pub(crate) fn author_date(&self, commit: &str) -> Result<String> {
        self.output_str(PlumbingCall::new([
            "show",
            "-s",
            "--format=%ad",
            "--date=raw",
            commit,
        ]))
        .map(|date| date.trim().to_string())
    }

    #[cfg(test)]
    fn advance_head(&self, commit: &str) -> Result<()> {
        // The commit's parent is the head observed when it was prepared.
        // A concurrent writer must never have its commit overwritten.
        let parents = self.output_str(PlumbingCall::new(["show", "-s", "--format=%P", commit]))?;
        let expected = parents.split_whitespace().next();
        self.update_history_head(commit, expected)
    }

    pub(crate) fn update_history_head(&self, commit: &str, expected: Option<&str>) -> Result<()> {
        self.update_ref(Self::HISTORY_REF, commit, expected)?;
        self.git.run(PlumbingCall::new([
            "symbolic-ref",
            "HEAD",
            Self::HISTORY_REF,
        ]))
    }

    /// Removes the history branch only when it still points at `expected`.
    pub(crate) fn delete_history_head(&self, expected: &str) -> Result<()> {
        self.git.run(PlumbingCall::new([
            "update-ref",
            "-d",
            Self::HISTORY_REF,
            expected,
        ]))
    }

    /// Ordinary ancestry is the source of truth, not per-checkpoint refs.
    #[cfg(test)]
    pub(crate) fn checkpoint_refs(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .history_messages()?
            .into_iter()
            .map(|(commit, _)| (commit.clone(), commit))
            .collect())
    }

    /// Every commit and message in ordinary ancestry, newest first.
    ///
    /// Reading messages through gix avoids starting a Git process for every
    /// checkpoint merely to distinguish annotations from file history. Open
    /// the repository for each walk so objects and refs written by Git are
    /// always visible.
    pub(crate) fn history_messages(&self) -> Result<Vec<(String, String)>> {
        let repo = self.gix()?;
        let Some(mut head) = repo.try_find_reference(Self::HISTORY_REF)? else {
            return Ok(vec![]);
        };
        let head = head.peel_to_id()?.detach();
        Self::messages_from(&repo, head)
    }

    fn messages_from(repo: &gix::Repository, head: gix::ObjectId) -> Result<Vec<(String, String)>> {
        let commits = gix::traverse::commit::topo::Builder::new(repo)
            .with_tips([head])
            .sorting(gix::traverse::commit::topo::Sorting::TopoOrder)
            .build()?;
        let mut messages = vec![];
        for commit in commits {
            let commit = commit?;
            let object = repo.find_commit(commit.id)?;
            let message = object.message_raw()?;
            let message = String::from_utf8_lossy(message.as_ref()).trim().to_string();
            messages.push((commit.id.to_string(), message));
        }
        Ok(messages)
    }

    /// This repository through gix, for reads that would otherwise start a
    /// Git process per commit. Open it for each walk so objects and refs
    /// written by Git are always visible.
    pub(crate) fn gix(&self) -> Result<gix::Repository> {
        #[cfg(test)]
        GIX_OPENS.with(|count| count.set(count.get() + 1));
        gix::open_opts(self.dir(), gix::open::Options::isolated())
            .wrap_err_with(|| format!("opening {} with gix", display_path(self.dir())))
    }

    /// Visits every file at or under one of `paths` in each of `commits`, in
    /// order. A subtree already visited at the same path is skipped, since
    /// everything in it was visited with it. Reuses the caller's repository
    /// for tree traversal and blob reads.
    pub(crate) fn visit_paths_in_open<'a>(
        &self,
        repo: &gix::Repository,
        commits: impl IntoIterator<Item = &'a String>,
        paths: &BTreeSet<String>,
        mut visit: impl FnMut(&str, TreeEntry) -> Result<()>,
    ) -> Result<()> {
        let mut subtrees = BTreeSet::new();
        for commit in commits {
            let tree = repo
                .find_commit(gix::ObjectId::from_hex(commit.as_bytes())?)?
                .tree()?;
            for path in paths {
                let Some(entry) = tree.lookup_entry_by_path(path)? else {
                    continue;
                };
                let mode = entry.mode();
                if mode.is_tree() {
                    if !subtrees.insert((path.clone(), entry.object_id())) {
                        continue;
                    }
                    let subtree = entry.object()?.into_tree();
                    for mut nested in Self::gix_tree_entries(repo, &subtree)? {
                        nested.path = format!("{path}/{}", nested.path);
                        visit(commit, nested)?;
                    }
                } else {
                    let mut bytes = [0; 6];
                    let size = mode
                        .is_blob_or_symlink()
                        .then(|| Self::blob_size_in(repo, entry.object_id()))
                        .transpose()?;
                    visit(
                        commit,
                        TreeEntry {
                            mode: std::str::from_utf8(mode.as_bytes(&mut bytes))?.to_string(),
                            oid: entry.object_id().to_string(),
                            size,
                            path: path.clone(),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read_meta(&self, commit: &str) -> Result<Checkpoint> {
        Self::read_meta_in(&self.gix()?, commit)
    }

    /// The portable streams `commit`'s own record names as omitted or
    /// incomplete, exactly as written. [`Self::read_meta`] turns them into
    /// display paths, which drops the variant a stream belongs to.
    pub(crate) fn uncaptured_streams(&self, commit: &str) -> Result<Vec<String>> {
        let repo = self.gix()?;
        let id = gix::ObjectId::from_hex(commit.as_bytes())?;
        let commit_object = repo.find_commit(id)?;
        let message = commit_object.message_raw()?;
        let message = String::from_utf8_lossy(message.as_ref());
        let Some(trailer) = message
            .trim()
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::RECORD_TRAILER))
        else {
            return Ok(vec![]);
        };
        let record: super::store::CommitRecord = serde_json::from_str(trailer)
            .wrap_err_with(|| format!("reading history metadata for {commit}"))?;
        Ok(record
            .omitted
            .into_iter()
            .chain(record.incomplete)
            .collect())
    }

    /// [`Self::read_meta`] through an open repository, so a walk over many
    /// commits opens it once rather than once per commit.
    pub(crate) fn read_meta_in(repo: &gix::Repository, commit: &str) -> Result<Checkpoint> {
        Self::read_meta_reusing(repo, &mut ManifestCache::default(), commit)
    }

    /// [`Self::read_meta_in`] over a walk: each distinct manifest is read and
    /// resolved once for the walk, not once per checkpoint.
    pub(crate) fn read_meta_reusing(
        repo: &gix::Repository,
        manifests: &mut ManifestCache,
        commit: &str,
    ) -> Result<Checkpoint> {
        #[cfg(test)]
        READ_META_CALLS.with(|count| count.set(count.get() + 1));
        let id = gix::ObjectId::from_hex(commit.as_bytes())?;
        let commit_object = repo.find_commit(id)?;
        let tree = commit_object.tree()?;
        let manifest = manifests.resolve(&tree)?;
        let message = commit_object.message_raw()?;
        let message = String::from_utf8_lossy(message.as_ref()).trim().to_string();
        let own_record = message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::RECORD_TRAILER));
        let mut record = Checkpoint {
            schema_version: super::store::SCHEMA_VERSION,
            uuid: commit.into(),
            machine: super::store::Machine {
                id: "git".into(),
                name: "git".into(),
            },
            created_at: String::new(),
            mise_version: String::new(),
            trigger: super::store::Trigger::Edit,
            description: String::new(),
            description_source: super::store::DescriptionSource::User,
            summary: String::new(),
            task: None,
            labels: vec![],
            tree: super::store::TreeInfo {
                snapshot: None,
                available: true,
                reason: None,
                roots: vec![],
                coverage: Default::default(),
                modes: Default::default(),
            },
            changes: Default::default(),
            operation: None,
        };
        record.tree.coverage.matcher = message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::MATCHER_TRAILER))
            .map(str::parse)
            .transpose()
            .wrap_err_with(|| format!("reading history matcher version for {commit}"))?;
        record.created_at = commit_object
            .time()?
            .format(gix::date::time::format::ISO8601_STRICT)?;
        record.description = message
            .lines()
            .next()
            .unwrap_or("edited tracked files")
            .into();
        record.summary = record.description.clone();
        if let Some(trailer) = own_record {
            let metadata: super::store::CommitRecord = serde_json::from_str(trailer)
                .wrap_err_with(|| format!("reading history metadata for {commit}"))?;
            record.trigger = metadata.trigger;
            record.description_source = metadata.description_source;
            record.task = metadata.task;
            record.labels = metadata.labels;
            let missing = |path: String| super::store::PathReason {
                path: super::tracked::tree_path_to_display(&path),
                reason: "not captured in this commit".into(),
            };
            record.tree.coverage.omitted = metadata.omitted.into_iter().map(missing).collect();
            record.tree.coverage.incomplete =
                metadata.incomplete.into_iter().map(missing).collect();
            record.operation = metadata.operation.map(|op| op.localize()).transpose()?;
        }
        record.tree.snapshot = Some(tree.id().to_string());
        record.changes = Default::default();
        let parent = commit_object.parent_ids().next().map(|id| id.detach());
        record.changes.since = parent.map(|id| id.to_string());
        let parent_tree = parent
            .map(|parent| repo.find_commit(parent))
            .transpose()?
            .map(|commit| commit.tree())
            .transpose()?;
        // One listing of this commit's tree answers both what changed and
        // what the tree holds: a rebuild over a whole history otherwise walks
        // every tree three times.
        let (changes, files) = Self::gix_changes(repo, parent_tree.as_ref(), &tree)?;
        for change in changes {
            if change.path.starts_with(".mise-history/") {
                continue;
            }
            let path = super::tracked::tree_path_to_display(&change.path);
            match change.status {
                'A' => record.changes.added.push(path),
                'D' => record.changes.removed.push(path),
                _ => record.changes.modified.push(path),
            }
        }
        // The commit tree is authoritative even if a normal Git operation
        // reused a message containing metadata from an older commit.
        record.tree.snapshot = Some(tree.id().to_string());
        record.tree.available = true;
        if let Some(manifest) = manifest {
            let previous = match parent_tree.as_ref() {
                Some(tree) => manifests.resolve(tree)?,
                None => None,
            };
            // the same manifest blob is the same saved rules: nothing moved
            // between the commits, so the permission diff has nothing to add
            if !previous
                .as_ref()
                .is_some_and(|previous| Rc::ptr_eq(&manifest, previous))
            {
                for path in manifest
                    .permissions
                    .keys()
                    .chain(
                        previous
                            .as_ref()
                            .into_iter()
                            .flat_map(|previous| previous.permissions.keys()),
                    )
                    .collect::<BTreeSet<_>>()
                {
                    if manifest.permissions.get(path)
                        != previous
                            .as_ref()
                            .and_then(|previous| previous.permissions.get(path))
                    {
                        let path = super::tracked::tree_path_to_display(path);
                        if !record.changes.touches(&path) {
                            record.changes.modified.push(path);
                        }
                    }
                }
            }
            // only the record under the key that governs the path on this
            // machine counts, the same key the pull planner applies: another
            // stream's record for a directory whose governing stream has
            // none (the default) is not this checkpoint's mode
            record.tree.modes = manifest.modes.clone();
            let mut coverage = manifest.coverage.clone();
            // The writer's matcher determines known absences; rebuilding
            // metadata must not reinterpret an old snapshot as current.
            coverage.matcher = record.tree.coverage.matcher;
            for entry in &mut coverage.entries {
                entry.state = record
                    .tree
                    .coverage
                    .entries
                    .iter()
                    .find(|prior| prior.path == entry.path && prior.variant == entry.variant)
                    .map_or_else(|| "saved".into(), |prior| prior.state.clone());
            }
            coverage.omitted.append(&mut record.tree.coverage.omitted);
            coverage
                .incomplete
                .append(&mut record.tree.coverage.incomplete);
            // the nested list is the only record of a skipped repository —
            // nothing is written to the tree for it — so it has to be
            // carried forward like the other two
            coverage.nested.append(&mut record.tree.coverage.nested);
            let layout = super::sync::layout::Roots::current();
            // **Another machine's checkpoint did not save this machine's
            // version of a per-machine file.** Its tree has no stream for
            // this machine, which must not read as a saved absence: a
            // rollback to it would delete the file here. Only this machine
            // writes its stream, so a stream its parent held and this
            // commit does not is this machine's own saved deletion, which
            // stays an absence.
            let parent_trees = commit_object
                .parent_ids()
                .map(|id| repo.find_commit(id.detach())?.tree().map_err(Into::into))
                .collect::<Result<Vec<_>>>()?;
            for entry in &coverage.entries {
                let Some(variant) = entry
                    .variant
                    .as_deref()
                    .filter(|variant| variant.starts_with(super::select::MACHINE_STREAM_PREFIX))
                else {
                    continue;
                };
                let local = super::tracked::normalize_target(Path::new(&entry.path));
                let Some(stream) = layout.branch_path(&local, Some(variant)) else {
                    continue;
                };
                let held = files.iter().any(|file| {
                    file.path == stream
                        || file
                            .path
                            .strip_prefix(&stream)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
                let deleted_here = parent_trees.iter().try_fold(false, |found, parent| {
                    Ok::<_, eyre::Report>(found || parent.lookup_entry_by_path(&stream)?.is_some())
                })?;
                if !held && !deleted_here {
                    coverage.omitted.push(super::store::PathReason {
                        path: entry.path.clone(),
                        reason: "this checkpoint holds no version from this machine".into(),
                    });
                }
            }
            record.tree.coverage = coverage;
            let mut roots: BTreeMap<String, RootRecord> = BTreeMap::new();
            for file in files {
                let located = layout.locate(&file.path);
                let Some(path) = located.path() else {
                    continue;
                };
                // a gitlink is derivable from the tree, so the record needs
                // no trailer field an older client would refuse to parse
                if file.mode == "160000" {
                    record.tree.coverage.nested.push(super::store::PathReason {
                        path: mise_util::file::display_path(path),
                        reason: super::tracked::NESTED_REPOSITORY_REASON.into(),
                    });
                }
                let label = file.path.split('/').next().unwrap_or_default().to_string();
                let root = roots.entry(label.clone()).or_insert_with(|| RootRecord {
                    label,
                    ..Default::default()
                });
                root.files += 1;
                root.bytes += file.size.unwrap_or_default();
            }
            record.tree.roots = roots.into_values().collect();
        }
        for root in &mut record.tree.roots {
            root.path = match root.label.split('@').next().unwrap_or_default() {
                "home" => mise_util::dirs::TILDE_HOME.to_path_buf(),
                "config" => super::tracked::global_config_dir(),
                "fs" => PathBuf::from(std::path::MAIN_SEPARATOR.to_string()),
                other => bail!("unknown history path root: {other}"),
            };
        }
        Ok(record)
    }

    /// The size of a blob, read from its header at most once per process.
    ///
    /// An object id is its content, so a size never changes and nothing has
    /// to invalidate this. It matters because a published tree repeats the
    /// same blobs in every commit: auditing 401 commits of 7,800 files asked
    /// for the same header 3 million times, 35 s of a 44 s sync.
    fn blob_size_in(repo: &gix::Repository, oid: gix::ObjectId) -> Result<u64> {
        static SIZES: LazyLock<Mutex<HashMap<gix::ObjectId, u64>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        // A cap keeps a long-lived process (the watcher) from growing
        // without bound. Past it the cache stops filling; lookups fall
        // through to a header read, which is the behavior without a cache.
        const MAX_ENTRIES: usize = 1 << 20;
        if let Some(size) = SIZES.lock().expect("blob size cache").get(&oid).copied() {
            return Ok(size);
        }
        #[cfg(test)]
        BLOB_HEADER_READS.with(|count| count.set(count.get() + 1));
        let size = repo.find_header(oid)?.size();
        let mut sizes = SIZES.lock().expect("blob size cache");
        if sizes.len() < MAX_ENTRIES {
            sizes.insert(oid, size);
        }
        Ok(size)
    }

    fn gix_tree_entries(repo: &gix::Repository, tree: &gix::Tree<'_>) -> Result<Vec<TreeEntry>> {
        let mut entries = tree
            .traverse()
            .breadthfirst
            .files()?
            .into_iter()
            .filter(|entry| entry.mode.is_no_tree())
            .map(|entry| {
                let path = std::str::from_utf8(entry.filepath.as_ref())
                    .wrap_err("history cannot represent a non-UTF-8 filename; refusing to change its bytes")?
                    .to_string();
                let mut mode = [0; 6];
                let mode = std::str::from_utf8(entry.mode.as_bytes(&mut mode))?.to_string();
                let size = entry
                    .mode
                    .is_blob_or_symlink()
                    .then(|| Self::blob_size_in(repo, entry.oid))
                    .transpose()?;
                Ok(TreeEntry {
                    mode,
                    oid: entry.oid.to_string(),
                    size,
                    path,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    /// A commit's changes against its parent, and the listing of its own
    /// tree the diff was measured on: **one walk of the tree answers both**,
    /// where reading a whole history used to walk every tree three times.
    fn gix_changes(
        repo: &gix::Repository,
        from: Option<&gix::Tree<'_>>,
        to: &gix::Tree<'_>,
    ) -> Result<(Vec<Change>, Vec<TreeEntry>)> {
        let to_entries = Self::gix_tree_entries(repo, to)?;
        let mut changes = vec![];
        Self::gix_diff_level(
            repo,
            from.map(|tree| tree.id),
            Some(to.id),
            "",
            &mut changes,
        )?;
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        Ok((changes, to_entries))
    }

    /// One level of [`Self::gix_changes`]. A subtree whose id is the same on
    /// both sides holds the same files, so it is not opened: a checkpoint
    /// that changed one file reads the directories on that file's path, not
    /// every saved file twice.
    fn gix_diff_level(
        repo: &gix::Repository,
        from: Option<gix::ObjectId>,
        to: Option<gix::ObjectId>,
        prefix: &str,
        changes: &mut Vec<Change>,
    ) -> Result<()> {
        // name -> (is a tree, mode, id)
        type Level = BTreeMap<String, (bool, gix::object::tree::EntryMode, gix::ObjectId)>;
        let read = |id: Option<gix::ObjectId>| -> Result<Level> {
            let Some(id) = id else {
                return Ok(Level::new());
            };
            let tree = repo.find_tree(id)?;
            let mut level = Level::new();
            for entry in tree.decode()?.entries.iter() {
                let name = std::str::from_utf8(entry.filename.as_ref()).wrap_err(
                    "history cannot represent a non-UTF-8 filename; refusing to change its bytes",
                )?;
                level.insert(
                    name.to_string(),
                    (entry.mode.is_tree(), entry.mode, entry.oid.to_owned()),
                );
            }
            Ok(level)
        };
        let (from, to) = (read(from)?, read(to)?);
        for name in from.keys().chain(to.keys()).collect::<BTreeSet<_>>() {
            let path = format!("{prefix}{name}");
            let (left, right) = (from.get(name), to.get(name));
            if left == right {
                continue;
            }
            let tree_of = |side: Option<&(bool, _, gix::ObjectId)>| {
                side.and_then(|(is_tree, _, id)| is_tree.then_some(*id))
            };
            let file_of = |side: Option<&(bool, gix::object::tree::EntryMode, gix::ObjectId)>| {
                side.and_then(|(is_tree, mode, id)| (!is_tree).then_some((*mode, *id)))
            };
            let (left_tree, right_tree) = (tree_of(left), tree_of(right));
            if left_tree.is_some() || right_tree.is_some() {
                Self::gix_diff_level(repo, left_tree, right_tree, &format!("{path}/"), changes)?;
            }
            let status = match (file_of(left), file_of(right)) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some(left), Some(right)) if left != right => 'M',
                _ => continue,
            };
            changes.push(Change { status, path });
        }
        Ok(())
    }

    /// [`Self::ls_tree`] through an already open repository. A walk over a
    /// tree's files opens it once and passes it here, not once per file.
    pub(crate) fn ls_tree_in(
        &self,
        objects: &gix::Repository,
        spec: &str,
    ) -> Result<Vec<TreeEntry>> {
        if let Some(id) = Self::object_id(spec) {
            let tree = objects
                .find_object(id)
                .wrap_err_with(|| format!("reading {spec}"))?
                .peel_to_tree()?;
            return Self::gix_tree_entries(objects, &tree);
        }
        self.ls_tree(spec)
    }

    /// Recursive listing of a tree (or a path inside it).
    pub fn ls_tree(&self, spec: &str) -> Result<Vec<TreeEntry>> {
        if let Some(id) = Self::object_id(spec) {
            let repo = self.gix()?;
            let tree = repo
                .find_object(id)
                .wrap_err_with(|| format!("reading {spec}"))?
                .peel_to_tree()?;
            // sorted by full path, which is the order `ls-tree -r` walks in
            return Self::gix_tree_entries(&repo, &tree);
        }
        let out = self
            .git
            .output(PlumbingCall::new(["ls-tree", "-r", "-l", "-z", spec]))?;
        let mut entries = vec![];
        for record in out.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let record = std::str::from_utf8(record).wrap_err(
                "history cannot represent a non-UTF-8 filename; refusing to change its bytes",
            )?;
            let Some((meta, path)) = record.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(_kind), Some(oid), Some(size)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            entries.push(TreeEntry {
                mode: mode.to_string(),
                oid: oid.to_string(),
                size: size.parse().ok(),
                path: path.to_string(),
            });
        }
        Ok(entries)
    }

    /// The type of the object at `spec`, or `None` when nothing is there.
    pub(crate) fn object_type(&self, spec: &str) -> Result<Option<String>> {
        let output = self
            .git
            .output_unchecked(PlumbingCall::new(["cat-file", "-t", spec]))?;
        if output.status.success() {
            Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_string(),
            ))
        } else {
            Ok(None)
        }
    }

    /// An empty object of `kind` (`tree` or `blob`), written so it can stand
    /// in for a side of a diff where a path does not exist.
    pub fn empty_object(&self, kind: &str) -> Result<String> {
        match kind {
            "tree" => self.mktree(""),
            _ => self.hash_blob(b""),
        }
    }

    pub fn cat_object(&self, oid: &str) -> Result<Vec<u8>> {
        if let Some(bytes) = self.transient_blob(oid) {
            return Ok(bytes);
        }
        if let Some(id) = Self::object_id(oid) {
            return self.gix_blob(id, u64::MAX);
        }
        self.git
            .output(PlumbingCall::new(["cat-file", "blob", oid]))
            .wrap_err_with(|| format!("reading {oid}"))
    }

    /// A full object id, which gix reads without starting Git. Anything
    /// else is a revision only Git resolves here.
    fn object_id(spec: &str) -> Option<gix::ObjectId> {
        spec.bytes()
            .all(|byte| byte.is_ascii_hexdigit())
            .then(|| gix::ObjectId::from_hex(spec.as_bytes()).ok())
            .flatten()
    }

    /// The blob `id`, refusing anything over `limit` bytes before reading
    /// it, as `cat-file blob` refuses an object that is not a blob.
    fn gix_blob(&self, id: gix::ObjectId, limit: u64) -> Result<Vec<u8>> {
        Self::blob_in(&self.gix()?, id, limit)
    }

    pub fn blob_starts_with(&self, oid: &str, prefix: &[u8]) -> Result<bool> {
        if self.transient_blob(oid).is_none() && Self::object_id(oid).is_some() {
            return self.blob_starts_with_in(&self.gix()?, oid, prefix);
        }
        self.blob_starts_with_in_git(oid, prefix)
    }

    /// [`Self::blob_starts_with`] through an already open repository. Opening
    /// one scans every pack index, so a walk that asks about many blobs opens
    /// it once and passes it here, not once per blob.
    /// Whether this store already holds `oid` as a blob. Only the object
    /// header is read: reusing a cached id must not decompress the file.
    fn holds_blob(&self, gix: &gix::Repository, oid: &str) -> bool {
        if self.transient_blob(oid).is_some() {
            return true;
        }
        let Some(id) = Self::object_id(oid) else {
            return false;
        };
        match gix.find_header(id) {
            Ok(header) => header.kind() == gix::object::Kind::Blob,
            Err(_) => false,
        }
    }

    pub(crate) fn blob_starts_with_in(
        &self,
        repo: &gix::Repository,
        oid: &str,
        prefix: &[u8],
    ) -> Result<bool> {
        if let (None, Some(id)) = (self.transient_blob(oid), Self::object_id(oid)) {
            // gix reads a full object id without starting Git; a blob
            // shorter than the prefix cannot match, so it is never read
            let header = repo
                .find_header(id)
                .wrap_err_with(|| format!("reading {id}"))?;
            if header.kind() != gix::object::Kind::Blob {
                bail!("reading {id}: a {} is not a blob", header.kind());
            }
            if header.size() < prefix.len() as u64 {
                return Ok(false);
            }
            let object = repo
                .find_object(id)
                .wrap_err_with(|| format!("reading {id}"))?;
            return Ok(object.data.starts_with(prefix));
        }
        self.blob_starts_with_in_git(oid, prefix)
    }

    /// A transient (not yet written) blob, or a revision only Git resolves.
    fn blob_starts_with_in_git(&self, oid: &str, prefix: &[u8]) -> Result<bool> {
        if let Some(bytes) = self.transient_blob(oid) {
            return Ok(bytes.starts_with(prefix));
        }
        self.git.blob_starts_with(oid, prefix)
    }

    pub(crate) fn cat_object_bounded(&self, oid: &str, limit: u64) -> Result<Vec<u8>> {
        if let Some(bytes) = self.transient_blob(oid) {
            if bytes.len() as u64 > limit {
                bail!("object exceeds the encrypted content size limit");
            }
            return Ok(bytes);
        }
        if let Some(id) = Self::object_id(oid) {
            return self.gix_blob(id, limit);
        }
        let size: u64 = self
            .output_str(PlumbingCall::new(["cat-file", "-s", oid]))?
            .trim()
            .parse()?;
        if size > limit {
            eyre::bail!("object exceeds the encrypted content size limit");
        }
        self.cat_object(oid)
    }

    /// [`Self::cat_object_bounded`] through an already open repository. A walk
    /// over many encrypted blobs opens the object database once.
    pub(crate) fn cat_object_bounded_in(
        &self,
        objects: &gix::Repository,
        oid: &str,
        limit: u64,
    ) -> Result<Vec<u8>> {
        if let Some(bytes) = self.transient_blob(oid) {
            if bytes.len() as u64 > limit {
                bail!("object exceeds the encrypted content size limit");
            }
            return Ok(bytes);
        }
        if let Some(id) = Self::object_id(oid) {
            return Self::blob_in(objects, id, limit);
        }
        self.cat_object_bounded(oid, limit)
    }

    fn blob_in(objects: &gix::Repository, id: gix::ObjectId, limit: u64) -> Result<Vec<u8>> {
        let header = objects
            .find_header(id)
            .wrap_err_with(|| format!("reading {id}"))?;
        if header.kind() != gix::object::Kind::Blob {
            bail!("reading {id}: a {} is not a blob", header.kind());
        }
        if header.size() > limit {
            bail!("object exceeds the encrypted content size limit");
        }
        Ok(objects
            .find_object(id)
            .wrap_err_with(|| format!("reading {id}"))?
            .detach()
            .data)
    }

    /// Writes `bytes` as a blob, as `hash-object -w --stdin` does (no
    /// filters), without starting Git once per file of a snapshot.
    pub(crate) fn hash_blob(&self, bytes: &[u8]) -> Result<String> {
        self.hash_blob_in(&self.gix()?, bytes)
    }

    /// [`Self::hash_blob`] through an already open repository, for a walk that
    /// writes many blobs (opening one scans every pack index).
    pub(crate) fn hash_blob_in(&self, repo: &gix::Repository, bytes: &[u8]) -> Result<String> {
        Ok(repo
            .write_blob(bytes)
            .wrap_err("writing a blob")?
            .to_string())
    }

<<<<<<< 478931d8361d31c656eedad0951a11afeef97df5
    /// Store a synthesized blob through the same Git child that writes the
    /// trees referring to it: a tree built from an object no child can read
    /// fails at `write-tree`.
    pub(crate) fn store_blob(&self, bytes: &[u8]) -> Result<String> {
        Ok(self
            .output_str(PlumbingCall::new(["hash-object", "-w", "--stdin"]).stdin(bytes))?
            .trim()
            .to_string())
||||||| acb8a1f34
=======
    /// The manifest already read at the full object id `tree`, if any.
    pub(crate) fn cached_manifest(&self, tree: &str) -> Option<super::manifest::Manifest> {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .manifests
            .get(tree)
            .cloned()
    }

    /// Remembers the manifest read at `tree`. Only a full object id is kept:
    /// a revision such as `HEAD` names different content over time.
    pub(crate) fn remember_manifest(&self, tree: &str, manifest: &super::manifest::Manifest) {
        if Self::object_id(tree).is_none() {
            return;
        }
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .manifests
            .insert(tree.to_string(), manifest.clone());
>>>>>>> origin/perf/dot-watch-single-open
    }

    /// Compute the normal Git identity without writing an object. Read APIs
    /// can resolve it in memory until this repository handle is dropped.
    pub(crate) fn transient_blob_id(&self, bytes: &[u8]) -> Result<String> {
        let oid = gix::objs::compute_hash(self.object_hash()?, gix::object::Kind::Blob, bytes)?
            .to_string();
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blobs
            .insert(oid.clone(), bytes.to_vec());
        Ok(oid)
    }

    fn transient_blob(&self, oid: &str) -> Option<Vec<u8>> {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blobs
            .get(oid)
            .cloned()
    }

    pub(crate) fn decrypted_object(&self, ciphertext: &str) -> Option<(String, (String, String))> {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .decrypted
            .get(ciphertext)
            .cloned()
    }

    pub(crate) fn remember_decrypted(
        &self,
        ciphertext: &str,
        path: &str,
        object: (String, String),
    ) {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .decrypted
            .insert(ciphertext.into(), (path.into(), object));
    }

    /// The hash kind of this repository, learned once. Computing a blob id
    /// from bytes does not need the object database open.
    pub(crate) fn object_hash(&self) -> Result<gix::hash::Kind> {
        if let Some(kind) = *self
            .object_hash
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return Ok(kind);
        }
        let kind = self.gix()?.object_hash();
        *self
            .object_hash
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(kind);
        Ok(kind)
    }

    /// Compares two trees, from `a` to `b`. With `paths`, a path that exists
    /// on only one side is compared against an empty tree or blob so an
    /// added or removed path shows up as its whole contents.
    pub fn diff(&self, a: &str, b: &str, opts: &DiffOpts) -> Result<DiffResult> {
        if !super::sync::files::encrypted_paths(self, Some(a))?.is_empty()
            || !super::sync::files::encrypted_paths(self, Some(b))?.is_empty()
        {
            return self.decrypted_diff(a, b, opts);
        }
        let (from, to) = match &opts.paths {
            Some((from_path, to_path)) => {
                let from = format!("{a}:{from_path}");
                let to = format!("{b}:{to_path}");
                match (self.object_type(&from)?, self.object_type(&to)?) {
                    (Some(_), Some(_)) => (from, to),
                    (Some(kind), None) => (from, self.empty_object(&kind)?),
                    (None, Some(kind)) => (self.empty_object(&kind)?, to),
                    (None, None) => {
                        let path = if from_path == to_path {
                            from_path.clone()
                        } else {
                            format!("{from_path} / {to_path}")
                        };
                        bail!("{path} is not in either snapshot");
                    }
                }
            }
            None => (a.to_string(), b.to_string()),
        };
        let call = PlumbingCall::new([
            "diff",
            "--no-ext-diff",
            "--exit-code",
            if opts.patch { "--patch" } else { "--stat" },
            if opts.color {
                "--color=always"
            } else {
                "--color=never"
            },
            &from,
            &to,
        ]);
        if opts.stream {
            let status = self.git.status_inherited(call)?;
            return match status.code() {
                Some(0) => Ok(DiffResult {
                    output: vec![],
                    changed: false,
                }),
                Some(1) => Ok(DiffResult {
                    output: vec![],
                    changed: true,
                }),
                _ => bail!("git diff failed ({status})"),
            };
        }
        let output = self.git.output_unchecked(call)?;
        match output.status.code() {
            Some(0) => Ok(DiffResult {
                output: output.stdout,
                changed: false,
            }),
            Some(1) => Ok(DiffResult {
                output: output.stdout,
                changed: true,
            }),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("git diff failed ({}): {}", output.status, stderr.trim())
            }
        }
    }

    /// Decrypt only for this requested comparison. Git's no-index diff sees
    /// private temporary files, never plaintext objects in the repository.
    fn decrypted_diff(&self, a: &str, b: &str, opts: &DiffOpts) -> Result<DiffResult> {
        use std::io::Write;
        let mut paths = BTreeSet::new();
        for (tree, prefix) in [
            (a, opts.paths.as_ref().map(|p| p.0.as_str())),
            (b, opts.paths.as_ref().map(|p| p.1.as_str())),
        ] {
            for entry in self.ls_tree(tree)? {
                if entry.path.starts_with(".mise-history/") {
                    continue;
                }
                if let Some(prefix) = prefix {
                    if entry.path == prefix {
                        paths.insert(String::new());
                    } else if let Some(relative) = entry.path.strip_prefix(&format!("{prefix}/")) {
                        paths.insert(relative.to_string());
                    }
                } else {
                    paths.insert(entry.path);
                }
            }
        }
        if paths.is_empty() && opts.paths.is_some() {
            bail!("path is not in either snapshot");
        }
        let mut output = vec![];
        let mut changed = false;
        for relative in paths {
            let path = |prefix: &str| {
                if relative.is_empty() {
                    prefix.to_string()
                } else {
                    format!("{prefix}/{relative}")
                }
            };
            let (left_path, right_path) = opts.paths.as_ref().map_or_else(
                || (relative.clone(), relative.clone()),
                |(left, right)| (path(left), path(right)),
            );
            let side = |tree: &str, path: &str, name: Option<&String>| {
                self.restored_object_at(tree, path)
                    .wrap_err_with(|| match name {
                        Some(name) => format!("comparing needs the version in {name}"),
                        None => format!("comparing needs both versions of {path}"),
                    })
            };
            let left = side(a, &left_path, opts.sides.as_ref().map(|s| &s.0))?;
            let right = side(b, &right_path, opts.sides.as_ref().map(|s| &s.1))?;
            if left == right {
                continue;
            }
            changed = true;
            if !opts.patch {
                output.extend_from_slice(format!("{right_path} | changed\n").as_bytes());
                continue;
            }
            let mut left_file = tempfile::NamedTempFile::new()?;
            let mut right_file = tempfile::NamedTempFile::new()?;
            if let Some((mode, oid)) = &left
                && mode != "160000"
            {
                left_file.write_all(&self.cat_object(oid)?)?;
            }
            if let Some((mode, oid)) = &right
                && mode != "160000"
            {
                right_file.write_all(&self.cat_object(oid)?)?;
            }
            let left_name = left_file.path().to_string_lossy().to_string();
            let right_name = right_file.path().to_string_lossy().to_string();
            let diff = self.git.output_unchecked(PlumbingCall::new([
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--patch",
                "--color=never",
                "--",
                &left_name,
                &right_name,
            ]))?;
            if !matches!(diff.status.code(), Some(0 | 1)) {
                bail!("git diff failed: {}", String::from_utf8_lossy(&diff.stderr));
            }
            let text = String::from_utf8_lossy(&diff.stdout)
                .replace(left_name.trim_start_matches('/'), &left_path)
                .replace(right_name.trim_start_matches('/'), &right_path);
            output.extend_from_slice(text.as_bytes());
            if left.as_ref().map(|v| &v.0) != right.as_ref().map(|v| &v.0) {
                output.extend_from_slice(
                    format!(
                        "{right_path}: mode {} -> {}\n",
                        left.as_ref().map_or("absent", |v| v.0.as_str()),
                        right.as_ref().map_or("absent", |v| v.0.as_str())
                    )
                    .as_bytes(),
                );
            }
        }
        Ok(DiffResult { output, changed })
    }

    /// The paths that differ between two snapshot trees (`None` = the empty
    /// tree), without rename detection so a rename reads as remove + add.
    pub(crate) fn changes(&self, from: Option<&str>, to: &str) -> Result<Vec<Change>> {
        let empty;
        let from = match from {
            Some(tree) => tree,
            None => {
                empty = self.empty_object("tree")?;
                &empty
            }
        };
        let out = self.git.output(PlumbingCall::new([
            "diff-tree",
            "-r",
            "-z",
            "--name-status",
            "--no-renames",
            from,
            to,
        ]))?;
        let mut fields = out.split(|byte| *byte == 0);
        let mut changes = vec![];
        while let Some(status) = fields.next() {
            if status.is_empty() {
                continue;
            }
            let Some(path) = fields.next() else {
                break;
            };
            let status = String::from_utf8_lossy(status);
            let Some(status) = status.chars().next() else {
                continue;
            };
            changes.push(Change {
                status,
                path: std::str::from_utf8(path).wrap_err("history cannot represent a non-UTF-8 filename; refusing to change its bytes")?.to_string(),
            });
        }
        Ok(changes)
    }

    /// The parents of a commit.
    pub(crate) fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        Ok(self
            .output_str(PlumbingCall::new(["rev-parse", &format!("{commit}^@")]))?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// The tree of a commit.
    pub(crate) fn output_tree_of(&self, commit: &str) -> Result<String> {
        // `<commit>:` (an empty path) names the commit's root tree. The
        // `^{tree}` spelling would not survive MSYS2's git, whose runtime
        // brace-expands it to `^tree` before git sees it.
        self.output_str(PlumbingCall::new(["rev-parse", &format!("{commit}:")]))
    }

    /// The object at `path` inside `tree_ish`: its mode and oid.
    pub fn object_at(&self, tree_ish: &str, path: &str) -> Result<Option<(String, String)>> {
        if Self::object_id(tree_ish).is_some() {
            return self.object_at_in(&self.gix()?, tree_ish, path);
        }
        self.object_at_by_git(tree_ish, path)
    }

    /// [`Self::object_at`] through an already open repository. Opening this
    /// repository scans every pack index, so a walk that looks up many paths
    /// opens it once and passes it here, not once per path.
    pub(crate) fn object_at_in(
        &self,
        objects: &gix::Repository,
        tree_ish: &str,
        path: &str,
    ) -> Result<Option<(String, String)>> {
        let Some(id) = Self::object_id(tree_ish) else {
            return self.object_at_by_git(tree_ish, path);
        };
        // a missing object holds nothing, as `ls-tree` reports it
        let Some(object) = objects.try_find_object(id)? else {
            return Ok(None);
        };
        // a blob holds no paths; any other failure to reach a tree is
        // the repository's, not an absence
        if object.kind == gix::object::Kind::Blob {
            return Ok(None);
        }
        let tree = object.peel_to_tree()?;
        // as `ls-tree` prints it: six octal digits, so a tree is 040000
        Ok(tree.lookup_entry_by_path(path)?.map(|entry| {
            (
                format!("{:06o}", entry.mode().value()),
                entry.object_id().to_string(),
            )
        }))
    }

    /// [`Self::object_at`] for a revision only Git resolves.
    fn object_at_by_git(&self, tree_ish: &str, path: &str) -> Result<Option<(String, String)>> {
        let output = self
            .git
            .output_unchecked(PlumbingCall::new(["ls-tree", "-z", tree_ish, "--", path]))?;
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(record) = text.split('\0').find(|record| !record.is_empty()) else {
            return Ok(None);
        };
        let Some((meta, _)) = record.split_once('\t') else {
            return Ok(None);
        };
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(_kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
        else {
            return Ok(None);
        };
        Ok(Some((mode.to_string(), oid.to_string())))
    }

    /// [`Self::object_at`] for several paths, in as few git calls as the
    /// command-line limit allows; paths absent from `tree_ish` are left out,
    /// and a failed lookup is an error rather than an absent path.
    pub(crate) fn objects_at(
        &self,
        tree_ish: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, (String, String)>> {
        // keep each command line well under Windows' 32,767-character limit
        const MAX_ARGS_LEN: usize = 16 * 1024;
        let mut objects = BTreeMap::new();
        let mut batch: Vec<&str> = vec![];
        let mut batch_len = 0;
        for (i, path) in paths.iter().enumerate() {
            batch.push(path);
            batch_len += path.len() + 1;
            if batch_len < MAX_ARGS_LEN && i + 1 < paths.len() {
                continue;
            }
            // never call ls-tree with no paths, which lists the whole tree
            let mut args = vec!["ls-tree", "-z", tree_ish, "--"];
            args.append(&mut batch);
            batch_len = 0;
            let output = self.git.output(PlumbingCall::new(args))?;
            for record in output.split(|byte| *byte == 0) {
                let record = String::from_utf8_lossy(record);
                let Some((meta, path)) = record.split_once('\t') else {
                    continue;
                };
                let mut fields = meta.split_whitespace();
                let (Some(mode), Some(_kind), Some(oid)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                objects.insert(path.to_string(), (mode.to_string(), oid.to_string()));
            }
        }
        Ok(objects)
    }

    /// Read live-file contents for restoration. Decrypted objects exist only
    /// in this process; callers must never compose them into a Git tree.
    pub(crate) fn restored_object_at(
        &self,
        tree: &str,
        path: &str,
    ) -> Result<Option<(String, String)>> {
        let Some(object) = self.object_at(tree, path)? else {
            return Ok(None);
        };
        self.restored(&self.encrypted_paths_of(tree)?, path, object)
            .map(Some)
    }

    /// The encrypted streams `tree` declares, read once for a walk over its
    /// files ([`Self::restored`]) instead of once per file.
    pub(crate) fn encrypted_paths_of(&self, tree: &str) -> Result<BTreeSet<String>> {
        self.encrypted_paths_of_in(&self.gix()?, tree)
    }

    /// [`Self::encrypted_paths_of`] through an already open repository.
    pub(crate) fn encrypted_paths_of_in(
        &self,
        objects: &gix::Repository,
        tree: &str,
    ) -> Result<BTreeSet<String>> {
        Ok(super::manifest::Manifest::read_in(objects, tree)?
            .map(|manifest| manifest.encrypted_paths())
            .unwrap_or_default())
    }

    /// [`Self::restored_object_at`] for an object already listed from the
    /// tree, with the tree's encrypted streams read beforehand: a walk over
    /// every saved file then reads the manifest once, not once per file.
    pub(crate) fn restored(
        &self,
        encrypted_paths: &BTreeSet<String>,
        path: &str,
        object: (String, String),
    ) -> Result<(String, String)> {
        // a tree or a gitlink is not a file to restore, so this never opens
        // the repository to answer it
        if matches!(object.0.as_str(), "040000" | "160000") {
            return Ok(object);
        }
        self.restored_in(&self.gix()?, encrypted_paths, path, object)
    }

    /// [`Self::restored`] through an already open repository. A walk that
    /// restores many saved files decrypts them through one open repository
    /// instead of opening it again for each file.
    pub(crate) fn restored_in(
        &self,
        objects: &gix::Repository,
        encrypted_paths: &BTreeSet<String>,
        path: &str,
        object: (String, String),
    ) -> Result<(String, String)> {
        if matches!(object.0.as_str(), "040000" | "160000") {
            return Ok(object);
        }
        let encrypted = encrypted_paths.iter().any(|prefix| {
            path == prefix
                || path
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if encrypted {
            return super::sync::files::decrypt_in(
                self,
                objects,
                path,
                &object,
                console::user_attended_stderr(),
            );
        }
        Ok(object)
    }

    /// Builds a tree from `base` with `overlays` applied: each path is
    /// removed from the tree and, when an object is given, replaced by it.
    ///
    /// **Applied to the tree in this process, writing only what changed.**
    /// Listing every file and handing the lot to Git cost the whole tree on
    /// every call, and a snapshot composes more than once. The result is the
    /// tree [`Self::compose_by_git`] builds, failures included: a path added
    /// beneath a file is refused, as `update-index` refuses it, while a
    /// subtree replaces a file in its way, as `read-tree --prefix` does.
    pub(crate) fn compose(&self, base: &str, overlays: &[Overlay]) -> Result<String> {
        if overlays.is_empty() {
            return Ok(base.to_string());
        }
        // the overlays are applied to the base tree in this process: only the
        // trees along the changed paths are read and written, where listing
        // every file and handing the lot to two Git processes cost the whole
        // tree on every call, and a save composes more than once
        let repo = self.gix()?;
        let base_id = Self::object_id(base)
            .ok_or_else(|| eyre::eyre!("composing needs a tree id, not {base}"))?;
        let mut editor = repo
            .find_object(base_id)
            .wrap_err_with(|| format!("reading {base}"))?
            .peel_to_tree()?
            .edit()?;
        for overlay in overlays {
            // the path and everything under it is replaced
            editor.remove(overlay.path.as_str())?;
            let ancestors: Vec<&str> = overlay
                .path
                .match_indices('/')
                .map(|(at, _)| &overlay.path[..at])
                .filter(|ancestor| {
                    editor
                        .get(*ancestor)
                        .is_some_and(|entry| !entry.mode().is_tree())
                })
                .collect();
            match &overlay.object {
                None => {}
                Some((mode, oid)) if mode == "040000" => {
                    let id = gix::ObjectId::from_hex(oid.as_bytes())?;
                    let holds_files = repo
                        .find_object(id)?
                        .peel_to_tree()?
                        .iter()
                        .next()
                        .is_some();
                    // an empty subtree adds nothing, and takes nothing away
                    if holds_files {
                        for ancestor in &ancestors {
                            editor.remove(*ancestor)?;
                        }
                        editor.upsert(overlay.path.as_str(), tree_entry_kind(mode)?, id)?;
                    }
                }
                Some((mode, oid)) => {
                    if let Some(ancestor) = ancestors.first() {
                        bail!(
                            "'{}' appears as both a file and as a directory ({ancestor} is a file)",
                            overlay.path
                        );
                    }
                    let id = gix::ObjectId::from_hex(oid.as_bytes())?;
                    editor.upsert(overlay.path.as_str(), tree_entry_kind(mode)?, id)?;
                }
            }
        }
        // Windows refuses a loose object another process holds open
        retry_on_permission_denied(|| Ok(editor.write()?.to_string()))
    }

    /// `git write-tree` over `index`, tried again when Windows refuses a loose
    /// object write.
    ///
    /// **Two writers of one object collide on Windows.** Composing trees at
    /// the same time writes the same blobs and subtrees, and Git cannot
    /// replace a loose object another process holds open, so it fails with
    /// `Permission denied`. The object is then written by the other process,
    /// and a second attempt finds it already there.
    #[cfg(test)]
    fn write_tree_retrying(&self, index: &Path) -> Result<String> {
        retry_on_permission_denied(|| {
            self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
        })
    }

    /// [`Self::compose`] as Git applies it, one overlay at a time: the
    /// reference the in-memory version is held to.
    #[cfg(test)]
    pub(crate) fn compose_by_git(&self, base: &str, overlays: &[Overlay]) -> Result<String> {
        if overlays.is_empty() {
            return Ok(base.to_string());
        }
        let scratch = ScratchIndex::new(self.dir(), "compose");
        let index = scratch.path();
        self.git
            .run(PlumbingCall::new(["read-tree", base]).index_file(index))?;
        for overlay in overlays {
            let listed = self.git.output(
                PlumbingCall::new([
                    "ls-files",
                    "-z",
                    "--",
                    &format!(":(literal){}", overlay.path),
                ])
                .index_file(index),
            )?;
            let mut removals: Vec<u8> = vec![];
            for entry in listed.split(|byte| *byte == 0) {
                if entry.is_empty() {
                    continue;
                }
                removals.extend_from_slice(entry);
                removals.push(0);
            }
            // index-only operations; git still insists on a work tree
            if !removals.is_empty() {
                self.git.run(
                    PlumbingCall::new(["update-index", "--force-remove", "-z", "--stdin"])
                        .work_tree(self.dir())
                        .index_file(index)
                        .stdin(&removals),
                )?;
            }
            if let Some((mode, oid)) = &overlay.object {
                if mode == "040000" {
                    let prefix = format!("--prefix={}/", overlay.path);
                    self.git.run(
                        PlumbingCall::new(["read-tree", &prefix, oid])
                            .work_tree(self.dir())
                            .index_file(index),
                    )?;
                } else {
                    let info = format!("{mode},{oid},{}", overlay.path);
                    self.git.run(
                        PlumbingCall::new(["update-index", "--add", "--cacheinfo", &info])
                            .work_tree(self.dir())
                            .index_file(index),
                    )?;
                }
            }
        }
        self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
    }

    /// The commit a ref points at, if the ref exists.
    pub fn ref_oid(&self, name: &str) -> Result<Option<String>> {
        // **Every pull reads these refs dozens of times**, and a Git process
        // apiece made them most of the processes a short pull started. A
        // full ref name gix resolves itself; anything else is a revision
        // only Git resolves here.
        if name == "HEAD" || name.starts_with("refs/") {
            // `rev-parse --verify` prints what the ref names without reading
            // that object, so neither does this; a symbolic ref is followed
            // as deep as Git follows one
            let repo = self.gix()?;
            let mut name = name.to_string();
            for _ in 0..5 {
                let Some(reference) = repo.try_find_reference(name.as_str())? else {
                    return Ok(None);
                };
                match reference.target() {
                    gix::refs::TargetRef::Object(id) => return Ok(Some(id.to_string())),
                    gix::refs::TargetRef::Symbolic(target) => name = target.as_bstr().to_string(),
                }
            }
            bail!("{name}: too many levels of symbolic refs");
        }
        let output = self.git.output_unchecked(PlumbingCall::new([
            "rev-parse",
            "--verify",
            "--quiet",
            name,
        ]))?;
        if !output.status.success() {
            return Ok(None);
        }
        let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!oid.is_empty()).then_some(oid))
    }

    /// Every ref under `prefix` as `(name, oid)`.
    pub(crate) fn list_refs(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let out = self.output_str(PlumbingCall::new([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            prefix,
        ]))?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (name, oid) = line.split_once(' ')?;
                Some((name.to_string(), oid.to_string()))
            })
            .collect())
    }

    /// A commit of `tree` with the given parents.
    pub(crate) fn commit_tree(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &str,
    ) -> Result<String> {
        self.commit_tree_dated(tree, parents, message, None)
    }

    /// [`Self::commit_tree`] with an author date (Git's raw form) other than
    /// now.
    fn commit_tree_dated(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &str,
        author_date: Option<&str>,
    ) -> Result<String> {
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        for parent in parents {
            args.push("-p".to_string());
            args.push(parent.to_string());
        }
        // The message goes on stdin: a large operation lists every affected
        // path, which overflows the kernel's per-argument limit as `-m`.
        let mut body = message.to_string();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let email = super::config::git_email()?;
        let name = super::config::git_name()?;
        let mut call = PlumbingCall::new(args)
            .stdin(body.as_bytes())
            .env("GIT_AUTHOR_NAME", name.as_str())
            .env("GIT_AUTHOR_EMAIL", email.as_str())
            .env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email);
        if let Some(date) = author_date {
            call = call.env("GIT_AUTHOR_DATE", date);
        }
        self.output_str(call)
    }

    /// A commit carrying another commit's identity: its author and committer
    /// as `[name, email, "seconds offset"]`, and its message verbatim.
    pub(crate) fn commit_tree_as(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &[u8],
        author: &[String; 3],
        committer: &[String; 3],
    ) -> Result<String> {
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        for parent in parents {
            args.push("-p".to_string());
            args.push(parent.to_string());
        }
        self.output_str(
            PlumbingCall::new(args)
                .stdin(message)
                .env("GIT_AUTHOR_NAME", author[0].as_str())
                .env("GIT_AUTHOR_EMAIL", author[1].as_str())
                .env("GIT_AUTHOR_DATE", author[2].as_str())
                .env("GIT_COMMITTER_NAME", committer[0].as_str())
                .env("GIT_COMMITTER_EMAIL", committer[1].as_str())
                .env("GIT_COMMITTER_DATE", committer[2].as_str()),
        )
    }

    /// A tree from `mktree -z` records (`<mode> <type> <oid>\t<name>\0`).
    pub(crate) fn mktree_z(&self, listing: &[u8]) -> Result<String> {
        self.output_str(PlumbingCall::new(["mktree", "-z"]).stdin(listing))
    }

    /// Forgets the reflog, which keeps replaced commits reachable.
    pub(crate) fn expire_reflog(&self) -> Result<()> {
        self.git.run(PlumbingCall::new([
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ]))
    }

    /// Deletes every object no ref reaches.
    pub(crate) fn prune_now(&self) -> Result<()> {
        self.git
            .run(PlumbingCall::new(["repack", "-a", "-d", "-q"]))?;
        self.git.run(PlumbingCall::new(["prune", "--expire=now"]))
    }

    /// Moves `name` to `commit` only if it still points at `expected`
    /// (`None`: must not exist).
    pub(crate) fn update_ref(
        &self,
        name: &str,
        commit: &str,
        expected: Option<&str>,
    ) -> Result<()> {
        eyre::ensure!(
            matches!(commit.len(), 40 | 64),
            "unsupported Git object id: {commit}"
        );
        let zero = "0".repeat(commit.len());
        self.git.run(PlumbingCall::new([
            "update-ref",
            name,
            commit,
            expected.unwrap_or(&zero),
        ]))
    }

    /// Deletes a ref if it exists.
    pub(crate) fn delete_ref(&self, name: &str) -> Result<()> {
        if self.ref_oid(name)?.is_some() {
            self.git
                .run(PlumbingCall::new(["update-ref", "-d", name]))?;
        }
        Ok(())
    }

    /// Find all common ancestors without treating Git failures as absence.
    pub(crate) fn merge_bases(&self, local: &str, remote: &str) -> Result<Vec<String>> {
        let output =
            self.git
                .output_unchecked(PlumbingCall::new(["merge-base", "--all", local, remote]))?;
        if output.status.code() == Some(1) {
            return Ok(vec![]);
        }
        if !output.status.success() {
            bail!(
                "cannot determine dotfile Git ancestry: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = String::from_utf8(output.stdout)?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// Merge complete ordinary trees using Git's recursive merge-base handling.
    /// Conflict trees are never adopted or written into live configuration.
    ///
    /// An encrypted blob is opaque. Git text-merges one because its bytes are
    /// ASCII, and the result (conflict markers, or a clean line merge of two
    /// envelopes) is not an age envelope. A path both sides changed is reported
    /// as a conflict and the tree keeps one parent's blob, never a synthesized
    /// merge. The caller decides which side; this layer only refuses to invent one.
    pub(crate) fn merge_tree(&self, local: &str, remote: &str) -> Result<(String, Vec<String>)> {
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            local,
            remote,
        ]))?;
        if !output.status.success() && output.status.code() != Some(1) {
            bail!(
                "cannot merge dotfile Git history: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = String::from_utf8(output.stdout)?;
        let mut fields = text.split('\0');
        let tree = fields
            .next()
            .filter(|tree| !tree.is_empty())
            .ok_or_else(|| eyre::eyre!("Git did not return a merged tree"))?
            .to_owned();
        let conflicts: Vec<String> = fields
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
        self.merge_union_paths(local, remote, tree, conflicts)
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
        let tree = self.refuse_merged_ciphertext(&tree, local, remote, &mut conflicts)?;
        Ok((tree, conflicts))
||||||||| b7b167606
        Ok((tree, conflicts))
=========
        self.merge_union_paths(local, remote, tree, conflicts)
=======
        let (tree, mut conflicts) = self.merge_union_paths(local, remote, tree, conflicts)?;
        let tree = self.refuse_merged_ciphertext(&tree, local, remote, &mut conflicts)?;
        Ok((tree, conflicts))
>>>>>>> origin/local/assembly-api-repair
    }

    /// Resolves the conflicts of `merge = "union"` files in a merged tree, the
    /// same way reconciliation merges them: Git's own result holds conflict
    /// markers, which would otherwise be adopted alongside other files.
    fn merge_union_paths(
        &self,
        local: &str,
        remote: &str,
        tree: String,
        conflicts: Vec<String>,
    ) -> Result<(String, Vec<String>)> {
        use super::manifest::Manifest;
        if conflicts.is_empty() {
            return Ok((tree, conflicts));
        }
        let bases = self.merge_bases(local, remote)?;
        let [base] = bases.as_slice() else {
            return Ok((tree, conflicts));
        };
        let (Some(before), Some(ours), Some(theirs)) = (
            Manifest::read(self, base)?,
            Manifest::read(self, local)?,
            Manifest::read(self, remote)?,
        ) else {
            return Ok((tree, conflicts));
        };
        // entries that disagree about their settings are reported by the
        // callers that merge the manifest itself
        let Ok(manifest) = Manifest::merge(&before, &ours, &theirs) else {
            return Ok((tree, conflicts));
        };
        let mut overlays = vec![];
        let mut unresolved = vec![];
        for path in conflicts {
            let versions = if manifest.union_merges(&path) {
                (
                    self.object_at(base, &path)?,
                    self.object_at(local, &path)?,
                    self.object_at(remote, &path)?,
                )
            } else {
                (None, None, None)
            };
            let (Some(b), Some(o), Some(t)) = versions else {
                unresolved.push(path);
                continue;
            };
            let regular = |mode: &str| matches!(mode, "100644" | "100755");
            if ![&b.0, &o.0, &t.0].into_iter().all(|mode| regular(mode)) {
                unresolved.push(path);
                continue;
            }
            let merged = self.merge3(
                &self.cat_object(&b.1)?,
                &self.cat_object(&o.1)?,
                &self.cat_object(&t.1)?,
                true,
            )?;
            let Some(merged) = merged else {
                unresolved.push(path);
                continue;
            };
            let mode = if o.0 == b.0 { t.0 } else { o.0 };
            overlays.push(Overlay {
                object: Some((mode, self.hash_blob(&merged)?)),
                path,
            });
        }
        if overlays.is_empty() {
            return Ok((tree, unresolved));
        }
        Ok((self.compose(&tree, &overlays)?, unresolved))
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
||||||| 834d2f640
        Ok((tree, conflicts))
=======
        let tree = self.refuse_merged_ciphertext(&tree, local, remote, &mut conflicts)?;
        Ok((tree, conflicts))
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
||||||| merged common ancestors
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
    }

    /// Replace an encrypted blob git synthesized (conflict markers, or a clean
    /// line merge of two envelopes) with one parent's blob and report the path.
    /// A blob only one side changed is left alone, and so is a blob that already
    /// is one parent's.
    fn refuse_merged_ciphertext(
        &self,
        tree: &str,
        local: &str,
        remote: &str,
        conflicts: &mut Vec<String>,
    ) -> Result<String> {
        let magic: &[u8] = b"mise-encrypted-file-v1\n";
        // One open for the whole walk. Opening this repository scans every
        // pack index, so the per-entry `blob_starts_with` and `object_at` this
        // loop used to call opened it once per entry, and a merge of a few
        // thousand saved files spent seconds scanning indexes.
        let objects = self.gix()?;
        let mut overlays = Vec::new();
        for entry in self.ls_tree_in(&objects, tree)? {
            if !self.blob_starts_with_in(&objects, &entry.oid, magic)? {
                continue;
            }
            let ours = self.object_at_in(&objects, local, &entry.path)?;
            let theirs = self.object_at_in(&objects, remote, &entry.path)?;
            let is_envelope = |object: &Option<(String, String)>| {
                object.as_ref().is_some_and(|object| {
                    self.blob_starts_with_in(&objects, &object.1, magic)
                        .unwrap_or(false)
                })
            };
            if !is_envelope(&ours) && !is_envelope(&theirs) {
                continue;
            }
            let synthesized = ours.as_ref().is_none_or(|object| object.1 != entry.oid)
                && theirs.as_ref().is_none_or(|object| object.1 != entry.oid);
            if !synthesized {
                continue;
            }
            if !conflicts.iter().any(|path| path == &entry.path) {
                conflicts.push(entry.path.clone());
            }
            overlays.push(Overlay {
                path: entry.path,
                object: ours.or(theirs),
            });
        }
        if overlays.is_empty() {
            return Ok(tree.to_owned());
        }
        self.compose(tree, &overlays)
    }

    /// Every object, including blobs of earlier versions, reachable from `head`.
    pub(crate) fn reachable_objects(
        &self,
        head: &str,
    ) -> Result<std::collections::BTreeSet<String>> {
        let out = self.output_str(PlumbingCall::new(["rev-list", "--objects", head]))?;
        Ok(out
            .lines()
            .filter_map(|line| line.split(' ').next())
            .map(str::to_string)
            .collect())
    }

    /// Up to `limit` commits reachable from `head`, newest first.
    pub(crate) fn rev_list(&self, head: &str, limit: usize) -> Result<Vec<String>> {
        let count = format!("--max-count={limit}");
        let mut args = vec!["rev-list", "--topo-order"];
        if limit != usize::MAX {
            args.push(&count);
        }
        args.push(head);
        let out = self.output_str(PlumbingCall::new(args))?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// The paths under `stream` that some commit reachable from `head`
    /// deleted: files that were saved and no longer are, whether or not a
    /// later commit saved them again.
    pub(crate) fn deleted_paths_under(&self, head: &str, stream: &str) -> Result<BTreeSet<String>> {
        let literal = format!(":(literal){stream}");
        let out = self.output_str(PlumbingCall::new([
            "log",
            "-z",
            "--format=",
            "--name-only",
            "--diff-filter=D",
            "--no-renames",
            "--full-history",
            // a merge that drops a file deletes it against each parent
            "-m",
            head,
            "--",
            &literal,
        ]))?;
        Ok(out
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub(crate) fn rev_list_after(&self, head: &str, verified: &str) -> Result<Vec<String>> {
        let exclude = format!("^{verified}");
        let out = self.output_str(PlumbingCall::new([
            "rev-list",
            "--topo-order",
            head,
            &exclude,
        ]))?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Three-way merges blob contents; `None` when they conflict or are not
    /// text.
    pub(crate) fn merge3(
        &self,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
        union: bool,
    ) -> Result<Option<Vec<u8>>> {
        for content in [base, ours, theirs] {
            if content.contains(&0) {
                return Ok(None);
            }
        }
        let dir = tempfile::tempdir()?;
        let (b, o, t) = (
            dir.path().join("base"),
            dir.path().join("ours"),
            dir.path().join("theirs"),
        );
        std::fs::write(&b, base)?;
        std::fs::write(&o, ours)?;
        std::fs::write(&t, theirs)?;
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< cbbc6e35f2f6259e1df9aa3547a009347b68aa70
        let mut args = vec!["merge-file", "-p"];
        if union {
            args.push("--union");
        }
        let (o, b, t) = (
            o.to_string_lossy(),
            b.to_string_lossy(),
            t.to_string_lossy(),
        );
        args.extend(["-L", "local", "-L", "base", "-L", "remote", &o, &b, &t]);
        let output = self.git.output_unchecked(PlumbingCall::new(args))?;
||||||| c759f87ba
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-file",
            "-p",
            "-L",
            "local",
            "-L",
            "base",
            "-L",
            "remote",
            &o.to_string_lossy(),
            &b.to_string_lossy(),
            &t.to_string_lossy(),
        ]))?;
=======
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-file",
            "-p",
            "--diff3",
            "-L",
            "local",
            "-L",
            "base",
            "-L",
            "remote",
            &o.to_string_lossy(),
            &b.to_string_lossy(),
            &t.to_string_lossy(),
        ]))?;
>>>>>>> origin/fix/keep-both-additions-01a1fb11
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-file",
            "-p",
            "--diff3",
            "-L",
            "local",
            "-L",
            "base",
            "-L",
            "remote",
            &o.to_string_lossy(),
            &b.to_string_lossy(),
            &t.to_string_lossy(),
        ]))?;
||||||||| b7b167606
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-file",
            "-p",
            "-L",
            "local",
            "-L",
            "base",
            "-L",
            "remote",
            &o.to_string_lossy(),
            &b.to_string_lossy(),
            &t.to_string_lossy(),
        ]))?;
=========
        let mut args = vec!["merge-file", "-p"];
        if union {
            args.push("--union");
        }
        let (o, b, t) = (
            o.to_string_lossy(),
            b.to_string_lossy(),
            t.to_string_lossy(),
        );
        args.extend(["-L", "local", "-L", "base", "-L", "remote", &o, &b, &t]);
        let output = self.git.output_unchecked(PlumbingCall::new(args))?;
>>>>>>>>> Temporary merge branch 2
=======
        let mut args = vec!["merge-file", "-p", "--diff3"];
        if union {
            args.push("--union");
        }
        let (o, b, t) = (
            o.to_string_lossy(),
            b.to_string_lossy(),
            t.to_string_lossy(),
        );
        args.extend(["-L", "local", "-L", "base", "-L", "remote", &o, &b, &t]);
        let output = self.git.output_unchecked(PlumbingCall::new(args))?;
>>>>>>> origin/local/assembly-api-repair
        // exit status is the number of conflicts; negative on error
        match output.status.code() {
            Some(0) => Ok(Some(output.stdout)),
            Some(code) if code > 0 => Ok(Self::keep_disjoint_additions(&output.stdout)),
            _ => bail!(
                "git merge-file failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
<<<<<<< cbbc6e35f2f6259e1df9aa3547a009347b68aa70
<<<<<<< a2794cae085c9f732620521b2b9e4867bba8cea8
    /// Copies every ref (and the objects behind them) into the repository at
    /// `destination`, as a `+refs/*:refs/*` fetch would. The refspec's globs
    /// would reach MSYS2's git expanded against the working directory, so this
    /// is a mirror push instead, run as plumbing: the user's push settings
    /// (`push.gpgSign`, `push.pushOption`) would fail a push to a local
    /// repository.
    pub(crate) fn mirror_into(&self, destination: &Path) -> Result<()> {
        // a mirror push of no refs fails, where the fetch did nothing
        if self.list_refs("refs/")?.is_empty() {
            return Ok(());
        }
        let url = url::Url::from_file_path(destination)
            .map_err(|_| eyre::eyre!("cannot address {}", display_path(destination)))?;
        self.git.run(PlumbingCall::new([
            // the user's configuration is not read, so `GIT_PROTOCOL_FROM_USER=0`
            // would otherwise refuse the file transport of this private copy
            "-c",
            "protocol.file.allow=always",
            "push",
            "--quiet",
            "--mirror",
            url.as_str(),
        ]))
    }

    /// Runs a network command with the user's git configuration.
||||||| 834d2f640
    /// Runs a network command with the user's git configuration.
=======
||||||| c759f87ba
=======
||||||| merged common ancestors
<<<<<<<<< Temporary merge branch 1
=======
    /// Copies every ref (and the objects behind them) into the repository at
    /// `destination`, as a `+refs/*:refs/*` fetch would. The refspec's globs
    /// would reach MSYS2's git expanded against the working directory, so this
    /// is a mirror push instead, run as plumbing: the user's push settings
    /// (`push.gpgSign`, `push.pushOption`) would fail a push to a local
    /// repository.
    pub(crate) fn mirror_into(&self, destination: &Path) -> Result<()> {
        // a mirror push of no refs fails, where the fetch did nothing
        if self.list_refs("refs/")?.is_empty() {
            return Ok(());
        }
        let url = url::Url::from_file_path(destination)
            .map_err(|_| eyre::eyre!("cannot address {}", display_path(destination)))?;
        self.git.run(PlumbingCall::new([
            // the user's configuration is not read, so `GIT_PROTOCOL_FROM_USER=0`
            // would otherwise refuse the file transport of this private copy
            "-c",
            "protocol.file.allow=always",
            "push",
            "--quiet",
            "--mirror",
            url.as_str(),
        ]))
    }

>>>>>>> origin/local/assembly-api-repair
    /// Two machines appended different lines at the same spot. `git merge-file`
    /// reports a conflict whose base side is empty, which is not a clash: neither
    /// side deleted or changed anything the other kept. Both additions stand, in
    /// local-then-remote order. A conflict whose base side holds text is a real
    /// clash and stays one.
    fn keep_disjoint_additions(merged: &[u8]) -> Option<Vec<u8>> {
        let text = std::str::from_utf8(merged).ok()?;
        if !text.contains("<<<<<<< local\n") {
            return None;
        }
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find("<<<<<<< local\n") {
            out.push_str(&rest[..start]);
            let body = &rest[start + "<<<<<<< local\n".len()..];
            let (local, after_local) = body.split_once("||||||| base\n")?;
            let (base, after_base) = after_local.split_once("=======\n")?;
            let (remote, after) = after_base.split_once(">>>>>>> remote\n")?;
            if !base.is_empty() {
                return None;
            }
            out.push_str(local);
            out.push_str(remote);
            rest = after;
        }
        out.push_str(rest);
        Some(out.into_bytes())
    }

>>>>>>> origin/fix/keep-both-additions-01a1fb11
    /// Runs a network command with the user's git configuration, bounded
    /// by `history.network_timeout`. `0` waits without a limit.
<<<<<<< b94211efdf93806ef9ab12bcec208b018403a170
>>>>>>> origin/fix/dotfiles-sync-source-a165f59
||||||| merged common ancestors
||||||||| abb46aeb8
    /// Runs a network command with the user's git configuration.
=========
    /// Copies every ref (and the objects behind them) into the repository at
    /// `destination`, as a `+refs/*:refs/*` fetch would. The refspec's globs
    /// would reach MSYS2's git expanded against the working directory, so this
    /// is a mirror push instead, run as plumbing: the user's push settings
    /// (`push.gpgSign`, `push.pushOption`) would fail a push to a local
    /// repository.
    pub(crate) fn mirror_into(&self, destination: &Path) -> Result<()> {
        // a mirror push of no refs fails, where the fetch did nothing
        if self.list_refs("refs/")?.is_empty() {
            return Ok(());
        }
        let url = url::Url::from_file_path(destination)
            .map_err(|_| eyre::eyre!("cannot address {}", display_path(destination)))?;
        self.git.run(PlumbingCall::new([
            // the user's configuration is not read, so `GIT_PROTOCOL_FROM_USER=0`
            // would otherwise refuse the file transport of this private copy
            "-c",
            "protocol.file.allow=always",
            "push",
            "--quiet",
            "--mirror",
            url.as_str(),
        ]))
    }

    /// Runs a network command with the user's git configuration.
>>>>>>>>> Temporary merge branch 2
=======
>>>>>>> origin/local/assembly-api-repair
    pub(crate) fn network<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
    ) -> Result<std::process::Output> {
        self.git
            .network_output(PlumbingCall::new(args), super::scope::network_timeout())
    }

    pub(crate) const ANNOTATION_TRAILER: &'static str = "Mise-Annotation: ";

    /// An annotation is an empty ordinary child commit, so labels and
    /// descriptions travel with the same ancestry without rewriting it.
    pub(crate) fn write_annotation(
        &self,
        target: &str,
        annotation: &super::store::Annotation,
    ) -> Result<()> {
        let head = self
            .ref_oid(Self::HISTORY_REF)?
            .ok_or_else(|| eyre::eyre!("no history to annotate"))?;
        if !self
            .rev_list(&head, usize::MAX)?
            .iter()
            .any(|commit| commit == target)
        {
            bail!("the annotated commit is not in the current history");
        }
        let message = format!(
            "annotate dotfile history\n\n{}{}",
            Self::ANNOTATION_TRAILER,
            serde_json::to_string(&(target, annotation))?
        );
        let commit = self.commit_tree(&self.output_tree_of(&head)?, vec![&head], &message)?;
        self.update_history_head(&commit, Some(&head))
    }

    pub(crate) fn read_annotation(
        &self,
        commit: &str,
    ) -> Result<Option<(String, super::store::Annotation)>> {
        let message = self.output_str(PlumbingCall::new(["show", "-s", "--format=%B", commit]))?;
        Self::annotation_from_message(&message)
    }

    pub(crate) fn annotation_from_message(
        message: &str,
    ) -> Result<Option<(String, super::store::Annotation)>> {
        message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::ANNOTATION_TRAILER))
            .map(|text| serde_json::from_str(text).map_err(Into::into))
            .transpose()
    }

    fn output_str(&self, call: PlumbingCall<'_>) -> Result<String> {
        self.git.output_str(call)
    }
}

#[cfg(unix)]
pub(crate) fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
pub(crate) fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(path.to_string_lossy().replace('\\', "/").into_bytes())
}

pub(crate) fn unavailable_reason() -> String {
    if cfg!(target_os = "macos") && Path::new("/usr/bin/git").exists() {
        "Xcode Command Line Tools are not installed (run `xcode-select --install`)".into()
    } else {
        "git not found".into()
    }
}

/// The kind a tree entry of git mode `mode` has in a gix tree editor.
fn tree_entry_kind(mode: &str) -> Result<gix::objs::tree::EntryKind> {
    use gix::objs::tree::EntryKind;
    Ok(match mode {
        "040000" => EntryKind::Tree,
        "100644" => EntryKind::Blob,
        "100755" => EntryKind::BlobExecutable,
        "120000" => EntryKind::Link,
        "160000" => EntryKind::Commit,
        other => bail!("unsupported tree entry mode {other}"),
    })
}

/// Runs `run`, again after a short pause while it fails with `Permission
/// denied`, up to five attempts in all; any other error is returned at once.
fn retry_on_permission_denied<T>(mut run: impl FnMut() -> Result<T>) -> Result<T> {
    const ATTEMPTS: u32 = 5;
    let mut attempt = 1;
    loop {
        match run() {
            Err(err) if attempt < ATTEMPTS && format!("{err:#}").contains("Permission denied") => {
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
                attempt += 1;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_history_can_be_written_and_read() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("repo.git");
        let output = std::process::Command::new(mise_util::git::plumbing_binary().unwrap())
            .args(["init", "--bare", "--quiet", "--object-format=sha256"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let repo = super::HistoryRepo {
            git: mise_util::git::GitPlumbing::new(path),
            transient: Default::default(),
            object_hash: Default::default(),
        };
        let tree = repo.empty_object("tree").unwrap();
        let commit = repo.commit_tree(&tree, vec![], "sha256 history").unwrap();
        assert_eq!(commit.len(), 64);
        repo.update_history_head(&commit, None).unwrap();
        assert_eq!(
            repo.history_messages().unwrap(),
            vec![(commit.clone(), "sha256 history".into())]
        );
        let checkpoint = repo.read_meta(&commit).unwrap();
        assert_eq!(checkpoint.uuid, commit);
        assert_eq!(checkpoint.description, "sha256 history");
    }

    /// A message past the kernel's per-argument limit (128 KiB) still commits.
    #[test]
    fn commit_tree_accepts_a_message_larger_than_one_argument() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("repo.git");
        let output = std::process::Command::new(mise_util::git::plumbing_binary().unwrap())
            .args(["init", "--bare", "--quiet", "--object-format=sha1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let repo = super::HistoryRepo {
            git: mise_util::git::GitPlumbing::new(path),
            transient: Default::default(),
            object_hash: Default::default(),
        };
        let tree = repo.empty_object("tree").unwrap();
        let message = format!("apply\n\n{}", "x".repeat(200 * 1024));
        let commit = repo.commit_tree(&tree, vec![], &message).unwrap();
        assert_eq!(commit.len(), 40);
        let git = repo.gix().unwrap();
        let object = git
            .find_commit(gix::ObjectId::from_hex(commit.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            object.message_raw().unwrap(),
            format!("{message}\n").as_bytes()
        );
    }

    /// Blobs written in-process get the ids `hash-object` gives them, in
    /// either object format, and Git reads back the same bytes.
    #[test]
    fn blob_ids_match_git_hash_object() {
        let Some(binary) = mise_util::git::plumbing_binary() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let contents: [&[u8]; 6] = [
            b"",
            b"line\n",
            b"crlf\r\nline\r\n",
            b"\0\xff\xfe binary \x00\n",
            b"../target/of/a/symlink",
            &vec![7; 8 * 1024 * 1024 + 1],
        ];
        for format in ["sha1", "sha256"] {
            let path = temp.path().join(format!("{format}.git"));
            let output = std::process::Command::new(binary)
                .args(["init", "--bare", "--quiet"])
                .arg(format!("--object-format={format}"))
                .arg(&path)
                .output()
                .unwrap();
            assert!(output.status.success());
            let repo = super::HistoryRepo {
                git: mise_util::git::GitPlumbing::new(path),
                transient: Default::default(),
                object_hash: Default::default(),
            };
            for bytes in contents {
                let expected = repo
                    .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(bytes))
                    .unwrap();
                assert_eq!(repo.transient_blob_id(bytes).unwrap(), expected);
                assert!(repo.object_type(&expected).unwrap().is_none());
                assert_eq!(repo.hash_blob(bytes).unwrap(), expected);
                assert_eq!(repo.hash_blob(bytes).unwrap(), expected);
                assert_eq!(
                    repo.git
                        .output(PlumbingCall::new(["cat-file", "blob", &expected]))
                        .unwrap(),
                    bytes
                );
            }
        }
    }

    /// The header check reads full object ids in-process and agrees with
    /// the Git-backed check on matches, mismatches, short blobs and trees.
    #[test]
    fn blob_starts_with_matches_git() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let magic: &[u8] = b"mise-encrypted-file-v1\n";
        let encrypted = repo.hash_blob(b"mise-encrypted-file-v1\nbody").unwrap();
        let plain = repo.hash_blob(b"mise-encrypted-file-v2\nbody").unwrap();
        let short = repo.hash_blob(b"mise").unwrap();
        for (oid, expected) in [(&encrypted, true), (&plain, false), (&short, false)] {
            assert_eq!(repo.blob_starts_with(oid, magic).unwrap(), expected);
            assert_eq!(repo.git.blob_starts_with(oid, magic).unwrap(), expected);
        }
        let tree = repo.empty_object("tree").unwrap();
        assert!(repo.blob_starts_with(&tree, magic).is_err());
        assert!(repo.blob_starts_with(&"0".repeat(40), magic).is_err());
    }

    #[test]
    fn history_messages_match_git_topological_order() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let tree = repo.empty_object("tree").unwrap();
        let base = repo.commit_tree(&tree, vec![], "base").unwrap();
        let first = repo.commit_tree(&tree, vec![&base], "first").unwrap();
        let second = repo.commit_tree(&tree, vec![&base], "second").unwrap();
        let merge = repo
            .commit_tree(&tree, vec![&first, &second], "merge")
            .unwrap();
        repo.update_history_head(&merge, None).unwrap();

        let messages = repo.history_messages().unwrap();
        let commits = messages
            .iter()
            .map(|(commit, _)| commit.clone())
            .collect::<Vec<_>>();
        assert_eq!(commits, repo.rev_list(&merge, usize::MAX).unwrap());
        for (commit, message) in messages {
            let expected = [
                (&base, "base"),
                (&first, "first"),
                (&second, "second"),
                (&merge, "merge"),
            ]
            .into_iter()
            .find_map(|(expected_commit, expected_message)| {
                (expected_commit == &commit).then_some(expected_message)
            });
            assert_eq!(Some(message.as_str()), expected);
        }
    }

    #[test]
    fn mirror_into_copies_every_ref_and_skips_an_empty_history() {
        let temp = tempfile::tempdir().unwrap();
        let source = repo(&temp.path().join("source"));
        let destination = repo(&temp.path().join("destination"));
        source.mirror_into(destination.dir()).unwrap();
        assert!(destination.list_refs("refs/").unwrap().is_empty());

        let tree = source.empty_object("tree").unwrap();
        let commit = source.commit_tree(&tree, vec![], "saved files").unwrap();
        source.update_history_head(&commit, None).unwrap();
        source.update_ref("refs/mise/other", &commit, None).unwrap();
        source.mirror_into(destination.dir()).unwrap();
        assert_eq!(
            destination.list_refs("refs/").unwrap(),
            source.list_refs("refs/").unwrap()
        );
        assert_eq!(destination.output_tree_of(&commit).unwrap(), tree);
    }

    #[test]
    fn annotations_are_ordinary_commits_not_parallel_refs() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let tree = crate::history::manifest::Manifest::default()
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let original = repo.commit_tree(&tree, vec![], "saved files").unwrap();
        repo.update_history_head(&original, None).unwrap();
        let annotation = crate::history::store::Annotation {
            description: Some("configure editor".into()),
            labels: Some(vec!["working".into()]),
            updated_at: crate::history::store::now_rfc3339(),
            ..Default::default()
        };
        repo.write_annotation(&original, &annotation).unwrap();
        let head = repo
            .ref_oid(super::HistoryRepo::HISTORY_REF)
            .unwrap()
            .unwrap();
        assert_ne!(head, original);
        assert_eq!(repo.output_tree_of(&head).unwrap(), tree);
        assert_eq!(
            repo.rev_list(&head, usize::MAX).unwrap(),
            vec![head.clone(), original.clone()]
        );
        let (target, restored) = repo.read_annotation(&head).unwrap().unwrap();
        assert_eq!(target, original);
        assert_eq!(restored.description, annotation.description);
        assert_eq!(restored.labels, annotation.labels);
        assert!(repo.list_refs("refs/notes/").unwrap().is_empty());
    }

    use super::*;
    use std::process::Command;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn repo(tmp: &Path) -> HistoryRepo {
        HistoryRepo::open_or_init_in(&tmp.join("state"))
            .unwrap()
            .expect("git is required for these tests")
    }

    #[test]
    fn merge_tree_never_writes_conflict_markers_into_saved_objects() {
        // Encryption is randomized, so two machines saving the same file hold
        // different ciphertext. Git sees a conflict; its text merge must not
        // become a saved version that no envelope parser can read.
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let path = "home/secret";
        let commit = |bytes: &[u8], parents: Vec<&str>| {
            let blob = repo.hash_blob(bytes).unwrap();
            let tree = repo
                .write_tree(&[("100644".into(), blob, path.into())])
                .unwrap();
            repo.commit_tree(&tree, parents, "save").unwrap()
        };
        let base = commit(b"mise-encrypted-file-v1\nbase\n", vec![]);
        let local = commit(b"mise-encrypted-file-v1\nlocal\n", vec![&base]);
        let remote = commit(b"mise-encrypted-file-v1\nremote\n", vec![&base]);
        let (merged, conflicts) = repo.merge_tree(&local, &remote).unwrap();
        assert_eq!(conflicts, vec![path.to_string()]);
        assert_eq!(
            repo.object_at(&merged, path).unwrap(),
            repo.object_at(&local, path).unwrap(),
        );
    }

    fn root(label: &str, path: &Path, files: &[&str]) -> CaptureRoot {
        CaptureRoot {
            label: label.into(),
            path: path.to_path_buf(),
            files: files.iter().map(PathBuf::from).collect(),
            bytes: 0,
        }
    }

    fn paths_of(repo: &HistoryRepo, tree: &str) -> Vec<String> {
        repo.ls_tree(tree)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    #[test]
    fn rebuilding_preserves_the_writers_matcher_version() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/.native".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: Some(vec!["sessions/**".into()]),
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = manifest
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let current = super::super::tracked::MATCHER_VERSION;
        for matcher in [None, Some(current), Some(current + 1)] {
            let mut checkpoint =
                crate::history::checkpoint::test_checkpoint("matcher", Some(&tree));
            checkpoint.tree.coverage.matcher = matcher;
            let commit = repo.write_checkpoint(Some(&tree), &checkpoint).unwrap();
            let rebuilt = repo.read_meta(&commit).unwrap();
            assert_eq!(rebuilt.tree.coverage.matcher, matcher);
            let state = super::super::replay::classify_coverage(
                &rebuilt.tree.coverage,
                "~/.native/new.txt",
            );
            if matcher == Some(current) {
                assert!(matches!(state, super::super::replay::PathState::Absent));
            } else {
                assert!(matches!(
                    state,
                    super::super::replay::PathState::Unevaluable(_)
                ));
            }
        }
    }

    /// The merged repository tree is adopted alongside the files a pull
    /// writes, so a union file must not hold conflict markers in it.
    #[test]
    fn merged_trees_keep_both_sides_of_union_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/notes".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: Some("union".into()),
            }],
            ..Default::default()
        };
        let commit = |index: &str, plain: &str, parents: Vec<&str>| {
            let blob = |content: &str| repo.hash_blob(content.as_bytes()).unwrap();
            let tree = repo
                .write_tree(&[
                    ("100644".into(), blob(index), "home/notes/index".into()),
                    ("100644".into(), blob(plain), "home/.plain".into()),
                ])
                .unwrap();
            let tree = manifest.write(&repo, &tree).unwrap();
            repo.commit_tree(&tree, parents, "test").unwrap()
        };
        let base = commit("start\n", "start\n", vec![]);
        let local = commit("start\nlocal\n", "local\n", vec![&base]);
        let remote = commit("start\nremote\n", "remote\n", vec![&base]);

        let (tree, conflicts) = repo.merge_tree(&local, &remote).unwrap();

        assert_eq!(conflicts, vec!["home/.plain".to_string()]);
        let (_, oid) = repo.object_at(&tree, "home/notes/index").unwrap().unwrap();
        assert_eq!(repo.cat_object(&oid).unwrap(), b"start\nlocal\nremote\n");
    }

    #[test]
    fn omitted_capture_paths_survive_rebuilding_from_git() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/.native".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = manifest
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let tracked = manifest.tracking().unwrap();
        let mut checkpoint = crate::history::checkpoint::test_checkpoint("omitted", Some(&tree));
        checkpoint.tree.coverage = tracked.coverage(&super::super::tracked::Walk {
            entries: tracked.entries.clone(),
            ..Default::default()
        });
        checkpoint
            .tree
            .coverage
            .omitted
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(mise_util::dirs::HOME.join(".native/large")),
                reason: "size limit".into(),
            });
        checkpoint
            .tree
            .coverage
            .incomplete
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(
                    mise_util::dirs::HOME.join(".native/unreadable"),
                ),
                reason: "scan limit".into(),
            });
        // a repository the capture skipped: the trailer is frozen for
        // released clients, so it cannot have a field of its own, and it
        // travels as the omission it is. A machine that rebuilds from Git
        // has to know about the skip — otherwise, once that directory
        // loses its `.git`, its files look like ones this checkpoint held
        // and did not have, and a rollback deletes them.
        checkpoint
            .tree
            .coverage
            .nested
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(mise_util::dirs::HOME.join(".native/plugin")),
                reason: super::super::tracked::NESTED_REPOSITORY_REASON.into(),
            });
        let commit = repo.write_checkpoint(Some(&tree), &checkpoint).unwrap();
        let rebuilt = repo.read_meta(&commit).unwrap();
        let omitted: Vec<_> = rebuilt
            .tree
            .coverage
            .omitted
            .iter()
            .map(|item| item.path.as_str())
            .collect();
        assert!(
            omitted.contains(&"~/.native/large"),
            "omissions lost: {omitted:?}"
        );
        assert!(
            omitted.contains(&"~/.native/plugin"),
            "the skipped repository did not survive the round trip: {omitted:?}"
        );
        assert_eq!(
            rebuilt.tree.coverage.incomplete[0].path,
            "~/.native/unreadable"
        );
        // sync reads the same record as portable streams
        let mut streams = repo.uncaptured_streams(&commit).unwrap();
        streams.sort();
        assert_eq!(
            streams,
            [
                "home/.native/large",
                "home/.native/plugin",
                "home/.native/unreadable"
            ]
        );
    }

    #[test]
    fn capture_ignores_attributes_and_preserves_raw_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(".gitattributes"), "* text eol=lf\n").unwrap();
        std::fs::write(home.join("native"), b"a\r\nb\r\n").unwrap();
        let Some(repo) = HistoryRepo::open_or_init_in(&tmp.path().join("store")).unwrap() else {
            return;
        };
        let captured = repo.capture(&[root("home", &home, &["native"])]).unwrap();
        let (_, oid) = repo
            .object_at(&captured.tree, "home/native")
            .unwrap()
            .unwrap();
        assert_eq!(repo.cat_object(&oid).unwrap(), b"a\r\nb\r\n");
    }

    #[test]
    fn capture_takes_exactly_the_listed_files() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".config/app")).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        std::fs::write(home.join(".config/app/a.toml"), "a\n").unwrap();
        std::fs::write(home.join(".config/app/skipped"), "no\n").unwrap();
        std::fs::write(home.join(".gitignore"), "*\n").unwrap();
        let repo = repo(tmp.path());
        let result = repo
            .capture(&[root(
                "home",
                &home,
                &[".zshrc", ".config/app/a.toml", ".gitignore"],
            )])
            .unwrap();
        assert_eq!(
            paths_of(&repo, &result.tree),
            vec!["home/.config/app/a.toml", "home/.gitignore", "home/.zshrc"]
        );
        assert_eq!(result.roots[0].files, 3);
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let tree = gix
            .find_tree(gix::ObjectId::from_hex(result.tree.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            HistoryRepo::gix_tree_entries(&gix, &tree).unwrap(),
            repo.ls_tree(&result.tree).unwrap()
        );
        // the same content is the same tree
        let again = repo
            .capture(&[root(
                "home",
                &home,
                &[".zshrc", ".config/app/a.toml", ".gitignore"],
            )])
            .unwrap();
        assert_eq!(again.tree, result.tree);
    }

    /// Composing in memory builds the tree Git builds one overlay at a time,
    /// and refuses what Git refuses.
    #[test]
    fn compose_matches_git() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = |content: &str| repo.hash_blob(content.as_bytes()).unwrap();
        let put = |path: &str, mode: &str, oid: &str| Overlay {
            path: path.into(),
            object: Some((mode.into(), oid.into())),
        };
        let absent = |path: &str| Overlay {
            path: path.into(),
            object: None,
        };
        let empty = repo.empty_object("tree").unwrap();
        let gitlink = "1111111111111111111111111111111111111111";
        let base = repo
            .compose_by_git(
                &empty,
                &[
                    put("home/a", "100644", &blob("a")),
                    put("home/dir/x", "100644", &blob("x")),
                    put("home/dir/y", "100755", &blob("y")),
                    put("home/dir/sub/z", "100644", &blob("z")),
                    put("home/dir-b/q", "100644", &blob("q")),
                    put("home/dir.txt", "100644", &blob("t")),
                    put("home/dir0", "100644", &blob("0")),
                    put("home/link", "120000", &blob("a")),
                    put("home/mod", "160000", gitlink),
                ],
            )
            .unwrap();
        let subtree = repo
            .compose_by_git(
                &empty,
                &[
                    put("s1", "100644", &blob("s1")),
                    put("deep/s2", "100644", &blob("s2")),
                ],
            )
            .unwrap();
        let cases: Vec<(&str, Vec<Overlay>)> = vec![
            ("replace a file", vec![put("home/a", "100644", &blob("a2"))]),
            ("remove a file", vec![absent("home/dir/x")]),
            ("remove a directory", vec![absent("home/dir")]),
            (
                "remove a sibling that sorts beside a directory",
                vec![absent("home/dir-b")],
            ),
            (
                "file over a directory",
                vec![put("home/dir", "100644", &blob("d"))],
            ),
            (
                "subtree over a file",
                vec![put("home/a", "040000", &subtree)],
            ),
            (
                "subtree beneath a file",
                vec![put("home/a/new", "040000", &subtree)],
            ),
            (
                "empty subtree beneath a file",
                vec![put("home/a/new", "040000", &empty)],
            ),
            (
                "file beneath a file",
                vec![put("home/a/new", "100644", &blob("n"))],
            ),
            (
                "a later overlay undoes an earlier one",
                vec![put("home/new/f", "100644", &blob("f")), absent("home/new")],
            ),
            (
                "the last overlay of a path wins",
                vec![
                    put("home/a", "100644", &blob("first")),
                    put("home/a", "100755", &blob("second")),
                ],
            ),
            (
                "gitlink over a directory",
                vec![put("home/dir/sub", "160000", gitlink)],
            ),
            (
                "symlink over a file",
                vec![put("home/dir0", "120000", &blob("x"))],
            ),
            ("remove everything", vec![absent("home")]),
            (
                "file beneath a file added earlier",
                vec![
                    put("home/fresh", "100644", &blob("f")),
                    put("home/fresh/inner", "100644", &blob("i")),
                ],
            ),
        ];
        for (name, overlays) in cases {
            let memory = repo.compose(&base, &overlays);
            let git = repo.compose_by_git(&base, &overlays);
            // only a path added beneath a file is refused; anything else
            // failing both ways would hide a broken comparison
            let refused = name.starts_with("file beneath a file");
            match (&memory, &git) {
                (Ok(memory), Ok(git)) if !refused => assert_eq!(memory, git, "{name}"),
                (Err(_), Err(_)) if refused => {}
                _ => panic!("{name}: in memory {memory:?}, by git {git:?}"),
            }
        }
    }

    /// The reads gix serves answer exactly as the Git commands they replace.
    #[test]
    fn gix_reads_match_git() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let file = repo.hash_blob(b"content").unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[
                    Overlay {
                        path: "home/dir/file".into(),
                        object: Some(("100644".into(), file.clone())),
                    },
                    Overlay {
                        path: "home/tool".into(),
                        object: Some(("100755".into(), file.clone())),
                    },
                ],
            )
            .unwrap();
        let commit = repo.commit_tree(&tree, vec![], "first").unwrap();
        repo.update_history_head(&commit, None).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg(format!("--git-dir={}", repo.dir().display()))
                .args(args)
                .output()
                .unwrap();
            out.status
                .success()
                .then(|| String::from_utf8(out.stdout).unwrap())
        };
        let ls_tree = |tree_ish: &str, path: &str| {
            git(&["ls-tree", tree_ish, "--", path]).and_then(|out| {
                let (meta, _) = out.split_once('\t')?;
                let fields: Vec<_> = meta.split_whitespace().collect();
                Some((fields[0].to_string(), fields[2].to_string()))
            })
        };
        let missing = "0".repeat(commit.len());
        for tree_ish in [&commit, &tree, &file, &missing] {
            for path in [
                "home/dir/file",
                "home/dir",
                "home/tool",
                "home/absent",
                "absent/deeper",
            ] {
                assert_eq!(
                    repo.object_at(tree_ish, path).unwrap(),
                    ls_tree(tree_ish, path),
                    "{tree_ish} {path}"
                );
            }
        }
        // a ref naming a missing object still resolves, as with Git
        std::fs::write(
            repo.dir().join("refs/heads/dangling"),
            format!("{missing}\n"),
        )
        .unwrap();
        for name in [
            HistoryRepo::HISTORY_REF,
            "HEAD",
            "refs/heads/absent",
            "refs/heads/dangling",
        ] {
            assert_eq!(
                repo.ref_oid(name).unwrap(),
                git(&["rev-parse", "--verify", "--quiet", name]).map(|out| out.trim().to_string()),
                "{name}"
            );
        }
        let mut deep = vec![];
        for (index, path) in ["a-b", "a/x", "a.c", "ab/y", "a/z/w", "home/dir/file"]
            .into_iter()
            .enumerate()
        {
            deep.push(Overlay {
                path: path.into(),
                object: Some((
                    "100644".into(),
                    repo.hash_blob(format!("{index}").as_bytes()).unwrap(),
                )),
            });
        }
        let deep = repo.compose(&tree, &deep).unwrap();
        for spec in [&deep, &commit] {
            let listed: Vec<_> = repo
                .ls_tree(spec)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    format!(
                        "{} {} {:?} {}",
                        entry.mode, entry.oid, entry.size, entry.path
                    )
                })
                .collect();
            let expected: Vec<_> = git(&["ls-tree", "-r", "-l", spec])
                .unwrap()
                .lines()
                .map(|line| {
                    let (meta, path) = line.split_once('\t').unwrap();
                    let fields: Vec<_> = meta.split_whitespace().collect();
                    format!(
                        "{} {} {:?} {path}",
                        fields[0],
                        fields[2],
                        fields[3].parse::<u64>().ok()
                    )
                })
                .collect();
            assert_eq!(listed, expected);
        }
        assert_eq!(repo.cat_object(&file).unwrap(), b"content");
        assert!(repo.cat_object(&tree).is_err());
        assert!(repo.cat_object(&missing).is_err());
        assert_eq!(repo.cat_object_bounded(&file, 7).unwrap(), b"content");
        assert!(repo.cat_object_bounded(&file, 6).is_err());
    }

    #[test]
    fn gix_tree_entries_report_large_blob_size() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let size = 8 * 1024 * 1024;
        let oid = repo.hash_blob(&vec![0; size]).unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: "home/large".into(),
                    object: Some(("100644".into(), oid.clone())),
                }],
            )
            .unwrap();
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let tree = gix
            .find_tree(gix::ObjectId::from_hex(tree.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            HistoryRepo::gix_tree_entries(&gix, &tree).unwrap(),
            vec![TreeEntry {
                mode: "100644".into(),
                oid,
                size: Some(size as u64),
                path: "home/large".into(),
            }]
        );
    }

    /// The count that matters is on the second walk: the cache is per
    /// process, so the content is unique to this test and no other test's
    /// blob can answer for it.
    #[test]
    fn a_second_walk_of_the_same_tree_reads_no_blob_header_again() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let content: &[u8] = b"a second walk reads no header: 8d80680c";
        let oid = repo.hash_blob(content).unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: "home/memo".into(),
                    object: Some(("100644".into(), oid.clone())),
                }],
            )
            .unwrap();
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let tree = gix
            .find_tree(gix::ObjectId::from_hex(tree.as_bytes()).unwrap())
            .unwrap();

        reset_blob_header_reads();
        let first = HistoryRepo::gix_tree_entries(&gix, &tree).unwrap();
        assert_eq!(
            first,
            vec![TreeEntry {
                mode: "100644".into(),
                oid,
                size: Some(content.len() as u64),
                path: "home/memo".into(),
            }]
        );
        assert!(
            blob_header_reads() >= 1,
            "the first walk must read the header"
        );

        reset_blob_header_reads();
        let second = HistoryRepo::gix_tree_entries(&gix, &tree).unwrap();
        assert_eq!(second, first);
        assert_eq!(
            blob_header_reads(),
            0,
            "the second walk read a header it already had"
        );
    }

    /// A checkpoint records a directory's mode only under the key that
    /// governs it on this machine: another platform's containing record for
    /// a directory whose own stream has no record (the default) is not this
    /// checkpoint's mode, so a rollback does not recreate it private.
    #[cfg(unix)]
    #[test]
    fn read_meta_takes_a_directory_mode_from_its_governing_stream_only() -> eyre::Result<()> {
        use crate::files::{FileMode, FilePolicy};
        use crate::history::checkpoint::test_checkpoint;
        use crate::history::manifest::{Enrollment, Manifest};
        use crate::history::sync::layout::Roots;
        use crate::history::tracked::{TrackedEntry, normalize};

        let state = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(state.path())? else {
            return Ok(());
        };
        let roots = Roots::current();
        let scratch = tempfile::Builder::new()
            .prefix(".history-read-meta-")
            .tempdir_in(&roots.home)?;
        let configs = normalize(scratch.path()).join("configs");
        let private = configs.join("private");
        std::fs::create_dir_all(&private)?;
        let policy = FilePolicy::for_mode(FileMode::Track);
        let outer = TrackedEntry::new(configs.clone(), "track", policy);
        let mut inner = TrackedEntry::new(private.clone(), "track", policy);
        inner.variant = Some("linux".into());
        let blob = repo.hash_blob(b"{}")?;
        let files = repo.compose(
            &repo.empty_object("tree")?,
            &[
                Overlay {
                    path: outer.tree_path(&private.join("settings.json"))?,
                    object: Some(("100644".into(), blob.clone())),
                },
                Overlay {
                    path: inner.tree_path(&private.join("notes"))?,
                    object: Some(("100644".into(), blob)),
                },
            ],
        )?;
        let variant = |os: &str| crate::history::select::Variant {
            os: vec![os.into()],
            ..Default::default()
        };
        let enrollment = |path: String, variants| Enrollment {
            path,
            autosave: true,
            encrypt: false,
            allow_plaintext: None,
            variants,
            exclude: None,
            include: None,
            merge: None,
        };
        let containing = outer.tree_path(&private)?;
        let permissions = std::collections::BTreeMap::from([(containing.clone(), 0o700)]);
        // the directory is enrolled per platform with no record of its own;
        // the retained record is another platform's, captured through the
        // outer enrollment where the nested one is not selected
        let nested = Manifest {
            enrollment: vec![
                enrollment(outer.tree_path(&configs)?, vec![]),
                enrollment(containing.clone(), vec![variant("linux"), variant("macos")]),
            ],
            permissions: permissions.clone(),
            ..Default::default()
        };
        let tree = nested.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("nested", Some(&tree)))?;
        let record = repo.read_meta(&commit)?;
        assert!(
            !record.tree.modes.contains_key(&display_path(&private)),
            "{:?}",
            record.tree.modes
        );
        // without the nested enrollment the outer stream governs the
        // directory, and its record is this checkpoint's mode
        let outer_only = Manifest {
            enrollment: vec![enrollment(outer.tree_path(&configs)?, vec![])],
            permissions,
            ..Default::default()
        };
        let tree = outer_only.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("outer", Some(&tree)))?;
        let record = repo.read_meta(&commit)?;
        assert_eq!(record.tree.modes.get(&display_path(&private)), Some(&0o700));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn read_meta_preserves_enrollment_after_a_directory_becomes_a_symlink() -> eyre::Result<()> {
        use crate::history::checkpoint::test_checkpoint;
        use crate::history::manifest::{Enrollment, Manifest};
        use crate::history::sync::layout::Roots;

        let state = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(state.path())? else {
            return Ok(());
        };
        let roots = Roots::current();
        let scratch = tempfile::Builder::new()
            .prefix(".history-saved-symlink-")
            .tempdir_in(&roots.home)?;
        let directory = scratch.path().join("skill");
        std::fs::create_dir(&directory)?;
        let path = directory.join("SKILL.md");
        let portable = roots.branch_path(&path, None).unwrap();
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: portable.clone(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let blob = repo.hash_blob(b"old skill")?;
        let files = repo.compose(
            &repo.empty_object("tree")?,
            &[Overlay {
                path: portable,
                object: Some(("100644".into(), blob)),
            }],
        )?;
        let tree = manifest.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("skill", Some(&tree)))?;
        let before = repo.read_meta(&commit)?;

        std::fs::remove_dir(&directory)?;
        std::os::unix::fs::symlink("shared-skill", &directory)?;
        assert!(
            manifest.tracking().is_err(),
            "live enrollment must remain protected"
        );
        let after = repo.read_meta(&commit)?;
        assert_eq!(before.tree.coverage.entries, after.tree.coverage.entries);
        assert_eq!(before.tree.snapshot, after.tree.snapshot);
        assert_eq!(before.changes.added, after.changes.added);
        Ok(())
    }

    #[test]
    fn ordinary_commits_preserve_ancestry_without_recovery_blobs() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let captured = repo.capture(&[root("home", &home, &[".zshrc"])]).unwrap();
        let checkpoint = crate::history::checkpoint::test_checkpoint("abc", Some(&captured.tree));
        let commit = repo
            .write_checkpoint(Some(&captured.tree), &checkpoint)
            .unwrap();
        assert_eq!(
            repo.checkpoint_refs().unwrap(),
            vec![(commit.clone(), commit.clone())]
        );
        let meta = repo.read_meta(&commit).unwrap();
        assert_eq!(meta.uuid, commit);
        let empty = repo.empty_object("tree").unwrap();
        let reused_metadata = repo
            .write_checkpoint_commit(Some(&empty), &checkpoint)
            .unwrap();
        assert_eq!(
            repo.read_meta(&reused_metadata).unwrap().tree.snapshot,
            Some(empty)
        );
        assert!(repo.object_at(&commit, "snapshot").unwrap().is_none());
        assert!(repo.object_at(&commit, "blobs/deadbeef").unwrap().is_none());
        assert_eq!(paths_of(&repo, &commit), vec!["home/.zshrc"]);
        let mut second = checkpoint.clone();
        second.uuid = "second".into();
        let next = repo
            .write_checkpoint(Some(&captured.tree), &second)
            .unwrap();
        assert_eq!(
            repo.rev_list(&next, 10).unwrap(),
            vec![next.clone(), commit]
        );
        assert_eq!(repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap(), Some(next));
        assert!(repo.list_refs("refs/checkpoints/").unwrap().is_empty());
        let stale = repo
            .write_checkpoint_commit(Some(&captured.tree), &checkpoint)
            .unwrap();
        let parent = repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap().unwrap();
        let manual = repo
            .commit_tree(&captured.tree, vec![&parent], "edit with ordinary git")
            .unwrap();
        repo.advance_head(&manual).unwrap();
        assert!(repo.advance_head(&stale).is_err());
        assert_eq!(
            repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap(),
            Some(manual.clone())
        );
        let manual_record = repo.read_meta(&manual).unwrap();
        assert_eq!(manual_record.uuid, manual);
        assert_eq!(manual_record.description, "edit with ordinary git");
        assert!(manual_record.operation.is_none());
    }

    #[test]
    fn encryption_cache_keys_are_private_stable_and_store_specific() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let key = encryption_cache_key(first.path()).unwrap();
        assert_eq!(key, encryption_cache_key(first.path()).unwrap());
        let other = encryption_cache_key(second.path()).unwrap();
        assert_ne!(key, other);
        assert_ne!(
            blake3::keyed_hash(&key, b"guessable-secret"),
            blake3::keyed_hash(&other, b"guessable-secret")
        );
        let path = first.path().join("encryption-cache.key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::write(&path, b"broken").unwrap();
        assert!(encryption_cache_key(first.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
    }

    #[test]
    fn encrypted_capture_never_stores_plaintext_objects_and_reuses_ciphertext() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("secret");
        let plaintext = b"never-store-this-plaintext-in-git";
        std::fs::write(&path, plaintext).unwrap();
        let repo = repo(tmp.path());
        let identity = age::pq::Identity::generate();
        let recipients = vec![identity.to_public().to_string()];
        let mut walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &["secret"])],
            ..Default::default()
        };
        let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
        policy.encrypt = true;
        walk.files.insert(path, (0, policy));
        let first = repo.capture_tracked(&walk, &recipients, false).unwrap();
        let second = repo.capture_tracked(&walk, &recipients, false).unwrap();
        assert_eq!(first.tree, second.tree);
        let cache_path = repo.dir().parent().unwrap().join("index/encryption.json");
        let cache = std::fs::read_to_string(&cache_path).unwrap();
        assert!(!cache.contains(&blake3::hash(plaintext).to_hex().to_string()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (_, encrypted) = repo.object_at(&first.tree, "home/secret").unwrap().unwrap();
        assert!(
            repo.cat_object(&encrypted)
                .unwrap()
                .starts_with(b"mise-encrypted-file-v1\n")
        );
        let plaintext_oid = repo
            .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(plaintext))
            .unwrap();
        assert!(repo.cat_object(&plaintext_oid).is_err());
        assert!(repo.capture_tracked(&walk, &[], false).is_err());
    }

    #[test]
    fn recovery_preimages_stay_outside_git_objects() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let bytes = vec![42; super::super::journal::BLOB_INLINE_MAX as usize + 1];
        let blob = super::super::journal::Blob::store_in(tmp.path(), &bytes).unwrap();
        assert!(blob.inline.is_none());
        let oid = repo
            .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(&bytes))
            .unwrap();
        assert!(repo.cat_object(&oid).is_err());
        assert_eq!(
            std::fs::read(super::super::journal::blobs_dir_in(tmp.path()).join(blob.sha256))
                .unwrap(),
            bytes
        );
    }

    #[test]
    fn changes_and_diff_between_trees() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        std::fs::write(home.join(".old"), "old\n").unwrap();
        let repo = repo(tmp.path());
        let a = repo
            .capture(&[root("home", &home, &[".zshrc", ".old"])])
            .unwrap();
        std::fs::write(home.join(".zshrc"), "two\n").unwrap();
        std::fs::write(home.join(".new"), "new\n").unwrap();
        let b = repo
            .capture(&[root("home", &home, &[".zshrc", ".new"])])
            .unwrap();
        let changes = repo.changes(Some(&a.tree), &b.tree).unwrap();
        assert_eq!(
            changes,
            vec![
                Change {
                    status: 'A',
                    path: "home/.new".into()
                },
                Change {
                    status: 'D',
                    path: "home/.old".into()
                },
                Change {
                    status: 'M',
                    path: "home/.zshrc".into()
                },
            ]
        );
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let a_tree = gix
            .find_tree(gix::ObjectId::from_hex(a.tree.as_bytes()).unwrap())
            .unwrap();
        let b_tree = gix
            .find_tree(gix::ObjectId::from_hex(b.tree.as_bytes()).unwrap())
            .unwrap();
        let (diff, listing) = HistoryRepo::gix_changes(&gix, Some(&a_tree), &b_tree).unwrap();
        assert_eq!(diff, changes);
        // the same walk answers what the tree holds, in path order
        assert_eq!(
            listing
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["home/.new", "home/.zshrc"]
        );
        let initial = repo.changes(None, &a.tree).unwrap();
        assert_eq!(initial.len(), 2);
        assert!(initial.iter().all(|change| change.status == 'A'));
        let same = repo.diff(&a.tree, &a.tree, &DiffOpts::default()).unwrap();
        assert!(!same.changed);
        let patch = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    patch: true,
                    paths: Some(("home/.zshrc".into(), "home/.zshrc".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let text = String::from_utf8_lossy(&patch.output);
        assert!(text.contains("-one") && text.contains("+two"), "{text}");
        let added = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    patch: true,
                    paths: Some(("home/.new".into(), "home/.new".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(String::from_utf8_lossy(&added.output).contains("+new"));
        let missing = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    paths: Some(("home/nope".into(), "home/nope".into())),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(missing.to_string().contains("not in either snapshot"));
    }

    #[test]
    fn previous_executable_falls_back_to_a_plain_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"#!/bin/sh").unwrap();
        assert!(
            repo.previous_executable(&("100755".into(), blob.clone()))
                .unwrap()
        );
        assert!(!repo.previous_executable(&("100644".into(), blob)).unwrap());
        // plaintext that only starts like an envelope is not one
        let marker = repo.hash_blob(b"mise-encrypted-file-v1\n").unwrap();
        assert!(
            repo.previous_executable(&("100755".into(), marker))
                .unwrap()
        );
        let tree = repo.empty_object("tree").unwrap();
        assert!(!repo.previous_executable(&("040000".into(), tree)).unwrap());
    }

    #[test]
    fn recorded_executable_follows_history() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"#!/bin/sh").unwrap();
        let tree = repo
            .write_tree(&[
                ("100755".into(), blob.clone(), "home/run.sh".into()),
                ("100644".into(), blob, "home/plain".into()),
            ])
            .unwrap();
        assert!(
            repo.recorded_executable(Some(&tree), "home/run.sh")
                .unwrap()
        );
        assert!(!repo.recorded_executable(Some(&tree), "home/plain").unwrap());
        assert!(!repo.recorded_executable(Some(&tree), "home/new").unwrap());
        assert!(!repo.recorded_executable(None, "home/run.sh").unwrap());
    }

    #[test]
    fn objects_at_finds_paths_across_several_git_calls() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"secret").unwrap();
        // about 24k characters of paths, more than one command line holds.
        // `compose` spawns git a couple of times per overlay, so long paths
        // keep the process count (and the macOS runtime) low.
        let dir = ["a", "b", "c"].map(|c| c.repeat(60)).join("/");
        let paths: Vec<String> = (0..120)
            .map(|i| format!("home/{dir}/file-{i:05}.json"))
            .collect();
        let overlays: Vec<Overlay> = paths
            .iter()
            .map(|path| Overlay {
                path: path.clone(),
                object: Some(("100644".into(), blob.clone())),
            })
            .collect();
        let empty = repo.empty_object("tree").unwrap();
        let tree = repo.compose(&empty, &overlays).unwrap();
        let mut wanted = paths.clone();
        wanted.push("home/absent".into());
        let objects = repo.objects_at(&tree, &wanted).unwrap();
        assert_eq!(objects.len(), paths.len());
        for path in &paths {
            assert_eq!(objects[path], ("100644".to_string(), blob.clone()));
        }
        assert!(repo.objects_at(&tree, &[]).unwrap().is_empty());
    }

    #[test]
    fn compose_replaces_paths_without_a_separate_saved_history() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("app")).unwrap();
        std::fs::write(home.join("app/state.json"), "v1\n").unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let v1 = repo
            .capture(&[root("home", &home, &["app/state.json", ".zshrc"])])
            .unwrap();
        let (mode, saved) = repo
            .object_at(&v1.tree, "home/app/state.json")
            .unwrap()
            .unwrap();
        assert_eq!(mode, "100644");
        std::fs::write(home.join("app/state.json"), "v2 live\n").unwrap();
        let v2 = repo
            .capture(&[root("home", &home, &["app/state.json", ".zshrc"])])
            .unwrap();
        let composed = repo
            .compose(
                &v2.tree,
                &[Overlay {
                    path: "home/app/state.json".into(),
                    object: Some((mode, saved.clone())),
                }],
            )
            .unwrap();
        assert_eq!(
            repo.object_at(&composed, "home/app/state.json")
                .unwrap()
                .unwrap()
                .1,
            saved
        );
        // an overlay without an object removes the path
        let without = repo
            .compose(
                &v2.tree,
                &[Overlay {
                    path: "home/app/state.json".into(),
                    object: None,
                }],
            )
            .unwrap();
        assert!(
            repo.object_at(&without, "home/app/state.json")
                .unwrap()
                .is_none()
        );
        assert!(repo.object_at(&without, "home/.zshrc").unwrap().is_some());
    }

    #[test]
    fn permission_denied_is_retried_until_it_clears() {
        let mut calls = 0;
        let result = retry_on_permission_denied(|| {
            calls += 1;
            if calls < 3 {
                bail!("unable to write file: Permission denied");
            }
            Ok(calls)
        });
        assert_eq!(result.unwrap(), 3);
    }

    #[test]
    fn permission_denied_gives_up_after_five_attempts() {
        let mut calls = 0;
        let result: Result<()> = retry_on_permission_denied(|| {
            calls += 1;
            bail!("unable to write file: Permission denied")
        });
        assert!(result.is_err());
        assert_eq!(calls, 5);
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut calls = 0;
        let result: Result<()> = retry_on_permission_denied(|| {
            calls += 1;
            bail!("fatal: not a git repository")
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn concurrent_composition_keeps_every_overlay() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let empty = repo.empty_object("tree").unwrap();
        let blob = repo.hash_blob(b"held\n").unwrap();
        // Each thread composes a snapshot of its own. A scratch index shared
        // between them loses whatever one thread inserted before another
        // reset it -- a sorted prefix of the paths, which a checkpoint then
        // records as deliberate deletions and publishes to every machine.
        const THREADS: usize = 3;
        // every round starts composing at once, so the calls really do
        // overlap instead of happening to be scheduled one after another
        let start = std::sync::Barrier::new(THREADS);
        let lost: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|thread| {
                    let (repo, empty, blob) = (&repo, empty.as_str(), blob.as_str());
                    let start = &start;
                    scope.spawn(move || {
                        let overlays: Vec<Overlay> = (0..8)
                            .map(|n| Overlay {
                                path: format!("home/{thread}/file-{n}"),
                                object: Some(("100644".into(), blob.to_string())),
                            })
                            .collect();
                        let mut lost = vec![];
                        for _ in 0..3 {
                            start.wait();
                            let tree = match repo.compose(empty, &overlays) {
                                Ok(tree) => tree,
                                Err(err) => {
                                    lost.push(format!("compose failed: {err:#}"));
                                    continue;
                                }
                            };
                            // never panic past the barrier: the other
                            // threads would block on it and the failure
                            // would surface as a hang instead
                            let present: BTreeSet<String> = match repo.ls_tree(&tree) {
                                Ok(entries) => {
                                    entries.into_iter().map(|entry| entry.path).collect()
                                }
                                Err(err) => {
                                    lost.push(format!("listing the tree failed: {err:#}"));
                                    continue;
                                }
                            };
                            lost.extend(
                                overlays
                                    .iter()
                                    .map(|overlay| &overlay.path)
                                    .filter(|path| !present.contains(*path))
                                    .cloned(),
                            );
                        }
                        lost
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap())
                .collect()
        });
        assert!(
            lost.is_empty(),
            "{} composed paths were lost, first: {}",
            lost.len(),
            lost[0]
        );
        let left: Vec<_> = std::fs::read_dir(repo.dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("mise-index-"))
            .collect();
        assert!(
            left.is_empty(),
            "scratch indexes were left behind: {left:?}"
        );
    }

    #[test]
    fn abandoned_scratch_indexes_are_swept_and_live_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let other = "00000000000000000000000000000001";
        let live = format!("mise-index-{other}-compose-0");
        let dead = format!("mise-index-{other}-compose-1");
        let unowned = format!("mise-index-{other}-compose-2");
        let starting = format!("mise-index-{other}-compose-3");
        let unrelated = "packed-refs".to_string();
        for name in [&live, &dead, &unowned, &unrelated] {
            std::fs::write(dir.path().join(name), b"index").unwrap();
        }
        // git's own lock, left when it was killed writing the dead index
        std::fs::write(dir.path().join(format!("{dead}.lock")), b"lock").unwrap();
        // a composition whose process is gone released its owner file; one
        // that is still running -- or suspended -- has not
        for name in [&live, &dead] {
            std::fs::write(dir.path().join(format!("{name}.owner")), b"").unwrap();
        }
        // a composition that has created its owner file but has not taken
        // the lock yet, so git has not written its index either
        std::fs::write(dir.path().join(format!("{starting}.owner")), b"").unwrap();
        let _held = mise_util::lock_file::LockFile::at(&dir.path().join(format!("{live}.owner")))
            .try_lock()
            .unwrap()
            .expect("the owner file starts unlocked");

        sweep_scratch_indexes(dir.path());

        let gone = |name: &str| !dir.path().join(name).exists();
        assert!(gone(&dead), "an abandoned index was kept");
        assert!(gone(&format!("{dead}.owner")), "its owner file was kept");
        assert!(gone(&format!("{dead}.lock")), "its git lock was kept");
        assert!(!gone(&live), "a running composition's index was swept");
        assert!(
            !gone(&format!("{live}.owner")),
            "a running composition's owner file was swept"
        );
        assert!(!gone(&unowned), "an index with no owner file was swept");
        assert!(
            !gone(&format!("{starting}.owner")),
            "the owner file of a composition still starting up was swept"
        );
        assert!(!gone(&unrelated), "an unrelated file was swept");
    }

    #[test]
    fn nested_repositories_become_gitlinks() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let nested = home.join(".config/plugin");
        std::fs::create_dir_all(&nested).unwrap();
        git_in(&nested, &["init", "-q"]);
        std::fs::write(nested.join("file"), "x\n").unwrap();
        git_in(&nested, &["add", "file"]);
        git_in(
            &nested,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        std::fs::write(nested.join("untracked"), "y\n").unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let result = repo
            .capture(&[root("home", &home, &[".zshrc", ".config/plugin"])])
            .unwrap();
        let entries = repo.ls_tree(&result.tree).unwrap();
        let link = entries
            .iter()
            .find(|entry| entry.path == "home/.config/plugin")
            .expect("gitlink recorded");
        assert_eq!(link.mode, "160000");
        // the nested repository itself was not touched
        assert_eq!(git_in(&nested, &["status", "--porcelain"]), "?? untracked");
    }

    /// Two encrypted envelopes that share the header and differ below it must
    /// not be text-merged. Git would commit the conflict markers; the merge
    /// keeps one parent's blob and reports the path.
    #[test]
    fn merging_two_encrypted_blobs_does_not_commit_conflict_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(tmp.path()).unwrap().unwrap();
        let envelope = |body: &str| {
            let mut bytes = b"mise-encrypted-file-v1\nshared line\n".to_vec();
            bytes.extend_from_slice(body.as_bytes());
            bytes.extend_from_slice(b"\ntrailer\n");
            repo.hash_blob(&bytes).unwrap()
        };
        let tree = |oid: String| {
            repo.write_tree(&[("100644".into(), oid, "home/secret".into())])
                .unwrap()
        };
        let base = repo
            .commit_tree(&tree(envelope("base")), vec![], "base")
            .unwrap();
        let local = repo
            .commit_tree(&tree(envelope("local side")), vec![&base], "local")
            .unwrap();
        let remote = repo
            .commit_tree(&tree(envelope("remote side")), vec![&base], "remote")
            .unwrap();
        let (merged, conflicts) = repo.merge_tree(&local, &remote).unwrap();
        assert!(
            conflicts.iter().any(|path| path == "home/secret"),
            "{conflicts:?}"
        );
        let object = repo.object_at(&merged, "home/secret").unwrap().unwrap();
        let bytes = repo.cat_object(&object.1).unwrap();
        assert!(!bytes.windows(7).any(|window| window == b"<<<<<<<"));
        assert_eq!(
            object.1,
            repo.object_at(&local, "home/secret").unwrap().unwrap().1
        );
    }

    /// Merging a tree that holds many encrypted files opens the repository
    /// once, not once per entry: the per-entry magic check and the per-entry
    /// parent lookups each opened it, so one incoming merge scanned every
    /// pack index thousands of times.
    #[test]
    fn merging_encrypted_files_opens_the_repository_once() {
        const FILES: usize = 40;
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let blobs = |side: &str| -> Vec<(String, String, String)> {
            (0..FILES)
                .map(|index| {
                    let path = format!("home/encrypted/file-{index}"); // portable-home-ok
                    let bytes = format!("mise-encrypted-file-v1\n{side} {index}");
                    (
                        "100644".to_string(),
                        repo.hash_blob(bytes.as_bytes()).unwrap(),
                        path,
                    )
                })
                .collect()
        };
        let commit = |side: &str, parents: Vec<&str>| {
            let tree = repo.write_tree(&blobs(side)).unwrap();
            repo.commit_tree(&tree, parents, side).unwrap()
        };
        let base = commit("base", vec![]);
        let local = commit("local", vec![&base]);
        let remote = commit("remote", vec![&base]);

        super::reset_gix_opens();
        let (_tree, conflicts) = repo.merge_tree(&local, &remote).unwrap();
        let opens = super::gix_opens();
        assert_eq!(conflicts.len(), FILES, "{conflicts:?}");
        assert!(
            opens <= 8,
            "merging {FILES} encrypted files opened the repository {opens} times"
        );
    }

    #[test]
    fn a_second_capture_reads_no_plain_file_whose_stats_are_unchanged() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        for name in [".zshrc", ".gitconfig"] {
            std::fs::write(home.join(name), format!("{name}\n")).unwrap();
        }
        // Times older than the cache a capture writes: a file changed in that
        // same second is read again by design, so it cannot show reuse.
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        for name in [".zshrc", ".gitconfig"] {
            std::fs::File::options()
                .write(true)
                .open(home.join(name))
                .unwrap()
                .set_modified(earlier)
                .unwrap();
        }
        let repo = repo(tmp.path());
        let walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &[".zshrc", ".gitconfig"])],
            ..Default::default()
        };
        super::reset_capture_reads();
        let first = repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(super::capture_reads(), 2);
        super::reset_capture_reads();
        let second = repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(second.tree, first.tree);
        assert_eq!(
            super::capture_reads(),
            0,
            "a second capture read a file whose size and time had not changed"
        );
    }

    #[test]
    fn a_capture_that_changed_nothing_does_not_rewrite_the_stats_file() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        for name in [".zshrc", ".gitconfig"] {
            std::fs::write(home.join(name), format!("{name}\n")).unwrap();
        }
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        for name in [".zshrc", ".gitconfig"] {
            std::fs::File::options()
                .write(true)
                .open(home.join(name))
                .unwrap()
                .set_modified(earlier)
                .unwrap();
        }
        let repo = repo(tmp.path());
        let walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &[".zshrc", ".gitconfig"])],
            ..Default::default()
        };
        super::reset_stats_writes();
        repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(
            super::stats_writes(),
            1,
            "the first capture must record every file it saw"
        );
        repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(
            super::stats_writes(),
            1,
            "a capture that changed nothing rewrote the stats file"
        );
        // A file whose contents changed gets a new entry, and that must reach disk
        std::fs::write(home.join(".zshrc"), "changed\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(home.join(".zshrc"))
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(
            super::stats_writes(),
            2,
            "a changed file must be written back"
        );
    }

    #[test]
    fn a_file_modified_in_the_caches_own_second_is_read_again() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &[".zshrc"])],
            ..Default::default()
        };
        repo.capture_tracked(&walk, &[], false).unwrap();
        super::reset_capture_reads();
        repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(
            super::capture_reads(),
            1,
            "a file whose recorded time is the cache's own second must be read again"
        );
    }

    #[test]
    fn a_second_capture_reads_no_unchanged_encrypted_file() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("secret");
        std::fs::write(&path, b"never-store-this-plaintext-in-git").unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        let repo = repo(tmp.path());
        let identity = age::x25519::Identity::generate();
        let recipients = vec![identity.to_public().to_string()];
        let mut walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &["secret"])],
            ..Default::default()
        };
        let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
        policy.encrypt = true;
        walk.files.insert(path.clone(), (0, policy));
        let first = repo.capture_tracked(&walk, &recipients, false).unwrap();
        let checkpoint = crate::history::checkpoint::test_checkpoint("reuse", Some(&first.tree));
        repo.write_checkpoint(Some(&first.tree), &checkpoint)
            .unwrap();
        super::reset_capture_reads();
        let second = repo.capture_tracked(&walk, &recipients, false).unwrap();
        assert_eq!(second.tree, first.tree);
        assert_eq!(
            super::capture_reads(),
            0,
            "a second capture read an encrypted file that had not changed"
        );
    }

    #[test]
    fn recorded_stats_never_reuse_across_a_policy_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("secret");
        std::fs::write(&file, b"x").unwrap();
        let meta = std::fs::symlink_metadata(&file).unwrap();
        let mut stats = CaptureStats {
            written: now_seconds() + 3_600,
            ..Default::default()
        };
        stats.remember(&file, &meta, "100644", "", false, "plaintext-blob");
        assert!(stats.recorded(&file, &meta, "100644", "", false).is_some());
        assert!(
            stats.recorded(&file, &meta, "100644", "", true).is_none(),
            "a plaintext blob must never stand in for an envelope"
        );
        assert!(stats.recorded(&file, &meta, "100755", "", false).is_none());
        assert!(
            stats
                .recorded(&file, &meta, "100644", "other-recipients", false)
                .is_none()
        );
        std::fs::write(&file, b"yy").unwrap();
        let grown = std::fs::symlink_metadata(&file).unwrap();
        assert!(stats.recorded(&file, &grown, "100644", "", false).is_none());
    }
    #[test]
    fn a_replaced_file_with_the_same_size_and_time_is_read_again() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let file = home.join(".zshrc");
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        std::fs::write(&file, "aaa\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        let repo = repo(tmp.path());
        let walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &[".zshrc"])],
            ..Default::default()
        };
        let first = repo.capture_tracked(&walk, &[], false).unwrap();
        // Same size, same modification time: only the status-change time and
        // the inode can tell this from the file the capture recorded.
        std::fs::write(&file, "bbb\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        super::reset_capture_reads();
        let second = repo.capture_tracked(&walk, &[], false).unwrap();
        assert_eq!(
            super::capture_reads(),
            1,
            "a file written after the capture must be read again"
        );
        assert_ne!(second.tree, first.tree);
    }
}
