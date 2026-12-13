// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: trimmed unused CLI/minimize/winsysroot/vcrd paths; rewrote payload
// selection to take arch and variant from the selection loop; replaced the `versions` and `regex`
// crates with small parsers; fixed the ATL spectre package IDs; always use the UCRT bundled with
// the SDK; add the separate ARM64 debug CRT packages when debug libs are requested.

use anyhow::{Context as _, Error};
pub(crate) use camino::{Utf8Path as Path, Utf8PathBuf as PathBuf};
use std::{
    collections::BTreeMap,
    fmt::{self, Debug},
    sync::Arc,
};

mod ctx;
mod download;
pub(crate) mod manifest;
mod splat;
mod unpack;
pub(crate) mod util;

pub(crate) use ctx::Ctx;
pub(crate) use splat::SplatConfig;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arch {
    X86 = 0x1,
    X86_64 = 0x2,
    Aarch = 0x4,
    Aarch64 = 0x8,
}

impl std::str::FromStr for Arch {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "x86" => Self::X86,
            "x86_64" => Self::X86_64,
            "aarch" => Self::Aarch,
            "aarch64" => Self::Aarch64,
            o => anyhow::bail!("unknown architecture '{o}'"),
        })
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Arch {
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::X86_64 => "x86_64",
            Self::Aarch => "aarch",
            Self::Aarch64 => "aarch64",
        }
    }

    #[inline]
    pub(crate) fn as_ms_str(&self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::X86_64 => "x64",
            Self::Aarch => "arm",
            Self::Aarch64 => "arm64",
        }
    }

    pub(crate) fn iter(val: u32) -> impl Iterator<Item = Self> {
        [Self::X86, Self::X86_64, Self::Aarch, Self::Aarch64]
            .into_iter()
            .filter(move |arch| *arch as u32 & val != 0)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Variant {
    Desktop = 0x1,
    OneCore = 0x2,
    Store = 0x4,
    /// All of the variants come in a spectre-safe form as well
    Spectre = 0x8,
}

impl fmt::Display for Variant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Variant {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "desktop" => Self::Desktop,
            "onecore" => Self::OneCore,
            "spectre" => Self::Spectre,
            o => anyhow::bail!("unknown variant '{o}'"),
        })
    }
}

impl Variant {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::OneCore => "onecore",
            Self::Store => "store",
            Self::Spectre => "spectre",
        }
    }

    pub(crate) fn iter(val: u32) -> impl Iterator<Item = (Self, &'static str)> {
        [
            (Self::Desktop, "Desktop"),
            (Self::OneCore, "OneCore.Desktop"),
            (Self::Store, "Store"),
        ]
        .into_iter()
        .filter(move |(var, _)| *var as u32 & val != 0)
    }
}

pub(crate) struct WorkItem {
    pub progress: indicatif::ProgressBar,
    pub payload: Payload,
}

