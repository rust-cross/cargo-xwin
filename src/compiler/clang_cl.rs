use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::convert::TryInto;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs_err as fs;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use path_slash::PathExt;
use which::which_in;

use crate::cache::prepare_xwin_cache_dir;
use crate::compiler::common::{
    CrtLinkage, adjust_canonicalization, crt_linkage, default_build_target_from_config, http_agent,
    resolve_target_info, setup_cmake_env, setup_env_path, setup_llvm_tools,
    setup_target_compiler_and_linker_env,
};
use crate::compiler::rustflags::CargoRustFlags;
use crate::options::XWinOptions;
use crate::xwin;

#[derive(Debug)]
pub struct ClangCl<'a> {
    xwin_options: &'a XWinOptions,
}

impl<'a> ClangCl<'a> {
    pub fn new(xwin_options: &'a XWinOptions) -> Self {
        Self { xwin_options }
    }

    pub fn apply_command_env(
        &self,
        manifest_path: Option<&Path>,
        cargo: &cargo_options::CommonOptions,
        cache_dir: PathBuf,
        cmd: &mut Command,
    ) -> Result<()> {
        let env_path = setup_env_path(&cache_dir)?;

        let xwin_cache_dir = prepare_xwin_cache_dir(cache_dir.clone())
            .context("Failed to prepare xwin cache dir")?;

        let workdir = manifest_path
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .or_else(|| env::current_dir().ok())
            .unwrap();
        let mut targets = cargo.target.clone();
        if targets.is_empty()
            && let Some(build_target) = default_build_target_from_config(&workdir)?
        {
            // if no target is specified, use the default build target
            // Note that this is required, otherwise it may fail with link errors
            cmd.arg("--target").arg(&build_target);
            targets.push(build_target);
        }

        for target in &targets {
            let (cargo_target_name, llvm_target, is_custom_target) = resolve_target_info(target)?;

            if llvm_target.contains("msvc") {
                self.setup_msvc_crt_with_retry(xwin_cache_dir.clone())
                    .context("Failed to setup MSVC CRT")?;
                let env_target = cargo_target_name.to_lowercase().replace('-', "_");

                setup_clang_cl_symlink(&env_path, &cache_dir)
                    .context("Failed to setup clang-cl symlink")?;
                setup_llvm_tools(&env_path, &cache_dir).context("Failed to setup LLVM tools")?;
                setup_target_compiler_and_linker_env(cmd, &env_target, "clang-cl");

                let user_set_cl_flags = env::var("CL_FLAGS").unwrap_or_default();
                let user_set_c_flags = env::var("CFLAGS").unwrap_or_default();
                let user_set_cxx_flags = env::var("CXXFLAGS").unwrap_or_default();

                let target_arch = llvm_target
                    .split_once('-')
                    .map(|(x, _)| x)
                    .context("invalid target triple")?;
                let xwin_arch = match target_arch {
                    "i586" | "i686" => "x86",
                    _ => target_arch,
                };

                let xwin_dir = adjust_canonicalization(xwin_cache_dir.to_slash_lossy().to_string());
                let (msvc_includes, include_flags) = include_flags(&xwin_dir)?;
                let mut cl_flags = vec![
                    format!("--target={llvm_target}"),
                    "-Wno-unused-command-line-argument".to_string(),
                    "-fuse-ld=lld-link".to_string(),
                    msvc_includes,
                ];
                // cc-rs otherwise splits CFLAGS/CXXFLAGS on whitespace alone.
                cmd.env("CC_SHELL_ESCAPED_FLAGS", "1");
                if !user_set_cl_flags.is_empty() {
                    cl_flags.push(user_set_cl_flags.clone());
                }
                let cl_flags = cl_flags.join(" ");
                cmd.env("CL_FLAGS", &cl_flags);
                cmd.env(
                    format!("CFLAGS_{env_target}"),
                    format!("{cl_flags} {user_set_c_flags}",),
                );
                cmd.env(
                    format!("CXXFLAGS_{env_target}"),
                    format!("{cl_flags} /EHsc {user_set_cxx_flags}",),
                );

                cmd.env(
                    format!("BINDGEN_EXTRA_CLANG_ARGS_{env_target}"),
                    &include_flags,
                );
                cmd.env("RCFLAGS", &include_flags);

                // Set LIB environment variable for clang-cl library path resolution
                let lib_paths = [
                    format!("{dir}/crt/lib/{arch}", dir = xwin_dir, arch = xwin_arch),
                    format!("{dir}/sdk/lib/um/{arch}", dir = xwin_dir, arch = xwin_arch),
                    format!(
                        "{dir}/sdk/lib/ucrt/{arch}",
                        dir = xwin_dir,
                        arch = xwin_arch
                    ),
                ];
                let existing_lib = env::var("LIB").unwrap_or_default();
                let lib_value = if existing_lib.is_empty() {
                    lib_paths.join(";")
                } else {
                    format!("{};{}", lib_paths.join(";"), existing_lib)
                };
                cmd.env("LIB", lib_value);

                let mut rustflags = CargoRustFlags::load(&workdir, &cargo_target_name)?;
                if is_custom_target {
                    rustflags.flags.push("-Zunstable-options".to_string());

                    let mut paths = std::env::var_os("RUST_TARGET_PATH")
                        .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
                        .unwrap_or_default();

                    if !paths.contains(&workdir) {
                        paths.insert(0, workdir.clone());
                        cmd.env("RUST_TARGET_PATH", std::env::join_paths(paths)?);
                    }
                }
                rustflags
                    .flags
                    .extend(["-C".to_string(), "linker-flavor=lld-link".to_string()]);

                // Check if static CRT is enabled
                let crt = crt_linkage(&workdir, &cargo_target_name)?;
                if crt == CrtLinkage::Static {
                    // When using static CRT, we need to link against the static version of libucrt
                    // instead of the import library. This resolves issues with symbols like
                    // __stdio_common_vsscanf being marked as dllimport.
                    rustflags.flags.extend([
                        "-C".to_string(),
                        "link-arg=-nodefaultlib:ucrt".to_string(),
                        "-C".to_string(),
                        "link-arg=-defaultlib:libucrt".to_string(),
                    ]);
                }

                rustflags.flags.push(format!(
                    "-Lnative={dir}/crt/lib/{arch}",
                    dir = xwin_dir,
                    arch = xwin_arch
                ));
                rustflags.flags.push(format!(
                    "-Lnative={dir}/sdk/lib/um/{arch}",
                    dir = xwin_dir,
                    arch = xwin_arch
                ));
                rustflags.flags.push(format!(
                    "-Lnative={dir}/sdk/lib/ucrt/{arch}",
                    dir = xwin_dir,
                    arch = xwin_arch
                ));
                rustflags.apply(cmd)?;
                cmd.env("PATH", &env_path);

                // CMake support
                let is_static_crt = crt != CrtLinkage::Dynamic;
                let cmake_toolchain = self
                    .setup_cmake_toolchain(&llvm_target, &xwin_cache_dir, is_static_crt)
                    .with_context(|| format!("Failed to setup CMake toolchain for {}", target))?;
                setup_cmake_env(cmd, target, cmake_toolchain);
            }
        }
        Ok(())
    }

