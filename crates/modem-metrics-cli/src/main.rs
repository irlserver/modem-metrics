use std::time::Duration;

use modem_metrics_core::registry::Registry;
use tokio::signal;
use tokio::time::{MissedTickBehavior, interval};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");
    let period_ms: u64 = args
        .iter()
        .position(|a| a == "--interval-ms")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(1000);
    let at_devices: Vec<String> = collect_multi(&args, "--at-device");
    let mifi_urls: Vec<String> = collect_multi(&args, "--mifi-url");

    let mut registry = Registry::new();
    #[cfg(feature = "modemmanager")]
    {
        register(
            &mut registry,
            std::sync::Arc::new(modem_metrics_modemmanager::ModemManagerProvider::new()),
            "modemmanager",
        );
    }
    #[cfg(feature = "at")]
    {
        for dev in &at_devices {
            let cfg = modem_metrics_at::AtProviderConfig::new(dev);
            register(
                &mut registry,
                std::sync::Arc::new(modem_metrics_at::AtProvider::new(cfg)),
                "at",
            );
        }
    }
    #[cfg(feature = "netgear")]
    {
        for url in &mifi_urls {
            let cfg = modem_metrics_netgear::NetgearConfig::new(url.clone());
            register(
                &mut registry,
                std::sync::Arc::new(modem_metrics_netgear::NetgearProvider::new(cfg)),
                "netgear-mifi",
            );
        }
    }
    // Silence unused-variable warnings when a provider feature is off.
    let _ = &at_devices;
    let _ = &mifi_urls;

    let names = registry.list_available().await?;
    if names.is_empty() {
        eprintln!("no providers available on this system");
        std::process::exit(2);
    }
    eprintln!("providers: {}", names.join(", "));

    if once {
        emit(&registry).await;
        return Ok(());
    }

    let mut tick = interval(Duration::from_millis(period_ms));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => emit(&registry).await,
            _ = signal::ctrl_c() => return Ok(()),
        }
    }
}

async fn emit(r: &Registry) {
    for s in r.snapshot_all().await {
        match serde_json::to_string(&s) {
            Ok(line) => println!("{line}"),
            Err(e) => tracing::warn!(error = %e, "serialize snapshot"),
        }
    }
}

fn register(
    registry: &mut Registry,
    provider: modem_metrics_core::DynProvider,
    name: &'static str,
) {
    if let Err(e) = registry.push(provider) {
        tracing::warn!(provider = name, error = %e, "provider rejected (claim conflict?)");
    }
}

/// Collect every occurrence of `--flag value` pair from the CLI args.
/// Multi-valued flags (e.g. `--at-device /dev/ttyUSB2 --at-device /dev/ttyUSB6`)
/// let operators add several modems from the command line.
fn collect_multi(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag
            && let Some(value) = iter.next()
        {
            out.push(value.clone());
        }
    }
    out
}
