//! `modem-metrics-probe` — emit one JSON object per line on stdout.
//!
//! Every line carries a `kind` tag so a single stream can multiplex
//! the four kinds of telemetry this binary surfaces:
//!
//! - `kind: "snapshot"` — RF metrics from a `ModemProvider`.
//! - `kind: "location"` — GPS / cell-id from a `LocationProvider`.
//! - `kind: "iface"` — link counters from `iface-metrics`.
//! - `kind: "scan"` — 3GPP operator scan from a `NetworkScanProvider`.
//!   Scans are slow (10–40 s); they run once before the poll loop.

use std::time::Duration;

use modem_metrics_core::registry::Registry;
use serde::Serialize;
use tokio::signal;
use tokio::time::{MissedTickBehavior, interval};

#[cfg(feature = "gps")]
use modem_metrics_core::location::DynLocationProvider;
#[cfg(feature = "scan")]
use modem_metrics_core::scan::NetworkScanProvider;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");
    let do_scan = args.iter().any(|a| a == "--scan");
    let do_gps = args.iter().any(|a| a == "--gps");
    let do_iface = args.iter().any(|a| a == "--iface");
    let period_ms: u64 = args
        .iter()
        .position(|a| a == "--interval-ms")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(1000);
    let at_devices: Vec<String> = collect_multi(&args, "--at-device");
    let mifi_urls: Vec<String> = collect_multi(&args, "--mifi-url");
    // Each `--huawei-device` is `url[,username,password]`, so a single flag
    // carries this device's own credentials. Repeat the flag (with different
    // urls and, where needed, different logins) to front a mixed fleet.
    let huawei_devices: Vec<String> = collect_multi(&args, "--huawei-device");
    let gps_at_devices: Vec<String> = collect_multi(&args, "--at-gps-device");
    let iface_only: Vec<String> = collect_multi(&args, "--iface-only");

    let mut registry = Registry::new();

    #[cfg(feature = "modemmanager")]
    let mm_provider = std::sync::Arc::new(modem_metrics_modemmanager::ModemManagerProvider::new());
    #[cfg(feature = "modemmanager")]
    {
        register(
            &mut registry,
            mm_provider.clone() as modem_metrics_core::DynProvider,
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

    #[cfg(feature = "huawei")]
    {
        for spec in &huawei_devices {
            let cfg = parse_huawei_spec(spec);
            register(
                &mut registry,
                std::sync::Arc::new(modem_metrics_huawei::HuaweiProvider::new(cfg)),
                "huawei",
            );
        }
    }

    // Silence unused-variable warnings when a provider feature is off.
    let _ = (&at_devices, &mifi_urls, &gps_at_devices, &huawei_devices);

    let names = registry.list_available().await?;
    if names.is_empty() && !do_iface {
        eprintln!("no providers available on this system");
        std::process::exit(2);
    }
    eprintln!("modem providers: {}", names.join(", "));

    // Optional scan pass — runs once, then either exits (--once) or
    // moves into the regular poll loop. Done up front so a hung MM
    // doesn't take down the snapshot stream.
    #[cfg(feature = "scan")]
    if do_scan {
        run_scan(&mm_provider).await;
    }
    #[cfg(not(feature = "scan"))]
    if do_scan {
        eprintln!("--scan requested but binary built without `scan` feature");
    }

    // Optional GPS providers — built lazily so a missing device path
    // doesn't crash startup.
    #[cfg(feature = "gps")]
    let gps_providers: Vec<DynLocationProvider> = gps_providers_from(&mm_provider, &gps_at_devices);
    #[cfg(not(feature = "gps"))]
    let _gps_providers: Vec<()> = Vec::new();
    #[cfg(feature = "gps")]
    if do_gps {
        let active: Vec<_> = futures_check_available(&gps_providers).await;
        eprintln!("location providers: {}", active.join(", "));
    }
    #[cfg(not(feature = "gps"))]
    if do_gps {
        eprintln!("--gps requested but binary built without `gps` feature");
    }

    // iface-metrics collector. Default filters: skip lo + DOWN.
    #[cfg(feature = "iface")]
    let iface_collector = {
        let mut c = iface_metrics::Collector::new();
        if !iface_only.is_empty() {
            c = c.only(iface_only.clone());
        }
        c
    };
    #[cfg(not(feature = "iface"))]
    let _iface_collector: () = ();
    #[cfg(not(feature = "iface"))]
    let _ = &iface_only;
    #[cfg(not(feature = "iface"))]
    if do_iface {
        eprintln!("--iface requested but binary built without `iface` feature");
    }

    if once {
        emit_snapshots(&registry).await;
        #[cfg(feature = "gps")]
        if do_gps {
            emit_locations(&gps_providers).await;
        }
        #[cfg(feature = "iface")]
        if do_iface {
            emit_ifaces(&iface_collector).await;
        }
        return Ok(());
    }

    let mut tick = interval(Duration::from_millis(period_ms));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                emit_snapshots(&registry).await;
                #[cfg(feature = "gps")]
                if do_gps {
                    emit_locations(&gps_providers).await;
                }
                #[cfg(feature = "iface")]
                if do_iface {
                    emit_ifaces(&iface_collector).await;
                }
            }
            _ = signal::ctrl_c() => return Ok(()),
        }
    }
}

