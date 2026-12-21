use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::news::{NewsHeadline, NewsProvider, NewsSnapshot};
use crate::online::{OnlineProvider, SourceHit};
use crate::review::{parse_ai_response, AiReviewResponse, AiReviewer, ReviewPacket};

pub struct ProjectAiReviewer {
    client: Client,
    url: String,
    token: String,
    timeout: Duration,
}

impl ProjectAiReviewer {
    pub fn from_env() -> Result<Self> {
        let base = std::env::var("NQ_GODKILLER_PROJECT_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8899".into());
        let url = format!("{}/api/v1/ai/godkiller-review", base.trim_end_matches('/'));
        let token = std::env::var("NQ_GODKILLER_PROJECT_TOKEN").unwrap_or_default();
        let timeout = std::env::var("NQ_GODKILLER_PROJECT_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);
        Ok(Self {
            client: Client::builder()
                .user_agent("NanoQuant-NQ-Godkiller/1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| Error::Review(e.to_string()))?,
            url,
            token,
            timeout: Duration::from_secs(timeout),
        })
    }
}

impl AiReviewer for ProjectAiReviewer {
    fn review(&self, packet: &ReviewPacket) -> Result<AiReviewResponse> {
        let mut request = self
            .client
            .post(&self.url)
            .timeout(self.timeout)
            .json(&serde_json::json!({"packet": packet}));
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        let response = request
            .send()
            .map_err(|e| Error::Review(format!("?? AI ??????: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().map_err(|e| Error::Review(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(Error::Review(format!(
                "?? AI ?? HTTP {status}: {}",
                crate::review::take_chars(&text, 300)
            )));
        }
        let value: Value = serde_json::from_str(&text)?;
        let body = value.get("response").cloned().unwrap_or(value);
        let response: AiReviewResponse = serde_json::from_value(body)?;
        if response.summary.is_empty() {
            return parse_ai_response(&text);
        }
        Ok(response)
    }
}

pub struct HttpNewsProvider {
    client: Client,
    base: String,
    api_key: String,
    limit: usize,
    timeout: Duration,
    poll_interval: Duration,
    cache: Mutex<Option<(Instant, NewsSnapshot)>>,
}

impl HttpNewsProvider {
    pub fn from_env() -> Result<Self> {
        let base = std::env::var("NQ_GODKILLER_NEWS_URL")
            .unwrap_or_else(|_| "https://api.1ms.news".into());
        let api_key = std::env::var("NQ_GODKILLER_NEWS_KEY").unwrap_or_default();
        let limit = std::env::var("NQ_GODKILLER_NEWS_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(80);
        let timeout = std::env::var("NQ_GODKILLER_NEWS_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15);
        // Default mirrors NanoQuant `engine.cycle_interval_sec` (15 seconds).
        // The host must pass the live value via `with_poll_interval` after
        // reading ????-????-?????-????.
        let poll = 15;
        Ok(Self {
            client: Client::builder()
                .user_agent("NanoQuant-NQ-Godkiller/1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| Error::Review(e.to_string()))?,
            base,
            api_key,
            limit,
            timeout: Duration::from_secs(timeout),
            poll_interval: Duration::from_secs(poll.max(1)),
            cache: Mutex::new(None),
        })
    }

    /// Host passes `engine.cycle_interval_sec` from ????-????-?????-???? here.
    pub fn with_poll_interval(mut self, seconds: u64) -> Self {
        self.poll_interval = Duration::from_secs(seconds.max(1));
        self
    }
}

impl NewsProvider for HttpNewsProvider {
    fn snapshot(&self) -> NewsSnapshot {
        if let Ok(guard) = self.cache.lock() {
            if let Some((at, snapshot)) = guard.as_ref() {
                if at.elapsed() < self.poll_interval {
                    return snapshot.clone();
                }
            }
        }
        match self.fetch() {
            Ok(snapshot) => {
                if let Ok(mut guard) = self.cache.lock() {
                    *guard = Some((Instant::now(), snapshot.clone()));
                }
                snapshot
            }
            Err(error) => {
                eprintln!("nq-godkiller news: {error}");
                NewsSnapshot::default()
            }
        }
    }
}

impl HttpNewsProvider {
    fn fetch(&self) -> Result<NewsSnapshot> {
        let url = format!("{}/v1/news", self.base.trim_end_matches('/'));
        let mut request = self.client.get(url).timeout(self.timeout).query(&[
            ("limit", self.limit.to_string()),
            ("fields", "compact".into()),
        ]);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .map_err(|e| Error::Review(format!("新闻请求失败: {e}")))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .map_err(|e| Error::Review(format!("新闻响应读取失败: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(Error::Review(format!("新闻 HTTP {status}")));
        }
        let value: Value = serde_json::from_str(&text)?;
        let items = value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut symbols: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        let mut headlines = Vec::new();
        let mut market_sum = 0.0;
        let mut market_n = 0.0;
        for item in items {
            let sentiment = parse_sentiment(
                item.get("sentiment")
                    .and_then(Value::as_str)
                    .unwrap_or("neutral"),
            );
            let importance = item
                .get("importance")
                .and_then(Value::as_f64)
                .unwrap_or(1.0)
                .clamp(0.1, 5.0);
            market_sum += sentiment * importance;
            market_n += importance;
            if let Some(list) = item.get("symbols").and_then(Value::as_array) {
                for symbol in list.iter().filter_map(Value::as_str) {
                    let entry = symbols.entry(symbol.to_string()).or_insert((0.0, 0.0));
                    entry.0 += sentiment * importance;
                    entry.1 += importance;
                }
            }
            headlines.push(NewsHeadline {
                title: item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                summary: item
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sentiment,
                importance,
                published_at: item.get("ts").and_then(Value::as_i64).unwrap_or(0),
                symbols: item
                    .get("symbols")
                    .and_then(Value::as_array)
                    .map(|v| {
                        v.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                url: item
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(NewsSnapshot {
            as_of: crate::now_ms(),
            market_sentiment: if market_n > 0.0 {
                (market_sum / market_n).clamp(-1.0, 1.0)
            } else {
                0.0
            },
            symbols: symbols
                .into_iter()
                .map(|(k, (sum, weight))| {
                    (
                        k,
                        if weight > 0.0 {
                            (sum / weight).clamp(-1.0, 1.0)
                        } else {
                            0.0
                        },
                    )
                })
                .collect(),
            headlines,
        })
    }
}

fn parse_sentiment(value: &str) -> f64 {
    match value.to_ascii_lowercase().as_str() {
        "positive" | "bullish" | "good" => 1.0,
        "negative" | "bearish" | "bad" => -1.0,
        _ => 0.0,
    }
}

pub struct HttpOnlineProvider {
    client: Client,
    timeout: Duration,
}

impl HttpOnlineProvider {
    pub fn new() -> Result<Self> {
        let timeout = std::env::var("NQ_GODKILLER_ONLINE_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);
        Ok(Self {
            client: Client::builder()
                .user_agent("NanoQuant-NQ-Godkiller/1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| Error::Review(e.to_string()))?,
            timeout: Duration::from_secs(timeout),
        })
    }
}

impl OnlineProvider for HttpOnlineProvider {
    fn fetch(&self, url: &str) -> Result<String> {
        let response = self
            .client
            .get(url)
            .timeout(self.timeout)
            .send()
            .map_err(|e| Error::Review(format!("??????: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().map_err(|e| Error::Review(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(Error::Review(format!("???? HTTP {status}: {url}")));
        }
        Ok(text)
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<SourceHit>> {
        // GitHub API works without a key and gives reproducible research sources.
        let response = self
            .client
            .get("https://api.github.com/search/repositories")
            .timeout(self.timeout)
            .query(&[("q", query), ("per_page", &limit.to_string() as &str)])
            .header("Accept", "application/vnd.github+json")
            .send()
            .map_err(|e| Error::Review(format!("??????: {e}")))?;
        if response.status().is_success() {
            let value: Value = response.json().map_err(|e| Error::Review(e.to_string()))?;
            let mut out = Vec::new();
            if let Some(items) = value.get("items").and_then(Value::as_array) {
                for item in items.iter().take(limit) {
                    if let Some(url) = item.get("html_url").and_then(Value::as_str) {
                        out.push(SourceHit {
                            title: item
                                .get("full_name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            url: url.to_string(),
                            snippet: item
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            published_at: 0,
                        });
                    }
                }
            }
            return Ok(out);
        }
        self.search_duckduckgo(query, limit)
    }
}

impl HttpOnlineProvider {
    fn search_duckduckgo(&self, query: &str, limit: usize) -> Result<Vec<SourceHit>> {
        let response = self
            .client
            .get("https://api.duckduckgo.com/")
            .timeout(self.timeout)
            .query(&[
                ("q", query),
                ("format", "json"),
                ("no_html", "1"),
                ("skip_disambig", "1"),
            ])
            .send()
            .map_err(|e| Error::Review(format!("??????: {e}")))?;
        let value: Value = response.json().map_err(|e| Error::Review(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(url) = value
            .get("AbstractURL")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            out.push(SourceHit {
                title: value
                    .get("AbstractText")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                url: url.to_string(),
                snippet: String::new(),
                published_at: 0,
            });
        }
        if let Some(topics) = value.get("RelatedTopics").and_then(Value::as_array) {
            collect_topics(topics, &mut out, limit);
        }
        out.truncate(limit);
        Ok(out)
    }
}

fn collect_topics(topics: &[Value], out: &mut Vec<SourceHit>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    for topic in topics {
        if out.len() >= limit {
            return;
        }
        if let Some(items) = topic.get("Topics").and_then(Value::as_array) {
            collect_topics(items, out, limit);
            continue;
        }
        if let Some(url) = topic.get("FirstURL").and_then(Value::as_str) {
            out.push(SourceHit {
                title: topic
                    .get("Text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                url: url.to_string(),
                snippet: String::new(),
                published_at: 0,
            });
        }
    }
}
