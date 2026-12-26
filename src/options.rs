use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use clap::{
    Parser, ValueEnum,
    builder::{PossibleValuesParser, TypedValueParser as _},
};
use fs_err as fs;

use crate::xwin;

/// MSVC cross compiler
#[derive(Clone, Debug, Default, ValueEnum)]
pub enum CrossCompiler {
    /// clang-cl backend
    #[default]
    ClangCl,
    /// clang backend
    Clang,
}

/// common xwin options
#[derive(Clone, Debug, Parser)]
pub struct XWinOptions {
    /// The cross compiler to use
    #[arg(long, env = "XWIN_CROSS_COMPILER", default_value = "clang-cl")]
    pub cross_compiler: CrossCompiler,

    /// xwin cache directory
    #[arg(long, env = "XWIN_CACHE_DIR", hide = true)]
    pub xwin_cache_dir: Option<PathBuf>,

    /// Use an existing windows-msvc-sysroot directory (clang backend only)
    #[arg(long, env = "XWIN_MSVC_SYSROOT")]
    pub msvc_sysroot: Option<PathBuf>,

    /// The architectures to include in CRT/SDK
    #[arg(
        long,
        env = "XWIN_ARCH",
        value_parser = PossibleValuesParser::new(["x86", "x86_64", "aarch", "aarch64"])
            .map(|s| s.parse::<xwin::Arch>().unwrap()),
        value_delimiter = ',',
        default_values_t = vec![xwin::Arch::X86_64, xwin::Arch::Aarch64],
    )]
    pub xwin_arch: Vec<xwin::Arch>,

    /// The variants to include
    #[arg(
        long,
        env = "XWIN_VARIANT",
        value_parser = PossibleValuesParser::new(["desktop", "onecore", /*"store",*/ "spectre"])
            .map(|s| s.parse::<xwin::Variant>().unwrap()),
        value_delimiter = ',',
        default_values_t = vec![xwin::Variant::Desktop],
        hide = true,
    )]
    pub xwin_variant: Vec<xwin::Variant>,

    /// The version to retrieve, can either be a major version of 15, 16, 17 or 18, or
    /// a "<major>.<minor>" version.
    #[arg(long, env = "XWIN_VERSION", default_value = "17")]
    pub xwin_version: u8,

    /// Read the Visual Studio channel manifest from this file instead of downloading
    /// the one for `--xwin-version` (clang-cl backend only)
    #[arg(long, env = "XWIN_MANIFEST")]
    pub xwin_manifest: Option<PathBuf>,

    /// If specified, this is the version of the SDK that the user wishes to use
    /// instead of defaulting to the latest SDK available in the the manifest
    #[arg(long, env = "XWIN_SDK_VERSION")]
    pub xwin_sdk_version: Option<String>,
    /// If specified, this is the version of the MSVCRT that the user wishes to use
    /// instead of defaulting to the latest MSVCRT available in the the manifest
    #[arg(long, env = "XWIN_CRT_VERSION")]
    pub xwin_crt_version: Option<String>,

    /// Whether to include the Active Template Library (ATL) in the installation
    #[arg(long, env = "XWIN_INCLUDE_ATL")]
    pub xwin_include_atl: bool,

    /// Whether or not to include debug libs
    #[arg(long, env = "XWIN_INCLUDE_DEBUG_LIBS", hide = true)]
    pub xwin_include_debug_libs: bool,

    /// Whether or not to include debug symbols (PDBs)
    #[arg(long, env = "XWIN_INCLUDE_DEBUG_SYMBOLS", hide = true)]
    pub xwin_include_debug_symbols: bool,

    /// Number of times to retry HTTP requests when downloading
    #[arg(long, env = "XWIN_HTTP_RETRIES", default_value = "3")]
    pub xwin_http_retries: u32,
}

impl Default for XWinOptions {
    fn default() -> Self {
        Self {
            xwin_cache_dir: None,
            msvc_sysroot: None,
            xwin_arch: vec![xwin::Arch::X86_64, xwin::Arch::Aarch64],
            xwin_variant: vec![xwin::Variant::Desktop],
            xwin_version: 17,
            xwin_manifest: None,
            xwin_sdk_version: None,
            xwin_crt_version: None,
            xwin_include_atl: false,
            xwin_include_debug_libs: false,
            xwin_include_debug_symbols: false,
            cross_compiler: CrossCompiler::ClangCl,
            xwin_http_retries: 3,
        }
    }
}

