//! Only the host publishes prefixes. Keep an install guard for each selected
//! output until its individual receipt is durable and the prefix is visible.
use super::private;
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::{
    Client, Object,
    gc::{LeasedInstall, Registry},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) const RECORD: &str = ".mise-gc.json";
const MAX_RECORD: u64 = 64 << 20;
pub(crate) type Infos = BTreeMap<String, String>;

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    let dir = File::open(path)?;
    dir.sync_all()?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(&dir).map_err(io::Error::from)?;
    Ok(())
}

pub(crate) fn registry(store: &Path) -> Result<Registry> {
    let parent = store
        .parent()
        .ok_or_else(|| eyre!("missing Nix store parent"))?;
    private(parent)?;
    // Serialize first use only. Never bootstrap an empty registry on restart
    // if the store or its root evidence disappeared.
    let marker = parent.join(".mise-gc-v1");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(parent.join(".mise-gc.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
            && meta.uid() == nix::unistd::geteuid().as_raw(),
        "invalid Nix GC lock"
    );
    lock.lock()?;
    match marker.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file() && meta.len() == 0, "invalid Nix GC marker");
            Ok(Registry::open(store)?)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let registry = Registry::initialize(store)?;
            File::create_new(marker)?.sync_all()?;
            sync_dir(parent)?;
            Ok(registry)
        }
        Err(e) => Err(e.into()),
    }
}

// Bind the cache pass to the selected output and retain only narinfos.
// Archive bodies stream through the store verifier once.
pub(crate) fn install<'a, 'r, R: Read + 'r>(
    registry: &'a Registry,
    client: &Client,
    root: &str,
    pin: Option<&mise_pkg::nix::catalog::InstallRecord>,
    infos: &mut Infos,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<LeasedInstall<'a>> {
    let root_key = mise_pkg::narinfo_path(root).ok_or_else(|| eyre!("invalid Nix root"))?;
    Ok(
        registry.install(client, root, |key| -> io::Result<Box<dyn Read + 'r>> {
            if !key.ends_with(".narinfo") {
                return Ok(Box::new(fetch(key)?));
            }
            if !infos.contains_key(key) {
                let mut text = String::new();
                fetch(key)?.take(65537).read_to_string(&mut text)?;
                infos.insert(key.to_owned(), text);
            }
            if key == root_key && pin.is_some_and(|pin| !pin.matches_narinfo(infos[key].as_bytes()))
            {
                return Err(io::Error::other(
                    "root narinfo does not match the signed catalog",
                ));
            }
            Ok(Box::new(io::Cursor::new(infos[key].clone())))
        })?,
    )
}

// Reuse the exact verified metadata for the existing higher-level relocation
// APIs. A missing metadata entry or a second archive request is an error.
pub(crate) fn replay<'a>(infos: &'a Infos, key: &str) -> io::Result<&'a [u8]> {
    infos
        .get(key)
        .map(String::as_bytes)
        .ok_or_else(|| io::Error::other("missing verified Nix metadata"))
}

// persist_noclobber can fall back to link + unlink. A crash in between
// would leave a two-link journal that cannot safely be read on retry.
// Require the same atomic no-replace operation as the store registry.
pub(crate) fn publish_new(mut pending: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, pending.path(), CWD, path, RenameFlags::NOREPLACE)
        .map_err(io::Error::from)
        .wrap_err_with(|| {
            format!(
                "cannot publish {} with atomic no-replace rename",
                path.display()
            )
        })?;
    pending.disable_cleanup(true);
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    prefix: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<Reservation>,
    owners: BTreeMap<String, String>,
    infos: Infos,
}

// A short prefix name can be reused. Bind a group journal to the exact
// reservation and keep the proof until its directory removal is durable.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    journal: PathBuf,
    device: u64,
    inode: u64,
    retired: bool,
}

