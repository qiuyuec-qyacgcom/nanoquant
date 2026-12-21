use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewsHeadline {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub sentiment: f64,
    #[serde(default)]
    pub importance: f64,
    #[serde(default)]
    pub published_at: i64,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NewsSnapshot {
    #[serde(default)]
    pub as_of: i64,
    #[serde(default)]
    pub market_sentiment: f64,
    #[serde(default)]
    pub symbols: BTreeMap<String, f64>,
    #[serde(default)]
    pub headlines: Vec<NewsHeadline>,
}

impl NewsSnapshot {
    pub fn sentiment(&self, symbol: &str) -> f64 {
        self.symbols
            .get(symbol)
            .copied()
            .unwrap_or(self.market_sentiment)
            .clamp(-1.0, 1.0)
    }
    pub fn to_json(&self) -> Value {
        json!({
            "as_of": self.as_of,
            "market_sentiment": self.market_sentiment,
            "headlines": self.headlines.iter().take(8).collect::<Vec<_>>(),
        })
    }
    pub fn merge(&mut self, other: NewsSnapshot) {
        if other.as_of >= self.as_of {
            self.as_of = other.as_of;
            self.market_sentiment = other.market_sentiment;
        }
        for (symbol, value) in other.symbols {
            self.symbols.insert(symbol, value);
        }
        self.headlines.extend(other.headlines);
        if self.headlines.len() > 200 {
            self.headlines
                .sort_by_key(|h| std::cmp::Reverse(h.published_at));
            self.headlines.truncate(200);
        }
    }
}

pub trait NewsProvider: Send + Sync {
    fn snapshot(&self) -> NewsSnapshot;
}
