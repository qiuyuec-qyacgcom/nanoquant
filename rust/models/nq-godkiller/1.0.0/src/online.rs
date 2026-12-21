use serde::{Deserialize, Serialize};

use crate::error::Result;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceHit {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub published_at: i64,
}

/// Host-provided online access. NanoQuant can inject its existing HTTP/news/AI
/// clients; NQ-Godkiller only depends on this small contract.
pub trait OnlineProvider: Send + Sync {
    fn fetch(&self, url: &str) -> Result<String>;
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SourceHit>>;
}

/// Offline default. Runtime must inject a real provider to satisfy the
/// "network-enabled" capability.
pub struct OfflineProvider;
impl OnlineProvider for OfflineProvider {
    fn fetch(&self, _url: &str) -> Result<String> {
        Err(crate::error::Error::NotFound(
            "online provider not configured".into(),
        ))
    }
    fn search(&self, _query: &str, _limit: usize) -> Result<Vec<SourceHit>> {
        Err(crate::error::Error::NotFound(
            "online provider not configured".into(),
        ))
    }
}
