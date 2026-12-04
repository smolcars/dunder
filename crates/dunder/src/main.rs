use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use dunder::App;
use dunder::config::Config;

enum CliAction {
    Run { config_path: PathBuf },
    Help,
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    let mut config_path: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-c" | "--config" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}"))?;
                let value = value.as_ref();
                if value.is_empty() {
                    return Err(format!("empty value for {arg}"));
                }
                if config_path.replace(PathBuf::from(value)).is_some() {
                    return Err("duplicate --config argument".to_string());
                }
            }
            _ if arg.starts_with("--config=") => {
                let value = &arg["--config=".len()..];
                if value.is_empty() {
                    return Err("empty value for --config".to_string());
                }
                if config_path.replace(PathBuf::from(value)).is_some() {
                    return Err("duplicate --config argument".to_string());
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let Some(config_path) = config_path else {
        return Err("missing required argument: --config <path>".to_string());
    };

    Ok(CliAction::Run { config_path })
}

fn print_usage() {
    eprintln!("Usage: dunder --config <path>");
}

fn main() -> ExitCode {
    let config_path = match parse_args(env::args()) {
        Ok(CliAction::Help) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Run { config_path }) => config_path,
        Err(err) => {
            eprintln!("error: {err}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    let config = match Config::load_file(&config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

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
        let app = match App::start(config).await {
            Ok(app) => app,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        };

        let mut exit_code = ExitCode::SUCCESS;
        if let Err(err) = wait_for_shutdown_signal().await {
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
    fn parses_config_flag_forms() {
        assert!(matches!(
            parse_args(["dunder", "--config", "/tmp/c.json"]),
            Ok(CliAction::Run { config_path }) if config_path == std::path::Path::new("/tmp/c.json")
        ));
        assert!(matches!(
            parse_args(["dunder", "--config=/tmp/c.json"]),
            Ok(CliAction::Run { config_path }) if config_path == std::path::Path::new("/tmp/c.json")
        ));
        assert!(parse_args(["dunder"]).is_err());
        assert!(parse_args(["dunder", "--bogus"]).is_err());
    }
}
