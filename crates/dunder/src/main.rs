use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dunder::App;
use dunder::admin;
use dunder::box_audit;
use dunder::config::Config;

const EXIT_CODE_AUDIT_NEEDS_PERSON: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
enum AdminCommand {
    Add { pubkey: String, name: String },
    Remove { pubkey: String },
    List,
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run {
        config_path: PathBuf,
    },
    Admin {
        config_path: PathBuf,
        command: AdminCommand,
    },
    BoxAudit {
        config_path: PathBuf,
        database_path: Option<PathBuf>,
        macaroon_path: Option<PathBuf>,
    },
    Help,
}

fn parse_option_value<I, S>(
    flag: &str,
    iter: &mut I,
    slot: &mut Option<PathBuf>,
) -> Result<(), String>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let value = iter
        .next()
        .ok_or_else(|| format!("missing value for {flag}"))?;
    set_option_value(flag, value.as_ref(), slot)
}

fn set_option_value(flag: &str, value: &str, slot: &mut Option<PathBuf>) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("empty value for {flag}"));
    }
    if slot.replace(PathBuf::from(value)).is_some() {
        return Err(format!("duplicate {flag} argument"));
    }
    Ok(())
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut database_path: Option<PathBuf> = None;
    let mut macaroon_path: Option<PathBuf> = None;
    let mut positionals: Vec<String> = Vec::new();

    while let Some(arg) = iter.next() {
        let arg = arg.as_ref();
        // Once `admin <subcommand>` has been parsed, every remaining argument is positional
        // (so e.g. an admin name may start with `-`).
        if positionals.first().map(String::as_str) == Some("admin") && positionals.len() >= 2 {
            positionals.push(arg.to_string());
            continue;
        }
        match arg {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-c" | "--config" => {
                parse_option_value("--config", &mut iter, &mut config_path)?;
            }
            _ if arg.starts_with("--config=") => {
                set_option_value("--config", &arg["--config=".len()..], &mut config_path)?;
            }
            "--database" => {
                parse_option_value("--database", &mut iter, &mut database_path)?;
            }
            _ if arg.starts_with("--database=") => {
                set_option_value(
                    "--database",
                    &arg["--database=".len()..],
                    &mut database_path,
                )?;
            }
            "--macaroon" => {
                parse_option_value("--macaroon", &mut iter, &mut macaroon_path)?;
            }
            _ if arg.starts_with("--macaroon=") => {
                set_option_value(
                    "--macaroon",
                    &arg["--macaroon=".len()..],
                    &mut macaroon_path,
                )?;
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown argument: {arg}"));
            }
            positional => {
                positionals.push(positional.to_string());
            }
        }
    }

    let Some(config_path) = config_path else {
        return Err("missing required argument: --config <path>".to_string());
    };

    if positionals.is_empty() {
        if database_path.is_some() || macaroon_path.is_some() {
            return Err("--database and --macaroon are only valid with `box audit`".to_string());
        }
        return Ok(CliAction::Run { config_path });
    }

    match positionals[0].as_str() {
        "admin" => {
            if database_path.is_some() || macaroon_path.is_some() {
                return Err("--database and --macaroon are only valid with `box audit`".to_string());
            }
            let command = match positionals.get(1).map(String::as_str) {
                Some("add") => {
                    if positionals.len() != 4 {
                        return Err(
                            "usage: dunder --config <path> admin add <pubkey> <name>".to_string()
                        );
                    }
                    AdminCommand::Add {
                        pubkey: positionals[2].clone(),
                        name: positionals[3].clone(),
                    }
                }
                Some("remove") => {
                    if positionals.len() != 3 {
                        return Err(
                            "usage: dunder --config <path> admin remove <pubkey>".to_string()
                        );
                    }
                    AdminCommand::Remove {
                        pubkey: positionals[2].clone(),
                    }
                }
                Some("list") => {
                    if positionals.len() != 2 {
                        return Err("usage: dunder --config <path> admin list".to_string());
                    }
                    AdminCommand::List
                }
                Some(other) => return Err(format!("unknown admin subcommand: {other}")),
                None => return Err("missing admin subcommand (add, remove, list)".to_string()),
            };

            Ok(CliAction::Admin {
                config_path,
                command,
            })
        }
        "box" => match positionals.get(1).map(String::as_str) {
            Some("audit") => {
                if positionals.len() != 2 {
                    return Err(
                        "usage: dunder --config <path> box audit [--database <path>] [--macaroon <path>]"
                            .to_string(),
                    );
                }
                Ok(CliAction::BoxAudit {
                    config_path,
                    database_path,
                    macaroon_path,
                })
            }
            Some(other) => Err(format!("unknown box subcommand: {other}")),
            None => Err("missing box subcommand (audit)".to_string()),
        },
        other => Err(format!("unknown command: {other}")),
    }
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  dunder --config <path>");
    eprintln!("  dunder --config <path> admin add <pubkey> <name>");
    eprintln!("  dunder --config <path> admin remove <pubkey>");
    eprintln!("  dunder --config <path> admin list");
    eprintln!("  dunder --config <path> box audit [--database <path>] [--macaroon <path>]");
}

