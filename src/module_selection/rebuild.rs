//! Rebuilds the installed `oms-next` with the selected modules (`oms-next module apply`).

#[cfg(any(windows, test))]
mod program_swap;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::{
    env,
    env::consts::EXE_SUFFIX,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

use oms_platform_user::home_dir;

pub(super) use self::system::INSTALLED_PROGRAM;
pub use self::system::remove_replaced_programs;
#[cfg(unix)]
use self::unix as system;
#[cfg(windows)]
use self::windows as system;
use crate::{
    config::{OmsNextConfig, OmsResult, default_config_path},
    modules::{detect_source_dir, normalize_feature_list},
};

fn find_cargo_binary() -> PathBuf {
    let file_name = format!("cargo{EXE_SUFFIX}");
    let search_path = env::var_os("PATH").unwrap_or_default();
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".cargo")));
    env::split_paths(&search_path)
        .chain(cargo_home.map(|dir| dir.join("bin")))
        .map(|dir| dir.join(&file_name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// The `PATH` with `dir` at the end, so that Cargo does not advise the user to add it.
fn search_path_with(dir: &Path) -> Option<OsString> {
    let old = env::var_os("PATH")?;
    env::join_paths(env::split_paths(&old).chain([dir.to_path_buf()])).ok()
}

/// Rebuild & install `oms-next` in the program folder of the user with ONLY `cfg.enabled_modules`.
pub fn apply_module_selection(cfg: &OmsNextConfig, release: bool) -> OmsResult<()> {
    let source_dir = detect_source_dir(cfg).ok_or_else(|| {
        let config = default_config_path().map_or_else(
            || "config.toml".to_owned(),
            |path| path.display().to_string(),
        );
        format!(
            "could not locate `oms-next` Cargo source directory; set `source_dir = '/path/to/oms-next'` in {config}"
        )
    })?;
    let install_root = system::install_root()?;
    let build_root = system::build_root(&install_root);

    let features = normalize_feature_list(&cfg.enabled_modules);
    let features_csv = features.join(",");
    let cargo_bin = find_cargo_binary();

    let mut args: Vec<String> = vec![
        "install".to_owned(),
        "--path".to_owned(),
        source_dir.to_string_lossy().into_owned(),
        "--no-default-features".to_owned(),
    ];
    if !features_csv.is_empty() {
        args.push("--features".to_owned());
        args.push(features_csv.clone());
    }
    args.push("--root".to_owned());
    args.push(build_root.to_string_lossy().into_owned());
    args.push("--force".to_owned());
    if !release {
        args.push("--debug".to_owned());
    }

    eprintln!(
        "==> Rebuilding tailored lean `oms-next` ({})",
        if release { "release" } else { "fast debug" }
    );
    eprintln!(
        "    modules : {}",
        if features_csv.is_empty() {
            "<core-only>".to_owned()
        } else {
            features_csv
        }
    );
    eprintln!("    command : {} {}", cargo_bin.display(), args.join(" "));

    let mut command = Command::new(&cargo_bin);
    command.args(&args);
    if build_root != install_root {
        if let Some(search_path) = search_path_with(&build_root.join("bin")) {
            command.env("PATH", search_path);
        }
    }
    let status = command
        .status()
        .map_err(|error| format!("failed spawning `{}`: {error}", cargo_bin.display()))?;

    if !status.success() {
        return Err(format!(
            "`cargo install` exited with status {}",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string())
        ));
    }

    let installed = program_in(&install_root);
    system::publish(&program_in(&build_root), &installed)?;
    eprintln!("✓ Installed updated binary to {}", installed.display());
    Ok(())
}

fn program_in(root: &Path) -> PathBuf {
    root.join("bin").join(format!("oms-next{EXE_SUFFIX}"))
}
