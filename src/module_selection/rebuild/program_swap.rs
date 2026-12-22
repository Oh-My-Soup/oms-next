//! Replaces a program file that may be running, on systems that allow only to rename it then.

use std::{
    ffi::OsString,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use oms_platform_user::rename;

/// Goes between the name of a program and a number, for a replaced program that may still run.
const REPLACED_MARK: &str = ".old";

/// Move `new` to the path `installed`. If that fails, the old program is back in its place.
pub(super) fn replace_program(new: &Path, installed: &Path) -> io::Result<()> {
    if let Some(dir) = installed.parent() {
        fs::create_dir_all(dir)?;
    }
    remove_leftovers(installed);
    let replaced = set_aside(installed)?;
    if let Err(error) = rename(new, installed) {
        if let Some(replaced) = replaced {
            rename(&replaced, installed).map_err(|restore_error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "{error}. The old program is now `{}`, because it could not be moved back: {restore_error}",
                        replaced.display()
                    ),
                )
            })?;
        }
        return Err(error);
    }
    remove_leftovers(installed);
    Ok(())
}

/// Rename `program`, if it exists, and return its new path.
fn set_aside(program: &Path) -> io::Result<Option<PathBuf>> {
    let mut number = 1_u32;
    loop {
        let mut name = OsString::from(program);
        name.push(format!("{REPLACED_MARK}{number}"));
        let replaced = PathBuf::from(name);
        if replaced.exists() {
            number += 1;
            continue;
        }
        return match rename(program, &replaced) {
            Ok(()) => Ok(Some(replaced)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
    }
}

/// Delete the replaced versions of `program` that no longer run.
#[expect(
    clippy::let_underscore_must_use,
    reason = "a program that still runs cannot be deleted, and is tried again next time"
)]
pub(super) fn remove_leftovers(program: &Path) {
    let (Some(dir), Some(name)) = (program.parent(), program.file_name()) else {
        return;
    };
    let mut prefix = OsString::from(name);
    prefix.push(REPLACED_MARK);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let is_replaced = entry
            .file_name()
            .as_encoded_bytes()
            .strip_prefix(prefix.as_encoded_bytes())
            .is_some_and(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit));
        if is_replaced {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("oms-next-swap-{label}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_program_is_replaced_and_leftovers_are_removed() {
        let dir = temp_dir("replace");
        let installed = dir.join("bin").join("tool.exe");
        for content in ["first", "second"] {
            let new = dir.join("new.exe");
            fs::write(&new, content).unwrap();
            replace_program(&new, &installed).unwrap();
            assert_eq!(fs::read_to_string(&installed).unwrap(), content);
            assert!(!new.exists());
        }

        let bin = dir.join("bin");
        fs::write(bin.join("tool.exe.old1"), "").unwrap();
        fs::write(bin.join("tool.exe.old-mine"), "").unwrap();
        remove_leftovers(&installed);
        assert!(!bin.join("tool.exe.old1").exists());
        assert!(bin.join("tool.exe.old-mine").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_replacement_brings_the_old_program_back() {
        let dir = temp_dir("restore");
        let installed = dir.join("tool.exe");
        fs::write(&installed, "old").unwrap();
        assert!(replace_program(&dir.join("missing.exe"), &installed).is_err());
        assert_eq!(fs::read_to_string(&installed).unwrap(), "old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Only Windows refuses to delete or overwrite a running program.
    #[cfg(windows)]
    #[test]
    fn a_running_program_is_replaced() {
        use std::process::{Command, Stdio};

        let dir = temp_dir("running");
        let installed = dir.join("tool.exe");
        fs::copy(std::env::current_exe().unwrap(), &installed).unwrap();
        // The copy waits for the end of its input, see `waits_for_the_end_of_input`.
        let mut running = Command::new(&installed)
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("module_selection::rebuild::program_swap::tests::waits_for_the_end_of_input")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let new = dir.join("new.exe");
        fs::write(&new, "new").unwrap();
        replace_program(&new, &installed).unwrap();
        assert_eq!(fs::read_to_string(&installed).unwrap(), "new");
        assert!(running.try_wait().unwrap().is_none(), "it still runs");

        drop(running.stdin.take());
        running.wait().unwrap();
        remove_leftovers(&installed);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A virus scanner opens a new program without letting others rename it.
    #[cfg(windows)]
    #[test]
    fn a_program_that_is_open_for_a_moment_is_still_installed() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = temp_dir("scanned");
        let installed = dir.join("tool.exe");
        let new = dir.join("new.exe");
        fs::write(&installed, "old").unwrap();
        fs::write(&new, "new").unwrap();
        let open_file = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&new)
            .unwrap();
        let old = installed.clone();
        let scanner = std::thread::spawn(move || {
            // The old program is moved away right before the new one is.
            while old.exists() {
                std::thread::yield_now();
            }
            drop(open_file);
        });
        replace_program(&new, &installed).unwrap();
        scanner.join().unwrap();
        assert_eq!(fs::read_to_string(&installed).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "started by `a_running_program_is_replaced`"]
    fn waits_for_the_end_of_input() {
        io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
    }
}
