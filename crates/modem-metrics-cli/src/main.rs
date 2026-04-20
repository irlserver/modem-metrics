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

    let mut registry = Registry::new();
    #[cfg(feature = "modemmanager")]
    {
        registry
            .push(std::sync::Arc::new(
                modem_metrics_modemmanager::ModemManagerProvider::new(),
            ))
            .expect("first provider cannot conflict");
    }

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