#[derive(Clone, Debug)]
pub(crate) struct Cab {
    pub filename: PathBuf,
    pub sha256: util::Sha256,
    pub url: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Payload {
    /// The "suggested" filename for the payload when stored on disk
    pub filename: PathBuf,
    /// The sha-256 checksum of the payload
    pub sha256: util::Sha256,
    /// The url from which to acquire the payload
    pub url: String,
    /// The kind of the payload, which determines how we un/pack it
    pub kind: PayloadKind,
    /// Specific architecture this payload targets
    pub target_arch: Option<Arch>,
    /// Specific variant this payload targets
    pub variant: Option<Variant>,
    /// Sibling CAB payloads from the parent manifest item (MSI payloads only)
    pub cabs: Arc<[Cab]>,
}

impl Payload {
    pub(crate) fn progress_prefix(&self) -> String {
        let arch = self.target_arch.map_or("all", |ta| ta.as_str());
        let variant = self.variant.map_or("none", |v| v.as_str());
        match self.kind {
            PayloadKind::CrtHeaders => "CRT.headers".to_owned(),
            PayloadKind::AtlHeaders => "ATL.headers".to_owned(),
            PayloadKind::CrtLibs if self.filename.as_str().contains(".debug.") => {
                format!("CRT.libs.{arch}.{variant}.debug")
            }
            PayloadKind::CrtLibs => format!("CRT.libs.{arch}.{variant}"),
            PayloadKind::AtlLibs if self.variant == Some(Variant::Spectre) => {
                format!("ATL.libs.{arch}.spectre")
            }
            PayloadKind::AtlLibs => format!("ATL.libs.{arch}"),
            PayloadKind::SdkHeaders => format!("SDK.headers.{arch}.{variant}"),
            PayloadKind::SdkLibs => format!("SDK.libs.{arch}"),
            PayloadKind::SdkStoreLibs => "SDK.libs.store.all".to_owned(),
            PayloadKind::Ucrt => "SDK.ucrt.all".to_owned(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    AtlHeaders,
    AtlLibs,
    CrtHeaders,
    CrtLibs,
    SdkHeaders,
    SdkLibs,
    SdkStoreLibs,
    Ucrt,
}

pub(crate) struct PrunedPackageList {
    pub sdk_version: String,
    pub payloads: Vec<Payload>,
}

fn parse_version(s: &str) -> Option<Vec<u32>> {
    let mut parts = Vec::new();
    for part in s.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

/// Returns the list of packages that are actually needed for cross compilation.
pub(crate) fn prune_pkg_list(
    pkgs: &BTreeMap<String, manifest::ManifestItem>,
    arches: u32,
    variants: u32,
    include_atl: bool,
    include_debug_libs: bool,
    sdk_version: Option<&str>,
    crt_version: Option<&str>,
) -> Result<PrunedPackageList, Error> {
    // We only really need 2 core pieces from the manifest, the CRT (headers + libs)
    // and the Windows SDK
    let mut payloads = Vec::new();

    get_crt(
        pkgs,
        arches,
        variants,
        &mut payloads,
        include_atl,
        include_debug_libs,
        crt_version,
    )?;
    let sdk_version = get_sdk(pkgs, arches, sdk_version, &mut payloads)?;

    Ok(PrunedPackageList {
        sdk_version,
        payloads,
    })
}

fn make_vc_payload(
    payload: &manifest::Payload,
    kind: PayloadKind,
    target_arch: Option<Arch>,
    variant: Option<Variant>,
) -> Payload {
    let filename = if target_arch == Some(Arch::Aarch64) {
        payload.file_name.replace("ARM", "arm").into()
    } else {
        payload.file_name.clone().into()
    };

    Payload {
        filename,
        sha256: payload.sha256.clone(),
        url: payload.url.clone(),
        kind,
        target_arch,
        variant,
        cabs: Arc::from([]),
    }
}

fn get_crt(
    pkgs: &BTreeMap<String, manifest::ManifestItem>,
    arches: u32,
    variants: u32,
    pruned: &mut Vec<Payload>,
    include_atl: bool,
    include_debug_libs: bool,
    crt_version: Option<&str>,
) -> Result<(), Error> {
    let build_tools = pkgs
        .get("Microsoft.VisualStudio.Product.BuildTools")
        .context("unable to find root BuildTools item")?;

    let crt_version = if let Some(user) = crt_version {
        parse_version(user).with_context(|| format!("invalid CRT version '{user}' specified"))?;

        build_tools
            .dependencies
            .get(&format!(
                "Microsoft.VisualStudio.Component.VC.{user}.x86.x64"
            ))
            .with_context(|| format!("CRT version '{user}' does not exist in the manifest"))?;

        user
    } else {
        build_tools
            .dependencies
            .keys()
            .filter_map(|key| {
                let ver = key
                    .strip_prefix("Microsoft.VisualStudio.Component.VC.")?
                    .strip_suffix(".x86.x64")?;
                Some((parse_version(ver)?, ver))
            })
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, ver)| ver)
            .context("unable to find latest CRT version")?
    };

    // The CRT headers are in `Microsoft.VC.<version>.CRT.Headers.base`
    let header_key = format!("Microsoft.VC.{crt_version}.CRT.Headers.base");
    let crt_headers = pkgs
        .get(&header_key)
        .with_context(|| format!("unable to find CRT headers item '{header_key}'"))?;
    pruned.push(make_vc_payload(
        &crt_headers.payloads[0],
        PayloadKind::CrtHeaders,
        None,
        None,
    ));

    // The CRT libs are each in a separate arch + variant specific package.
    // The spectre versions include both the regular and spectre version of every lib.
    let spectre = (variants & Variant::Spectre as u32) != 0;

    // Force include the Store version as well, as it includes libraries
    // often linked by default, eg oldnames.lib
    let variants = variants | Variant::Store as u32;

    for arch in Arch::iter(arches) {
        // arm64 is uppercased in CRT lib package IDs
        let arch_id = if arch == Arch::Aarch64 {
            "ARM64"
        } else {
            arch.as_ms_str()
        };

        for (variant, variant_id) in Variant::iter(variants) {
            // The Store variant doesn't have a spectre version
            let spectre_suffix = if spectre && variant != Variant::Store {
                ".spectre"
            } else {
                ""
            };
            let crt_lib_id =
                format!("Microsoft.VC.{crt_version}.CRT.{arch_id}.{variant_id}{spectre_suffix}");

            match pkgs.get(&format!("{crt_lib_id}.base")) {
                Some(crt_libs) => pruned.push(make_vc_payload(
                    &crt_libs.payloads[0],
                    PayloadKind::CrtLibs,
                    Some(arch),
                    Some(variant),
                )),
                None => tracing::warn!("Unable to locate '{crt_lib_id}.base'"),
            }

            // Some arches (currently ARM64) ship the static debug CRT, such as
            // libcmtd.lib, in a separate package with the same layout
            if include_debug_libs
                && let Some(debug_libs) = pkgs.get(&format!("{crt_lib_id}.debug.base"))
            {
                pruned.push(make_vc_payload(
                    &debug_libs.payloads[0],
                    PayloadKind::CrtLibs,
                    Some(arch),
                    Some(variant),
                ));
            }
        }
    }

    if include_atl {
        get_atl(pkgs, arches, spectre, pruned, crt_version)?;
    }

    Ok(())
}

fn get_atl(
    pkgs: &BTreeMap<String, manifest::ManifestItem>,
    arches: u32,
    spectre: bool,
    pruned: &mut Vec<Payload>,
    crt_version: &str,
) -> Result<(), Error> {
    let header_key = format!("Microsoft.VC.{crt_version}.ATL.Headers.base");
    let atl_headers = pkgs
        .get(&header_key)
        .with_context(|| format!("unable to find ATL headers item '{header_key}'"))?;
    pruned.push(make_vc_payload(
        &atl_headers.payloads[0],
        PayloadKind::AtlHeaders,
        None,
        None,
    ));

    // Unlike the CRT libs, the ATL spectre package IDs use `.Spectre`. Spectre
    // payloads are tagged so splat knows they live under `lib/spectre`.
    let spectre_suffixes: &[(&str, Option<Variant>)] = if spectre {
        &[("", None), (".Spectre", Some(Variant::Spectre))]
    } else {
        &[("", None)]
    };

    for &(suffix, variant) in spectre_suffixes {
        for arch in Arch::iter(arches) {
            let arch_id = arch.as_ms_str().to_ascii_uppercase();
            let atl_lib_id = format!("Microsoft.VC.{crt_version}.ATL.{arch_id}{suffix}.base");

            match pkgs.get(&atl_lib_id) {
                Some(atl_libs) => pruned.push(make_vc_payload(
                    &atl_libs.payloads[0],
                    PayloadKind::AtlLibs,
                    Some(arch),
                    variant,
                )),
                None => tracing::warn!("Unable to locate '{atl_lib_id}'"),
            }
        }
    }

    Ok(())
}

fn get_latest_sdk_version<'keys>(
    keys: impl Iterator<Item = &'keys String>,
) -> Option<(String, String)> {
    keys.filter_map(|key| {
        let rest = key.strip_prefix("Win")?;
        let (major, ver) = rest.split_once("SDK_")?;
        if !major.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // A Win11 SDK still has a 10.* version, so sort by Win major version first
        let sdk_major: u8 = major.parse().ok()?;
        let parsed = parse_version(ver)?;
        Some(((sdk_major, parsed), key.clone(), ver.to_owned()))
    })
    .max_by(|(a, _, _), (b, _, _)| a.cmp(b))
    .map(|(_, full, ver)| (full, ver))
}

#[inline]
fn match_sdk_msi(fname: &str, prefix: &str, arch: Arch) -> bool {
    fname
        .strip_prefix("Installers")
        .and_then(|s| s.strip_prefix('\\').or_else(|| s.strip_prefix('/')))
        .and_then(|s| s.strip_prefix(prefix))
        .and_then(|s| s.strip_suffix("-x86_en-us.msi"))
        .is_some_and(|s| s == arch.as_ms_str())
}

fn extract_cabs(mi: &manifest::ManifestItem) -> Arc<[Cab]> {
    mi.payloads
        .iter()
        .filter(|pay| pay.file_name.ends_with(".cab"))
        .map(|pay| Cab {
            filename: pay
                .file_name
                .strip_prefix("Installers")
                .and_then(|s| s.strip_prefix('/').or_else(|| s.strip_prefix('\\')))
                .unwrap_or(pay.file_name.as_str())
                .into(),
            sha256: pay.sha256.clone(),
            url: pay.url.clone(),
        })
        .collect()
}

fn get_sdk(
    pkgs: &BTreeMap<String, manifest::ManifestItem>,
    arches: u32,
    sdk_version: Option<&str>,
    pruned: &mut Vec<Payload>,
) -> Result<String, Error> {
    let (sdk, sdk_version) = if let Some(sdk_version) = sdk_version {
        parse_version(sdk_version)
            .with_context(|| format!("invalid SDK version '{sdk_version}'"))?;

        let (_, mi) = pkgs
            .iter()
            .find(|(key, _)| key.ends_with(sdk_version))
            .with_context(|| format!("unable to locate SDK '{sdk_version}'"))?;

        (mi, sdk_version.to_owned())
    } else {
        let (full, sdk_version) =
            get_latest_sdk_version(pkgs.keys()).context("unable to find latest WinSDK version")?;

        let sdk = pkgs
            .get(&full)
            .with_context(|| format!("unable to locate SDK {sdk_version}"))?;

        (sdk, sdk_version)
    };

    let sdk_cabs = extract_cabs(sdk);
    let mut push_msi = |p: &manifest::Payload,
                        filename: String,
                        kind: PayloadKind,
                        target_arch: Option<Arch>,
                        variant: Option<Variant>,
                        cabs: &Arc<[Cab]>| {
        pruned.push(Payload {
            filename: filename.into(),
            sha256: p.sha256.clone(),
            url: p.url.clone(),
            kind,
            target_arch,
            variant,
            cabs: Arc::clone(cabs),
        });
    };

    // There are multiple SDK Desktop Headers, one per architecture. However,
    // all of the non-x86 ones include either 0 or few files, with x86 containing
    // the vast majority of the actual needed headers. Additional required headers
    // live in the Store Apps Headers and OnecoreUap packages.
    let fixed_headers = [
        (
            "Windows SDK Desktop Headers x86-x86_en-us.msi",
            "headers",
            None,
            true,
        ),
        (
            "Windows SDK OnecoreUap Headers x86-x86_en-us.msi",
            "uap_headers",
            None,
            false,
        ),
        (
            "Windows SDK for Windows Store Apps Headers-x86_en-us.msi",
            "store_headers",
            Some(Variant::Store),
            true,
        ),
        (
            "Windows SDK for Windows Store Apps Headers OnecoreUap-x86_en-us.msi",
            "store_headers_onecoreuap",
            Some(Variant::Store),
            false,
        ),
    ];

    for (suffix, name, variant, required) in fixed_headers {
        match sdk
            .payloads
            .iter()
            .find(|payload| payload.file_name.ends_with(suffix))
        {
            Some(p) => push_msi(
                p,
                format!("{}_{name}.msi", sdk.id),
                PayloadKind::SdkHeaders,
                None,
                variant,
                &sdk_cabs,
            ),
            None if required => anyhow::bail!("unable to find {suffix} for {}", sdk.id),
            None => {}
        }
    }

    for arch in Arch::iter(arches) {
        if arch == Arch::X86 {
            continue;
        }

        let header_payload = sdk
            .payloads
            .iter()
            .find(|payload| match_sdk_msi(&payload.file_name, "Windows SDK Desktop Headers ", arch))
            .with_context(|| format!("unable to find {arch} headers for {}", sdk.id))?;
        push_msi(
            header_payload,
            format!("{}_{}_headers.msi", sdk.id, arch.as_ms_str()),
            PayloadKind::SdkHeaders,
            Some(arch),
            None,
            &sdk_cabs,
        );

        if let Some(uap_payload) = sdk.payloads.iter().find(|payload| {
            match_sdk_msi(&payload.file_name, "Windows SDK OnecoreUap Headers ", arch)
        }) {
            push_msi(
                uap_payload,
                format!("{}_{}_uap_headers.msi", sdk.id, arch.as_ms_str()),
                PayloadKind::SdkHeaders,
                Some(arch),
                None,
                &sdk_cabs,
            );
        }
    }

    // Each target architecture has its own separate lib installer, plus the
    // Windows Store Apps Libs package which has libraries such as kernel32.
    for arch in Arch::iter(arches) {
        let lib = sdk
            .payloads
            .iter()
            .find(|payload| match_sdk_msi(&payload.file_name, "Windows SDK Desktop Libs ", arch))
            .with_context(|| format!("unable to find SDK libs for '{arch}'"))?;
        push_msi(
            lib,
            format!("{}_libs_{arch}.msi", sdk.id),
            PayloadKind::SdkLibs,
            Some(arch),
            None,
            &sdk_cabs,
        );
    }

    let store_libs_suffix = "Windows SDK for Windows Store Apps Libs-x86_en-us.msi";
    let lib_payload = sdk
        .payloads
        .iter()
        .find(|payload| payload.file_name.ends_with(store_libs_suffix))
        .with_context(|| format!("unable to find {store_libs_suffix} for {}", sdk.id))?;
    push_msi(
        lib_payload,
        format!("{}_store_libs.msi", sdk.id),
        PayloadKind::SdkStoreLibs,
        None,
        None,
        &sdk_cabs,
    );

    // Take the Universal CRT bundled with the selected SDK, as Visual Studio does.
    // The standalone `Microsoft.Windows.UniversalCRT.HeadersLibsSources.Msi`
    // package is an old UCRT kept for the v140 and Windows XP toolsets.
    let msi = sdk
        .payloads
        .iter()
        .find(|payload| {
            payload
                .file_name
                .strip_prefix("Installers")
                .is_some_and(|name| {
                    name.trim_start_matches(['\\', '/'])
                        == "Universal CRT Headers Libraries and Sources-x86_en-us.msi"
                })
        })
        .with_context(|| format!("unable to find Universal CRT MSI in {}", sdk.id))?;

    push_msi(
        msi,
        "ucrt.msi".to_owned(),
        PayloadKind::Ucrt,
        None,
        None,
        &sdk_cabs,
    );

    Ok(sdk_version)
}

#[cfg(unix)]
#[inline]
fn symlink(original: &str, link: &Path) -> Result<(), Error> {
    fs_err::os::unix::fs::symlink(original, link)
        .with_context(|| format!("unable to symlink from {link} to {original}"))
}

#[cfg(windows)]
#[inline]
fn symlink(_original: &str, _link: &Path) -> Result<(), Error> {
    Ok(())
}

#[inline]
fn symlink_on_windows_too(original: &str, link: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        symlink(original, link)
    }

