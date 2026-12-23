//! 1ms.news REST/SSE 客户端与数据模型。

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewsItem {
    pub id: i64,
    #[serde(default)]
    pub ts: i64,
    #[serde(default)]
    pub time: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub sentiment: String,
    #[serde(default)]
    pub importance: Option<i64>,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub source: Option<SourceRef>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub event: Option<EventRef>,
    #[serde(default)]
    pub asset: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub ai: bool,
    #[serde(default)]
    pub original_truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceRef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventRef {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub messages: i64,
    #[serde(default)]
    pub sources: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub whats_new: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewsList {
    #[serde(default)]
    pub data: Vec<NewsItem>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub next_before_id: Option<i64>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Event {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub sources: i64,
    #[serde(default)]
    pub messages: i64,
    #[serde(default)]
    pub first_at: Option<String>,
    #[serde(default)]
    pub last_update_at: Option<String>,
    #[serde(default)]
    pub items: Vec<NewsItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub members: i64,
    #[serde(default)]
    pub recent_messages: i64,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DigestItem {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub sentiment: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub links: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Digest {
    #[serde(default)]
    pub hour_start: String,
    #[serde(default)]
    pub hour_end: String,
    #[serde(default)]
    pub message_count: i64,
    #[serde(default)]
    pub items: Vec<DigestItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Me {
    #[serde(default)]
    pub account_id: i64,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub credits: Option<i64>,
    #[serde(default)]
    pub limits: Value,
    #[serde(default)]
    pub usage_today: Value,
}

#[derive(Debug, Clone)]
pub struct ClientError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub retry_after_sec: u64,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} ({})", self.status, self.message, self.code)
    }
}

#[derive(Clone)]
pub struct NewsClient {
    http: reqwest::Client,
    base: String,
    key: Option<String>,
    timeout_sec: u64,
}

impl NewsClient {
    pub fn new(base: &str, key: Option<String>, timeout_sec: u64) -> Result<Self, String> {
        // 只设连接超时：总超时在 REST 请求上逐请求设置。
        // SSE 流永不结束，客户端级总超时会在 timeout_sec 后杀死流——
        // 这正是「SSE 断开 error decoding response body」每 18 秒重连的根因。
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(timeout_sec.max(1)))
            .build()
            .map_err(|error| format!("创建资讯 HTTP 客户端失败: {error}"))?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            key,
            timeout_sec: timeout_sec.max(1),
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .timeout(Duration::from_secs(self.timeout_sec));
        match self.key.as_deref() {
            Some(key) if !key.is_empty() => request.bearer_auth(key),
            _ => request,
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ClientError> {
        let value = self.get_value(path, query).await?;
        serde_json::from_value(value).map_err(|error| ClientError {
            status: 200,
            code: "parse".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })
    }

    async fn get_value(&self, path: &str, query: &[(&str, String)]) -> Result<Value, ClientError> {
        let response = self
            .request(reqwest::Method::GET, path)
            .query(query)
            .send()
            .await
            .map_err(|error| ClientError {
                status: 0,
                code: "network".into(),
                message: error.to_string(),
                retry_after_sec: 0,
            })?;
        decode(response).await
    }

    pub async fn news_since(&self, since_id: i64, limit: usize) -> Result<NewsList, ClientError> {
        let value = self
            .get_value(
                "/v1/news",
                &[
                    ("since_id", since_id.to_string()),
                    ("limit", limit.clamp(1, 200).to_string()),
                    ("fields", "compact".into()),
                ],
            )
            .await?;
        Ok(news_list_from_value(value))
    }

    pub async fn news_backfill(&self, hours: i64, limit: usize) -> Result<NewsList, ClientError> {
        let value = self
            .get_value(
                "/v1/news",
                &[
                    ("hours", hours.clamp(1, 336).to_string()),
                    ("limit", limit.clamp(1, 100).to_string()),
                    ("fields", "compact".into()),
                ],
            )
            .await?;
        Ok(news_list_from_value(value))
    }

    pub async fn search(&self, q: &str, hours: i64, limit: usize) -> Result<NewsList, ClientError> {
        self.get(
            "/v1/search",
            &[
                ("q", q.to_string()),
                ("hours", hours.clamp(1, 336).to_string()),
                ("limit", limit.clamp(1, 100).to_string()),
                ("fields", "compact".into()),
            ],
        )
        .await
    }

    pub async fn event(&self, id: i64) -> Result<Event, ClientError> {
        let value: Value = self.get(&format!("/v1/events/{id}"), &[]).await?;
        serde_json::from_value(value).map_err(|error| ClientError {
            status: 200,
            code: "parse".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })
    }

    pub async fn sources(&self) -> Result<Vec<Source>, ClientError> {
        let value: Value = self.get("/v1/sources", &[]).await?;
        serde_json::from_value(value).map_err(|error| ClientError {
            status: 200,
            code: "parse".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })
    }

    pub async fn digests(&self, limit: usize) -> Result<Vec<Digest>, ClientError> {
        let value: Value = self
            .get("/v1/digests", &[("limit", limit.clamp(1, 72).to_string())])
            .await?;
        serde_json::from_value(value).map_err(|error| ClientError {
            status: 200,
            code: "parse".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })
    }

    pub async fn me(&self) -> Result<Me, ClientError> {
        let value: Value = self.get("/v1/me", &[]).await?;
        serde_json::from_value(value).map_err(|error| ClientError {
            status: 200,
            code: "parse".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })
    }

    /// 申请免费 key；只返回完整 key 一次。
    pub async fn request_key(&self) -> Result<String, ClientError> {
        let response = self
            .http
            .post(format!("{}/v1/keys", self.base))
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|error| ClientError {
                status: 0,
                code: "network".into(),
                message: error.to_string(),
                retry_after_sec: 0,
            })?;
        let value: Value = decode(response).await?;
        value["data"]["key"]
            .as_str()
            .map(|key| key.to_string())
            .ok_or_else(|| ClientError {
                status: 200,
                code: "parse".into(),
                message: "1ms.news 未返回 key".into(),
                retry_after_sec: 0,
            })
    }

    /// SSE 长连接；调用方负责逐块读取响应体。
    pub async fn open_stream(&self, since_id: i64) -> Result<reqwest::Response, ClientError> {
        // SSE 长连接：不带逐请求总超时，只保留连接超时。
        let mut request = self
            .http
            .request(reqwest::Method::GET, format!("{}/v1/stream", self.base))
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        if !self.key.as_deref().unwrap_or_default().is_empty() {
            request = request.bearer_auth(self.key.as_deref().unwrap_or_default());
        }
        if since_id > 0 {
            request = request.query(&[("since_id", since_id.to_string())]);
        }
        let response = request.send().await.map_err(|error| ClientError {
            status: 0,
            code: "network".into(),
            message: error.to_string(),
            retry_after_sec: 0,
        })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = retry_after_sec(&response);
            let body = response.text().await.unwrap_or_default();
            return Err(ClientError {
                status,
                code: "stream".into(),
                message: body,
                retry_after_sec: retry_after,
            });
        }
        Ok(response)
    }
}

/// 容错解析资讯列表：正常返回 `{"data":[...]}`；偶发返回裸数组或
/// map 形状的 data（线上约 1% 轮次）。map 形状按空批软跳过，下一轮对账自愈，
/// 不再让整轮 REST 对账失败刷屏。
fn news_list_from_value(value: Value) -> NewsList {
    let items = match &value {
        Value::Array(items) => items.clone(),
        value => match value.get("data") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        },
    };
    let data = items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<NewsItem>(item).ok())
        .collect();
    NewsList {
        data,
        has_more: value
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        next_before_id: value.get("next_before_id").and_then(|v| v.as_i64()),
        next_cursor: value
            .get("next_cursor")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    }
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, ClientError> {
    let status = response.status().as_u16();
    let retry_after = retry_after_sec(&response);
    let body = response.text().await.map_err(|error| ClientError {
        status,
        code: "network".into(),
        message: error.to_string(),
        retry_after_sec: 0,
    })?;
    if !(200..300).contains(&status) {
        let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        return Err(ClientError {
            status,
            code: value["error"]["code"]
                .as_str()
                .unwrap_or("http")
                .to_string(),
            message: value["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or(body),
            retry_after_sec: retry_after,
        });
    }
    let value: Value = serde_json::from_str(&body).map_err(|error| ClientError {
        status,
        code: "parse".into(),
        message: error.to_string(),
        retry_after_sec: 0,
    })?;
    serde_json::from_value(value["data"].clone()).map_err(|error| ClientError {
        status,
        code: "parse".into(),
        message: error.to_string(),
        retry_after_sec: 0,
    })
}

fn retry_after_sec(response: &reqwest::Response) -> u64 {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(1)
}

/// 解析一条 SSE 事件块；`data:` 多行按换行拼接。
pub fn parse_sse_block(block: &str) -> Option<(String, String)> {
    let mut event = "message".to_string();
    let mut data = Vec::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
    }
    if data.is_empty() {
        None
    } else {
        Some((event, data.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sse_block_separates_event_and_multiline_data() {
        let block = "event: news\ndata: {\"id\":1,\ndata: \"title\":\"x\"}";
        let (event, data) = parse_sse_block(block).unwrap();
        assert_eq!(event, "news");
        assert_eq!(data, "{\"id\":1,\n\"title\":\"x\"}");
        assert!(parse_sse_block(": keepalive").is_none());
    }

    #[test]
    fn news_item_deserializes_openapi_compact_shape() {
        let value: NewsItem = serde_json::from_value(serde_json::json!({
            "id": 7,
            "ts": 1_700_000_000_000i64,
            "title": "BTC 突破",
            "summary": "summary",
            "sentiment": "up",
            "symbols": ["BTCUSDT"],
            "source": {"id": "tg:1", "name": "频道", "type": "tg"},
            "url": "https://example.com",
            "event": {"id": 9, "messages": 2, "sources": 1, "title": "事件"}
        }))
        .unwrap();
        assert_eq!(value.id, 7);
        assert_eq!(value.sentiment, "up");
        assert_eq!(value.symbols, vec!["BTCUSDT"]);
        assert_eq!(value.source.unwrap().kind, "tg");
        assert_eq!(value.event.unwrap().id, 9);
    }
}
