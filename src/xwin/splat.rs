// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: removed the copy/map/winsysroot/MS-arch-notation options; versioned
// and title-case SDK links are created once in `finalize_sdk_links`; include scanning no longer
// uses `regex`; added `DirectML.lib`, `PathCch.lib` and `Ip2string.h` casing aliases.

use super::{
    Arch, Ctx, Error, Path, PathBuf, PayloadKind, Variant, WorkItem, symlink,
    symlink_on_windows_too, unpack::FileTree, util,
};
use anyhow::Context as _;
use fs_err as fs;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};

/// While most of the CRT libs are lowercase, the runtime-library selection
/// flags (`/MT`, `/MTd`, `/MD`, `/MDd`) make the compiler emit `/DEFAULTLIB`
/// directives in SCREAMING case, so on a case-sensitive filesystem the linker
/// asks for e.g. `LIBCMT.lib` rather than `libcmt.lib`. We add a symlink for
/// the few CRT libs this applies to.
///
/// The debug variants (`libcmtd`/`msvcrtd`, selected by `/MTd`/`/MDd` and only
/// splatted with `--xwin-include-debug-libs`) need the exact same alias as their
/// release twins — see <https://github.com/Jake-Shadle/xwin/issues/166>.
fn angry_crt_alias(fname: &str) -> Option<&'static str> {
    match fname.strip_suffix(".lib") {
        Some("libcmt") => Some("LIBCMT.lib"),
        Some("libcmtd") => Some("LIBCMTD.lib"),
        Some("msvcrt") => Some("MSVCRT.lib"),
        Some("msvcrtd") => Some("MSVCRTD.lib"),
        Some("oldnames") => Some("OLDNAMES.lib"),
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct SplatConfig {
    pub include_debug_libs: bool,
    pub include_debug_symbols: bool,
    pub enable_symlinks: bool,
    pub output: PathBuf,
}

/// Tracks splatted SDK headers keyed by lowercased include-relative path so we
/// can detect duplicates and create case-folding symlinks across Desktop and Store.
pub(crate) struct SdkHeaders {
    pub(crate) inner: BTreeMap<String, PathBuf>,
    pub(crate) root: PathBuf,
}

impl SdkHeaders {
    fn new(root: PathBuf) -> Self {
        Self {
            inner: BTreeMap::new(),
            root,
        }
    }

    #[inline]
    fn get_relative_path<'path>(&self, path: &'path Path) -> anyhow::Result<&'path Path> {
        let mut rel = path.strip_prefix(&self.root)?;

        // Skip the first directory, which directly follows the "include", as it
        // is the one that includes are actually relative to
        if let Some(first) = rel.iter().next() {
            rel = rel.strip_prefix(first)?;
        }

        Ok(rel)
    }
}

pub(crate) struct SplatRoots {
    pub root: PathBuf,
    pub crt: PathBuf,
    pub sdk: PathBuf,
    src: PathBuf,
}

pub(crate) fn prep_splat(work_dir: &Path, root: &Path) -> Result<SplatRoots, Error> {
    // Ensure we create the path first, you can't canonicalize a non-existent path
    if !root.exists() {
        fs::create_dir_all(root)
            .with_context(|| format!("unable to create splat directory {root}"))?;
    }

    let root = util::canonicalize(root)?;
    let crt_root = root.join("crt");
    let sdk_root = root.join("sdk");

    if crt_root.exists() {
        fs::remove_dir_all(&crt_root)
            .with_context(|| format!("unable to delete existing CRT directory {crt_root}"))?;
    }

    if sdk_root.exists() {
        fs::remove_dir_all(&sdk_root)
            .with_context(|| format!("unable to delete existing SDK directory {sdk_root}"))?;
    }

    fs::create_dir_all(&crt_root)
        .with_context(|| format!("unable to create CRT directory {crt_root}"))?;
    fs::create_dir_all(&sdk_root)
        .with_context(|| format!("unable to create SDK directory {sdk_root}"))?;

    let src_root = work_dir.join("unpack");

    Ok(SplatRoots {
        root,
        crt: crt_root,
        sdk: sdk_root,
        src: src_root,
    })
}

