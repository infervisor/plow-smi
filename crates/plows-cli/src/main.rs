//! Plow SMI — Unified GPU management CLI.
//!
//! Single binary providing (`plow-smi` alone opens `top`):
//!   plow-smi export   — Start Prometheus metrics exporter
//!   plow-smi top      — Interactive TUI GPU monitor
//!   plow-smi ctl      — GPU power & clock control (NVIDIA + AMD)

mod cmd_export;

use std::ffi::OsString;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "plow-smi",
    version,
    about = "Plow SMI — Professional GPU observability & control toolkit",
    long_about = "Unified binary for GPU monitoring, metrics export, and power control.\n\n\
                  Running plow-smi with no subcommand opens the terminal monitor (top).\n\n\
                  Subcommands:\n\
                  • export  — Start Prometheus metrics HTTP server\n\
                  • top     — Interactive terminal GPU dashboard\n\
                  • ctl     — GPU power/clock control operations (NVIDIA + AMD)"
)]
struct Cli {
    /// With no subcommand, `plow-smi` opens the terminal monitor (`top`).
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Prometheus metrics exporter server
    Export(plows_exporter::config::Config),

    /// Interactive terminal GPU monitor (htop for GPUs)
    Top,

    /// GPU power & clock control
    #[command(subcommand)]
    Ctl(plows_ctl::cli::Commands),
}

/// Rewrite legacy flat `plow-smi ctl nvidia-list` spellings to the canonical
/// `nvidia list` tree shared with `plows-ctl`.
fn canonicalize_ctl_args(args: &mut Vec<OsString>) {
    if args.get(1).and_then(|a| a.to_str()) != Some("ctl") {
        return;
    }
    let Some(name) = args.get(2).and_then(|a| a.to_str()) else {
        return;
    };
    let Some((vendor, rest)) = ["nvidia", "amd", "apple", "intel"]
        .into_iter()
        .find_map(|v| Some((v, name.strip_prefix(v)?.strip_prefix('-')?)))
        .filter(|(_, rest)| !rest.is_empty())
    else {
        return;
    };
    let rest = rest.to_owned();
    args[2] = vendor.into();
    args.insert(3, rest.into());
}

fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    canonicalize_ctl_args(&mut args);
    Cli::try_parse_from(args)
}

fn main() -> anyhow::Result<()> {
    let cli = parse_cli(std::env::args_os()).unwrap_or_else(|e| e.exit());
    let command = cli.command.unwrap_or(Commands::Top);
    let log_level = match &command {
        Commands::Export(config) => config.log_level.as_str(),
        _ => "warn",
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| log_level.into()),
        )
        .init();

    match command {
        Commands::Export(config) => cmd_export::run(config),

        Commands::Top => plows_top::run().map_err(|e| anyhow::anyhow!("{e}")),

        Commands::Ctl(ctl) => plows_ctl::cli::run_command(ctl),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use plows_ctl::cli::{Commands as CtlCommands, NvidiaCommands};
    use plows_ctl::OutputFormat;

    #[test]
    fn unified_cli_exposes_export_and_control_features() {
        Cli::command().debug_assert();
        assert!(parse_cli(["plow-smi", "export", "--interval", "0"]).is_err());
        for args in [
            vec!["plow-smi", "ctl", "capabilities"],
            vec!["plow-smi", "ctl", "apply", "--dry-run"],
            vec!["plow-smi", "ctl", "cpu", "info"],
        ] {
            assert!(parse_cli(args).is_ok());
        }
    }

    #[test]
    fn flat_ctl_names_accept_format_flags() {
        let cli = parse_cli([
            "plow-smi",
            "ctl",
            "nvidia-set-power-limit",
            "0",
            "--watts",
            "250",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Ctl(CtlCommands::Nvidia(
                NvidiaCommands::SetPowerLimit {
                    gpu: 0,
                    watts: 250,
                    format: OutputFormat::Json,
                }
            )))
        ));
        for args in [
            vec!["plow-smi", "ctl", "nvidia-list", "--format", "json"],
            vec!["plow-smi", "ctl", "amd-info", "0", "--format", "json"],
            vec!["plow-smi", "ctl", "apple-info", "--format", "json"],
            vec!["plow-smi", "ctl", "intel-list", "--format", "json"],
            vec!["plow-smi", "ctl", "nvidia", "list", "--format", "json"],
        ] {
            assert!(parse_cli(args).is_ok());
        }
    }

    #[test]
    fn no_subcommand_opens_top_and_help_still_works() {
        assert!(parse_cli(["plow-smi"]).unwrap().command.is_none());
        assert!(matches!(
            parse_cli(["plow-smi", "top"]).unwrap().command,
            Some(Commands::Top)
        ));
        let help = parse_cli(["plow-smi", "--help"]).err().unwrap();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
