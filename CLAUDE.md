# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Workspace

Cargo workspace, edition 2024, MSRV 1.88. Crates under `crates/`:

| Crate | Role |
| --- | --- |
| `modem-metrics-core` | `ModemProvider` trait, `RfMetrics`, `ModemSnapshot`, `Registry` |
| `modem-metrics-modemmanager` | ModemManager via DBus (zbus, system bus) |
| `modem-metrics-at` | Serial AT commands (Quectel, SimCom, Fibocom, Telit) over `tokio-serial` |
| `modem-metrics-netgear` | NETGEAR Nighthawk / MiFi `http://<device>/api/model.json` (ureq, blocking inside spawn_blocking) |
| `modem-metrics-huawei` | Huawei HiLink XML web API `http://<device>/api/...` (ureq + quick-xml, stateful session + adaptive login) |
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

Direct zbus, not `mmcli` shellout (the previous implementation forked per poll). Bootstrap flow per modem (`crates/modem-metrics-modemmanager/src/lib.rs`): enumerate via `ObjectManager` on `/org/freedesktop/ModemManager1`, resolve `ModemProxy` / `Modem3gppProxy` / `SignalProxy` (defined in `proxies.rs`), then call `Signal.Setup(rate)` whenever the modem's `Signal.Rate` reads 0 so the per-tech property dicts (`Lte`, `Nr5g`, ...) actually get refreshed server-side. The rate is checked on every snapshot instead of cached per path: ModemManager forgets it on restart, and the modem can come back at the same DBus path.

### Huawei provider specifics

One `HuaweiProvider` fronts one device; register several with their own `HuaweiConfig` (each carrying its own credentials) for a mixed fleet. The HiLink web API is XML and stateful, so the session machinery lives in `client.rs` while `lib.rs` does field mapping and `xml.rs` flattens each `<response>` document into a `tag -> text` map.

Session lifecycle (`crates/modem-metrics-huawei/src/client.rs`): `GET /api/webserver/SesTokInfo` yields a `SessionID` cookie plus a `__RequestVerificationToken`; both replay on later requests, and the device rotates the token (and sometimes the cookie) on most replies, so every response is harvested for fresh values. Login is adaptive per device: `GET /api/user/state-login` reports whether a login is needed and which `password_type` it wants (0 = base64, 4 = salted SHA-256, encoded by `encode_password` to match huawei-lte-api). Open devices report `State == 0` and skip login entirely. The error envelope `<error><code>N</code></error>` arrives with HTTP 200, so `xml::error_code` inspects the body; `device/information` gates session health while `device/signal` / `net/current-plmn` / `monitoring/status` are tolerated as empty on locked devices. Sessions are not expiry-tracked: `fetch` retries once from a clean session on any failure, which also recovers a rotated-out token.

## Repo conventions

- Conventional Commits, lowercase, scoped by package name (`feat(core):`, `feat(modemmanager)!:`, `feat: add AT-commands and NETGEAR MiFi providers`). See `git log` for the established style.
- Doc comments on public items already explain the *why* (provider design tradeoffs, registry behavior). Match that tone when adding to the public surface; don't restate what the signature already says.
- License: MIT.
