# modem-metrics

Pluggable cellular modem RF metrics for Rust streaming stacks.

A small trait crate plus one or more provider crates. Consumers wire the providers they need at compile time and poll a `Registry` for snapshots (RSRP, RSRQ, SINR, registration state, operator, bands, cell id, vendor extras).

## Crates

| Crate | Role |
| --- | --- |
| `modem-metrics-core` | `ModemProvider` trait, `RfMetrics`, `ModemSnapshot`, `Registry` |
| `modem-metrics-modemmanager` | Provider backed by ModemManager via `mmcli --output-json` |
| `modem-metrics-cli` | Small `modem-metrics-probe` binary that polls every provider and emits NDJSON |

Each provider is a separate crate so consumers opt in only to the backends they actually need. Unknown or vendor-specific fields flow through `RfMetrics::extras` instead of being lost.

## Quick start

```rust
use std::sync::Arc;
use modem_metrics_core::registry::Registry;
use modem_metrics_modemmanager::ModemManagerProvider;

let mut r = Registry::new();
r.push(Arc::new(ModemManagerProvider::new()));
let snapshots = r.snapshot_all().await;
```

## Probe binary

```
cargo run -p modem-metrics-cli -- --interval-ms 1000
cargo run -p modem-metrics-cli -- --once
```

Emits one JSON object per modem per tick on stdout.

## Adding a provider

1. New crate `modem-metrics-<vendor>`.
2. Implement `modem_metrics_core::ModemProvider`.
3. Consumers add it to the `Registry`.

Providers should:
* Return `false` from `available()` when the backend is not present (missing binary, daemon down, bus unreachable) so the registry can skip them quietly.
* Populate `ModemInfo::id` with something stable across polls (IMEI when available).
* Leave unknown numeric fields as `None`, not zero.

## License

MIT.