impl Record {
    fn read(path: &Path) -> Result<Option<Self>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() <= MAX_RECORD
                && meta.nlink() == 1
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "unsafe Nix GC receipt"
        );
        let record: Record = serde_json::from_reader(file.take(MAX_RECORD + 1))?;
        ensure!(!record.owners.is_empty(), "empty Nix GC receipt");
        Ok(Some(record))
    }

    fn save(&self, path: &Path, first: bool) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| eyre!("missing receipt parent"))?;
        let pending = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&pending, self)?;
        ensure!(
            pending.as_file().metadata()?.len() <= MAX_RECORD,
            "Nix registration too large"
        );
        pending.as_file().sync_all()?;
        // Only this writer owns the prefix and group reservation. Never
        // replace a receipt left by a different installation.
        if first {
            publish_new(pending, path)?;
        } else {
            pending.persist(path)?;
        }
        sync_dir(parent)
    }
}

// Call only while holding the prefix reservation. The callback's last step
// must be atomic publication. An error must mean no publication.
pub(crate) fn publish(
    registry: &Registry,
    installs: &[LeasedInstall<'_>],
    infos: &Infos,
    prefix: &Path,
    group_journal: Option<&Path>,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(!installs.is_empty(), "empty Nix installation");
    let group = if let Some(path) = group_journal {
        let meta = prefix.symlink_metadata()?;
        Some(Reservation {
            journal: path.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            retired: false,
        })
    } else {
        None
    };
    let mut record = Record {
        group,
        prefix: prefix.to_owned(),
        owners: BTreeMap::new(),
        infos: Infos::new(),
    };
    for install in installs {
        for entry in install.objects() {
            let key = mise_pkg::narinfo_path(&entry.object.store_path)
                .ok_or_else(|| eyre!("invalid Nix path"))?;
            let info = infos
                .get(&key)
                .ok_or_else(|| eyre!("missing Nix metadata"))?;
            record.infos.entry(key).or_insert_with(|| info.clone());
        }
    }
    let receipt = prefix.join(RECORD);
    // Tools already have a durable link from their slot. Groups use a
    // stable journal under the group writer lock until every ID is recorded.
    let journal = group_journal.unwrap_or(&receipt);
    sync_dir(prefix)?;
    sync_dir(
        prefix
            .parent()
            .ok_or_else(|| eyre!("missing prefix parent"))?,
    )?;
    let mut saved = false;
    let register = || -> Result<()> {
        for install in installs {
            let object = install.root();
            ensure!(
                !record.owners.contains_key(&object.store_path),
                "duplicate Nix installation"
            );
            if let Err(err) = registry.record_installation_with(object, |id| {
                record
                    .owners
                    .insert(object.store_path.clone(), id.to_owned());
                record
                    .save(journal, !saved)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                saved = true;
                Ok(())
            }) {
                err.cancel()
                    .wrap_err_with(|| format!("failed to cancel Nix registration after {err}"))?;
                return Err(err.into());
            }
        }
        if group_journal.is_some() {
            // Keep the journal until the group receipt or the removal
            // of the unpublished prefix is durable.
            // A saved copy from an older, repaired generation must never
            // serve as a pending journal authorizing prefix deletion.
            record.group = None;
            record.save(&receipt, true)?;
        }
        publish()
    };
    if let Err(err) = register() {
        let roots = installs.iter().filter_map(|install| {
            let object = install.root();
            record.owners.get(&object.store_path).map(|id| (object, id))
        });
        retire_all(registry, roots)
            .wrap_err_with(|| format!("incomplete Nix registration rollback after {err}"))?;
        // Retired IDs do not prove the prefix is gone. Leave the group
        // journal for recovery under the writer lock, even after rollback.
        return Err(err);
    }
    Ok(())
}

pub(crate) fn clear_journal(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    sync_dir(
        path.parent()
            .ok_or_else(|| eyre!("missing journal parent"))?,
    )
}

// A failed retirement must never prevent another owner from being retired.
// The full journal remains valid across retries of already-retired IDs.
fn retire_all<'a>(
    registry: &Registry,
    roots: impl Iterator<Item = (&'a Object, &'a String)>,
) -> Result<()> {
    let mut errors = Vec::new();
    for (object, id) in roots {
        if let Err(err) = registry.retire_installation(object, id) {
            errors.push(format!("{}: {err}", object.store_path));
        }
    }
    ensure!(
        errors.is_empty(),
        "could not retire Nix receipts: {}",
        errors.join(", ")
    );
    Ok(())
}

