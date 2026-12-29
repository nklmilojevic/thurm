use std::process::ExitCode;

use clap::Parser as _;
use thurm_iroh_relay::{Cli, ResolvedConfig, RunningRelay, spawn_server};

enum ExitReason {
    Signal,
    SupervisorExited(Result<(), String>),
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();
    let cfg = match ResolvedConfig::from_cli(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("thurm-iroh-relay: configuration error: {e}");
            return ExitCode::from(2);
        }
    };

    let mut relay = match spawn_server(&cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("thurm-iroh-relay: failed to start: {e}");
            return ExitCode::FAILURE;
        }
    };

    log::info!(
        "thurm-iroh-relay listening (http={:?}, https={:?}, quic={:?})",
        relay.http_addr(),
        relay.https_addr(),
        relay.quic_addr()
    );

    match wait_for_shutdown_or_exit(&mut relay).await {
        ExitReason::Signal => {
            log::info!("thurm-iroh-relay shutting down");
            if let Err(e) = relay.shutdown().await {
                log::error!("thurm-iroh-relay shutdown error: {e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        ExitReason::SupervisorExited(Ok(())) => {
            log::error!("thurm-iroh-relay supervisor exited unexpectedly without a signal");
            ExitCode::FAILURE
        }
        ExitReason::SupervisorExited(Err(e)) => {
            log::error!("thurm-iroh-relay supervisor exited with error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn wait_for_shutdown_or_exit(relay: &mut RunningRelay) -> ExitReason {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let term_fut = async {
            match sigterm.as_mut() {
                Some(s) => {
                    let _ = s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => ExitReason::Signal,
            _ = term_fut => ExitReason::Signal,
            res = relay.join() => ExitReason::SupervisorExited(res),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => ExitReason::Signal,
            res = relay.join() => ExitReason::SupervisorExited(res),
        }
    }
}