#[derive(Serialize)]
struct Tagged<'a, T: Serialize> {
    kind: &'a str,
    #[serde(flatten)]
    payload: &'a T,
}

fn print_tagged<T: Serialize>(kind: &str, payload: &T) {
    match serde_json::to_string(&Tagged { kind, payload }) {
        Ok(line) => println!("{line}"),
        Err(e) => tracing::warn!(error = %e, "serialize {kind}"),
    }
}

async fn emit_snapshots(r: &Registry) {
    for s in r.snapshot_all().await {
        print_tagged("snapshot", &s);
    }
}

#[cfg(feature = "gps")]
async fn emit_locations(providers: &[DynLocationProvider]) {
    for p in providers {
        if !p.available().await {
            continue;
        }
        match p.snapshot_all().await {
            Ok(snaps) => {
                for s in snaps {
                    print_tagged("location", &s);
                }
            }
            Err(e) => tracing::warn!(provider = p.name(), error = %e, "location snapshot_all"),
        }
    }
}

#[cfg(feature = "iface")]
async fn emit_ifaces(c: &iface_metrics::Collector) {
    match c.collect_all().await {
        Ok(snaps) => {
            for s in snaps {
                print_tagged("iface", &s);
            }
        }
        Err(e) => tracing::warn!(error = %e, "iface collect_all"),
    }
}

#[cfg(feature = "scan")]
async fn run_scan(mm: &std::sync::Arc<modem_metrics_modemmanager::ModemManagerProvider>) {
    use modem_metrics_core::ModemProvider;
    let modems = match mm.list().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "scan: list modems");
            return;
        }
    };
    for info in modems {
        match mm.scan(&info.id).await {
            Ok(operators) => {
                #[derive(Serialize)]
                struct ScanResult {
                    modem_id: modem_metrics_core::ModemId,
                    operators: Vec<modem_metrics_core::scan::OperatorScan>,
                }
                print_tagged(
                    "scan",
                    &ScanResult {
                        modem_id: info.id.clone(),
                        operators,
                    },
                );
            }
            Err(e) => tracing::warn!(modem = %info.id, error = %e, "scan failed"),
        }
    }
}

#[cfg(feature = "gps")]
fn gps_providers_from(
    mm_provider: &std::sync::Arc<modem_metrics_modemmanager::ModemManagerProvider>,
    at_devices: &[String],
) -> Vec<DynLocationProvider> {
    let mut out: Vec<DynLocationProvider> = Vec::new();
    let _ = mm_provider; // kept for symmetry; MM-GPS is its own provider
    out.push(std::sync::Arc::new(
        modem_metrics_gps::ModemManagerLocationProvider::new(),
    ));
    for dev in at_devices {
        let cfg = modem_metrics_gps::AtLocationConfig::new(dev);
        out.push(std::sync::Arc::new(
            modem_metrics_gps::AtLocationProvider::new(cfg),
        ));
    }
    out
}

#[cfg(feature = "gps")]
async fn futures_check_available(providers: &[DynLocationProvider]) -> Vec<&'static str> {
    let mut out = Vec::new();
    for p in providers {
        if p.available().await {
            out.push(p.name());
        }
    }
    out
}

#[allow(dead_code)] // unused when no provider feature is enabled
fn register(
    registry: &mut Registry,
    provider: modem_metrics_core::DynProvider,
    name: &'static str,
) {
    if let Err(e) = registry.push(provider) {
        tracing::warn!(provider = name, error = %e, "provider rejected (claim conflict?)");
    }
}

/// Parse a `--huawei-device` spec of the form `url[,username,password]`.
/// URLs carry no commas, so a plain comma split cleanly separates the
/// optional per-device credentials. A lone password (`url,,pass`) defaults
/// the username to `admin`, the Huawei factory default.
#[cfg(feature = "huawei")]
fn parse_huawei_spec(spec: &str) -> modem_metrics_huawei::HuaweiConfig {
    let mut parts = spec.splitn(3, ',');
    let url = parts.next().unwrap_or("").trim();
    let username = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let password = parts.next().map(str::trim).filter(|s| !s.is_empty());

    let cfg = modem_metrics_huawei::HuaweiConfig::new(url);
    match (username, password) {
        (_, Some(pass)) => cfg.with_credentials(username.unwrap_or("admin"), pass),
        _ => cfg,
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
