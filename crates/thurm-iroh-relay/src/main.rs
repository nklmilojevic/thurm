use std::process::ExitCode;

use clap::Parser as _;
use thurm_iroh_relay::{Cli, ResolvedConfig, spawn_server};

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

    let mut server = match spawn_server(&cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("thurm-iroh-relay: failed to start: {e}");
            return ExitCode::FAILURE;
        }
    };

    log::info!(
        "thurm-iroh-relay listening (http={:?}, https={:?}, quic={:?})",
        server.http_addr(),
        server.https_addr(),
        server.quic_addr()
    );

    wait_for_shutdown_or_exit(&mut server).await;

    log::info!("thurm-iroh-relay shutting down");
    if let Err(e) = server.shutdown().await {
        log::warn!("thurm-iroh-relay shutdown error: {e}");
    }
    ExitCode::SUCCESS
}

async fn wait_for_shutdown_or_exit(server: &mut iroh_relay::server::Server) {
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
            _ = tokio::signal::ctrl_c() => {}
            _ = term_fut => {}
            res = server.join() => {
                if let Err(e) = res {
                    log::error!("thurm-iroh-relay supervisor exited with error: {e}");
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {}
            res = server.join() => {
                if let Err(e) = res {
                    log::error!("thurm-iroh-relay supervisor exited with error: {e}");
                }
            }
        }
    }
}
