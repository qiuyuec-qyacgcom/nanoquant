use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::error::{Error, Result};
use crate::strategy::Strategy;

pub const PACK_PREFIX: &str = "NQG1.";

pub fn pack(strategy: &Strategy) -> Result<String> {
    strategy.validate()?;
    let bytes = serde_json::to_vec(strategy)?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&bytes)?;
    let compressed = encoder.finish()?;
    Ok(format!(
        "{PACK_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(compressed)
    ))
}

pub fn unpack(token: &str) -> Result<Strategy> {
    let body = token
        .trim()
        .strip_prefix(PACK_PREFIX)
        .ok_or_else(|| Error::Validation("compact token 缺少 NQG1. 前缀".into()))?;
    let compressed = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|e| Error::Validation(format!("compact base64: {e}")))?;
    let mut decoder = ZlibDecoder::new(&compressed[..]);
    let mut json = Vec::new();
    decoder.read_to_end(&mut json)?;
    let strategy: Strategy = serde_json::from_slice(&json)?;
    strategy.validate()?;
    Ok(strategy)
}

pub fn pack_dir(root: impl AsRef<Path>, out: impl AsRef<Path>) -> Result<usize> {
    let root = root.as_ref();
    let out = out.as_ref();
    fs::create_dir_all(out)?;
    let mut count = 0;
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        if path
            .file_name()
            .and_then(|v| v.to_str())
            .map(|v| v.starts_with('_'))
            .unwrap_or(false)
        {
            continue;
        }
        let strategy: Strategy = serde_json::from_str(&fs::read_to_string(&path)?)?;
        let token = pack(&strategy)?;
        fs::write(out.join(format!("{}.nqg", strategy.id)), token)?;
        count += 1;
    }
    Ok(count)
}
