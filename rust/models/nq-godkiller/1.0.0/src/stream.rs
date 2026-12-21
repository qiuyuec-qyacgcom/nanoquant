use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::review::{ReviewDecision, ReviewPacket};
use crate::types::{ClosedTrade, Reflection, SymbolDecision, TradeIntent};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionEvent {
    Signal {
        decision: SymbolDecision,
    },
    ReviewRequest {
        packet: ReviewPacket,
    },
    ReviewResult {
        packet: ReviewPacket,
        decision: ReviewDecision,
        raw: serde_json::Value,
    },
    AiReviewPassed {
        intent: TradeIntent,
        decision: ReviewDecision,
    },
    Close {
        trade: ClosedTrade,
    },
    Reflection {
        reflection: Reflection,
    },
}

impl DecisionEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Signal { .. } => "signal",
            Self::ReviewRequest { .. } => "review_request",
            Self::ReviewResult { .. } => "review_result",
            Self::AiReviewPassed { .. } => "ai_review_passed",
            Self::Close { .. } => "close",
            Self::Reflection { .. } => "reflection",
        }
    }
}

pub trait DecisionSink: Send + Sync {
    fn emit(&self, event: &DecisionEvent) -> Result<()>;
}

pub struct JsonlSink {
    path: PathBuf,
    file: Mutex<File>,
}

impl JsonlSink {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            file: Mutex::new(file),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl DecisionSink for JsonlSink {
    fn emit(&self, event: &DecisionEvent) -> Result<()> {
        let line = serde_json::to_string(event)?;
        let mut file = self.file.lock().map_err(|_| {
            crate::error::Error::Io(std::io::Error::other("decision stream lock poisoned"))
        })?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    }
}

#[derive(Default)]
pub struct MemorySink {
    events: Mutex<Vec<DecisionEvent>>,
}

impl MemorySink {
    pub fn events(&self) -> Vec<DecisionEvent> {
        self.events.lock().map(|v| v.clone()).unwrap_or_default()
    }
    pub fn len(&self) -> usize {
        self.events.lock().map(|v| v.len()).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl DecisionSink for MemorySink {
    fn emit(&self, event: &DecisionEvent) -> Result<()> {
        self.events
            .lock()
            .map_err(|_| {
                crate::error::Error::Io(std::io::Error::other("memory sink lock poisoned"))
            })?
            .push(event.clone());
        Ok(())
    }
}
