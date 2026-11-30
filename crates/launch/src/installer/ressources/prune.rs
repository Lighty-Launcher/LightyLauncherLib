// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Removal of downloaded files a manifest no longer lists.
//!
//! Each install records, in a ledger, the files it downloaded into the folders it owns:
//! libraries under the game folder, mod-like files under the instance root. The next
//! install deletes the ledger entries the manifest dropped. A file the player added, or a
//! library a Forge processor generated, was never downloaded, so it is never touched.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use lighty_core::extract::is_path_within_base;
use lighty_loaders::types::version_metadata::{Library, Mods};
use lighty_loaders::types::VersionInfo;
use tokio::fs;

use super::asset_partition::path_in_subdir;

const MODS_LEDGER_FILE: &str = ".lighty-installed.json";
const LIBRARIES_LEDGER_FILE: &str = ".lighty-libraries.json";
const LIBRARIES_SUBDIR: &str = "libraries";

/// The folders whose files come from the mods slice, and whether a bare file name maps there.
const MANAGED_SUBDIRS: [(&str, bool); 5] = [
    ("mods", true),
    ("resourcepacks", false),
    ("shaderpacks", false),
    ("datapacks", false),
    ("config", false),
];

/// A folder tree the installer owns. `from_manifest` maps a manifest path to
/// `<subdir>/<rest>` (`None` when it lands elsewhere); `is_entry` tells whether a ledger
/// entry is a well-formed path of this tree.
struct Owned<'a> {
    root: &'a Path,
    ledger_file: &'static str,
    from_manifest: fn(&str) -> Option<String>,
    is_entry: fn(&str) -> bool,
}

/// Deletes the libraries and mod-like files a previous install downloaded that the manifest
/// no longer lists, then records what this install downloads. Never fails the install: a
/// file left behind is only logged.
pub async fn prune_removed_files(version: &impl VersionInfo, libraries: &[Library], mods: &[Mods]) {
    let library_entries = libraries.iter().filter_map(|library| {
        let path = library.path.as_deref()?;
        // An empty URL marks a library a Forge processor builds: the installer never downloads it.
        let downloaded = library.url.as_deref().is_some_and(|url| !url.is_empty());
        Some((path, downloaded))
    });
    let mod_entries = mods
        .iter()
        .filter_map(|entry| Some((entry.path.as_deref()?, entry.url.is_some())));

    let libraries_owned = libraries_tree(version.game_dirs());
    let mods_owned = mods_tree(version.runtime_dir());
    tokio::join!(prune(&libraries_owned, library_entries), prune(&mods_owned, mod_entries));
}

fn libraries_tree(game_dir: &Path) -> Owned<'_> {
    Owned {
        root: game_dir,
        ledger_file: LIBRARIES_LEDGER_FILE,
        from_manifest: library_path,
        is_entry: |entry| entry.strip_prefix(LIBRARIES_SUBDIR).is_some_and(|rest| rest.starts_with('/')),
    }
}

fn mods_tree(runtime_dir: &Path) -> Owned<'_> {
    Owned {
        root: runtime_dir,
        ledger_file: MODS_LEDGER_FILE,
        from_manifest: managed_path,
        is_entry: |entry| managed_path(entry).is_some_and(|path| path == entry),
    }
}

/// `entries` pairs each manifest path with whether the installer downloads it.
async fn prune<'a>(tree: &Owned<'_>, entries: impl Iterator<Item = (&'a str, bool)>) {
    let ledger_path = tree.root.join(tree.ledger_file);
    let previous = read_ledger(&ledger_path).await;

    let mut listed = BTreeSet::new();
    let mut downloaded = BTreeSet::new();
    for (path, is_downloaded) in entries {
        let Some(relative) = (tree.from_manifest)(path) else { continue };
        // Folded case so a rename that only changes case never deletes the new file on
        // case-insensitive filesystems (Windows, macOS).
        listed.insert(relative.to_lowercase());
        if is_downloaded {
            downloaded.insert(relative);
        }
    }

    for stale in previous.iter().filter(|path| !listed.contains(&path.to_lowercase())) {
        remove_stale(tree, stale).await;
    }

    if previous != downloaded {
        write_ledger(tree, &downloaded).await;
    }
}

/// `<subdir>/<rest>` for a manifest path that lands in a mod-like folder.
fn managed_path(path: &str) -> Option<String> {
    MANAGED_SUBDIRS.iter().find_map(|(subdir, legacy_fallback)| {
        path_in_subdir(path, subdir, *legacy_fallback).map(|rest| format!("{subdir}/{rest}"))
    })
}

/// `libraries/<maven path>` for a library path, which the manifest gives relative to `libraries/`.
fn library_path(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| format!("{LIBRARIES_SUBDIR}/{path}"))
}

async fn read_ledger(ledger_path: &Path) -> BTreeSet<String> {
    let bytes = match fs::read(ledger_path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return BTreeSet::new(),
        Err(error) => {
            lighty_core::trace_warn!("[Installer] Cannot read {}: {}", ledger_path.display(), error);
            return BTreeSet::new();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        lighty_core::trace_warn!("[Installer] Ignoring corrupt {}: {}", ledger_path.display(), error);
        BTreeSet::new()
    })
}

