// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: kept only the manifest fields cargo-xwin reads, uses derived
// deserializers, picks the release channel from the VS version, and can read the channel manifest
// from a file.

use anyhow::{Context as _, ensure};
use fs_err as fs;
use serde::{Deserialize, de};
use std::collections::BTreeMap;

use super::Ctx;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Payload {
    pub file_name: String,
    pub sha256: super::util::Sha256,
    pub url: String,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug, Deserialize)]
pub(crate) enum ItemKind {
    /// Top level manifest
    Manifest,
    /// Any other VS manifest item type
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestItem {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ItemKind,
    #[serde(default)]
    pub payloads: Vec<Payload>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, de::IgnoredAny>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    channel_items: Vec<ManifestItem>,
}

/// Retrieves the top-level manifest which contains the link to the package manifest.
pub(crate) fn get_manifest(
    ctx: &Ctx,
    version: u8,
    progress: indicatif::ProgressBar,
) -> Result<Manifest, anyhow::Error> {
    let channel = if version >= 18 { "stable" } else { "release" };
    let url = format!("https://aka.ms/vs/{version}/{channel}/channel");

    let manifest_bytes =
        ctx.get_and_validate(&url, &format!("manifest_{version}.json"), None, progress)?;

    serde_json::from_slice(&manifest_bytes)
        .with_context(|| format!("failed to deserialize manifest from {url}"))
}

/// Marks errors of [`read_manifest`], which are the same on every try.
#[derive(Debug)]
pub(crate) struct ManifestFileError(std::path::PathBuf);

impl std::fmt::Display for ManifestFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed to read manifest from {}", self.0.display())
    }
}

/// Reads the top-level manifest from a file instead of downloading it.
pub(crate) fn read_manifest(path: &std::path::Path) -> Result<Manifest, anyhow::Error> {
    let manifest_error = || ManifestFileError(path.to_path_buf());
    let manifest_bytes = fs::read(path).with_context(manifest_error)?;

    serde_json::from_slice(&manifest_bytes).with_context(manifest_error)
}

/// Retrieves the package manifest specified in the input manifest.
pub(crate) fn get_package_manifest(
    ctx: &Ctx,
    manifest: &Manifest,
    progress: indicatif::ProgressBar,
) -> Result<BTreeMap<String, ManifestItem>, anyhow::Error> {
    let pkg_manifest = manifest
        .channel_items
        .iter()
        .find(|ci| ci.kind == ItemKind::Manifest && !ci.payloads.is_empty())
        .context("Unable to locate package manifest")?;

    // This is always a single payload, ensure it stays that way in the future
    ensure!(
        pkg_manifest.payloads.len() == 1,
        "VS package manifest should have exactly 1 payload"
    );

    // While the payload includes a sha256 checksum for the payload it is actually
    // never correct (even though it is part of the url!) so we have to just download
    // it without checking
    let payload = &pkg_manifest.payloads[0];

    let manifest_bytes = ctx.get_and_validate(
        &payload.url,
        &format!("pkg_manifest_{}.vsman", payload.sha256),
        None,
        progress,
    )?;

    #[derive(Deserialize)]
    struct PkgManifest {
        packages: Vec<ManifestItem>,
    }

    let manifest: PkgManifest =
        serde_json::from_slice(&manifest_bytes).context("unable to parse manifest")?;

    let mut packages = BTreeMap::new();
    let mut package_counts = BTreeMap::new();

    for pkg in manifest.packages {
        // Build a unique key for each duplicate id to prevent overriding distinct packages
        let pkg_id = if packages.contains_key(&pkg.id) {
            let count = package_counts
                .entry(pkg.id.clone())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            format!("{}#{count}", pkg.id)
        } else {
            pkg.id.clone()
        };

        packages.insert(pkg_id, pkg);
    }

    Ok(packages)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn deserialize_manifest_ignores_unknown_fields_and_item_types() {
        let json = r#"{
            "manifestVersion": "1.1",
            "channelItems": [
                {
                    "id": "Microsoft.VisualStudio.Product.BuildTools",
                    "type": "FutureNewItemType",
                    "extraField": 123,
                    "dependencies": {
                        "Microsoft.VisualStudio.Component.VC.14.40.17.10.x86.x64": {
                            "version": "[17.10,18.0)",
                            "type": "Recommended"
                        }
                    }
                },
                {
                    "id": "Microsoft.VisualStudio.Manifests.VisualStudio",
                    "type": "Manifest",
                    "payloads": [
                        {
                            "fileName": "VisualStudio.vsman",
                            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                            "size": 42,
                            "url": "https://example.invalid/vsman"
                        }
                    ]
                }
            ]
        }"#;

        let manifest: Manifest = serde_json::from_str(json).unwrap();
        assert_eq!(manifest.channel_items.len(), 2);
        assert_eq!(manifest.channel_items[0].kind, ItemKind::Other);
        assert!(
            manifest.channel_items[0]
                .dependencies
                .contains_key("Microsoft.VisualStudio.Component.VC.14.40.17.10.x86.x64")
        );
        assert_eq!(manifest.channel_items[1].kind, ItemKind::Manifest);
        assert_eq!(manifest.channel_items[1].payloads.len(), 1);
    }

    #[test]
    fn read_manifest_errors_name_the_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("channel.json");

        let err = read_manifest(&path).unwrap_err();
        assert!(format!("{err:#}").contains(&path.display().to_string()));

        fs::write(&path, "not json").unwrap();
        let err = read_manifest(&path).unwrap_err();
        assert!(format!("{err:#}").contains(&path.display().to_string()));
    }
}