    #[cfg(windows)]
    {
        let full_path = link.parent().unwrap().join(original);
        if full_path.is_dir() {
            fs_err::os::windows::fs::symlink_dir(original, link)
                .with_context(|| format!("unable to symlink from {link} to {original}"))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        Arch, PayloadKind, Variant, get_atl, get_crt, get_latest_sdk_version as glsv, manifest,
        match_sdk_msi, parse_version,
    };
    use std::collections::BTreeMap;

    /// Builds a package map with one VSIX payload per package ID.
    fn vsix_pkgs(ids: &[&str]) -> BTreeMap<String, manifest::ManifestItem> {
        ids.iter()
            .map(|&id| {
                let item = serde_json::from_value(serde_json::json!({
                    "id": id,
                    "type": "Vsix",
                    "payloads": [{
                        "fileName": format!("{id}.vsix"),
                        "sha256": "00".repeat(32),
                        "url": "https://example.invalid",
                    }],
                }))
                .unwrap();
                (id.to_owned(), item)
            })
            .collect()
    }

    /// ARM64 ships its static debug CRT (libcmtd.lib etc.) in a separate
    /// `.debug.base` package, which is only wanted with debug libs.
    #[test]
    fn crt_debug_packages_follow_include_debug_libs() {
        let mut pkgs = vsix_pkgs(&[
            "Microsoft.VC.14.44.CRT.Headers.base",
            "Microsoft.VC.14.44.CRT.x64.Desktop.base",
            "Microsoft.VC.14.44.CRT.ARM64.Desktop.base",
            "Microsoft.VC.14.44.CRT.ARM64.Desktop.debug.base",
        ]);
        pkgs.insert(
            "Microsoft.VisualStudio.Product.BuildTools".to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": "Microsoft.VisualStudio.Product.BuildTools",
                "type": "Product",
                "dependencies": { "Microsoft.VisualStudio.Component.VC.14.44.x86.x64": {} },
            }))
            .unwrap(),
        );

