//! Private filesystem fixtures for actual-binary startup measurements.

use std::{fs, path::PathBuf, process::Command};

use tempfile::TempDir;

use crate::PerfError;

const TOOL_FILE: &str = "benchmark.txt";
const TOOL_CONTENT: &str = "oms-perf-local-tool-ok";
const WARM_CONFIG: &[u8] = b"theme = \"amethyst\"\ncomposer_shape = \"box\"\n";

pub(super) struct StartupFixture {
    _root: TempDir,
    home: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) data_dir: PathBuf,
}

impl StartupFixture {
    pub(super) fn new(label: &str) -> Result<Self, PerfError> {
        let root = tempfile::Builder::new()
            .prefix(&format!("oms-perf-{label}-"))
            .tempdir()
            .map_err(|source| PerfError::operation("create startup fixture", source))?;
        let home = root.path().join("home");
        let config_home = root.path().join("config");
        let data_home = root.path().join("xdg-data");
        let workspace = root.path().join("workspace");
        let data_dir = root.path().join("oms-data");
        for dir in [&home, &config_home, &data_home, &workspace, &data_dir] {
            fs::create_dir(dir).map_err(|source| {
                PerfError::operation("create startup fixture directory", source)
            })?;
        }
        fs::write(workspace.join(TOOL_FILE), TOOL_CONTENT)
            .map_err(|source| PerfError::operation("write startup tool fixture", source))?;
        Ok(Self {
            _root: root,
            home,
            config_home,
            data_home,
            workspace,
            data_dir,
        })
    }

    pub(super) fn install_warm_config(&self) -> Result<(), PerfError> {
        let path = self.warm_config_path();
        let parent = path.parent().ok_or_else(|| PerfError::Workload {
            context: "prepare warm startup config",
            detail: "config path had no parent".to_owned(),
        })?;
        fs::create_dir(parent).map_err(|source| {
            PerfError::operation("create warm startup config directory", source)
        })?;
        fs::write(&path, WARM_CONFIG)
            .map_err(|source| PerfError::operation("write warm startup config", source))
    }

    pub(super) fn assert_warm_config(&self) -> Result<(), PerfError> {
        let path = self.warm_config_path();
        let bytes = fs::read(&path)
            .map_err(|source| PerfError::operation("read primed warm startup config", source))?;
        if bytes.is_empty() || bytes != WARM_CONFIG {
            return Err(PerfError::Workload {
                context: "validate primed warm startup state",
                detail: format!(
                    "{} did not contain the expected non-empty persistent OMS configuration",
                    path.display()
                ),
            });
        }
        Ok(())
    }

    pub(super) fn isolate(&self, command: &mut Command) {
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .current_dir(&self.workspace);
    }

    fn warm_config_path(&self) -> PathBuf {
        self.config_home.join("oms-next").join("config.toml")
    }
}

pub(super) const fn tool_file() -> &'static str {
    TOOL_FILE
}

pub(super) const fn tool_content() -> &'static str {
    TOOL_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_fixture_contains_real_nonempty_oms_config() {
        let fixture = StartupFixture::new("warm-state").expect("fixture");
        let path = fixture.warm_config_path();
        assert!(!path.exists());
        fixture.install_warm_config().expect("install config");
        fixture.assert_warm_config().expect("validate config");
        let text = fs::read_to_string(path).expect("read config");
        assert!(text.contains("composer_shape = \"box\""));
        assert_ne!(text.trim(), "");
    }

    #[test]
    fn fixture_instances_keep_cold_state_separate() {
        let cold_a = StartupFixture::new("cold-a").expect("cold fixture A");
        let cold_b = StartupFixture::new("cold-b").expect("cold fixture B");
        assert_ne!(cold_a.data_dir, cold_b.data_dir);
        assert_ne!(cold_a.config_home, cold_b.config_home);
        assert!(!cold_a.warm_config_path().exists());
        assert!(!cold_b.warm_config_path().exists());
    }
}
