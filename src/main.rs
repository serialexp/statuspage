use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use reqwest::Client;
use tracing_subscriber::EnvFilter;

use statuspage::banner::load_banner;
use statuspage::cache::TimelineCache;
use statuspage::config::{Config, DEFAULT_LISTEN};
use statuspage::routes::{AppState, router};

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    config: PathBuf,
    listen: String,
    vm_url: Option<String>,
    state_file: Option<PathBuf>,
    banner_max_stale_secs: Option<u64>,
    check_config: bool,
}

fn parse_cli_args(args: &[String]) -> anyhow::Result<CliArgs> {
    let mut config = std::env::var("STATUSPAGE_CONFIG").ok().map(PathBuf::from);
    let mut listen = std::env::var("STATUSPAGE_LISTEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_LISTEN.to_string());
    let mut vm_url = std::env::var("STATUSPAGE_VM_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let mut state_file = std::env::var("STATUSPAGE_STATE_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut banner_max_stale_secs = None;
    let mut check_config = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--config requires a path");
                };
                config = Some(PathBuf::from(val));
            }
            "--listen" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--listen requires an address");
                };
                listen = val.clone();
            }
            "--vm-url" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--vm-url requires a URL");
                };
                vm_url = Some(val.clone());
            }
            "--state-file" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--state-file requires a path");
                };
                state_file = Some(PathBuf::from(val));
            }
            "--banner-max-stale-secs" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--banner-max-stale-secs requires an integer");
                };
                let parsed: u64 = val
                    .parse()
                    .with_context(|| format!("invalid --banner-max-stale-secs value {val:?}"))?;
                if parsed == 0 {
                    bail!("--banner-max-stale-secs must be > 0");
                }
                banner_max_stale_secs = Some(parsed);
            }
            "--check-config" => {
                check_config = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: statuspage --config <path> [--listen <addr>] [--vm-url <url>] [--state-file <path>] [--banner-max-stale-secs <secs>] [--check-config]"
                );
                std::process::exit(0);
            }
            unknown => bail!("unknown argument: {unknown}"),
        }
        i += 1;
    }

    let Some(config) = config else {
        bail!("--config <path> (or STATUSPAGE_CONFIG) is required");
    };

    Ok(CliArgs {
        config,
        listen,
        vm_url,
        state_file,
        banner_max_stale_secs,
        check_config,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (log_writer, _log_guard) = tracing_appender::non_blocking(std::io::stdout());
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("statuspage=info")),
        )
        .with_writer(log_writer)
        .init();

    let args: Vec<String> = std::env::args().collect();
    let cli = parse_cli_args(&args)?;

    let (config, assets) = Config::from_file(&cli.config)?;
    if cli.check_config {
        println!(
            "config ok: {} ({} groups, {} services)",
            config.site.title,
            config.groups.len(),
            config.all_services().count()
        );
        return Ok(());
    }

    let vm_url = cli.vm_url.unwrap_or_else(|| config.metrics.url.clone());
    let banner_max_stale_secs = cli
        .banner_max_stale_secs
        .unwrap_or(config.banner.max_stale_secs);
    let admin_token = std::env::var(&config.banner.admin_token_env)
        .ok()
        .filter(|t| !t.is_empty());
    if admin_token.is_none() {
        tracing::warn!(
            "{} unset — POST /api/incidents disabled (503)",
            config.banner.admin_token_env
        );
    }

    let banner = cli.state_file.as_deref().and_then(load_banner);
    let client = Client::builder()
        .timeout(config.metrics.request_timeout())
        .user_agent(concat!("statuspage/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let state = Arc::new(AppState {
        config,
        assets,
        client,
        vm_url,
        banner: Mutex::new(banner),
        admin_token,
        state_file: cli.state_file,
        banner_max_stale_secs,
        page_cache: Mutex::new(None),
        last_vm_snapshot: Mutex::new(None),
        history_cache: Mutex::new(None),
        timeline_cache: Mutex::new(TimelineCache::default()),
    });

    let app = router(state);
    tracing::info!("listening on {}", cli.listen);
    let listener = tokio::net::TcpListener::bind(&cli.listen).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