fn run_admin_command(config: &Config, command: AdminCommand) -> ExitCode {
    let db_path = Path::new(&config.database_path);
    match command {
        AdminCommand::Add { pubkey, name } => match admin::cli_add_admin(db_path, &pubkey, &name) {
            Ok(added) => {
                println!(
                    "Added admin {} ({}) at {}",
                    added.pubkey, added.name, added.created_at
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        AdminCommand::Remove { pubkey } => match admin::cli_remove_admin(db_path, &pubkey) {
            Ok(()) => {
                println!("Removed admin {pubkey}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        AdminCommand::List => match admin::cli_list_admins(db_path) {
            Ok(admins) => {
                if admins.is_empty() {
                    println!("No admins configured.");
                } else {
                    for a in admins {
                        println!("{}\t{}\t{}", a.pubkey, a.created_at, a.name);
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_box_audit(
    config: &Config,
    database_path: Option<&Path>,
    macaroon_path: Option<&Path>,
) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(async move {
        match box_audit::run_audit(config, database_path, macaroon_path).await {
            Ok(report) => {
                print!("{}", report.format_plain_text());
                if report.needs_person() {
                    ExitCode::from(EXIT_CODE_AUDIT_NEEDS_PERSON)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        }
    })
}

fn main() -> ExitCode {
    let action = match parse_args(env::args()) {
        Ok(CliAction::Help) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Ok(action) => action,
        Err(err) => {
            eprintln!("error: {err}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    let config_path = match &action {
        CliAction::Run { config_path }
        | CliAction::Admin { config_path, .. }
        | CliAction::BoxAudit { config_path, .. } => config_path,
        CliAction::Help => return ExitCode::SUCCESS,
    };

    let config = match Config::load_file(config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match action {
        CliAction::Admin { command, .. } => return run_admin_command(&config, command),
        CliAction::BoxAudit {
            database_path,
            macaroon_path,
            ..
        } => {
            return run_box_audit(&config, database_path.as_deref(), macaroon_path.as_deref());
        }
        CliAction::Run { .. } | CliAction::Help => {}
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(async move {
        // The signal handlers are installed before start-up, not after it. A process that
        // runs as PID 1 in a container ignores a signal it has no handler for, so a stop
        // request during a slow start (lnd not answering) would otherwise be ignored until
        // the container runtime gives up and kills the process. Start-up has no await after
        // it spawns the workers, so dropping it here never abandons a running worker.
        let shutdown_signal = wait_for_shutdown_signal();
        tokio::pin!(shutdown_signal);

        let app = tokio::select! {
            started = App::start(config) => match started {
                Ok(app) => app,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            },
            signal = &mut shutdown_signal => {
                return match signal {
                    Ok(()) => {
                        log::info!("shutdown signal received during start-up, stopping");
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("error: signal handler failed: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
        };

        let mut exit_code = ExitCode::SUCCESS;
        if let Err(err) = shutdown_signal.await {
            log::error!("signal handler failed: {err}");
            eprintln!("error: signal handler failed: {err}");
            exit_code = ExitCode::FAILURE;
        } else {
            log::info!("shutdown signal received, stopping");
        }

        if let Err(err) = app.shutdown().await {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }

        exit_code
    })
}

async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => res,
            _ = sigterm.recv() => Ok(()),
        }
    }

    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_flag_and_admin_subcommands() {
        assert_eq!(
            parse_args(["dunder", "--config", "/tmp/c.json"]),
            Ok(CliAction::Run {
                config_path: PathBuf::from("/tmp/c.json")
            })
        );
        assert_eq!(
            parse_args(["dunder", "--config=/tmp/c.json"]),
            Ok(CliAction::Run {
                config_path: PathBuf::from("/tmp/c.json")
            })
        );
        assert_eq!(
            parse_args([
                "dunder",
                "--config",
                "/tmp/c.json",
                "admin",
                "add",
                "02abc",
                "Alice Admin"
            ]),
            Ok(CliAction::Admin {
                config_path: PathBuf::from("/tmp/c.json"),
                command: AdminCommand::Add {
                    pubkey: "02abc".to_string(),
                    name: "Alice Admin".to_string(),
                }
            })
        );
        // Arguments after the subcommand are positional, so names starting with `-` work.
        for dash_name in ["-Alice", "--help", "-c", "-"] {
            assert_eq!(
                parse_args([
                    "dunder",
                    "--config",
                    "/tmp/c.json",
                    "admin",
                    "add",
                    "02abc",
                    dash_name
                ]),
                Ok(CliAction::Admin {
                    config_path: PathBuf::from("/tmp/c.json"),
                    command: AdminCommand::Add {
                        pubkey: "02abc".to_string(),
                        name: dash_name.to_string(),
                    }
                })
            );
        }
        assert_eq!(
            parse_args(["dunder", "-c", "/tmp/c.json", "admin", "remove", "02abc"]),
            Ok(CliAction::Admin {
                config_path: PathBuf::from("/tmp/c.json"),
                command: AdminCommand::Remove {
                    pubkey: "02abc".to_string(),
                }
            })
        );
        assert_eq!(
            parse_args(["dunder", "--config=/tmp/c.json", "admin", "list"]),
            Ok(CliAction::Admin {
                config_path: PathBuf::from("/tmp/c.json"),
                command: AdminCommand::List
            })
        );
        assert!(parse_args(["dunder"]).is_err());
        assert!(parse_args(["dunder", "--bogus"]).is_err());
        assert!(parse_args(["dunder", "--config", "/tmp/c.json", "admin"]).is_err());
        assert!(
            parse_args(["dunder", "--config", "/tmp/c.json", "admin", "add", "02abc"]).is_err()
        );
        assert!(
            parse_args([
                "dunder",
                "--config",
                "/tmp/c.json",
                "admin",
                "list",
                "extra"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_box_audit_subcommand_and_flags() {
        assert_eq!(
            parse_args(["dunder", "--config", "/tmp/c.json", "box", "audit"]),
            Ok(CliAction::BoxAudit {
                config_path: PathBuf::from("/tmp/c.json"),
                database_path: None,
                macaroon_path: None,
            })
        );
        assert_eq!(
            parse_args([
                "dunder",
                "--config=/tmp/c.json",
                "box",
                "audit",
                "--database",
                "/tmp/copy.db",
                "--macaroon",
                "/tmp/audit.macaroon",
            ]),
            Ok(CliAction::BoxAudit {
                config_path: PathBuf::from("/tmp/c.json"),
                database_path: Some(PathBuf::from("/tmp/copy.db")),
                macaroon_path: Some(PathBuf::from("/tmp/audit.macaroon")),
            })
        );
        assert_eq!(
            parse_args([
                "dunder",
                "-c",
                "/tmp/c.json",
                "box",
                "audit",
                "--database=/tmp/copy.db",
                "--macaroon=/tmp/audit.macaroon",
            ]),
            Ok(CliAction::BoxAudit {
                config_path: PathBuf::from("/tmp/c.json"),
                database_path: Some(PathBuf::from("/tmp/copy.db")),
                macaroon_path: Some(PathBuf::from("/tmp/audit.macaroon")),
            })
        );
        // Invalid box invocations and misplaced flags.
        for bad in [
            vec!["dunder", "--config", "/tmp/c.json", "box"],
            vec!["dunder", "--config", "/tmp/c.json", "box", "other"],
            vec!["dunder", "--config", "/tmp/c.json", "box", "audit", "extra"],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--database",
            ],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--database=",
            ],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--macaroon",
            ],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--macaroon=",
            ],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--database",
                "a.db",
                "--database",
                "b.db",
            ],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "box",
                "audit",
                "--macaroon",
                "a.mac",
                "--macaroon",
                "b.mac",
            ],
            vec!["dunder", "--config", "/tmp/c.json", "--database", "a.db"],
            vec!["dunder", "--config", "/tmp/c.json", "--macaroon", "a.mac"],
            vec![
                "dunder",
                "--config",
                "/tmp/c.json",
                "--database",
                "a.db",
                "admin",
                "list",
            ],
        ] {
            assert!(
                parse_args(bad.clone()).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