    fn setup_msvc_crt_with_retry(&self, cache_dir: PathBuf) -> Result<()> {
        let max_retries = self.xwin_options.xwin_http_retries;
        let mut last_error = None;

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let wait_time = Duration::from_secs(2u64.pow(attempt - 1));
                std::thread::sleep(wait_time);
                eprintln!(
                    "Retrying MSVC CRT setup (attempt {}/{})",
                    attempt + 1,
                    max_retries + 1
                );
                self.cleanup_partial_download(&cache_dir);
            }

            match self.setup_msvc_crt(cache_dir.clone(), false) {
                Ok(()) => return Ok(()),
                // Reading the `--xwin-manifest` file again gives the same error
                Err(e) if e.is::<xwin::manifest::ManifestFileError>() => return Err(e),
                Err(e) => {
                    last_error = Some(e);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Failed to setup MSVC CRT")))
    }

    fn cleanup_partial_download(&self, cache_dir: &Path) {
        let dl_dir = cache_dir.join("dl");
        if dl_dir.exists() {
            let _ = fs::remove_dir_all(&dl_dir);
        }
        let unpack_dir = cache_dir.join("unpack");
        if unpack_dir.exists() {
            let _ = fs::remove_dir_all(&unpack_dir);
        }
    }

    /// Downloads and extracts the specified MSVC CRT components into the specified `cache_dir`.
    pub fn setup_msvc_crt(&self, cache_dir: PathBuf, update: bool) -> Result<()> {
        let done_mark_file = cache_dir.join("DONE");
        let xwin_arches: HashSet<_> = self
            .xwin_options
            .xwin_arch
            .iter()
            .map(|x| x.as_str().to_string())
            .collect();
        let mut downloaded_arches = HashSet::new();
        let mut downloaded_files = HashSet::new();
        let done_mark_file_content = fs::read_to_string(&done_mark_file);
        if let Ok(content) = &done_mark_file_content {
            let mut lines = content.lines();

            if let Some(archs) = lines.next() {
                for arch in archs.split_whitespace() {
                    downloaded_arches.insert(arch.to_string());
                }
            }

            for file in lines {
                downloaded_files.insert(file);
            }
        }
        if !update && xwin_arches.difference(&downloaded_arches).next().is_none() {
            return Ok(());
        }

        let agent = http_agent()?;
        let xwin_dir = adjust_canonicalization(cache_dir.to_slash_lossy().to_string());
        let ctx = xwin::Ctx::with_dir(
            xwin::PathBuf::from(xwin_dir),
            agent,
            self.xwin_options.xwin_http_retries,
        )?;
        let packages = self.load_manifest(&ctx)?;

        let arches = self
            .xwin_options
            .xwin_arch
            .iter()
            .fold(0, |acc, arch| acc | *arch as u32);
        let variants = self
            .xwin_options
            .xwin_variant
            .iter()
            .fold(0, |acc, var| acc | *var as u32);
        let pruned = xwin::prune_pkg_list(
            &packages,
            arches,
            variants,
            self.xwin_options.xwin_include_atl,
            self.xwin_options.xwin_include_debug_libs,
            self.xwin_options.xwin_sdk_version.as_deref(),
            self.xwin_options.xwin_crt_version.as_deref(),
        )?;
        if pruned
            .payloads
            .iter()
            .all(|pay| downloaded_files.contains(pay.filename.as_str()))
        {
            return Ok(());
        }
        let splat_config = xwin::SplatConfig {
            include_debug_libs: self.xwin_options.xwin_include_debug_libs,
            include_debug_symbols: self.xwin_options.xwin_include_debug_symbols,
            enable_symlinks: !cfg!(target_os = "macos"),
            output: cache_dir.clone().try_into()?,
        };
        let mut downloaded_files = BTreeSet::new();

        let mp = MultiProgress::with_draw_target(ctx.draw_target());
        let work_items: Vec<_> = pruned
            .payloads
            .into_iter()
            .map(|pay| {
                downloaded_files.insert(pay.filename.clone());

                let pb = mp.add(
                    ProgressBar::with_draw_target(Some(0), ctx.draw_target())
                        .with_prefix(pay.progress_prefix())
                        .with_style(
                            ProgressStyle::default_bar()
                                .template("{spinner:.green} {prefix:.bold} [{elapsed}] {wide_bar:.green} {bytes}/{total_bytes} {msg}")
                                .unwrap()
                                .progress_chars("=> "),
                        ),
                );
                xwin::WorkItem {
                    payload: pay,
                    progress: pb,
                }
            })
            .collect();

        mp.set_move_cursor(true);
        if mp.is_hidden() {
            eprintln!("⏬ Downloading MSVC CRT...");
        }
        let start_time = Instant::now();
        ctx.execute(
            work_items,
            &pruned.sdk_version,
            arches,
            variants,
            splat_config,
        )?;

        let downloaded_arches: Vec<_> = self
            .xwin_options
            .xwin_arch
            .iter()
            .map(|x| x.as_str().to_string())
            .collect();
        let downloaded_files: Vec<_> = downloaded_files
            .into_iter()
            .map(|x| x.to_string())
            .collect();
        let contents = String::from_iter([
            &downloaded_arches.join(" "),
            "\n",
            &downloaded_files.join("\n"),
        ]);
        fs::write(done_mark_file, contents)?;

        let dl = cache_dir.join("dl");
        if dl.exists() {
            let _ = fs::remove_dir_all(dl);
        }
        let unpack = cache_dir.join("unpack");
        if unpack.exists() {
            let _ = fs::remove_dir_all(unpack);
        }
        if mp.is_hidden() {
            // Display elapsed time in human-readable format to seconds only
            let elapsed =
                humantime::format_duration(Duration::from_secs(start_time.elapsed().as_secs()));
            eprintln!("✅ Downloaded MSVC CRT in {elapsed}.");
        }
        Ok(())
    }

    fn load_manifest(
        &self,
        ctx: &xwin::Ctx,
    ) -> Result<BTreeMap<String, xwin::manifest::ManifestItem>> {
        let manifest_pb = ProgressBar::with_draw_target(Some(0), ctx.draw_target()).with_style(
            ProgressStyle::default_bar()
                .template(
                    "{spinner:.green} {prefix:.bold} [{elapsed}] {wide_bar:.green} {bytes}/{total_bytes} {msg}",
                )?
                .progress_chars("=> "),
        );
        manifest_pb.set_prefix("Manifest");
        manifest_pb.set_message("📥 downloading");

        let manifest = match &self.xwin_options.xwin_manifest {
            Some(path) => xwin::manifest::read_manifest(path)?,
            None => xwin::manifest::get_manifest(
                ctx,
                self.xwin_options.xwin_version,
                manifest_pb.clone(),
            )?,
        };
        let pkg_manifest =
            xwin::manifest::get_package_manifest(ctx, &manifest, manifest_pb.clone())?;
        manifest_pb.finish_with_message("📥 downloaded");
        Ok(pkg_manifest)
    }

    fn setup_cmake_toolchain(
        &self,
        target: &str,
        xwin_cache_dir: &Path,
        is_static_crt: bool,
    ) -> Result<PathBuf> {
        let cmake_cache_dir = xwin_cache_dir
            .parent()
            .unwrap()
            .join("cmake")
            .join("clang-cl");
        fs::create_dir_all(&cmake_cache_dir)?;

        let override_file = cmake_cache_dir.join("override.cmake");
        fs::write(override_file, include_bytes!("override.cmake"))?;

        let toolchain_file = cmake_cache_dir.join(format!("{}-toolchain.cmake", target));
        let target_arch = target
            .split_once('-')
            .map(|(x, _)| x)
            .context("invalid target triple")?;
        let processor = match target_arch {
            "i586" | "i686" => "X86",
            "x86_64" => "AMD64",
            "aarch64" => "ARM64",
            "arm64ec" => "ARM64EC",
            _ => target_arch,
        };
        let xwin_arch = match target_arch {
            "i586" | "i686" => "x86",
            _ => target_arch,
        };

        // Due to https://github.com/rust-lang/rust/issues/39016
        // rust always links against non-debug Windows runtime
        // so we must set the runtime library to MultiThreadedDLL or MultiThreaded
        let runtime_library = if is_static_crt {
            "MultiThreaded"
        } else {
            "MultiThreadedDLL"
        };

        let content = format!(
            r#"
set(CMAKE_SYSTEM_NAME Windows)
set(CMAKE_SYSTEM_PROCESSOR {processor})

set(CMAKE_C_COMPILER clang-cl CACHE FILEPATH "")
set(CMAKE_CXX_COMPILER clang-cl CACHE FILEPATH "")
set(CMAKE_AR llvm-lib)
set(CMAKE_LINKER lld-link CACHE FILEPATH "")
set(CMAKE_MSVC_RUNTIME_LIBRARY CACHE STRING "{runtime_library}")

set(COMPILE_FLAGS
    --target={target}
    -Wno-unused-command-line-argument
    -fuse-ld=lld-link

    /imsvc {xwin_dir}/crt/include
    /imsvc {xwin_dir}/sdk/include/ucrt
    /imsvc {xwin_dir}/sdk/include/um
    /imsvc {xwin_dir}/sdk/include/shared
    /imsvc {xwin_dir}/sdk/include/winrt)

set(LINK_FLAGS
    /manifest:no

    -libpath:"{xwin_dir}/crt/lib/{xwin_arch}"
    -libpath:"{xwin_dir}/sdk/lib/um/{xwin_arch}"
    -libpath:"{xwin_dir}/sdk/lib/ucrt/{xwin_arch}")

string(REPLACE ";" " " COMPILE_FLAGS "${{COMPILE_FLAGS}}")

set(_CMAKE_C_FLAGS_INITIAL "${{CMAKE_C_FLAGS}}" CACHE STRING "")
set(CMAKE_C_FLAGS "${{_CMAKE_C_FLAGS_INITIAL}} ${{COMPILE_FLAGS}}" CACHE STRING "" FORCE)

set(_CMAKE_CXX_FLAGS_INITIAL "${{CMAKE_CXX_FLAGS}}" CACHE STRING "")
set(CMAKE_CXX_FLAGS "${{_CMAKE_CXX_FLAGS_INITIAL}} ${{COMPILE_FLAGS}} /EHsc" CACHE STRING "" FORCE)

string(REPLACE ";" " " LINK_FLAGS "${{LINK_FLAGS}}")

set(_CMAKE_EXE_LINKER_FLAGS_INITIAL "${{CMAKE_EXE_LINKER_FLAGS}}" CACHE STRING "")
set(CMAKE_EXE_LINKER_FLAGS "${{_CMAKE_EXE_LINKER_FLAGS_INITIAL}} ${{LINK_FLAGS}}" CACHE STRING "" FORCE)

set(_CMAKE_MODULE_LINKER_FLAGS_INITIAL "${{CMAKE_MODULE_LINKER_FLAGS}}" CACHE STRING "")
set(CMAKE_MODULE_LINKER_FLAGS "${{_CMAKE_MODULE_LINKER_FLAGS_INITIAL}} ${{LINK_FLAGS}}" CACHE STRING "" FORCE)

set(_CMAKE_SHARED_LINKER_FLAGS_INITIAL "${{CMAKE_SHARED_LINKER_FLAGS}}" CACHE STRING "")
set(CMAKE_SHARED_LINKER_FLAGS "${{_CMAKE_SHARED_LINKER_FLAGS_INITIAL}} ${{LINK_FLAGS}}" CACHE STRING "" FORCE)

# CMake populates these with a bunch of unnecessary libraries, which requires
# extra case-correcting symlinks and what not. Instead, let projects explicitly
# control which libraries they require.
set(CMAKE_C_STANDARD_LIBRARIES "" CACHE STRING "" FORCE)
set(CMAKE_CXX_STANDARD_LIBRARIES "" CACHE STRING "" FORCE)

set(CMAKE_TRY_COMPILE_CONFIGURATION Release)

# Allow clang-cl to work with macOS paths.
set(CMAKE_USER_MAKE_RULES_OVERRIDE "${{CMAKE_CURRENT_LIST_DIR}}/override.cmake")
        "#,
            xwin_dir = adjust_canonicalization(xwin_cache_dir.to_slash_lossy().to_string()),
        );
        fs::write(&toolchain_file, content)?;
        Ok(toolchain_file)
    }
}

/// Creates a symlink to the `clang` binary in `cache_dir` and names it
/// `clang-cl`. This is necessary because the `clang-cl` binary doesn't
/// exist on macOS, but `clang` does and can be used as a drop-in
/// replacement for `clang-cl`.
///
/// The `clang` binary is first searched for in `PATH` (skipping the system
/// clang), and if no suitable clang is found, the Xcode clang is tried as
/// a fallback. If no usable clang is found, the function does nothing.
#[cfg(target_os = "macos")]
pub fn setup_clang_cl_symlink(env_path: &OsStr, cache_dir: &Path) -> Result<()> {
    // Try PATH first, but skip system clang
    let clang = which_in("clang", Some(env_path), env::current_dir()?)
        .ok()
        .and_then(|clang| {
            if clang != Path::new("/usr/bin/clang") {
                Some(clang)
            } else {
                None
            }
        });

    // Fall back to xcrun if no suitable clang found in PATH
    let clang = if let Some(clang) = clang {
        clang
    } else {
        // Try Xcode clang as fallback
        let Ok(output) = Command::new("xcrun").args(["--find", "clang"]).output() else {
            // No usable clang found
            return Ok(());
        };
        if !output.status.success() {
            // No usable clang found
            return Ok(());
        }
        let Ok(path) = String::from_utf8(output.stdout) else {
            // No usable clang found
            return Ok(());
        };
        PathBuf::from(path.trim())
    };

    let symlink = cache_dir.join("clang-cl");
    if symlink.is_symlink() || symlink.is_file() {
        fs::remove_file(&symlink)?;
    }
    fs_err::os::unix::fs::symlink(clang, symlink)?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn setup_clang_cl_symlink(env_path: &OsStr, cache_dir: &Path) -> Result<()> {
    if let Ok(clang) = which_in("clang", Some(env_path), env::current_dir()?) {
        #[cfg(windows)]
        {
            let symlink = cache_dir.join("clang-cl.exe");
            if symlink.exists() {
                fs::remove_file(&symlink)?;
            }
            fs_err::os::windows::fs::symlink_file(clang, symlink)?;
        }

        #[cfg(unix)]
        {
            let symlink = cache_dir.join("clang-cl");
            if symlink.exists() {
                fs::remove_file(&symlink)?;
            }
            fs_err::os::unix::fs::symlink(clang, symlink)?;
        }
    }
    Ok(())
}

/// Serialize paths for shell-style parsers used by native build tools.
fn include_flags(xwin_dir: &str) -> Result<(String, String)> {
    let mut msvc = Vec::new();
    let mut clang = Vec::new();
    for suffix in [
        "crt/include",
        "sdk/include/ucrt",
        "sdk/include/um",
        "sdk/include/shared",
        "sdk/include/winrt",
    ] {
        let path = format!("{xwin_dir}/{suffix}");
        msvc.push("/imsvc".to_owned());
        msvc.push(path.clone());
        clang.push(format!("-I{path}"));
    }
    Ok((
        shlex::try_join(msvc.iter().map(String::as_str))?,
        shlex::try_join(clang.iter().map(String::as_str))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_arguments_preserve_paths() -> Result<()> {
        for root in [
            "/cache/xwin",
            "/cache with spaces/xwin",
            "/cache's \"quoted\" $directory/xwin",
            "C:/Users/Build User/xwin",
        ] {
            let (msvc, clang) = include_flags(root)?;
            let msvc = shlex::split(&msvc).unwrap();
            let clang = shlex::split(&clang).unwrap();
            assert_eq!(msvc.len(), 10);
            assert_eq!(clang.len(), 5);
            for (pair, flag) in msvc.chunks_exact(2).zip(clang) {
                assert_eq!(pair[0], "/imsvc");
                assert!(pair[1].starts_with(&format!("{root}/")));
                assert_eq!(flag, format!("-I{}", pair[1]));
            }
        }
        Ok(())
    }

    #[test]
    fn load_manifest_prefers_xwin_manifest_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let work_dir = xwin::PathBuf::try_from(temp.path().to_path_buf())?;
        let ctx = xwin::Ctx::with_hidden_progress(work_dir, ureq::Agent::new_with_defaults(), 0)?;

        // Files in `dl` are used as is, so nothing is downloaded here
        let write_manifests = |channel: &Path, sha256: &str, package: &str| -> Result<()> {
            let channel_json = format!(
                r#"{{"channelItems": [{{"id": "vs", "type": "Manifest", "payloads": [{{
                    "fileName": "VisualStudio.vsman",
                    "sha256": "{sha256}",
                    "url": "https://example.invalid/vsman"
                }}]}}]}}"#
            );
            fs::write(channel, channel_json)?;
            fs::write(
                temp.path().join(format!("dl/pkg_manifest_{sha256}.vsman")),
                format!(r#"{{"packages": [{{"id": "{package}", "type": "Vsix"}}]}}"#),
            )?;
            Ok(())
        };
        let file = temp.path().join("channel.json");
        write_manifests(&file, &"a".repeat(64), "from-file")?;
        let downloaded = temp.path().join("dl/manifest_17.json");
        write_manifests(&downloaded, &"b".repeat(64), "from-channel")?;

        let mut options = XWinOptions::default();
        let packages = ClangCl::new(&options).load_manifest(&ctx)?;
        assert!(packages.keys().eq(["from-channel"]));

        options.xwin_manifest = Some(file);
        let packages = ClangCl::new(&options).load_manifest(&ctx)?;
        assert!(packages.keys().eq(["from-file"]));
        Ok(())
    }

    #[test]
    fn setup_retries_network_errors_but_not_manifest_file_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("channel.json");
        let cache_dir = temp.path().join("xwin");
        // A retry removes `dl`, so this file is gone after the first one
        let partial = cache_dir.join("dl/partial");
        fs::create_dir_all(cache_dir.join("dl"))?;
        fs::write(&partial, "")?;

        let options = XWinOptions {
            xwin_manifest: Some(file.clone()),
            xwin_http_retries: 1,
            ..Default::default()
        };
        let setup = || ClangCl::new(&options).setup_msvc_crt_with_retry(cache_dir.clone());

        for content in [None, Some("not json")] {
            if let Some(content) = content {
                fs::write(&file, content)?;
            }
            let start_time = Instant::now();
            let err = setup().unwrap_err();
            assert!(start_time.elapsed() < Duration::from_secs(1));
            assert!(partial.exists(), "retried after: {err:#}");
            assert!(format!("{err:#}").contains(&file.display().to_string()));
        }

        // Nothing listens on this port, so the package manifest download fails
        let payload = format!(
            r#"{{"fileName": "a.vsman", "sha256": "{}", "url": "http://127.0.0.1:9/a.vsman"}}"#,
            "a".repeat(64)
        );
        fs::write(
            &file,
            format!(
                r#"{{"channelItems": [{{"id": "vs", "type": "Manifest", "payloads": [{payload}]}}]}}"#
            ),
        )?;
        let err = setup().unwrap_err();
        assert!(!partial.exists(), "not retried after: {err:#}");

        // A filled cache is used without reading the file
        fs::remove_file(&file)?;
        fs::write(cache_dir.join("DONE"), "x86_64 aarch64")?;
        setup()
    }
}
