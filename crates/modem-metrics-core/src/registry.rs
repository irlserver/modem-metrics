//! Composition of multiple [`crate::ModemProvider`]s into one view.
//!
//! Two non-obvious behaviours worth calling out:
//!
//! ## Exclusive device claims
//!
//! Some providers (ModemManager, raw QMI, AT-over-serial) compete for
//! exclusive access to the same kernel character device. Two of them
//! targeting `/dev/cdc-wdm0` simultaneously is a guaranteed bad time —
//! ModemManager will refuse to talk after raw QMI grabs the port, or
//! vice versa. [`Registry::push`] refuses to register a provider whose
//! [`crate::ModemProvider::exclusive_claims`] overlap any earlier
//! provider's claims. Order of registration = priority.
//!
//! ## IMEI-based dedup
//!
//! A single modem can surface through multiple providers — e.g. a
//! Quectel EM9191 is visible via ModemManager *and* via raw AT. Both
//! will report a snapshot, but they refer to the same physical radio.
//! [`Registry::snapshot_all`] dedupes by IMEI after collection, keeping
//! the first-registered (highest-priority) provider's version. Snapshots
//! with no IMEI are passed through untouched — dedup is opt-in by the
//! provider populating `ModemInfo::imei`.

use std::collections::HashSet;
use std::sync::Arc;

use futures::future::join_all;

use crate::{DynProvider, Error, ModemProvider, ModemSnapshot, Result};

/// Collection of providers queried as one. Providers that fail are logged and
/// skipped; a single bad backend never blocks the healthy ones.
#[derive(Default, Clone)]
pub struct Registry {
    providers: Vec<DynProvider>,
    /// Per-provider exclusive claims, kept aligned with `providers` for
    /// conflict detection on subsequent `push`es.
    claims: Vec<Vec<String>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a provider, taking ownership. Returns an error if the
    /// provider's [`ModemProvider::exclusive_claims`] overlap any earlier
    /// provider's claims.
    pub fn push(&mut self, provider: DynProvider) -> Result<()> {
        let new_claims = provider.exclusive_claims();
        for (i, existing) in self.claims.iter().enumerate() {
            for claim in &new_claims {
                if existing.iter().any(|c| c == claim) {
                    let earlier = self
                        .providers
                        .get(i)
                        .map(|p| p.name())
                        .unwrap_or("?");
                    return Err(Error::Unavailable(
                        provider.name(),
                        format!("device '{claim}' already claimed by earlier provider '{earlier}'"),
                    ));
                }
            }
        }
        self.claims.push(new_claims);
        self.providers.push(provider);
        Ok(())
    }

    /// Builder-style push. Logs a warning and skips the provider on claim
    /// conflict rather than panicking, so a slightly-misconfigured stack
    /// still boots with whatever providers *did* register cleanly.
    pub fn with<P: ModemProvider>(mut self, provider: P) -> Self {
        if let Err(e) = self.push(Arc::new(provider)) {
            tracing::warn!(error = %e, "provider skipped");
        }
        self
    }

    pub fn providers(&self) -> &[DynProvider] {
        &self.providers
    }

    /// Query every provider concurrently and merge their output. Duplicate
    /// snapshots (same IMEI) are collapsed to the first-registered
    /// provider's version. Snapshots without an IMEI pass through unchanged.
    pub async fn snapshot_all(&self) -> Vec<ModemSnapshot> {
        // Gather per-provider results *in registration order* so dedup
        // preserves priority. We can't use join_all's output order directly
        // because it's not guaranteed; use enumerated indices instead.
        let futs = self.providers.iter().enumerate().map(|(idx, p)| {
            let p = Arc::clone(p);
            async move {
                if !p.available().await {
                    return (idx, Vec::new());
                }
                match p.snapshot_all().await {
                    Ok(v) => (idx, v),
                    Err(e) => {
                        tracing::warn!(provider = p.name(), error = %e, "snapshot_all failed");
                        (idx, Vec::new())
                    }
                }
            }
        });
        let mut per_provider: Vec<(usize, Vec<ModemSnapshot>)> = join_all(futs).await;
        per_provider.sort_by_key(|(idx, _)| *idx);

        let mut seen_imeis: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for (_idx, snaps) in per_provider {
            for snap in snaps {
                if let Some(imei) = snap.info.imei.as_ref()
                    && !seen_imeis.insert(imei.clone())
                {
                    tracing::debug!(
                        imei,
                        provider = %snap.info.provider,
                        "dropped duplicate snapshot (earlier provider wins)"
                    );
                    continue;
                }
                out.push(snap);
            }
        }
        out
    }

