//! Installs to `~/.local`. A running program can be replaced, so Cargo does it.

use std::path::{Path, PathBuf};

use oms_platform_user::home_dir;

use crate::config::OmsResult;

pub(in crate::module_selection) const INSTALLED_PROGRAM: &str = "~/.local/bin/oms-next";

pub(super) fn install_root() -> OmsResult<PathBuf> {
    home_dir().map(|home| home.join(".local")).ok_or_else(|| {
        "cannot resolve install prefix: HOME environment variable is unset".to_owned()
    })
}

/// Where Cargo installs the new program.
pub(super) fn build_root(install_root: &Path) -> PathBuf {
    install_root.to_path_buf()
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the same function on Windows can fail"
)]
pub(super) fn publish(_built: &Path, _installed: &Path) -> OmsResult<()> {
    Ok(())
}

/// Does nothing: only Windows keeps the replaced program for a while.
pub fn remove_replaced_programs() {}
