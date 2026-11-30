// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Removal of mod-like files a manifest no longer lists.
//!
//! Each install records, in a ledger at the instance root, the files it placed under
//! the managed folders. The next install deletes the ledger entries the manifest dropped:
//! a file the player added was never in the ledger, so it is never touched.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use lighty_core::extract::is_path_within_base;
use lighty_loaders::types::{version_metadata::Mods, VersionInfo};
use tokio::fs;

use super::asset_partition::path_in_subdir;

const LEDGER_FILE: &str = ".lighty-installed.json";
const LEDGER_TEMP_FILE: &str = ".lighty-installed.json.tmp";

/// The folders whose files come from the mods slice, and whether a bare file name maps there.
const MANAGED_SUBDIRS: [(&str, bool); 5] = [
    ("mods", true),
    ("resourcepacks", false),
    ("shaderpacks", false),
    ("datapacks", false),
    ("config", false),
];

/// Deletes the files a previous install wrote that `mods` no longer lists, then records
/// what this install manages. Never fails the install: a file left behind is only logged.
pub async fn prune_removed_files(version: &impl VersionInfo, mods: &[Mods]) {
    prune_in(version.runtime_dir(), mods).await;
}

async fn prune_in(runtime: &Path, mods: &[Mods]) {
    let ledger_path = runtime.join(LEDGER_FILE);
    let previous = read_ledger(&ledger_path).await;

    // Folded case so a rename that only changes case never deletes the new file on
    // case-insensitive filesystems (Windows, macOS).
    let listed: BTreeSet<String> = mods
        .iter()
        .filter_map(|entry| entry.path.as_deref().and_then(managed_path))
        .map(|path| path.to_lowercase())
        .collect();
    let installed: BTreeSet<String> = mods
        .iter()
        .filter(|entry| entry.url.is_some())
        .filter_map(|entry| entry.path.as_deref().and_then(managed_path))
        .collect();

    for stale in previous.iter().filter(|path| !listed.contains(&path.to_lowercase())) {
        remove_stale(runtime, stale).await;
    }

    if previous != installed {
        write_ledger(runtime, &installed).await;
    }
}

/// `<subdir>/<rest>` for a manifest path that lands in a managed folder.
fn managed_path(path: &str) -> Option<String> {
    MANAGED_SUBDIRS.iter().find_map(|(subdir, legacy_fallback)| {
        path_in_subdir(path, subdir, *legacy_fallback).map(|rest| format!("{subdir}/{rest}"))
    })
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
async fn write_ledger(runtime: &Path, installed: &BTreeSet<String>) {
    let temp_path = runtime.join(LEDGER_TEMP_FILE);
    let result = match serde_json::to_vec_pretty(installed) {
        Ok(bytes) => match fs::write(&temp_path, bytes).await {
            Ok(()) => fs::rename(&temp_path, runtime.join(LEDGER_FILE)).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error.into()),
    };
    if let Err(error) = result {
        lighty_core::trace_warn!("[Installer] Cannot write {}: {}", LEDGER_FILE, error);
    }
}

async fn remove_stale(runtime: &Path, relative: &str) {
    // The ledger sits in the game folder and may have been edited: re-check each entry.
    let Some(managed) = managed_path(relative).filter(|path| path == relative) else {
        lighty_core::trace_warn!("[Installer] Ignoring ledger entry '{}'", relative);
        return;
    };
    let Some((subdir, _)) = managed.split_once('/') else { return };
    let target = runtime.join(&managed);
    if !is_path_within_base(&target, &runtime.join(subdir)) {
        lighty_core::trace_warn!("[Installer] Ignoring ledger entry '{}': outside {}/", relative, subdir);
        return;
    }

    match fs::remove_file(&target).await {
        Ok(()) => lighty_core::trace_info!("[Installer] Removed {} (no longer in the manifest)", managed),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => lighty_core::trace_warn!("[Installer] Cannot remove {}: {}", managed, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_paths_map_to_their_folder() {
        assert_eq!(managed_path("mods/a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(managed_path("a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(managed_path("config/sub/b.toml").as_deref(), Some("config/sub/b.toml"));
        assert_eq!(managed_path("saves/world/level.dat"), None);
        assert_eq!(managed_path("modsextra/a.jar"), None);
    }

    fn entry(path: &str) -> Mods {
        Mods {
            name: path.to_string(),
            url: Some(format!("https://example.invalid/{path}")),
            path: Some(path.to_string()),
            sha1: None,
            size: None,
        }
    }

    async fn touch(runtime: &Path, relative: &str) {
        let target = runtime.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await.expect("create test folder");
        }
        fs::write(target, b"jar").await.expect("write test file");
    }

    #[tokio::test]
    async fn a_file_dropped_from_the_manifest_is_removed_and_player_files_stay() {
        let folder = tempfile::tempdir().expect("temp dir");
        let runtime = folder.path();
        for relative in ["mods/kept.jar", "mods/dropped.jar", "mods/player.jar", "config/dropped.toml"] {
            touch(runtime, relative).await;
        }

        prune_in(runtime, &[entry("mods/kept.jar"), entry("mods/dropped.jar"), entry("config/dropped.toml")]).await;
        prune_in(runtime, &[entry("mods/kept.jar")]).await;

        assert!(runtime.join("mods/kept.jar").exists());
        assert!(runtime.join("mods/player.jar").exists());
        assert!(!runtime.join("mods/dropped.jar").exists());
        assert!(!runtime.join("config/dropped.toml").exists());
        assert_eq!(read_ledger(&runtime.join(LEDGER_FILE)).await, BTreeSet::from(["mods/kept.jar".to_string()]));
    }

    #[tokio::test]
    async fn a_case_only_rename_keeps_the_file() {
        let folder = tempfile::tempdir().expect("temp dir");
        let runtime = folder.path();
        touch(runtime, "mods/Mod.jar").await;

        prune_in(runtime, &[entry("mods/Mod.jar")]).await;
        prune_in(runtime, &[entry("mods/mod.jar")]).await;

        assert!(runtime.join("mods/Mod.jar").exists());
    }

    #[tokio::test]
    async fn an_edited_ledger_cannot_reach_outside_the_managed_folders() {
        let folder = tempfile::tempdir().expect("temp dir");
        let runtime = folder.path();
        touch(runtime, "options.txt").await;
        touch(runtime, "saves/world/level.dat").await;
        fs::write(runtime.join(LEDGER_FILE), br#"["mods/../options.txt","saves/world/level.dat"]"#)
            .await
            .expect("write ledger");

        prune_in(runtime, &[]).await;

        assert!(runtime.join("options.txt").exists());
        assert!(runtime.join("saves/world/level.dat").exists());
    }

    #[test]
    fn a_ledger_entry_outside_its_folder_is_not_managed() {
        let entry = "mods/../options.txt";
        let target = Path::new("/game").join(entry);
        assert!(!is_path_within_base(&target, Path::new("/game/mods")));
    }
}
