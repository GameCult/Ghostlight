//! The admitted state layout: every declared state path must be a direct,
//! single-linked regular file or directory before anything is written to it.

use anyhow::{Context, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// The stores one timeline owns, each proved direct before it is opened.
pub(crate) const TIMELINE_STORES: [&str; 6] = [
    "world.cc",
    "controller-work.cc",
    "play-turn-v1.cc",
    "calls.cc",
    "waves.cc",
    "gestalt-knobs.cc",
];

fn default_runtime_root() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"F:\GameCult\GhostlightDungeon")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/var/lib/gamecult/ghostlight-dungeon")
    }
}

pub(crate) fn admitted_runtime_root(binding: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let Some(binding) = binding else {
        #[cfg(target_os = "linux")]
        bail!("--state-root is mandatory for the managed Linux runtime");
        #[cfg(not(target_os = "linux"))]
        return Ok(default_runtime_root());
    };
    ensure!(binding.is_absolute(), "state-root binding is not absolute");
    let metadata = fs::symlink_metadata(&binding)
        .with_context(|| format!("inspecting state-root binding {}", binding.display()))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "state-root binding is not a direct directory"
    );
    let canonical = fs::canonicalize(&binding)
        .with_context(|| format!("canonicalizing state-root binding {}", binding.display()))?;
    ensure!(
        canonical == binding,
        "state-root binding is indirect or non-canonical"
    );
    Ok(binding)
}

fn ensure_direct_directory(path: &Path, label: &str) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path)
                .with_context(|| format!("creating direct {label} {}", path.display()))?;
        }
        Err(error) => return Err(error).with_context(|| format!("inspecting {label}")),
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {label} {}", path.display()))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "{label} is indirect or not a directory"
    );
    Ok(())
}

pub(crate) fn prepare_admitted_state_layout(runtime_root: &Path) -> anyhow::Result<()> {
    let rebound = admitted_runtime_root(Some(runtime_root.to_owned()))?;
    ensure!(
        rebound == runtime_root,
        "state-root binding changed after process-write-lease admission"
    );
    let service_root = runtime_root.join("service");
    ensure_direct_directory(&service_root, "service state directory")?;
    ensure_direct_directory(&runtime_root.join("timelines"), "timelines directory")?;
    ensure_direct_directory(
        &runtime_root.join(crate::vaults::SNAPSHOT_DIRECTORY),
        "vault snapshot directory",
    )?;
    for path in [
        runtime_root.join("catalog.cc"),
        service_root.join("app-sessions-v2.cc"),
    ] {
        require_direct_state_file_or_absent(&path)?;
        require_direct_state_file_or_absent(&sibling_state_lock_path(&path))?;
    }
    Ok(())
}

/// Proves a timeline's stores direct before it is opened and returns its
/// directory, created if absent.
pub(crate) fn prepare_timeline_directory(
    runtime_root: &Path,
    directory_name: &str,
) -> anyhow::Result<PathBuf> {
    let directory = runtime_root.join("timelines").join(directory_name);
    ensure_direct_directory(&directory, "timeline directory")?;
    for name in TIMELINE_STORES {
        let path = directory.join(name);
        require_direct_state_file_or_absent(&path)?;
        require_direct_state_file_or_absent(&sibling_state_lock_path(&path))?;
    }
    Ok(directory)
}

fn require_direct_state_file_or_absent(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "declared state path {} is indirect or not a regular file",
                path.display()
            );
            #[cfg(target_os = "linux")]
            ensure!(
                std::os::unix::fs::MetadataExt::nlink(&metadata) == 1,
                "declared state path {} is multiply linked",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("inspecting declared state path {}", path.display()))
        }
    }
}

fn sibling_state_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_else(|| "state.cc".into());
    name.push(".lock");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_linux_runtime_requires_the_admitted_state_root_binding() {
        assert!(admitted_runtime_root(None).is_err());
    }

    #[test]
    fn admitted_state_root_must_name_the_direct_canonical_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        assert_eq!(admitted_runtime_root(Some(root.clone())).unwrap(), root);
        assert!(admitted_runtime_root(Some(directory.path().join("missing"))).is_err());
    }

    #[test]
    fn post_lease_state_layout_creates_only_the_direct_declared_directories() {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        prepare_admitted_state_layout(&root).unwrap();
        for name in ["service", "timelines"] {
            let metadata = fs::symlink_metadata(root.join(name)).unwrap();
            assert!(metadata.is_dir());
            assert!(!metadata.file_type().is_symlink());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn post_lease_state_layout_rejects_symlinks_and_hardlinks() {
        use std::os::unix::fs::symlink;

        let symlink_directory = tempfile::tempdir().unwrap();
        let symlink_root = fs::canonicalize(symlink_directory.path()).unwrap();
        let target = symlink_root.join("other.cc");
        fs::write(&target, b"not-catalog").unwrap();
        symlink(&target, symlink_root.join("catalog.cc")).unwrap();
        assert!(prepare_admitted_state_layout(&symlink_root).is_err());

        let hardlink_directory = tempfile::tempdir().unwrap();
        let hardlink_root = fs::canonicalize(hardlink_directory.path()).unwrap();
        let target = hardlink_root.join("other.cc");
        fs::write(&target, b"not-catalog").unwrap();
        fs::hard_link(&target, hardlink_root.join("catalog.cc")).unwrap();
        assert!(prepare_admitted_state_layout(&hardlink_root).is_err());
    }

    /// A timeline's own stores get the same proof as the service's, before the
    /// timeline is opened: a symlink standing in for its play-turn store is
    /// refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_symlinked_timeline_store_is_refused() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        prepare_admitted_state_layout(&root).unwrap();
        let name = "00000000-0000-4000-8000-000000000001";
        let timeline = prepare_timeline_directory(&root, name).unwrap();
        let target = root.join("other.cc");
        fs::write(&target, b"not-play-turn").unwrap();
        symlink(&target, timeline.join("play-turn-v1.cc")).unwrap();
        assert!(prepare_timeline_directory(&root, name).is_err());
    }
}
