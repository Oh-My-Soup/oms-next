//! Finds the programs that the user configured by name or path.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use oms_platform_user::home_dir;

#[cfg(unix)]
use self::unix as system;
#[cfg(windows)]
use self::windows as system;

/// Absolute path of a configured command, looked up in `PATH` if it is only a name.
pub(super) fn find_configured_program(command: &str) -> Result<PathBuf, String> {
    find_program(
        command,
        home_dir().as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

/// Absolute path of a configured command. A relative path is refused: what it names would depend
/// on the workspace.
fn find_program(
    command: &str,
    home: Option<&Path>,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(rest) = command.strip_prefix("~/") {
        let home = home.ok_or_else(|| format!("`{command}`: the home directory is not known"))?;
        let path = home.join(rest);
        return system::executable(&path)
            .ok_or_else(|| format!("`{}` is not an executable file", path.display()));
    }
    let path = Path::new(command);
    if path.is_absolute() {
        return system::executable(path)
            .ok_or_else(|| format!("`{command}` is not an executable file"));
    }
    if command.is_empty() || command.contains(system::PATH_CHARACTERS) {
        return Err(format!(
            "`{command}` must be a program name, or a path that is absolute or starts with `~/`"
        ));
    }
    env::split_paths(search_path.unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| system::executable(&dir.join(command)))
        .ok_or_else(|| format!("`{command}` was not found in `PATH`"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn commands_are_found_in_path_but_never_relative_to_the_workspace() {
        let dir = env::temp_dir().join(format!("oms-next-lookup-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file_name = if cfg!(windows) { "tool.cmd" } else { "tool" };
        let program = dir.join(file_name);
        fs::write(&program, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(dir.join("notes.txt"), "").unwrap();

        let missing = dir.join("missing");
        let search_path = env::join_paths([Path::new("relative"), &missing, &dir]).unwrap();
        let found = find_program("tool", None, Some(&search_path));
        assert_eq!(found.as_ref(), Ok(&program));
        assert_eq!(
            find_program("~/tool", Some(&dir), None).as_ref(),
            Ok(&program)
        );
        assert_eq!(
            find_program(program.to_str().unwrap(), None, None).as_ref(),
            Ok(&program)
        );

        let folder = dir.to_str().unwrap();
        let absent = missing.to_str().unwrap();
        for command in [
            "./tool",
            "bin/tool",
            "",
            folder,
            absent,
            "~/none",
            "notes.txt",
        ] {
            assert!(
                find_program(command, Some(&dir), Some(&search_path)).is_err(),
                "{command}"
            );
        }
        #[cfg(windows)]
        for command in [r"bin\tool", "C:tool", r"\tool"] {
            assert!(
                find_program(command, Some(&dir), Some(&search_path)).is_err(),
                "{command}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