// Written to a temporary file then renamed, so a crash never leaves a truncated ledger.
async fn write_ledger(tree: &Owned<'_>, downloaded: &BTreeSet<String>) {
    let temp_path = tree.root.join(format!("{}.tmp", tree.ledger_file));
    let result = match serde_json::to_vec_pretty(downloaded) {
        Ok(bytes) => match fs::write(&temp_path, bytes).await {
            Ok(()) => fs::rename(&temp_path, tree.root.join(tree.ledger_file)).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error.into()),
    };
    if let Err(error) = result {
        lighty_core::trace_warn!("[Installer] Cannot write {}: {}", tree.ledger_file, error);
    }
}

async fn remove_stale(tree: &Owned<'_>, relative: &str) {
    // The ledger sits in the game folder and may have been edited: re-check each entry.
    let subdir = relative.split_once('/').map(|(subdir, _)| subdir);
    let Some(subdir) = subdir.filter(|_| (tree.is_entry)(relative) && !relative.contains('\\')) else {
        lighty_core::trace_warn!("[Installer] Ignoring ledger entry '{}'", relative);
        return;
    };
    let target = tree.root.join(relative);
    if !is_path_within_base(&target, &tree.root.join(subdir)) {
        lighty_core::trace_warn!("[Installer] Ignoring ledger entry '{}': outside {}/", relative, subdir);
        return;
    }

    match fs::remove_file(&target).await {
        Ok(()) => lighty_core::trace_info!("[Installer] Removed {} (no longer in the manifest)", relative),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => lighty_core::trace_warn!("[Installer] Cannot remove {}: {}", relative, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mod_entry(path: &str) -> (&str, bool) {
        (path, true)
    }

    async fn prune_mods(runtime: &Path, paths: &[&str]) {
        prune(&mods_tree(runtime), paths.iter().map(|path| mod_entry(path))).await;
    }

    async fn touch(root: &Path, relative: &str) {
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await.expect("create test folder");
        }
        fs::write(target, b"jar").await.expect("write test file");
    }

    #[test]
    fn manifest_paths_map_to_their_folder() {
        assert_eq!(managed_path("mods/a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(managed_path("a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(managed_path("config/sub/b.toml").as_deref(), Some("config/sub/b.toml"));
        assert_eq!(managed_path("saves/world/level.dat"), None);
        assert_eq!(managed_path("modsextra/a.jar"), None);
        assert_eq!(library_path("net/a/1.0/a-1.0.jar").as_deref(), Some("libraries/net/a/1.0/a-1.0.jar"));
        assert_eq!(library_path(""), None);
    }

    #[tokio::test]
    async fn a_file_dropped_from_the_manifest_is_removed_and_player_files_stay() {
        let folder = tempfile::tempdir().expect("temp dir");
        let runtime = folder.path();
        for relative in ["mods/kept.jar", "mods/dropped.jar", "mods/player.jar", "config/dropped.toml"] {
            touch(runtime, relative).await;
        }

        prune_mods(runtime, &["mods/kept.jar", "mods/dropped.jar", "config/dropped.toml"]).await;
        prune_mods(runtime, &["mods/kept.jar"]).await;

        assert!(runtime.join("mods/kept.jar").exists());
        assert!(runtime.join("mods/player.jar").exists());
        assert!(!runtime.join("mods/dropped.jar").exists());
        assert!(!runtime.join("config/dropped.toml").exists());
        assert_eq!(
            read_ledger(&runtime.join(MODS_LEDGER_FILE)).await,
            BTreeSet::from(["mods/kept.jar".to_string()])
        );
    }

    #[tokio::test]
    async fn a_dropped_library_is_removed_and_processor_outputs_stay() {
        let folder = tempfile::tempdir().expect("temp dir");
        let game_dir = folder.path();
        for relative in ["libraries/net/kept.jar", "libraries/net/dropped.jar", "libraries/net/processed.jar"] {
            touch(game_dir, relative).await;
        }
        let tree = libraries_tree(game_dir);

        // A processor output is listed but never downloaded, so it never enters the ledger.
        prune(&tree, [("net/kept.jar", true), ("net/dropped.jar", true), ("net/processed.jar", false)].into_iter()).await;
        prune(&tree, [("net/kept.jar", true)].into_iter()).await;

        assert!(game_dir.join("libraries/net/kept.jar").exists());
        assert!(game_dir.join("libraries/net/processed.jar").exists());
        assert!(!game_dir.join("libraries/net/dropped.jar").exists());
    }

    #[tokio::test]
    async fn a_case_only_rename_keeps_the_file() {
        let folder = tempfile::tempdir().expect("temp dir");
        let runtime = folder.path();
        touch(runtime, "mods/Mod.jar").await;

        prune_mods(runtime, &["mods/Mod.jar"]).await;
        prune_mods(runtime, &["mods/mod.jar"]).await;

        assert!(runtime.join("mods/Mod.jar").exists());
    }

    #[tokio::test]
    async fn an_edited_ledger_cannot_reach_outside_the_owned_folders() {
        let folder = tempfile::tempdir().expect("temp dir");
        let root = folder.path();
        touch(root, "options.txt").await;
        touch(root, "saves/world/level.dat").await;
        fs::write(root.join(MODS_LEDGER_FILE), br#"["mods/../options.txt","saves/world/level.dat"]"#)
            .await
            .expect("write mods ledger");
        fs::write(root.join(LIBRARIES_LEDGER_FILE), br#"["libraries/../options.txt","saves/world/level.dat"]"#)
            .await
            .expect("write libraries ledger");

        prune_mods(root, &[]).await;
        prune(&libraries_tree(root), std::iter::empty()).await;

        assert!(root.join("options.txt").exists());
        assert!(root.join("saves/world/level.dat").exists());
    }
}
