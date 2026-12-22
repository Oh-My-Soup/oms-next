//! Gives a program the folders of a user that exists only for one test.

#![allow(
    dead_code,
    reason = "which functions a test program uses depends on the enabled features"
)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Let `command` run for a user with this home directory.
pub(crate) fn set_home<'a>(command: &'a mut Command, home: &Path) -> &'a mut Command {
    command
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        // Windows takes the folders from these.
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"))
}

/// The default config file of this user.
pub(crate) fn config_path(home: &Path) -> PathBuf {
    let config_home = if cfg!(windows) {
        home.join("AppData").join("Roaming")
    } else {
        home.join(".config")
    };
    config_home.join("oms-next").join("config.toml")
}