impl XWinOptions {
    /// Configure a command produced by cargo-options before adding arguments
    /// intended for the program, test harness, or compiler after `--`.
    pub(crate) fn configure_command(
        &self,
        manifest_path: Option<&Path>,
        cargo: &cargo_options::CommonOptions,
        original: Command,
    ) -> Result<Command> {
        let mut cmd = Command::new(original.get_program());
        for (key, value) in original.get_envs() {
            match value {
                Some(value) => {
                    cmd.env(key, value);
                }
                None => {
                    cmd.env_remove(key);
                }
            }
        }
        if let Some(cwd) = original.get_current_dir() {
            cmd.current_dir(cwd);
        }
        let args: Vec<_> = original.get_args().collect();
        let split = args
            .iter()
            .position(|arg| *arg == "--")
            .unwrap_or(args.len());
        cmd.args(&args[..split]);
        self.apply_command_env(manifest_path, cargo, &mut cmd)?;
        cmd.args(&args[split..]);
        Ok(cmd)
    }

    pub fn apply_command_env(
        &self,
        manifest_path: Option<&Path>,
        cargo: &cargo_options::CommonOptions,
        cmd: &mut Command,
    ) -> Result<()> {
        let cache_dir = {
            let cache_dir = self.xwin_cache_dir.clone().unwrap_or_else(|| {
                dirs::cache_dir()
                    .unwrap_or_else(|| std::env::current_dir().expect("Failed to get current dir"))
                    .join(env!("CARGO_PKG_NAME"))
            });
            fs::create_dir_all(&cache_dir)?;
            cache_dir.canonicalize()?
        };
        match self.cross_compiler {
            CrossCompiler::ClangCl => {
                let clang_cl = crate::compiler::clang_cl::ClangCl::new(self);
                clang_cl.apply_command_env(manifest_path, cargo, cache_dir, cmd)?;
            }
            CrossCompiler::Clang => {
                let clang = crate::compiler::clang::Clang::new(self.msvc_sysroot.as_deref());
                clang.apply_command_env(manifest_path, cargo, cache_dir, cmd)?;
            }
        }
        Ok(())
    }
}

/// Configure Wine for each Windows MSVC target in the final Cargo command.
/// This also handles targets added from Cargo's build.target configuration.
pub(crate) fn configure_wine_runner(cmd: &mut Command) {
    for target in msvc_targets(cmd) {
        if env::var_os("WINEDEBUG").is_none() {
            cmd.env("WINEDEBUG", "-all");
        }

        let runner_env = format!(
            "CARGO_TARGET_{}_RUNNER",
            target.to_uppercase().replace('-', "_")
        );
        if env::var_os(&runner_env).is_none() {
            cmd.env(runner_env, "wine");
        }
    }
}

/// Cargo arguments after `--` belong to the test binary, not to Cargo.
fn msvc_targets(cmd: &Command) -> Vec<String> {
    let mut targets = Vec::new();
    let mut args = cmd.get_args();

    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }

        let target = if arg == "--target" {
            args.next().and_then(|value| value.to_str())
        } else {
            arg.to_str()
                .and_then(|value| value.strip_prefix("--target="))
        };
        if let Some(target) = target
            && target.contains("msvc")
        {
            targets.push(target.to_owned());
        }
    }

    targets
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;

    #[test]
    fn xwin_manifest_option_and_env() {
        // `--xwin-version` has a default and an env var, so it must not conflict
        let args = [
            "xwin",
            "--xwin-manifest",
            "channel.json",
            "--xwin-version",
            "18",
        ];
        let options = XWinOptions::try_parse_from(args).unwrap();
        assert_eq!(options.xwin_manifest, Some(PathBuf::from("channel.json")));

        let cmd = XWinOptions::command();
        let arg = cmd
            .get_arguments()
            .find(|arg| arg.get_long() == Some("xwin-manifest"))
            .unwrap();
        assert_eq!(arg.get_env(), Some("XWIN_MANIFEST".as_ref()));
    }

    #[test]
    fn test_msvc_targets_from_final_cargo_command() {
        let mut cmd = Command::new("cargo");
        cmd.args([
            "test",
            "--target",
            "x86_64-pc-windows-msvc",
            "--target=aarch64-pc-windows-msvc",
            "--",
            "--target",
            "ignored-windows-msvc",
        ]);

        assert_eq!(
            msvc_targets(&cmd),
            vec![
                "x86_64-pc-windows-msvc".to_owned(),
                "aarch64-pc-windows-msvc".to_owned(),
            ]
        );
    }

    #[test]
    fn test_msvc_targets_ignore_non_msvc_and_harness_args() {
        let mut cmd = Command::new("cargo");
        cmd.args([
            "test",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--",
            "--target=x86_64-pc-windows-msvc",
        ]);

        assert!(msvc_targets(&cmd).is_empty());
    }
}
