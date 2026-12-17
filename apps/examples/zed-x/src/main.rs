#![forbid(unsafe_code)]

use std::{env, net::Ipv4Addr, ops::RangeInclusive, path::PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use teka_zed_x::service::{Config, Service};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = 8011)]
    port: u16,
}

fn directory(variable: &str, fallback: &str) -> PathBuf {
    env::var_os(variable).map_or_else(|| fallback.into(), PathBuf::from)
}

fn ports(value: &str) -> Result<RangeInclusive<u16>> {
    let (start, end) = value.split_once('-').context("expected FIRST-LAST")?;
    let range = start.parse()?..=end.parse()?;
    anyhow::ensure!(!range.is_empty(), "the port range is empty");
    Ok(range)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let service = Service::new(Config {
        state_dir: directory("STATE_DIRECTORY", "/var/lib/teka-zed-x"),
        runtime_dir: directory("RUNTIME_DIRECTORY", "/run/teka-zed-x"),
        runtime_url: env::var("TEKA_RUNTIME_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".into()),
        rtc_ports: env::var("ZED_X_RTC_PORTS")
            .ok()
            .map(|value| ports(&value).context("ZED_X_RTC_PORTS"))
            .transpose()?,
    });
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, args.port)).await?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    service.start_discovery();
    let shutdown = service.clone();
    axum::serve(listener, service.router())
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => (),
                _ = interrupt.recv() => (),
            }
            shutdown.close().await;
        })
        .await?;
    Ok(())
}