// Read only after checking the independent prefix ownership proof. Authenticate
// the full original metadata locally, without consulting the network or lockfile.
pub(crate) struct Retirement {
    store: PathBuf,
    roots: Vec<(Object, String)>,
}

impl Retirement {
    pub(crate) fn load(prefix: &Path, client: &Client) -> Result<Option<Self>> {
        let Some(record) = Record::read(&prefix.join(RECORD))? else {
            return Ok(None);
        };
        ensure!(
            record.prefix == prefix && record.group.is_none(),
            "wrong Nix GC receipt"
        );
        let attempt = Self::from_record(&record, client)?;
        // Validate every generation before allowing destructive uninstall.
        let registry = Registry::open(&attempt.store)?;
        for (object, id) in &attempt.roots {
            registry.check_installation(object, id)?;
        }
        Ok(Some(attempt))
    }

    fn from_record(record: &Record, client: &Client) -> Result<Self> {
        let parent = record
            .prefix
            .parent()
            .ok_or_else(|| eyre!("missing Nix prefix parent"))?;
        // Authenticate the journal even when the store is unavailable.
        // A completed publication or removal needs no registry access.
        let store = parent.join("store");
        let mut roots = Vec::new();
        for (path, id) in &record.owners {
            let object = client
                .resolve(path, |key| replay(&record.infos, key))?
                .into_iter()
                .next()
                .ok_or_else(|| eyre!("empty Nix closure"))?;
            roots.push((object, id.clone()));
        }
        Ok(Self { store, roots })
    }

    // Only after durable unpublication. Keep the local marker for retries
    // until every matching generation has retired successfully.
    pub(crate) fn finish(self) -> Result<()> {
        retire_all(
            &Registry::open(&self.store)?,
            self.roots.iter().map(|(root, id)| (root, id)),
        )
    }
}

// The group writer lock must span the publication check, retirement,
// directory cleanup and removal of this journal.
pub(crate) struct GroupJournal {
    record: Record,
    reservation: Reservation,
    retirement: Retirement,
}

impl GroupJournal {
    pub(crate) fn open(path: &Path, client: &Client) -> Result<Option<Self>> {
        let Some(mut record) = Record::read(path)? else {
            return Ok(None);
        };
        let reservation = record
            .group
            .take()
            .ok_or_else(|| eyre!("missing Nix group reservation"))?;
        ensure!(
            reservation.journal == path && record.prefix.parent() == path.parent(),
            "wrong Nix group journal"
        );
        let retirement = Retirement::from_record(&record, client)?;
        Ok(Some(Self {
            record,
            reservation,
            retirement,
        }))
    }

    pub(crate) fn prefix(&self) -> &Path {
        &self.record.prefix
    }

    pub(crate) fn retired(&self) -> bool {
        self.reservation.retired
    }

    pub(crate) fn check_directory(&self, meta: &fs::Metadata) -> Result<()> {
        ensure!(
            (self.reservation.device, self.reservation.inode) == (meta.dev(), meta.ino()),
            "Nix package reservation changed"
        );
        Ok(())
    }

    // Persist success before unlinking anything. A retry can then recognize
    // a crash after removing the marker or the directory itself.
    pub(crate) fn retire(mut self) -> Result<()> {
        self.retirement.finish()?;
        if !self.reservation.retired {
            self.reservation.retired = true;
            let journal = self.reservation.journal.clone();
            self.record.group = Some(self.reservation);
            self.record.save(&journal, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_publication_preserves_existing_names_and_rejects_extra_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("group.registering");
        let pending = tempfile::NamedTempFile::new_in(dir.path())?;
        fs::write(pending.path(), b"original")?;
        let source = pending.path().to_owned();
        publish_new(pending, &path)?;
        assert!(!source.exists());
        assert_eq!(path.symlink_metadata()?.nlink(), 1);
        assert!(publish_new(tempfile::NamedTempFile::new_in(dir.path())?, &path).is_err());
        assert_eq!(fs::read(&path)?, b"original");
        fs::hard_link(&path, dir.path().join("alias"))?;
        let error = Record::read(&path).err().unwrap();
        assert!(error.to_string().contains("unsafe Nix GC receipt"));
        assert_eq!(path.symlink_metadata()?.nlink(), 2);
        Ok(())
    }
}