        let crt_libs = |include_debug_libs| {
            let mut pruned = Vec::new();
            get_crt(
                &pkgs,
                Arch::X86_64 as u32 | Arch::Aarch64 as u32,
                Variant::Desktop as u32,
                &mut pruned,
                false,
                include_debug_libs,
                None,
            )
            .unwrap();
            pruned
                .into_iter()
                .filter(|p| p.kind == PayloadKind::CrtLibs)
                .map(|p| (p.filename.to_string(), p.target_arch, p.variant))
                .collect::<Vec<_>>()
        };

        let desktop = Some(Variant::Desktop);
        let base = vec![
            (
                "Microsoft.VC.14.44.CRT.x64.Desktop.base.vsix".to_owned(),
                Some(Arch::X86_64),
                desktop,
            ),
            (
                "Microsoft.VC.14.44.CRT.arm64.Desktop.base.vsix".to_owned(),
                Some(Arch::Aarch64),
                desktop,
            ),
        ];
        assert_eq!(crt_libs(false), base);

        let mut with_debug = base;
        with_debug.push((
            "Microsoft.VC.14.44.CRT.arm64.Desktop.debug.base.vsix".to_owned(),
            Some(Arch::Aarch64),
            desktop,
        ));
        assert_eq!(crt_libs(true), with_debug);
    }

    /// ATL spectre packages are named `.Spectre`, unlike the CRT's `.spectre`,
    /// and must be selected alongside the regular ATL libs.
    #[test]
    fn atl_spectre_libs_are_selected_and_tagged() {
        let pkgs = vsix_pkgs(&[
            "Microsoft.VC.14.52.ATL.Headers.base",
            "Microsoft.VC.14.52.ATL.X64.base",
            "Microsoft.VC.14.52.ATL.X64.Spectre.base",
        ]);

        let mut pruned = Vec::new();
        get_atl(&pkgs, Arch::X86_64 as u32, true, &mut pruned, "14.52").unwrap();

        let libs: Vec<_> = pruned
            .iter()
            .filter(|p| p.kind == PayloadKind::AtlLibs)
            .map(|p| (p.filename.as_str(), p.variant))
            .collect();
        assert_eq!(
            libs,
            vec![
                ("Microsoft.VC.14.52.ATL.X64.base.vsix", None),
                (
                    "Microsoft.VC.14.52.ATL.X64.Spectre.base.vsix",
                    Some(Variant::Spectre)
                ),
            ]
        );
    }

    #[test]
    fn sdk_versions() {
        let just_10 = [
            "Win10SDK_10.0.1629".to_owned(),
            "Win10SDK_10.0.17763".to_owned(),
            "Win10SDK_10.0.17134".to_owned(),
        ];

        let (full, vers) = glsv(just_10.iter()).unwrap();

        assert_eq!(just_10[1], full);
        assert_eq!("10.0.17763", vers);

        let just_11 = [
            "Win11SDK_10.0.22001".to_owned(),
            "Win11SDK_10.0.22000".to_owned(),
        ];

        assert_eq!(just_11[0], glsv(just_11.iter()).unwrap().0);

        assert_eq!(
            just_11[0],
            glsv(just_11.iter().chain(just_10.iter())).unwrap().0
        );
    }

    #[test]
    fn parse_version_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_version("14.40.17.10"), Some(vec![14, 40, 17, 10]));
        assert!(parse_version("14.40.17.10") > parse_version("14.40.17.9"));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("14..0"), None);
        assert_eq!(parse_version("14.40.abc"), None);
    }

    #[test]
    fn match_sdk_msi_handles_separators_and_short_names() {
        assert!(match_sdk_msi(
            r"Installers\Windows SDK Desktop Libs x64-x86_en-us.msi",
            "Windows SDK Desktop Libs ",
            Arch::X86_64
        ));
        assert!(match_sdk_msi(
            "Installers/Windows SDK OnecoreUap Headers arm64-x86_en-us.msi",
            "Windows SDK OnecoreUap Headers ",
            Arch::Aarch64
        ));
        assert!(!match_sdk_msi(
            "Installers",
            "Windows SDK Desktop Libs ",
            Arch::X86
        ));
        assert!(!match_sdk_msi(
            "Installers/Windows SDK Desktop Libs x86-x86_en-us.msi",
            "Windows SDK Desktop Libs ",
            Arch::X86_64
        ));
    }
}
