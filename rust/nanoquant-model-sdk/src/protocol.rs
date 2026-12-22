//! 主进程 <-> 模型进程的帧协议：4 字节大端长度前缀 + UTF-8 JSON。
//!
//! 模型进程与主进程共用这套编解码，避免两边对长度/上限理解不一致。
//! 单帧上限 16 MiB；超限、截断或非法 JSON 一律返回结构化错误。

use std::io::{Read, Write};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ModelError;

/// 单帧 JSON 上限（16 MiB）。
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// 编码一帧完整消息（含 4 字节长度前缀）。
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ModelError> {
    let json = serde_json::to_vec(value)
        .map_err(|error| ModelError::invalid_frame(format!("帧序列化失败: {error}")))?;
    if json.len() > MAX_FRAME_BYTES {
        return Err(ModelError::invalid_frame(format!(
            "帧过大: {} 字节，上限 {MAX_FRAME_BYTES}",
            json.len()
        )));
    }
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

/// 解码一帧完整消息（含长度前缀），要求长度与实际内容完全一致。
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ModelError> {
    if bytes.len() < 4 {
        return Err(ModelError::invalid_frame("帧缺少 4 字节长度前缀"));
    }
    let length = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(ModelError::invalid_frame(format!(
            "帧长度 {length} 超过上限 {MAX_FRAME_BYTES}"
        )));
    }
    if bytes.len() != 4 + length {
        return Err(ModelError::invalid_frame(format!(
            "帧长度不一致: 声明 {length}，实际 {}",
            bytes.len().saturating_sub(4)
        )));
    }
    serde_json::from_slice(&bytes[4..])
        .map_err(|error| ModelError::invalid_frame(format!("帧 JSON 非法: {error}")))
}

/// 同步写入一帧，供模型进程的 stdin/stdout 使用。
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<(), ModelError> {
    let bytes = encode_frame(value)?;
    writer
        .write_all(&bytes)
        .and_then(|_| writer.flush())
        .map_err(|error| ModelError::internal(format!("写入帧失败: {error}")))
}

/// 同步读取一帧，供模型进程的 stdin/stdout 使用。
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, ModelError> {
    let mut length = [0u8; 4];
    reader
        .read_exact(&mut length)
        .map_err(|error| ModelError::internal(format!("读取帧长度失败: {error}")))?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(ModelError::invalid_frame(format!(
            "帧长度 {length} 超过上限 {MAX_FRAME_BYTES}"
        )));
    }
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|error| ModelError::internal(format!("读取帧内容失败: {error}")))?;
    serde_json::from_slice(&payload)
        .map_err(|error| ModelError::invalid_frame(format!("帧 JSON 非法: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Signal, SignalBatch};

    fn batch() -> SignalBatch {
        SignalBatch {
            as_of: 1_800_000_000_000,
            model_version: "nq-godkiller-1.0.0".into(),
            signals: vec![Signal {
                symbol: "BTCUSDT".into(),
                action: Action::Long,
                score: 0.7,
                consensus_confidence_x50: 12.0,
                horizon_bars: 8,
                max_hold_minutes: 480,
                direction_probs: [0.6, 0.3, 0.1],
                direction_strength: 2,
                stop_atr_band: [1.8, 2.2],
                factor_scores: vec![("trend".into(), 0.6)],
                plan_band: None,
            }],
        }
    }

    #[test]
    fn frame_roundtrips_through_sync_io() {
        let bytes = encode_frame(&batch()).unwrap();
        let decoded: SignalBatch = decode_frame(&bytes).unwrap();
        assert_eq!(decoded, batch());

        let mut buffer = Vec::new();
        write_frame(&mut buffer, &batch()).unwrap();
        let mut cursor = std::io::Cursor::new(buffer);
        let decoded: SignalBatch = read_frame(&mut cursor).unwrap();
        assert_eq!(decoded, batch());
    }

    #[test]
    fn oversized_and_truncated_frames_are_rejected() {
        let mut huge = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec();
        huge.extend_from_slice(b"{}");
        assert_eq!(
            decode_frame::<SignalBatch>(&huge).unwrap_err().code,
            crate::ModelErrorCode::InvalidFrame
        );

        let bytes = encode_frame(&batch()).unwrap();
        assert!(decode_frame::<SignalBatch>(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode_frame::<SignalBatch>(&[1, 2]).is_err());
    }

    #[test]
    fn invalid_json_reports_structured_error() {
        let mut bytes = 2u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"[]");
        let error = decode_frame::<SignalBatch>(&bytes).unwrap_err();
        assert_eq!(error.code, crate::ModelErrorCode::InvalidFrame);
    }
}
