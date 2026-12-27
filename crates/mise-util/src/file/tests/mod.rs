use super::*;

mod archive_contents;
mod atomic_write;
mod directories;
mod extraction;
mod file_operations;
mod links;
mod msi_package;
mod path_entry;
mod symlinks;
mod text;

#[test]
fn resolve_pkgutil_path_prefers_discovered_path() {
    let discovered = std::path::PathBuf::from("/tmp/custom/pkgutil");
    assert_eq!(
        resolve_pkgutil_path(
            Some(discovered.clone()),
            std::path::Path::new("/usr/sbin/pkgutil")
        ),
        discovered
    );
}

#[test]
fn resolve_pkgutil_path_falls_back_to_executable_system_path() {
    let fallback = std::env::current_exe().unwrap();
    assert_eq!(resolve_pkgutil_path(None, &fallback), fallback);
}

#[test]
fn resolve_pkgutil_path_returns_name_when_fallback_missing() {
    let missing = std::path::Path::new("/nonexistent/pkgutil-for-test");
    assert_eq!(
        resolve_pkgutil_path(None, missing),
        std::path::PathBuf::from("pkgutil")
    );
}
