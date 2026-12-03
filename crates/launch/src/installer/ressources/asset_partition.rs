// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Shared partition + download helpers for mod-like assets (mods,
//! resourcepacks, shaderpacks, datapacks, config). Each public asset module
//! is a thin wrapper around these helpers with a fixed subdir prefix.

use lighty_core::extract::is_path_within_base;
use lighty_core::time_it;
use lighty_loaders::types::{version_metadata::Mods, VersionInfo};

use crate::errors::InstallerResult;
use crate::installer::downloader::{download_with_concurrency_limit, DownloadTask};
use crate::installer::verifier::needs_download;

#[cfg(feature = "events")]
use lighty_event::EventBus;

/// Collects the download tasks for the `Mods` entries under `subdir`.
/// `legacy_fallback` accepts an unqualified `path` as `<subdir>/<filename>`.
pub(super) async fn collect<'a, V: VersionInfo>(
    version: &V,
    mods: &'a [Mods],
    subdir: &str,
    legacy_fallback: bool,
) -> Vec<DownloadTask<'a>> {
    if mods.is_empty() {
        return Vec::new();
    }

    let runtime = version.runtime_dir();
    let parent = runtime.join(subdir);
    lighty_core::mkdir!(&parent);

    let prefix = format!("{}/", subdir);
    let mut tasks = Vec::new();

    for entry in mods {
        let Some(url) = &entry.url else { continue };
        let Some(path_str) = &entry.path else { continue };

        let Some(rest) = path_in_subdir(path_str, subdir, legacy_fallback) else { continue };
        if !path_str.starts_with(&prefix) {
            lighty_core::trace_warn!(
                "[Installer] Legacy unqualified path '{}' — falling back to {}/",
                path_str,
                subdir
            );
        }
        let target = parent.join(rest);

        if !is_path_within_base(&target, &parent) {
            lighty_core::trace_warn!(
                "[Installer] Rejecting '{}': resolves outside {}/",
                path_str,
                subdir
            );
            continue;
        }

        if let Some(dir) = target.parent() {
            lighty_core::mkdir!(dir);
        }

        if needs_download(&target, entry.sha1.as_ref(), entry.size, &entry.name).await {
            tasks.push(DownloadTask {
                url,
                dest: target,
                sha1: entry.sha1.as_deref(),
                size: entry.size.unwrap_or(0),
            });
        }
    }

    tasks
}

/// The part of a manifest `path` below `subdir`, or `None` when the entry
/// belongs to another bucket. `legacy_fallback` maps a bare file name to
/// `<subdir>/<name>`.
pub(super) fn path_in_subdir<'a>(path: &'a str, subdir: &str, legacy_fallback: bool) -> Option<&'a str> {
    match path.strip_prefix(subdir).and_then(|rest| rest.strip_prefix('/')) {
        Some(rest) => Some(rest),
        None if legacy_fallback && !path.contains('/') && !path.contains('\\') => Some(path),
        None => None,
    }
}

/// Downloads a partitioned task batch with a human-readable label
/// used for logging (`"mods"`, `"resourcepacks"`, ...).
pub(super) async fn download(
    tasks: Vec<DownloadTask<'_>>,
    label: &str,
    #[cfg(feature = "events")] event_bus: Option<&EventBus>,
) -> InstallerResult<()> {
    if tasks.is_empty() {
        return Ok(());
    }

    lighty_core::trace_info!("[Installer] Downloading {} {}...", tasks.len(), label);
    let label_owned = format!("{} download", label);
    time_it!(label_owned.as_str(), {
        download_with_concurrency_limit(
            tasks,
            #[cfg(feature = "events")]
            event_bus,
        )
        .await?
    });
    lighty_core::trace_info!("[Installer] {} installed", label);
    Ok(())
}
