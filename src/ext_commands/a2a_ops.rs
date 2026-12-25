//! Opt-in `oms-next a2a` CLI runner forwarding to `oms-a2a`'s full A2A v1.0.1 + v0.3.0
//! client, server, and OMS mesh gateway CLI (`--features a2a`).

#![forbid(unsafe_code)]

use crate::config::OmsResult;

/// Execute an `oms-next a2a ...` command via `oms-a2a` when compiled, or return a clear
/// lean-build enable hint otherwise.
pub async fn run_a2a_cmd(args: &[String]) -> OmsResult<()> {
    #[cfg(feature = "a2a")]
    {
        use std::io::{self, Write as _};

        use clap::{Parser as _, error::ErrorKind};

        let mut command_args = Vec::with_capacity(args.len().saturating_add(1));
        command_args.push("oms-a2a".to_owned());
        command_args.extend(args.iter().cloned());

        let cli = match oms_a2a::cli::Cli::try_parse_from(&command_args) {
            Ok(parsed) => parsed,
            Err(err) => {
                if matches!(
                    err.kind(),
                    ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
                ) {
                    let mut stdout = io::stdout().lock();
                    write!(stdout, "{err}")
                        .map_err(|io_err| format!("failed writing a2a output: {io_err}"))?;
                    return Ok(());
                }
                return Err(err.to_string());
            }
        };

        // Pass unlocked `io::Stdout` (locks per `write`/`flush`) so no stdout mutex is held across `.await`.
        let mut stdout = io::stdout();
        Box::pin(oms_a2a::cli::execute_cli(cli, &mut stdout))
            .await
            .map_err(|err| err.public_message())
    }
    #[cfg(not(feature = "a2a"))]
    {
        let _ = args;
        Err(crate::modules::format_enable_hint("a2a", None))
    }
}
