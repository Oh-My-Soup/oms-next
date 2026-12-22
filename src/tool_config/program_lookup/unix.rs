//! A program is a file with the permission to run.

use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

/// Characters that a program name cannot have.
pub(super) const PATH_CHARACTERS: &[char] = &['/'];

/// `path`, if it is a program.
pub(super) fn executable(path: &Path) -> Option<PathBuf> {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .then(|| path.to_owned())
}
