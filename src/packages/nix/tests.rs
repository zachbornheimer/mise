use super::*;
use base64::{Engine, prelude::BASE64_STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

// Entries are in NAR order, one file per top-level name.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tokens = vec!["nix-archive-1", "(", "type", "directory"];
    for &(path, contents) in files {
        for (i, name) in path.split('/').enumerate() {
            if i > 0 {
                tokens.extend(["type", "directory"]);
            }
            tokens.extend(["entry", "(", "name", name, "node", "("]);
        }
        tokens.extend(["type", "regular", "contents", contents]);
        for _ in path.split('/') {
            tokens.extend([")", ")"]);
        }
    }
    tokens.push(")");
    let mut bytes = Vec::new();
    for token in tokens {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

fn nar_hash(nar: &[u8]) -> String {
    let hash = Sha256::digest(nar);
    let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut encoded = String::from("sha256:");
    for digit in (0..52).rev() {
        let mut value = 0;
        for bit in (digit * 5..digit * 5 + 5).rev() {
            let byte = hash.get(bit / 8).copied().unwrap_or(0);
            value = (value << 1) | ((byte >> (bit % 8)) & 1);
        }
        encoded.push(alphabet[value as usize] as char);
    }
    encoded
}

// Recreate the journal that existed immediately before receipt publication.
// The permanent GC record alone deliberately cannot authorize cleanup.
fn interrupted(root: &Path, journal: &Path) -> Result<()> {
    let mut record: serde_json::Value =
        serde_json::from_reader(File::open(root.join(gc::RECORD))?)?;
    assert!(record.get("group").is_none());
    let meta = root.symlink_metadata()?;
    record["group"] = serde_json::json!({
        "journal": journal,
        "device": meta.dev(),
        "inode": meta.ino(),
        "retired": false,
    });
    let mut pending = tempfile::NamedTempFile::new_in(journal.parent().unwrap())?;
    serde_json::to_writer(&mut pending, &record)?;
    gc::publish_new(pending, journal)?;
    Ok(())
}

#[test]
fn signed_group_replay_and_private_discovery() -> Result<()> {
    let nar = archive(&[(
        "default.nix",
        r#"{ system, ... }: {
      demo = derivation {
        inherit system; name = "demo"; builder = "/never";
        outputs = [ "out" "dev" ];
      } // { version = "edge"; };
    }"#,
    )]);
    let sri = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&nar)));
    let source = LargeSource::verify(&nar, &sri)?;
    let requests = [PackageRequest {
        name: "demo".into(),
        version: "edge".into(),
        outputs: vec![],
    }];
    let (group, _) = select(&source, &requests, None)?;
    let (_, outputs) = select(&source, &requests, Some(&group))?;
    let mut changed = group.clone();
    changed.outputs.push(group.outputs[0].clone());
    changed.outputs.last_mut().unwrap().attr = "extra".into();
    assert!(select(&source, &requests, Some(&changed)).is_err());
    changed.outputs.pop();
    changed.outputs.reverse();
    assert!(select(&source, &requests, Some(&changed)).is_err());
    changed.outputs.pop();
    assert!(select(&source, &requests, Some(&changed)).is_err());

    let key = SigningKey::from_bytes(&[23; 32]);
    let client = mise_pkg::nix::Client::new(&format!(
        "fixture:{}",
        BASE64_STANDARD.encode(key.verifying_key().to_bytes())
    ))?;
    let mut cache = BTreeMap::new();
    let dev = archive(&[
        ("include/zlib.h", "#define ZLIB_VERSION \"1.4\"\n"),
        ("share/pkgconfig/demo.pc", "fixture"),
    ]);
    let out = archive(&[("lib/libz.a", "fixture")]);
    for (record, nar) in group.outputs.iter().zip([dev, out]) {
        let hash = nar_hash(&nar);
        let size = nar.len();
        let store = &record.store_path;
        let signature = key.sign(format!("1;{store};{hash};{size};").as_bytes());
        let sig = BASE64_STANDARD.encode(signature.to_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {store}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: fixture:{sig}\n"
        );
        cache.insert(mise_pkg::narinfo_path(store).unwrap(), info.into_bytes());
        cache.insert(url, nar);
    }
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let parent = temp.path().canonicalize()?;
    let tool = parent.join("pa");
    fs::create_dir(&tool)?;
    fs::write(tool.join(".owner"), "tool slot")?;
    assert!(!group_id(&tool, &parent));
    let second = mise_pkg::narinfo_path(&group.outputs[1].store_path).unwrap();
    let failed = materialize(
        &parent,
        &parent.join("store"),
        &group,
        &outputs,
        &client,
        |name| {
            if name == second {
                Ok(&b"bad signature"[..])
            } else {
                Ok(cache[name].as_slice())
            }
        },
    );
    assert!(failed.is_err());
    assert!(
        parent
            .read_dir()?
            .all(|e| !group_id(&e.unwrap().path(), &parent))
    );
    assert_eq!(fs::read_to_string(tool.join(".owner"))?, "tool slot");
    assert!(read(&parent, &group)?.is_none());
    materialize(
        &parent,
        &parent.join("store"),
        &group,
        &outputs,
        &client,
        |name| Ok(cache[name].as_slice()),
    )?;
    // Both the dev and out roots must survive once the install guards drop.
    use mise_pkg::nix::gc::{Entry, Inventory, Reason, Registry, RootKind};
    let objects = outputs
        .iter()
        .map(|output| {
            Ok(output
                .resolve(&client, |key| Ok(cache[key].as_slice()))?
                .remove(0))
        })
        .collect::<Result<Vec<_>>>()?;
    let entries = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: None,
        })
        .collect::<Vec<_>>();
    let inventory = Inventory {
        entries: &entries,
        roots: &[],
        complete: true,
    };
    let registry = Registry::open(&parent.join("store"))?;
    let snapshot = || registry.plan(&inventory, 1, 0);
    let plan = snapshot()?;
    assert_eq!(plan.objects.len(), 2);
    for decision in plan.objects {
        assert!(
            decision
                .reasons
                .iter()
                .any(|r| matches!(r, Reason::Root(root)
            if root.kind == RootKind::Receipt && root.store_path == decision.object.store_path))
        );
    }
    materialize(
        &parent,
        &parent.join("store"),
        &group,
        &outputs,
        &client,
        |_| -> io::Result<&[u8]> { panic!("warm group must not fetch") },
    )?;
    // A separate fixture has no other readers or damaged generations.
    // Unpublish the trusted receipt durably before releasing its two owners.
    let isolated = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let other = isolated.path().canonicalize()?;
    let store = other.join("store");
    materialize(&other, &store, &group, &outputs, &client, |key| {
        Ok(cache[key].as_slice())
    })?;
    assert!(read(&other, &group)?.is_some());
    let path = receipt_path(&other, &group)?;
    let published: Receipt = serde_json::from_reader(File::open(&path)?)?;
    // Receipt rename won, but the parent sync or journal cleanup failed.
    // Retrying must preserve the live registration and require no transport.
    let journal = path.with_extension("registering");
    let record = published.root.join(gc::RECORD);
    interrupted(&published.root, &journal)?;
    let retry = || {
        materialize(
            &other,
            &store,
            &group,
            &outputs,
            &client,
            |_| -> io::Result<&[u8]> { Err(io::Error::other("offline")) },
        )
    };
    let unavailable = other.join("unavailable");
    let alias = other.join("journal-alias");
    fs::hard_link(&journal, &alias)?;
    assert!(retry().is_err());
    assert!(journal.is_file());
    assert!(record.is_file());
    fs::remove_file(alias)?;
    fs::rename(&store, &unavailable)?;
    retry()?;
    assert!(!store.exists());
    assert!(!journal.exists());
    fs::rename(&unavailable, &store)?;
    let retained = Registry::open(&store)?.plan(&inventory, 1, 0)?;
    assert!(retained.objects.iter().all(|d| !d.is_candidate()));

    let retirement = gc::Retirement::load(&published.root, &client)?.unwrap();
    // Unpublished registration with two owners. Reject a wrong prefix
    // marker, then force the first retirement to fail. The other must
    // still complete, and retrying both IDs must be safe.
    fs::rename(&path, other.join("unpublished"))?;
    fs::copy(&record, &journal)?;
    assert!(retry().is_err());
    assert!(journal.exists());
    assert!(record.is_file());
    fs::remove_file(&journal)?;
    interrupted(&published.root, &journal)?;
    fs::remove_file(&record)?;
    gc::sync_dir(&other)?;
    let marker = published.root.join(".mise-package");
    let original = fs::read(&marker)?;
    fs::rename(&store, &unavailable)?;
    assert!(retry().is_err());
    assert!(journal.exists());
    assert!(published.root.join(OBJECTS).is_file());
    assert!(!store.exists());
    fs::rename(&unavailable, &store)?;
    fs::write(&marker, "wrong group")?;
    assert!(retry().is_err());
    assert!(journal.exists());
    fs::write(&marker, &original)?;
    // A group marker alone cannot identify a recycled short name.
    let moved = other.join("moved");
    fs::rename(&published.root, &moved)?;
    fs::create_dir(&published.root)?;
    fs::set_permissions(&published.root, fs::Permissions::from_mode(0o700))?;
    fs::write(&marker, &original)?;
    let unrelated = published.root.join("other");
    fs::write(&unrelated, "unrelated")?;
    assert!(retry().is_err());
    assert_eq!(fs::read(&unrelated)?, b"unrelated");
    assert!(journal.exists());
    file::remove_all(&published.root)?;
    std::os::unix::fs::symlink(&moved, &published.root)?;
    assert!(retry().is_err());
    assert!(published.root.is_symlink());
    fs::remove_file(&published.root)?;
    fs::rename(&moved, &published.root)?;
    let reader = File::open(&published.root)?;
    reader.lock_shared()?;
    assert!(retry().is_err());
    assert!(journal.exists());
    assert!(published.root.join(OBJECTS).is_file());
    assert!(
        Registry::open(&store)?
            .plan(&inventory, 1, 0)?
            .objects
            .iter()
            .all(|d| !d.is_candidate())
    );
    drop(reader);
    let valid = fs::read(&journal)?;
    let mut damaged: serde_json::Value = serde_json::from_slice(&valid)?;
    let first = objects.iter().map(|o| &o.store_path).min().unwrap();
    damaged["owners"][first.as_str()] = "invalid".into();
    fs::write(&journal, serde_json::to_vec(&damaged)?)?;
    assert!(retry().is_err());
    assert!(journal.exists());
    assert!(published.root.join(OBJECTS).is_file());
    let partial = Registry::open(&store)?.plan(&inventory, 1, 0)?;
    assert_eq!(
        partial.objects.iter().filter(|d| d.is_candidate()).count(),
        1
    );
    fs::write(&journal, valid)?;
    assert!(retry().is_err()); // The new download fails after recovery.
    assert!(!journal.exists());
    assert!(!published.root.exists());
    assert!(
        Registry::open(&store)?
            .plan(&inventory, 1, 0)?
            .objects
            .iter()
            .all(|d| d.is_candidate())
    );
    retirement.finish()?; // Retrying a normal retirement is idempotent too.

    let registry = Registry::open(&store)?;
    let mut infos = gc::Infos::new();
    let mut guards = Vec::new();
    for object in &objects {
        guards.push(gc::install(
            &registry,
            &client,
            &object.store_path,
            None,
            &mut infos,
            |key| Ok(cache[key].as_slice()),
        )?);
    }
    fs::create_dir(&published.root)?;
    fs::set_permissions(&published.root, fs::Permissions::from_mode(0o700))?;
    fs::write(&marker, &original)?;
    // Stop after successful rollback but before removing the reservation.
    // Recovery cannot discard the journal until the prefix is gone.
    assert!(
        gc::publish(
            &registry,
            &guards,
            &infos,
            &published.root,
            Some(&journal),
            || eyre::bail!("publication failed"),
        )
        .is_err()
    );
    let reader = File::open(&published.root)?;
    reader.lock_shared()?;
    assert!(retry().is_err());
    assert!(journal.is_file());
    assert!(record.is_file());
    drop(reader);
    let reservation = File::open(&published.root)?;
    recover_group(
        &other,
        &group,
        &client,
        &path,
        &journal,
        Some((&published.root, &reservation)),
    )?;
    assert!(!published.root.exists());
    assert!(!journal.exists());

    fs::create_dir(&published.root)?;
    fs::set_permissions(&published.root, fs::Permissions::from_mode(0o700))?;
    fs::write(&marker, &original)?;
    // A stale open handle cannot authorize deleting a reused short name.
    assert!(
        recover_group(
            &other,
            &group,
            &client,
            &path,
            &journal,
            Some((&published.root, &reservation))
        )
        .is_err()
    );
    assert_eq!(fs::read(&marker)?, original);
    drop(reservation);
    // Make the store unavailable to the rollback itself. The journal
    // must outlive the failed callback, even after the guards are gone.
    let failure = gc::publish(
        &registry,
        &guards,
        &infos,
        &published.root,
        Some(&journal),
        || {
            fs::rename(&store, &unavailable)?;
            eyre::bail!("publication failed")
        },
    )
    .unwrap_err();
    fs::rename(&unavailable, &store)?;
    drop(guards);
    assert!(
        failure
            .to_string()
            .contains("incomplete Nix registration rollback")
    );
    assert!(journal.exists());
    assert!(
        registry
            .plan(&inventory, 1, 0)?
            .objects
            .iter()
            .all(|d| !d.is_candidate())
    );
    // Interruption after retiring the owners and before finishing cleanup.
    gc::GroupJournal::open(&journal, &client)?
        .unwrap()
        .retire()?;
    assert!(
        gc::GroupJournal::open(&journal, &client)?
            .unwrap()
            .retired()
    );
    let retired = fs::read(&journal)?;
    // A missing marker cannot authorize deleting data even after retirement.
    fs::remove_file(&marker)?;
    assert!(retry().is_err());
    assert_eq!(fs::read(&journal)?, retired);
    assert!(record.is_file());
    // A crash after unlinking the last marker leaves only the empty,
    // still-identified reservation. Recovery can finish removing it.
    fs::remove_file(&record)?;
    assert!(retry().is_err()); // No transport after rollback.
    assert!(!published.root.exists());
    assert!(!journal.exists());
    // The directory removal persisted but the journal unlink did not.
    fs::write(&journal, retired)?;
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o600))?;
    fs::rename(&store, &unavailable)?;
    assert!(retry().is_err()); // Recovery succeeds, the missing store prevents reinstall.
    assert!(!journal.exists());
    assert!(!store.exists());
    fs::rename(&unavailable, &store)?;
    assert!(
        registry
            .plan(&inventory, 1, 0)?
            .objects
            .iter()
            .all(|d| d.is_candidate())
    );
    for entry in walkdir::WalkDir::new(&other) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
        }
    }
    let mut env = mise_util::testing::EnvVarGuard::new();
    env.set("MISE_NIX_ROOT", &parent)
        .set("MISE_NIXPKGS_NAR_HASH", &sri)
        .set("MISE_NIXPKGS_NAR", parent.join("absent.nar"));
    // A signed install remains usable without the source archive. Explicit
    // source replay still has to verify the archive independently.
    drop(NixRoot::prepare()?);
    assert!(resolve(&requests, Some(&group), None).is_err());
    let active = environment(&group, &requests)?;
    assert_eq!(active, read(&parent, &group)?.unwrap());
    let mut wrong = requests.clone();
    wrong[0].version = "other".into();
    assert!(environment(&group, &wrong).is_err());
    assert!(read(&parent, &changed)?.is_none());
    let single = changed;
    check_requests(&single, &requests)?;
    assert!(environment(&single, &requests).is_err());
    for field in [
        "source_nar_hash",
        "system",
        "attr",
        "output",
        "version",
        "drv_path",
        "store_path",
    ] {
        let mut data = serde_json::to_value(&group)?;
        data["outputs"][0][field] =
            format!("{}x", data["outputs"][0][field].as_str().unwrap()).into();
        let forged: NixGroup = serde_json::from_value(data)?;
        assert!(environment(&forged, &requests).is_err(), "{field}");
    }
    // Even a receipt copied to the expected filename must match the group.
    fs::copy(
        receipt_path(&parent, &group)?,
        receipt_path(&parent, &single)?,
    )?;
    assert!(
        environment(&single, &requests)
            .unwrap_err()
            .to_string()
            .contains("wrong Nix package receipt")
    );
    let environment = active;
    assert_eq!(environment.pkg_config_dirs.len(), 1);
    assert!(environment.pkg_config_dirs[0].join("demo.pc").is_file());
    check_task_cmake(&environment)?;
    let root = environment.pkg_config_dirs[0]
        .strip_prefix(&parent)?
        .components()
        .next()
        .unwrap();
    let root = parent.join(root);
    let marker = root.join(".mise-package");
    let expected = fs::read(&marker)?;
    let install = || {
        materialize(
            &parent,
            &parent.join("store"),
            &group,
            &outputs,
            &client,
            |name| Ok(cache[name].as_slice()),
        )
    };
    let metadata = receipt_path(&parent, &group)?;
    let original = fs::read(&metadata)?;
    let saved: serde_json::Value = serde_json::from_slice(&original)?;
    assert!(saved.get("cmake_prefixes").is_none());
    assert!(saved.get("pkg_config_dirs").is_none());
    let index = root.join(OBJECTS);
    let objects = fs::read(&index)?;
    fs::write(&index, "[[\"/tmp\"]]")?;
    assert!(super::environment(&group, &requests).is_err());
    fs::write(index, objects)?;
    assert_eq!(super::environment(&group, &requests)?, environment);
    fs::write(&marker, "foreign")?;
    assert!(install().is_err());
    assert_eq!(original, fs::read(&metadata)?);
    assert!(
        read(&parent, &group)
            .unwrap_err()
            .to_string()
            .contains("another package group")
    );
    fs::write(&marker, expected)?;
    assert!(read(&parent, &group)?.is_some());
    fs::write(root.join("changed"), "modified")?;
    assert!(super::environment(&group, &requests).is_err());
    assert!(!installed(&group)?);
    // A failed replacement keeps both the old receipt and the old prefix.
    assert!(
        materialize(
            &parent,
            &parent.join("store"),
            &group,
            &outputs,
            &client,
            |_| Ok(&b"bad signature"[..]),
        )
        .is_err()
    );
    assert_eq!(original, fs::read(&metadata)?);
    assert!(root.join("changed").is_file());
    install()?;
    assert!(snapshot()?.objects.iter().all(|d| !d.is_candidate()));
    assert!(root.join(gc::RECORD).is_file());
    let repaired = super::environment(&group, &requests)?;
    assert_ne!(repaired.pkg_config_dirs, environment.pkg_config_dirs);
    assert!(root.join("changed").is_file());
    let pc = repaired.pkg_config_dirs[0].join("demo.pc");
    fs::set_permissions(pc.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
    fs::remove_file(&pc)?;
    assert!(super::environment(&group, &requests).is_err());
    install()?;
    let receipt: Receipt = serde_json::from_slice(&fs::read(&metadata)?)?;
    // A missing marker allows a fresh installation, but never authorizes
    // reusing or deleting the old directory. A dangling symlink is foreign.
    let lost = receipt.root.join(".mise-package");
    fs::remove_file(&lost)?;
    std::os::unix::fs::symlink("missing", &lost)?;
    assert!(install().is_err());
    assert!(lost.is_symlink());
    fs::remove_file(&lost)?;
    assert!(!installed(&group)?);
    assert!(super::environment(&group, &requests).is_err());
    let journal = metadata.with_extension("registering");
    interrupted(&receipt.root, &journal)?;
    install()?;
    assert!(!journal.exists());
    assert!(receipt.root.join(gc::RECORD).is_file());
    let fresh: Receipt = serde_json::from_slice(&fs::read(&metadata)?)?;
    assert_ne!(fresh.root, receipt.root);
    assert!(receipt.root.is_dir());
    assert!(!lost.exists());
    assert!(super::environment(&group, &requests).is_ok());
    interrupted(&fresh.root, &journal)?;
    crate::file::remove_all(&fresh.root)?;
    assert!(super::environment(&group, &requests).is_err());
    install()?;
    assert!(!journal.exists());
    assert!(super::environment(&group, &requests).is_ok());

    // Never follow or replace a receipt symlink, malformed JSON or a
    // receipt for another group, even when a replacement could be fetched.
    let backup = parent.join("backup");
    fs::rename(&metadata, &backup)?;
    std::os::unix::fs::symlink(&backup, &metadata)?;
    assert!(install().is_err());
    assert!(metadata.is_symlink());
    fs::remove_file(&metadata)?;
    fs::write(&metadata, "broken")?;
    fs::set_permissions(&metadata, fs::Permissions::from_mode(0o600))?;
    assert!(install().is_err());
    assert_eq!(fs::read_to_string(&metadata)?, "broken");
    let mut foreign: Receipt = serde_json::from_slice(&fs::read(&backup)?)?;
    foreign.group = single;
    fs::write(&metadata, serde_json::to_vec(&foreign)?)?;
    assert!(install().is_err());
    assert_eq!(fs::read(&metadata)?, serde_json::to_vec(&foreign)?);
    for entry in walkdir::WalkDir::new(parent) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn check_task_cmake(package: &PackageEnvironment) -> Result<()> {
    use crate::env_diff::EnvMap;
    use crate::packages::activation::paths_for_child;
    let [dev, out] = package.cmake_prefixes.as_slice() else {
        eyre::bail!("expected only the selected dev and out prefixes");
    };
    assert!(dev.join("include/zlib.h").is_file());
    assert!(out.join("lib/libz.a").is_file());
    let mut task = EnvMap::from([("CMAKE_PREFIX_PATH".into(), "/caller".into())]);
    let mut remove = BTreeSet::new();
    let paths = paths_for_child(Some(package), &mut task, &mut remove)?;
    assert_eq!(
        paths["CMAKE_PREFIX_PATH"],
        format!("{}:{}:/caller", dev.display(), out.display())
    );
    assert_eq!(paths.len(), 2);
    assert!(paths.contains_key("PKG_CONFIG_PATH"));
    assert!(paths_for_child(None, &mut task, &mut remove)?.is_empty());
    assert_eq!(task["CMAKE_PREFIX_PATH"], "/caller");

    // Configure only. FindZLIB must discover the split synthetic outputs
    // through the same child environment as a task, without a config file.
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.15)
project(check NONE)
set(CMAKE_FIND_USE_SYSTEM_ENVIRONMENT_PATH FALSE)
set(CMAKE_FIND_USE_CMAKE_SYSTEM_PATH FALSE)
find_package(ZLIB REQUIRED)
if(NOT ZLIB_INCLUDE_DIR STREQUAL "$ENV{EXPECTED_DEV}/include" OR
   NOT ZLIB_LIBRARY_RELEASE STREQUAL "$ENV{EXPECTED_OUT}/lib/libz.a")
  message(FATAL_ERROR "Selected a library outside the task group")
endif()
"#,
    )?;
    let result = std::process::Command::new("cmake")
        .current_dir(dir.path())
        .args(["-S", ".", "-B", "build"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("CMAKE_PREFIX_PATH", &paths["CMAKE_PREFIX_PATH"])
        .env("EXPECTED_DEV", dev)
        .env("EXPECTED_OUT", out)
        .output();
    let result = match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    ensure!(
        result.status.success(),
        "CMake failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
fn discovery_rechecks_selected_outputs_and_rejects_escaping_links() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let selected = root.join("0/app");
    let dependency = root.join("0/dependency");
    fs::create_dir_all(&selected)?;
    fs::create_dir_all(dependency.join("lib/pkgconfig"))?;
    let objects = vec![vec![&selected, &dependency]];
    fs::write(root.join(OBJECTS), serde_json::to_vec(&objects)?)?;
    let initial = discover(&root, 1)?;
    assert!(initial.cmake_prefixes.is_empty() && initial.pkg_config_dirs.is_empty());
    std::os::unix::fs::symlink(dependency.join("lib"), selected.join("lib"))?;
    let linked = discover(&root, 1)?;
    assert_eq!(linked.cmake_prefixes, std::slice::from_ref(&selected));
    assert_eq!(linked.pkg_config_dirs, [dependency.join("lib/pkgconfig")]);
    std::os::unix::fs::symlink(dir.path().parent().unwrap(), selected.join("include"))?;
    assert!(discover(&root, 1).is_err());
    Ok(())
}
