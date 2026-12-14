//! 主进程侧的模型帧协议：长度前缀 JSON、回复判别与上限检查。
//!
//! 编解码格式与 SDK `protocol` 模块一致；主进程使用 tokio 异步 IO。

use nanoquant_model_sdk::protocol::MAX_FRAME_BYTES;
use nanoquant_model_sdk::{FeatureFrame, ModelError, ModelErrorCode, SignalBatch};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 模型回复：正常批次或结构化错误，两者靠字段形状区分。
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(untagged)]
pub enum ModelReply {
    Batch(SignalBatch),
    Error(ModelError),
}

impl ModelReply {
    pub fn into_result(self) -> Result<SignalBatch, ModelError> {
        match self {
            Self::Batch(batch) => Ok(batch),
            Self::Error(error) => Err(error),
        }
    }
}

/// 写入一帧任意可序列化 JSON 请求；四类模型共用同一长度前缀协议。
pub async fn write_json_frame<W, T>(writer: &mut W, value: &T, what: &str) -> Result<(), ModelError>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let json = serde_json::to_vec(value)
        .map_err(|error| ModelError::invalid_frame(format!("{what}序列化失败: {error}")))?;
    if json.len() > MAX_FRAME_BYTES {
        return Err(ModelError::invalid_frame(format!(
            "{what}过大: {} 字节，上限 {MAX_FRAME_BYTES}",
            json.len()
        )));
    }
    writer
        .write_all(&(json.len() as u32).to_be_bytes())
        .await
        .map_err(|error| ModelError::internal(format!("写入{what}长度失败: {error}")))?;
    writer
        .write_all(&json)
        .await
        .map_err(|error| ModelError::internal(format!("写入{what}失败: {error}")))?;
    writer
        .flush()
        .await
        .map_err(|error| ModelError::internal(format!("刷新{what}失败: {error}")))
}

/// 读取一帧任意可反序列化 JSON 回复；非法 JSON 按输出契约错误处理。
pub async fn read_json_frame<R, T>(reader: &mut R, what: &str) -> Result<T, ModelError>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut length = [0u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|error| ModelError::internal(format!("读取{what}长度失败: {error}")))?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(ModelError::invalid_output(format!(
            "{what}长度非法: {length}"
        )));
    }
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|error| ModelError::internal(format!("读取{what}内容失败: {error}")))?;
    serde_json::from_slice::<T>(&payload)
        .map_err(|error| ModelError::invalid_output(format!("{what} JSON 非法: {error}")))
}

/// 写入一帧 `FeatureFrame`。
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &FeatureFrame,
) -> Result<(), ModelError> {
    write_json_frame(writer, frame, "特征帧").await
}

/// 读取一帧模型回复；非法 JSON 按输出契约错误处理。
pub async fn read_reply<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ModelReply, ModelError> {
    read_json_frame(reader, "模型回复").await
}

/// 把任意模型错误标记为超时，供上层区分「进程慢」与「契约错」。
pub fn timeout_error(message: impl Into<String>) -> ModelError {
    ModelError::new(ModelErrorCode::Timeout, message)
}

#[cfg(test)]
pub(crate) fn sample_frame(as_of: i64) -> FeatureFrame {
    FeatureFrame {
        footprints: Default::default(),
        extras: Default::default(),
        as_of,
        mode: "live".into(),
        symbols: vec![nanoquant_model_sdk::SymbolFeatures {
            symbol: "BTCUSDT".into(),
            candles_1h: vec![],
            candles_4h: vec![],
            candles_1d: vec![],
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
            cross_section_zscore: None,
        }],
        market: nanoquant_model_sdk::MarketContext {
            regime: "unknown".into(),

            btc_return_24h: None,
            universe_size: 1,
            median_spread_bps: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use nanoquant_model_sdk::{Action, Signal};

    use super::*;

    fn sample_batch(as_of: i64) -> SignalBatch {
        SignalBatch {
            as_of,
            model_version: "nq-qxqy-1.0.0".into(),
            signals: vec![Signal {
                symbol: "BTCUSDT".into(),
                action: Action::Flat,
                score: 0.5,
                expected_edge_bps: 0.0,
                horizon_bars: 0,
                max_hold_minutes: 0,
                direction_probs: [0.2, 0.2, 0.6],
                direction_strength: 0,
                stop_atr_band: [0.0, 0.0],
                factor_scores: vec![],
                plan_band: None,
            }],
        }
    }

    #[test]
    fn reply_distinguishes_batch_and_structured_error() {
        let batch = serde_json::to_vec(&sample_batch(1)).unwrap();
        let reply: ModelReply = serde_json::from_slice(&batch).unwrap();
        assert!(matches!(reply, ModelReply::Batch(_)));

        let error = serde_json::to_vec(&ModelError::internal("boom")).unwrap();
        let reply: ModelReply = serde_json::from_slice(&error).unwrap();
        assert_eq!(
            reply.into_result().unwrap_err().code,
            ModelErrorCode::Internal
        );
    }

    #[tokio::test]
    async fn read_reply_rejects_invalid_json_and_oversized_lengths() {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        writer.write_all(&2u32.to_be_bytes()).await.unwrap();
        writer.write_all(b"[]").await.unwrap();
        let error = read_reply(&mut reader).await.unwrap_err();
        assert_eq!(error.code, ModelErrorCode::InvalidOutput);

        let (mut writer, mut reader) = tokio::io::duplex(1024);
        writer
            .write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        let error = read_reply(&mut reader).await.unwrap_err();
        assert_eq!(error.code, ModelErrorCode::InvalidOutput);
    }

    #[tokio::test]
    async fn frame_roundtrips_over_async_io() {
        let frame = sample_frame(1_800_000_000_000);
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        write_frame(&mut writer, &frame).await.unwrap();
        drop(writer);
        let mut length = [0u8; 4];
        reader.read_exact(&mut length).await.unwrap();
        let mut payload = vec![0u8; u32::from_be_bytes(length) as usize];
        reader.read_exact(&mut payload).await.unwrap();
        let decoded: FeatureFrame = serde_json::from_slice(&payload).unwrap();
        assert_eq!(decoded, frame);
    }

    #[tokio::test]
    async fn timeout_error_is_structured() {
        let error = timeout_error("模型无响应");
        assert_eq!(error.code, ModelErrorCode::Timeout);
    }
}
