//! `/copy`: gives a text to a clipboard program of the system.

use std::{env, path::Path, time::Duration};

use oms_confinement::{StdioConfig, StdioMode, default_search_path, spawn_clean_env};
use oms_frontend_tui::InteractiveRuntimeUpdate;
use tokio::{io::AsyncWriteExt as _, sync::mpsc, time::timeout};

use super::ui::{Ui, grouped};
use crate::tool_config::find_configured_program;

/// Longest wait for one program to take the text.
const PROGRAM_LIMIT: Duration = Duration::from_secs(3);

/// What the programs need to find the desktop of the user. API keys in the environment stay here.
const PASSED_ENV: [&str; 8] = [
    "DISPLAY",
    "HOME",
    "WAYLAND_DISPLAY",
    "WSLENV",
    "WSL_DISTRO_NAME",
    "WSL_INTEROP",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
];

/// A program that puts its standard input into the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClipboardProgram {
    name: &'static str,
    args: &'static [&'static str],
}

const WL_COPY: ClipboardProgram = ClipboardProgram {
    name: "wl-copy",
    args: &["--type", "text/plain;charset=utf-8"],
};
const XCLIP: ClipboardProgram = ClipboardProgram {
    name: "xclip",
    args: &["-selection", "clipboard", "-in"],
};
const XSEL: ClipboardProgram = ClipboardProgram {
    name: "xsel",
    args: &["--clipboard", "--input"],
};
const PBCOPY: ClipboardProgram = ClipboardProgram {
    name: "pbcopy",
    args: &[],
};
const CLIP: ClipboardProgram = ClipboardProgram {
    name: "clip.exe",
    args: &[],
};

/// Copy each text that comes from the interface, until the interface is gone.
pub(super) async fn run_clipboard(mut texts: mpsc::Receiver<String>, ui: Ui) {
    while let Some(text) = texts.recv().await {
        match copy(&text).await {
            Some(program) => {
                let count = grouped(text.chars().count() as u64);
                ui.success(
                    "COPY",
                    format!("Copied the last answer ({count} characters) with `{program}`."),
                )
                .await;
            }
            None => {
                ui.send(InteractiveRuntimeUpdate::CopyViaTerminal(text))
                    .await;
            }
        }
    }
}

/// Give the text to the first program that takes it. `None` if there is none.
async fn copy(text: &str) -> Option<&'static str> {
    let variable = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
    let mut passed: Vec<(String, String)> = PASSED_ENV
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), variable(name)?)))
        .collect();
    passed.push(("PATH".to_owned(), default_search_path()));
    // Without it `pbcopy` does not read the text as UTF-8.
    passed.push(("LC_CTYPE".to_owned(), "UTF-8".to_owned()));

    for program in programs(|name| variable(name).is_some()) {
        let Ok(path) = find_configured_program(program.name) else {
            continue;
        };
        let input = encode(program, text);
        if give(&path, program.args, &passed, &input, PROGRAM_LIMIT).await {
            return Some(program.name);
        }
    }
    None
}

/// The programs that can reach the clipboard of the user, the best one first.
fn programs(is_set: impl Fn(&str) -> bool) -> Vec<ClipboardProgram> {
    if cfg!(any(windows, target_os = "macos")) {
        // They would use the clipboard of this computer, but the user sits at another one.
        if is_set("SSH_CONNECTION") || is_set("SSH_TTY") {
            return Vec::new();
        }
        return vec![if cfg!(windows) { CLIP } else { PBCOPY }];
    }
    let mut programs = Vec::new();
    if is_set("WAYLAND_DISPLAY") {
        programs.push(WL_COPY);
    }
    if is_set("DISPLAY") {
        programs.extend([XCLIP, XSEL]);
    }
    if is_set("WSL_DISTRO_NAME") {
        programs.push(CLIP);
    }
    programs
}

/// `clip.exe` reads text as UTF-16 or in the old code page of the system. Only ASCII is the same in
/// all of them.
fn encode(program: ClipboardProgram, text: &str) -> Vec<u8> {
    if program == CLIP && !text.is_ascii() {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    } else {
        text.as_bytes().to_vec()
    }
}

/// Run `program` with `input`. Returns whether it reported success in time.
///
/// The text is never an argument, so other users do not see it in the list of processes, and it
/// cannot be taken for an option.
async fn give(
    program: &Path,
    args: &[&str],
    env: &[(String, String)],
    input: &[u8],
    limit: Duration,
) -> bool {
    // A program that stays in the background to serve the text would keep a pipe open.
    let streams = StdioConfig::Custom {
        stdin: StdioMode::Piped,
        stdout: StdioMode::Null,
        stderr: StdioMode::Null,
    };
    let Ok(mut process) = spawn_clean_env(program, args, None, env, streams) else {
        return false;
    };
    let Some(mut stdin) = process.take_stdin() else {
        return false;
    };
    // If the time is over, dropping the process kills it.
    timeout(limit, async {
        stdin.write_all(input).await?;
        stdin.shutdown().await?;
        drop(stdin);
        process.wait().await
    })
    .await
    .is_ok_and(|ended| ended.is_ok_and(|status| status.success()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clipboard_that_the_user_can_reach_is_used() {
        let found = |set: &[&str]| programs(|name| set.contains(&name));
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(found(&[]).len(), 1);
            assert_eq!(found(&["SSH_CONNECTION"]), []);
        } else {
            assert_eq!(found(&["SSH_CONNECTION"]), []);
            assert_eq!(found(&["DISPLAY"]), [XCLIP, XSEL]);
            assert_eq!(
                found(&["DISPLAY", "WAYLAND_DISPLAY"]),
                [WL_COPY, XCLIP, XSEL]
            );
            assert_eq!(found(&["WSL_DISTRO_NAME"]), [CLIP]);
        }
    }

    #[test]
    fn only_the_program_of_windows_gets_utf_16() {
        assert_eq!(encode(CLIP, "ab"), b"ab");
        assert_eq!(encode(CLIP, "é"), [0xE9, 0x00]);
        assert_eq!(encode(XCLIP, "é"), "é".as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_gets_the_text_but_not_the_environment_and_cannot_hang() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let dir = env::temp_dir().join(format!("oms-next-clipboard-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let env = [
            ("PATH".to_owned(), default_search_path()),
            ("OUT".to_owned(), dir.to_str().unwrap().to_owned()),
        ];
        let long = Duration::from_secs(20);

        // The background process outlives the program, as that of `wl-copy` does.
        let good = script(
            "good",
            "cat > \"$OUT/text\"; env > \"$OUT/env\"; printf %s \"$*\" > \"$OUT/args\"; sleep 5 &",
        );
        let text = "--help $(id)\n`x` é";
        assert!(give(&good, &["-in"], &env, text.as_bytes(), long).await);
        assert_eq!(fs::read_to_string(dir.join("text")).unwrap(), text);
        assert_eq!(fs::read_to_string(dir.join("args")).unwrap(), "-in");
        let passed = fs::read_to_string(dir.join("env")).unwrap();
        assert!(!passed.contains("CARGO"), "{passed}");

        let bad = script("bad", "cat > /dev/null; exit 1");
        assert!(!give(&bad, &[], &env, b"text", long).await);
        let hanging = script("hanging", "exec sleep 60");
        assert!(!give(&hanging, &[], &env, b"text", Duration::from_millis(50)).await);
        assert!(!give(&dir.join("missing"), &[], &env, b"text", long).await);
        fs::remove_dir_all(&dir).unwrap();
    }
}
