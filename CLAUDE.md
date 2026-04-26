# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Workspace

Cargo workspace, edition 2024, MSRV 1.88. Five crates under `crates/`:

| Crate | Role |
| --- | --- |
| `modem-metrics-core` | `ModemProvider` trait, `RfMetrics`, `ModemSnapshot`, `Registry` |
| `modem-metrics-modemmanager` | ModemManager via DBus (zbus, system bus) |
| `modem-metrics-at` | Serial AT commands (Quectel, SimCom, Fibocom, Telit) over `tokio-serial` |
| `modem-metrics-netgear` | NETGEAR Nighthawk / MiFi `http://<device>/api/model.json` (ureq, blocking inside spawn_blocking) |
| `modem-metrics-cli` | `modem-metrics-probe` binary, NDJSON to stdout |

Every workspace dep lives in the root `Cargo.toml` `[workspace.dependencies]`. New deps go there first, then are referenced as `dep = { workspace = true }` from the consuming crate.

## Common commands

```
cargo build                                 # default features: modemmanager only
cargo build -p modem-metrics-cli --features all-providers
cargo test                                  # workspace; registry tests live in core
cargo test -p modem-metrics-core registry::tests::dedupes_by_imei_keeping_first_provider
cargo clippy --workspace --all-targets
cargo fmt --all
cargo run -p modem-metrics-cli -- --interval-ms 1000
cargo run -p modem-metrics-cli --features all-providers -- \
    --at-device /dev/ttyUSB2 --mifi-url http://192.168.1.1 --once
```

The CLI binary is named `modem-metrics-probe` (not `modem-metrics-cli`). Logging uses `RUST_LOG` via `tracing-subscriber::EnvFilter`, default `info`.

## Architecture: things that need reading multiple files to grasp

### Provider feature flags live in the CLI, not core

`modem-metrics-cli/Cargo.toml` gates each provider behind a feature (`modemmanager`, `at`, `netgear`, plus `all-providers`). `default = ["modemmanager"]`. The `main.rs` registration blocks are wrapped in `#[cfg(feature = "...")]`. When adding a new provider crate, mirror this pattern: workspace dep, optional in CLI, gated registration block, add to `all-providers`.

### Registry has two non-obvious behaviors

Both implemented in `crates/modem-metrics-core/src/registry.rs`, both with tests in the same file.

1. **Exclusive device claims.** `ModemProvider::exclusive_claims()` returns paths the provider needs sole access to (e.g. `/dev/ttyUSB2`, `/dev/cdc-wdm0`). `Registry::push` rejects any provider whose claims overlap an earlier one. Order of registration is priority. HTTP backends (MiFi) claim nothing. AT and ModemManager often fight over the same character device, which is what this prevents.

2. **IMEI based dedup.** A single physical modem often appears through multiple providers (ModemManager + raw AT on the same Quectel). `Registry::snapshot_all` collapses by IMEI, keeping the first-registered provider's snapshot. Snapshots without an IMEI pass through untouched, so dedup is opt in via populating `ModemInfo::imei`.

### Provider conventions

- `available()` returns `false` when the backend is genuinely absent (DBus down, daemon not installed, port missing). The registry skips unavailable providers silently per poll instead of logging on every tick.
- Unknown numeric fields stay `None`, never zero. Consumers treat `None` as "unknown".
- Vendor specific data that doesn't fit the common schema goes into `RfMetrics::extras` (a `BTreeMap<String, serde_json::Value>`) rather than being dropped or forced into the core type.
- `ModemId` should be IMEI when available so it survives reconnects, falling back to a provider-specific stable string (DBus path, device path).
- Providers should be cheap to clone: wrap state in `Arc` (see `ModemManagerProvider` for the pattern with `OnceCell<Connection>` and `Mutex<HashSet>`).

### ModemManager provider specifics

Direct zbus, not `mmcli` shellout (the previous implementation forked per poll). Bootstrap flow per modem (`crates/modem-metrics-modemmanager/src/lib.rs`): enumerate via `ObjectManager` on `/org/freedesktop/ModemManager1`, resolve `ModemProxy` / `Modem3gppProxy` / `SignalProxy` (defined in `proxies.rs`), then call `Signal.Setup(rate)` once per modem path so the per-tech property dicts (`Lte`, `Nr5g`, ...) actually get refreshed server-side. The "primed" set is cached on the provider so `Signal.Setup` only runs once per modem path per process lifetime.

## Repo conventions

- Conventional Commits, lowercase, scoped by package name (`feat(core):`, `feat(modemmanager)!:`, `feat: add AT-commands and NETGEAR MiFi providers`). See `git log` for the established style.
- Doc comments on public items already explain the *why* (provider design tradeoffs, registry behavior). Match that tone when adding to the public surface; don't restate what the signature already says.
- License: MIT.
