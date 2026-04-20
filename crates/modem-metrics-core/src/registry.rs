//! Minimal registry for composing multiple [`ModemProvider`]s.

use std::sync::Arc;

use futures::future::join_all;

use crate::{DynProvider, ModemProvider, ModemSnapshot, Result};

/// Collection of providers queried as one. Providers that fail are logged and
/// skipped; a single bad backend never blocks the healthy ones.
#[derive(Default, Clone)]
pub struct Registry {
    providers: Vec<DynProvider>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with<P: ModemProvider>(mut self, provider: P) -> Self {
        self.providers.push(Arc::new(provider));
        self
    }

    pub fn push(&mut self, provider: DynProvider) {
        self.providers.push(provider);
    }

    pub fn providers(&self) -> &[DynProvider] {
        &self.providers
    }

    /// Query every provider concurrently, concatenating all snapshots. Providers
    /// marked unavailable are skipped silently.
    pub async fn snapshot_all(&self) -> Vec<ModemSnapshot> {
        let futs = self.providers.iter().map(|p| {
            let p = Arc::clone(p);
            async move {
                if !p.available().await {
                    return Vec::new();
                }
                match p.snapshot_all().await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(provider = p.name(), error = %e, "snapshot_all failed");
                        Vec::new()
                    }
                }
            }
        });
        join_all(futs).await.into_iter().flatten().collect()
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
