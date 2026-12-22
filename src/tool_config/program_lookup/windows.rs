//! A program is a file with the extension of a program, which the user can leave out.

use std::path::{Path, PathBuf};

/// Characters that a program name cannot have.
pub(super) const PATH_CHARACTERS: &[char] = &['/', '\\', ':'];

/// Extensions that Rust can start directly, in the order of the search. Packages from npm install
/// `.cmd` files.
const PROGRAM_EXTENSIONS: [&str; 3] = ["exe", "cmd", "bat"];

/// The program that `path` names with or without its extension.
pub(super) fn executable(path: &Path) -> Option<PathBuf> {
    let has_extension = path.extension().is_some_and(|extension| {
        PROGRAM_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    if has_extension {
        return path.is_file().then(|| path.to_owned());
    }
    PROGRAM_EXTENSIONS.iter().find_map(|extension| {
        let mut name = path.file_name()?.to_owned();
        name.push(".");
        name.push(extension);
        Some(path.with_file_name(name)).filter(|candidate| candidate.is_file())
    })
}
