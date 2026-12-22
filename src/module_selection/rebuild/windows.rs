//! Installs to the folder of the user for programs.
//!
//! Windows does not let Cargo overwrite a program that runs, and the program that calls Cargo is
//! usually the installed one. So Cargo installs to a folder beside it, and the new program then
//! takes the place of the old one.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use oms_platform_user::data_home;

use super::program_swap::{remove_leftovers, replace_program};
use crate::config::OmsResult;

pub(in crate::module_selection) const INSTALLED_PROGRAM: &str =
    r"%LOCALAPPDATA%\Programs\oms-next\bin\oms-next.exe";

pub(super) fn install_root() -> OmsResult<PathBuf> {
    data_home()
        .map(|dir| dir.join("Programs").join("oms-next"))
        .ok_or_else(|| {
            "cannot resolve install prefix: LOCALAPPDATA environment variable is unset".to_owned()
        })
}

/// Where Cargo installs the new program.
pub(super) fn build_root(install_root: &Path) -> PathBuf {
    install_root.join("new")
}

/// Put the built program in the place of the installed one.
pub(super) fn publish(built: &Path, installed: &Path) -> OmsResult<()> {
    replace_program(built, installed).map_err(|error| {
        format!(
            "failed to replace `{}` by `{}`: {error}",
            installed.display(),
            built.display()
        )
    })?;
    if let Some(build_root) = built.ancestors().nth(2) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "what is left of the build folder is overwritten next time"
        )]
        let _ = fs::remove_dir_all(build_root);
    }
    Ok(())
}

/// Delete programs that [`apply_module_selection`](super::apply_module_selection) replaced while
/// they ran, if this is the installed program.
pub fn remove_replaced_programs() {
    if let Ok(program) = env::current_exe() {
        remove_leftovers(&program);
    }
}