pub(crate) fn splat(
    config: &SplatConfig,
    roots: &SplatRoots,
    item: &WorkItem,
    tree: &FileTree,
    arches: u32,
    variants: u32,
) -> Result<Option<SdkHeaders>, Error> {
    struct Mapping<'ft> {
        src: PathBuf,
        target: PathBuf,
        tree: &'ft FileTree,
        kind: PayloadKind,
        variant: Option<Variant>,
    }

    let mut src = roots.src.join(&item.payload.filename);

    let get_tree = |src_path: &Path| -> Result<&FileTree, Error> {
        let src_path = src_path
            .strip_prefix(&roots.src)
            .context("incorrect src root")?;
        let src_path = src_path
            .strip_prefix(&item.payload.filename)
            .context("incorrect src subdir")?;

        tree.subtree(src_path)
            .with_context(|| format!("missing expected subtree '{src_path}'"))
    };

    let push_arch = |src: &mut PathBuf, target: &mut PathBuf, arch: Arch| {
        src.push(arch.as_ms_str());
        target.push(arch.as_str());
    };

    let variant = item.payload.variant;
    let kind = item.payload.kind;

    let mappings = match kind {
        PayloadKind::CrtHeaders | PayloadKind::AtlHeaders => {
            src.push("include");
            let tree = get_tree(&src)?;

            vec![Mapping {
                src,
                target: roots.crt.join("include"),
                tree,
                kind,
                variant,
            }]
        }
        PayloadKind::AtlLibs => {
            src.push("lib");
            let mut target = roots.crt.join("lib");

            // The regular and spectre ATL libs are separate packages
            if variant == Some(Variant::Spectre) {
                src.push("spectre");
                target.push("spectre");
            }

            push_arch(
                &mut src,
                &mut target,
                item.payload
                    .target_arch
                    .context("ATL libs didn't specify an architecture")?,
            );

            let tree = get_tree(&src)?;

            vec![Mapping {
                src,
                target,
                tree,
                kind,
                variant,
            }]
        }
        PayloadKind::CrtLibs => {
            src.push("lib");
            let mut target = roots.crt.join("lib");

            let spectre = (variants & Variant::Spectre as u32) != 0;

            match item
                .payload
                .variant
                .context("CRT libs didn't specify a variant")?
            {
                Variant::Desktop => {
                    if spectre {
                        src.push("spectre");
                        target.push("spectre");
                    }
                }
                Variant::OneCore => {
                    if spectre {
                        src.push("spectre");
                        target.push("spectre");
                    }

                    src.push("onecore");
                    target.push("onecore");
                }
                Variant::Store => {}
                Variant::Spectre => unreachable!(),
            }

            push_arch(
                &mut src,
                &mut target,
                item.payload
                    .target_arch
                    .context("CRT libs didn't specify an architecture")?,
            );

            let tree = get_tree(&src)?;

            vec![Mapping {
                src,
                target,
                tree,
                kind,
                variant,
            }]
        }
        PayloadKind::SdkHeaders => {
            src.push("include");
            let tree = get_tree(&src)?;

            vec![Mapping {
                src,
                target: roots.sdk.join("include"),
                tree,
                kind,
                variant,
            }]
        }
        PayloadKind::SdkLibs => {
            src.push("lib/um");

            let mut target = roots.sdk.join("lib/um");

            push_arch(
                &mut src,
                &mut target,
                item.payload
                    .target_arch
                    .context("SDK libs didn't specify an architecture")?,
            );

            let tree = get_tree(&src)?;

            vec![Mapping {
                src,
                target,
                tree,
                kind,
                variant,
            }]
        }
        PayloadKind::SdkStoreLibs => {
            src.push("lib/um");

            let target = roots.sdk.join("lib/um");

            Arch::iter(arches)
                .map(|arch| -> Result<Mapping<'_>, Error> {
                    let mut src = src.clone();
                    let mut target = target.clone();

                    push_arch(&mut src, &mut target, arch);

                    let tree = get_tree(&src)?;

                    Ok(Mapping {
                        src,
                        target,
                        tree,
                        kind,
                        variant,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        PayloadKind::Ucrt => {
            let inc_src = src.join("include/ucrt");
            let tree = get_tree(&inc_src)?;

            let mut mappings = vec![Mapping {
                src: inc_src,
                target: roots.sdk.join("include/ucrt"),
                tree,
                kind,
                variant,
            }];

            src.push("lib/ucrt");

            let target = roots.sdk.join("lib/ucrt");

            for arch in Arch::iter(arches) {
                let mut src = src.clone();
                let mut target = target.clone();

                push_arch(&mut src, &mut target, arch);

                let tree = get_tree(&src)?;

                mappings.push(Mapping {
                    src,
                    target,
                    tree,
                    kind,
                    variant,
                });
            }

            mappings
        }
    };

    item.progress.reset();
    item.progress
        .set_length(mappings.iter().map(|map| map.tree.stats().1).sum());
    item.progress.set_message("📦 splatting");

    struct Dir<'ft> {
        src: PathBuf,
        tar: PathBuf,
        tree: &'ft FileTree,
    }

    let include_debug_libs = config.include_debug_libs;
    let include_debug_symbols = config.include_debug_symbols;
    let filter_store = variants & Variant::Store as u32 == 0;

    let headers = mappings
        .into_par_iter()
        .map(|mapping| -> Result<Option<SdkHeaders>, Error> {
            let mut sdk_headers = (mapping.kind == PayloadKind::SdkHeaders)
                .then(|| SdkHeaders::new(mapping.target.clone()));

            let mut dir_stack = vec![Dir {
                src: mapping.src,
                tar: mapping.target,
                tree: mapping.tree,
            }];

            while let Some(Dir { src, mut tar, tree }) = dir_stack.pop() {
                fs::create_dir_all(&tar).with_context(|| format!("unable to create {tar}"))?;

                for (fname, size) in &tree.files {
                    // Even if we don't splat 100% of the source files, we still
                    // want to show that we processed them all
                    item.progress.inc(*size);

                    if !include_debug_symbols && fname.extension() == Some("pdb") {
                        tracing::debug!("skipping {fname}");
                        continue;
                    }

                    let fname_str = fname.as_str();
                    if !include_debug_libs
                        && (mapping.kind == PayloadKind::CrtLibs
                            || mapping.kind == PayloadKind::Ucrt)
                        && let Some(stripped) = fname_str.strip_suffix(".lib")
                        && (stripped.ends_with('d')
                            || stripped.ends_with("d_netcore")
                            || stripped
                                .strip_suffix(|c: char| c.is_ascii_digit())
                                .is_some_and(|fname| fname.ends_with('d')))
                    {
                        tracing::debug!("skipping {fname}");
                        continue;
                    }

                    tar.push(fname);

                    let src_path = src.join(fname);

                    fs::rename(&src_path, &tar)
                        .with_context(|| format!("failed to move {src_path} to {tar}"))?;

                    let kind = mapping.kind;

                    let mut add_symlinks = || -> Result<(), Error> {
                        match kind {
                            PayloadKind::CrtHeaders
                            | PayloadKind::AtlHeaders
                            | PayloadKind::Ucrt
                            | PayloadKind::AtlLibs => {}

                            PayloadKind::SdkHeaders => {
                                if let Some(sdk_headers) = &mut sdk_headers {
                                    let rel_target_path = sdk_headers.get_relative_path(&tar)?;
                                    let rel_lower = rel_target_path.as_str().to_ascii_lowercase();

                                    if sdk_headers.inner.insert(rel_lower, tar.clone()).is_some() {
                                        anyhow::bail!(
                                            "found duplicate relative path '{rel_target_path}'"
                                        );
                                    }

                                    if let Some(additional_name) = match fname_str {
                                        // https://github.com/zeromq/libzmq/blob/3070a4b2461ec64129062907d915ed665d2ac126/src/precompiled.hpp#L73
                                        "mstcpip.h" => Some("Mstcpip.h"),
                                        // https://github.com/ponylang/ponyc/blob/8d41d6650b48b9733cd675df199588e6fccc6346/src/common/platform.h#L191
                                        "basetsd.h" => Some("BaseTsd.h"),
                                        // https://github.com/Jake-Shadle/xwin/issues/153
                                        "ip2string.h" => Some("Ip2string.h"),
                                        _ => None,
                                    } {
                                        tar.pop();
                                        tar.push(additional_name);

                                        symlink(fname_str, &tar)?;
                                    }
                                }
                            }
                            PayloadKind::CrtLibs => {
                                if let Some(angry_lib) = angry_crt_alias(fname_str) {
                                    tar.pop();
                                    tar.push(angry_lib);

                                    symlink(fname_str, &tar)?;
                                }
                            }
                            PayloadKind::SdkLibs | PayloadKind::SdkStoreLibs => {
                                // The SDK libraries are inconsistent in casing (including
                                // uppercase .Lib extensions), so add lowercase symlinks
                                if fname_str.contains(|c: char| c.is_ascii_uppercase()) {
                                    tar.pop();
                                    tar.push(fname_str.to_ascii_lowercase());

                                    symlink(fname_str, &tar)?;
                                }

                                // https://github.com/time-rs/time/blob/v0.3.2/src/utc_offset.rs#L454
                                // https://github.com/webrtc-rs/util/blob/main/src/ifaces/ffi/windows/mod.rs#L33
                                if let Some(additional_name) = match fname_str {
                                    "kernel32.Lib" => Some("Kernel32.lib"),
                                    "iphlpapi.lib" => Some("Iphlpapi.lib"),
                                    // Linked by onnxruntime, eg via the `ort` crate:
                                    // https://github.com/Jake-Shadle/xwin/issues/145
                                    "directml.lib" => Some("DirectML.lib"),
                                    "pathcch.lib" => Some("PathCch.lib"),
                                    _ => None,
                                } {
                                    tar.pop();
                                    tar.push(additional_name);

                                    symlink(fname_str, &tar)?;
                                }

                                // Support SCREAMING case for library names:
                                // https://github.com/microsoft/windows-rs/blob/a27a74784ccf304ab362bf2416f5f44e98e5eecd/src/bindings.rs#L3772
                                if tar.extension() == Some("lib") {
                                    tar.pop();
                                    tar.push(fname_str.to_ascii_uppercase());
                                    tar.set_extension("lib");

                                    symlink(fname_str, &tar)?;
                                }
                            }
                        }

                        Ok(())
                    };

                    if config.enable_symlinks {
                        add_symlinks()?;
                    }

                    tar.pop();
                }

                // Due to some libs from the CRT Store libs variant being needed
                // by the regular Desktop variant, if we are not actually
                // targeting the Store we can avoid adding the additional
                // uwp and store subdirectories
                if mapping.variant == Some(Variant::Store)
                    && filter_store
                    && mapping.kind == PayloadKind::CrtLibs
                {
                    tracing::debug!("skipping CRT subdirs");

                    item.progress
                        .inc(tree.dirs.iter().map(|(_, ft)| ft.stats().1).sum());
                    continue;
                }

                for (dir, dtree) in &tree.dirs {
                    dir_stack.push(Dir {
                        src: src.join(dir),
                        tar: tar.join(dir),
                        tree: dtree,
                    });
                }
            }

            Ok(sdk_headers)
        })
        .collect::<Result<Vec<_>, _>>()?;

    item.progress.finish_with_message("📦 splatted");

    Ok(headers.into_iter().flatten().next())
}

/// Creates top-level versioned and title-case symlinks under `sdk/lib` and `sdk/include`
/// once all payloads have been splatted.
pub(crate) fn finalize_sdk_links(
    roots: &SplatRoots,
    sdk_version: &str,
    enable_symlinks: bool,
) -> Result<(), Error> {
    for (dir, title_case) in [("lib", "Lib"), ("include", "Include")] {
        let base = roots.sdk.join(dir);
        if !base.exists() {
            continue;
        }

        // Symlink sdk/{dir}/{sdk_version} -> sdk/{dir}, regardless of filesystem case sensitivity.
        let versioned = base.join(sdk_version);
        if !versioned.exists() {
            symlink_on_windows_too(".", &versioned)?;
        }

        // https://github.com/llvm/llvm-project/blob/release/14.x/clang/lib/Driver/ToolChains/MSVC.cpp#L1102
        // https://github.com/llvm/llvm-project/blob/release/14.x/clang/lib/Driver/ToolChains/MSVC.cpp#L1340-L1346
        if enable_symlinks {
            let titled = roots.sdk.join(title_case);
            if !titled.exists() {
                symlink(dir, &titled)?;
            }
        }
    }

    Ok(())
}

/// Scans C/C++ source bytes for `#include "..."` and `#include <...>` paths.
fn extract_includes(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    const NEEDLE: &[u8] = b"#include";
    std::iter::from_fn(move || {
        loop {
            let pos = bytes.iter().position(|&b| b == b'#')?;
            bytes = &bytes[pos..];
            let Some(rest) = bytes.strip_prefix(NEEDLE) else {
                bytes = &bytes[1..];
                continue;
            };
            bytes = rest;

            let ws_len = bytes.iter().take_while(|b| b.is_ascii_whitespace()).count();
            if ws_len == 0 {
                continue;
            }
            bytes = &bytes[ws_len..];

            let &delim = bytes.first()?;
            if delim != b'"' && delim != b'<' {
                continue;
            }
            bytes = &bytes[1..];

            let path_len = bytes
                .iter()
                .take_while(|&&b| !matches!(b, b'"' | b'>' | b'\n' | b'\r'))
                .count();
            if path_len == 0 {
                continue;
            }

            let path = &bytes[..path_len];
            bytes = &bytes[path_len..];
            return Some(path);
        }
    })
}

fn scan_includes(
    path: &Path,
    label: &str,
    is_sdk: bool,
    includes: &mut HashMap<PathBuf, bool>,
) -> Result<(), Error> {
    let contents = fs::read(path).with_context(|| format!("unable to read {label}{path}"))?;

    for raw in extract_includes(&contents) {
        let rel_path = std::str::from_utf8(raw)
            .with_context(|| format!("{path} contained an include with non-utf8 characters"))?;

        if !includes.contains_key(Path::new(rel_path)) {
            includes.insert(PathBuf::from(rel_path), is_sdk);
        }
    }

    Ok(())
}

pub(crate) fn finalize_splat(
    ctx: &Ctx,
    roots: &SplatRoots,
    sdk_headers: Vec<SdkHeaders>,
    crt_headers: Option<FileTree>,
    atl_headers: Option<FileTree>,
) -> Result<(), Error> {
    let mut files: HashMap<&str, &PathBuf> = HashMap::new();

    for hdrs in &sdk_headers {
        for (rel_lower, path) in &hdrs.inner {
            if let Some(existing) = files.get(rel_lower.as_str()) {
                anyhow::ensure!(
                    fs::read(existing)? == fs::read(path)?,
                    "2 files with same relative path were not equal: '{existing}' != '{path}'"
                );
                tracing::debug!("skipped {path}, a matching path already exists");
            } else {
                files.insert(rel_lower.as_str(), path);
            }
        }
    }

    let mut includes: HashMap<PathBuf, bool> = HashMap::new();

    // Many headers won't necessarily be referenced internally by an all
    // lower case filename, even when that is common from outside the sdk
    // for basically all files (eg windows.h, psapi.h etc)
    for (&rel_lower, &disk_path) in &files {
        // Ignore the 2 opengl includes, since they are the one exception
        // where all subdirectories are lowercased
        if rel_lower.starts_with("gl/") {
            continue;
        }

        if disk_path
            .file_name()
            .is_some_and(|name| name.contains(|c: char| c.is_ascii_uppercase()))
        {
            includes.insert(PathBuf::from(rel_lower), true);
        }
    }

    let pb = indicatif::ProgressBar::with_draw_target(Some(files.len() as u64), ctx.draw_target())
        .with_style(
            indicatif::ProgressStyle::default_bar()
                .template(
                    "{spinner:.green} {prefix:.bold} [{elapsed}] {wide_bar:.green} {pos}/{len}",
                )?
                .progress_chars("█▇▆▅▄▃▂▁  "),
        );

    pb.set_prefix("symlinks");
    pb.set_message("🔍 SDK includes");

    // Scan all of the files in the include directory for includes so that
    // we can add symlinks to make the SDK headers internally consistent
    for &path in files.values() {
        scan_includes(path, "", true, &mut includes)?;
        pb.inc(1);
    }

    let crt_include_root = roots.crt.join("include");
    for (tree, msg, label) in [
        (&crt_headers, "🔍 CRT includes", "CRT "),
        (&atl_headers, "🔍 ATL includes", "ATL "),
    ] {
        if let Some(sub) = tree.as_ref().and_then(|t| t.subtree(Path::new("include"))) {
            pb.set_message(msg);
            for (rel, _) in &sub.files {
                scan_includes(&crt_include_root.join(rel), label, false, &mut includes)?;
                pb.inc(1);
            }
        }
    }

    pb.finish();

    for (include, is_sdk) in includes {
        let lower = include.as_str().to_ascii_lowercase();

        match files.get(lower.as_str()) {
            Some(disk_file) => match (disk_file.file_name(), include.file_name()) {
                (Some(disk_name), Some(include_name)) if disk_name != include_name => {
                    let mut link = (*disk_file).clone();
                    link.pop();
                    link.push(include_name);
                    symlink(disk_name, &link)?;
                }
                _ => {}
            },
            None => {
                if is_sdk {
                    tracing::debug!("SDK include for '{include}' was not found in the SDK headers");
                }
            }
        }
    }

    // There is a um/gl directory, but of course there is an include for GL/
    symlink("gl", &roots.sdk.join("include/um/GL"))?;

    Ok(())
}

#[cfg(test)]
mod test {
    use super::{angry_crt_alias, extract_includes};

    /// The CRT runtime-selection flags emit SCREAMING `/DEFAULTLIB` directives;
    /// the debug variants (`/MTd`, `/MDd`) must get the same alias as their
    /// release twins. Regression test for #166.
    #[test]
    fn crt_debug_libs_get_screaming_alias() {
        assert_eq!(angry_crt_alias("libcmt.lib"), Some("LIBCMT.lib"));
        assert_eq!(angry_crt_alias("libcmtd.lib"), Some("LIBCMTD.lib"));
        assert_eq!(angry_crt_alias("msvcrt.lib"), Some("MSVCRT.lib"));
        assert_eq!(angry_crt_alias("msvcrtd.lib"), Some("MSVCRTD.lib"));
        assert_eq!(angry_crt_alias("oldnames.lib"), Some("OLDNAMES.lib"));
        assert_eq!(angry_crt_alias("vcruntime.lib"), None);
    }

    #[test]
    fn extract_includes_parses_quotes_and_angle_brackets() {
        let src = br#"
#include <Windows.h>
#include   "WinBase.h"
#include_next <stdlib.h>
#include MACRO_ONLY
#include ""
// #include <gl/GL.h>
#include #include "nested/Path.h"
"#;
        let found: Vec<&str> = extract_includes(src)
            .map(|b| std::str::from_utf8(b).unwrap())
            .collect();
        assert_eq!(
            found,
            vec!["Windows.h", "WinBase.h", "gl/GL.h", "nested/Path.h"]
        );
    }

    #[test]
    fn finalize_sdk_links_and_splat_create_expected_layout() {
        use super::{SplatConfig, finalize_sdk_links, finalize_splat, prep_splat, splat};
        use crate::xwin::{Arch, Ctx, PathBuf, Payload, PayloadKind, WorkItem, util::Sha256};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let work_dir = PathBuf::from_path_buf(temp.path().join("work")).unwrap();
        let out_dir = PathBuf::from_path_buf(temp.path().join("out")).unwrap();
        let ctx = Ctx::with_hidden_progress(work_dir.clone(), ureq::Agent::new_with_defaults(), 0)
            .unwrap();

        let unpack_dir = work_dir.join("unpack/sdk_headers.msi/include/um");
        fs_err::create_dir_all(&unpack_dir).unwrap();
        fs_err::write(unpack_dir.join("Windows.h"), b"#include <WinBase.h>\n").unwrap();
        fs_err::write(unpack_dir.join("WinBase.h"), b"// winbase\n").unwrap();
        let gl_dir = unpack_dir.join("gl");
        fs_err::create_dir_all(&gl_dir).unwrap();
        fs_err::write(gl_dir.join("GL.h"), b"// gl\n").unwrap();

        let mut tree = super::FileTree {
            files: Vec::new(),
            dirs: Vec::new(),
        };
        let um_tree = super::FileTree {
            files: vec![
                (PathBuf::from("Windows.h"), 21),
                (PathBuf::from("WinBase.h"), 11),
            ],
            dirs: vec![(
                PathBuf::from("gl"),
                super::FileTree {
                    files: vec![(PathBuf::from("GL.h"), 6)],
                    dirs: Vec::new(),
                },
            )],
        };
        tree.dirs.push((
            PathBuf::from("include"),
            super::FileTree {
                files: Vec::new(),
                dirs: vec![(PathBuf::from("um"), um_tree)],
            },
        ));

        let roots = prep_splat(&work_dir, &out_dir).unwrap();
        let config = SplatConfig {
            include_debug_libs: false,
            include_debug_symbols: false,
            enable_symlinks: true,
            output: out_dir,
        };
        let item = WorkItem {
            progress: indicatif::ProgressBar::hidden(),
            payload: Payload {
                filename: PathBuf::from("sdk_headers.msi"),
                sha256: Sha256([0; 32]),
                url: String::new(),
                kind: PayloadKind::SdkHeaders,
                target_arch: None,
                variant: None,
                cabs: Arc::from([]),
            },
        };

        let sdk_headers = splat(&config, &roots, &item, &tree, Arch::X86_64 as u32, 0)
            .unwrap()
            .expect("SdkHeaders payload should return SdkHeaders");
        assert!(sdk_headers.inner.contains_key("windows.h"));
        assert!(sdk_headers.inner.contains_key("winbase.h"));

        finalize_sdk_links(&roots, "10.0.22621", false).unwrap();
        assert!(roots.sdk.join("include/10.0.22621/um/Windows.h").exists());

        // Only verify case-folding symlinks on case-sensitive filesystems
        let probe = roots.root.join("CASE_PROBE.tmp");
        fs_err::write(&probe, "").unwrap();
        let case_sensitive = fs_err::read(roots.root.join("case_probe.tmp")).is_err();
        let _ = fs_err::remove_file(&probe);

        if case_sensitive {
            finalize_splat(&ctx, &roots, vec![sdk_headers], None, None).unwrap();
            assert!(roots.sdk.join("include/um/windows.h").exists());
            assert!(roots.sdk.join("include/um/winbase.h").exists());
            assert!(roots.sdk.join("include/um/GL/GL.h").exists());
        }
    }
}