    pub async fn list_available(&self) -> Result<Vec<&'static str>> {
        let mut out = Vec::new();
        for p in &self.providers {
            if p.available().await {
                out.push(p.name());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModemId, ModemInfo, ModemSnapshot, RfMetrics};
    use async_trait::async_trait;
    use std::time::SystemTime;

    struct FakeProvider {
        name: &'static str,
        claims: Vec<String>,
        snapshots: Vec<ModemSnapshot>,
    }

    #[async_trait]
    impl ModemProvider for FakeProvider {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn list(&self) -> Result<Vec<ModemInfo>> {
            Ok(self.snapshots.iter().map(|s| s.info.clone()).collect())
        }
        async fn snapshot(&self, id: &ModemId) -> Result<ModemSnapshot> {
            self.snapshots
                .iter()
                .find(|s| &s.info.id == id)
                .cloned()
                .ok_or_else(|| Error::Parse("not found".into()))
        }
        async fn snapshot_all(&self) -> Result<Vec<ModemSnapshot>> {
            Ok(self.snapshots.clone())
        }
        fn exclusive_claims(&self) -> Vec<String> {
            self.claims.clone()
        }
    }

    fn make_snap(provider: &str, imei: Option<&str>, id: &str) -> ModemSnapshot {
        ModemSnapshot {
            info: ModemInfo {
                id: ModemId(id.into()),
                provider: provider.into(),
                manufacturer: None,
                model: None,
                imei: imei.map(str::to_string),
                iccid: None,
                interface: None,
                object_path: None,
            },
            metrics: RfMetrics::default(),
            at: SystemTime::now(),
        }
    }

    #[tokio::test]
    async fn dedupes_by_imei_keeping_first_provider() {
        let mm = FakeProvider {
            name: "mm",
            claims: vec![],
            snapshots: vec![make_snap("mm", Some("IMEI-1"), "path-a")],
        };
        let at = FakeProvider {
            name: "at",
            claims: vec![],
            // Same IMEI — should be deduped out.
            snapshots: vec![make_snap("at", Some("IMEI-1"), "/dev/ttyUSB2")],
        };
        let mut reg = Registry::new();
        reg.push(Arc::new(mm)).unwrap();
        reg.push(Arc::new(at)).unwrap();
        let snaps = reg.snapshot_all().await;
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].info.provider, "mm");
    }

    #[tokio::test]
    async fn passes_through_snapshots_without_imei() {
        let p1 = FakeProvider {
            name: "p1",
            claims: vec![],
            snapshots: vec![make_snap("p1", None, "path-a")],
        };
        let p2 = FakeProvider {
            name: "p2",
            claims: vec![],
            snapshots: vec![make_snap("p2", None, "path-b")],
        };
        let mut reg = Registry::new();
        reg.push(Arc::new(p1)).unwrap();
        reg.push(Arc::new(p2)).unwrap();
        let snaps = reg.snapshot_all().await;
        assert_eq!(snaps.len(), 2);
    }

    #[test]
    fn push_rejects_overlapping_claims() {
        let first = FakeProvider {
            name: "mm",
            claims: vec!["/dev/cdc-wdm0".into()],
            snapshots: vec![],
        };
        let second = FakeProvider {
            name: "at",
            claims: vec!["/dev/cdc-wdm0".into()],
            snapshots: vec![],
        };
        let mut reg = Registry::new();
        reg.push(Arc::new(first)).unwrap();
        let err = reg.push(Arc::new(second)).unwrap_err();
        assert!(format!("{err}").contains("/dev/cdc-wdm0"));
        assert_eq!(reg.providers().len(), 1);
    }

    #[test]
    fn with_logs_on_conflict_rather_than_panic() {
        let a = FakeProvider {
            name: "mm",
            claims: vec!["/dev/cdc-wdm0".into()],
            snapshots: vec![],
        };
        let b = FakeProvider {
            name: "at",
            claims: vec!["/dev/cdc-wdm0".into()],
            snapshots: vec![],
        };
        let reg = Registry::new().with(a).with(b);
        // Second provider was skipped silently by `with`.
        assert_eq!(reg.providers().len(), 1);
    }
}
