//! 资讯文本清洗与交易对推断：上游 1ms.news 可能带 U+FFFD 或漏标 symbols。

/// 去掉上游正文里的 U+FFFD 替换符与不可见控制字符；保留换行与正常标点。
pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{FFFD}' => {}
            '\u{0000}'..='\u{0008}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// 清洗数组字段：去替换符并丢弃空项。
pub fn sanitize_list(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|item| sanitize_text(item))
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// 静态别名表：中文名/英文名/常见 ticker -> 交易对。
const ALIASES: &[(&[&str], &str)] = &[
    (&["BTC", "比特币", "Bitcoin"], "BTCUSDT"),
    (&["ETH", "以太坊", "以太币", "Ethereum"], "ETHUSDT"),
    (&["SOL", "索拉纳", "Solana"], "SOLUSDT"),
    (&["BNB", "币安币", "Binance Coin"], "BNBUSDT"),
    (&["XRP", "瑞波", "Ripple"], "XRPUSDT"),
    (&["DOGE", "狗狗币", "Dogecoin"], "DOGEUSDT"),
    (&["ADA", "艾达币", "Cardano"], "ADAUSDT"),
    (&["AVAX", "雪崩", "Avalanche"], "AVAXUSDT"),
    (&["LINK", "Chainlink", "链环"], "LINKUSDT"),
    (&["LTC", "莱特币", "Litecoin"], "LTCUSDT"),
    (&["BCH", "比特币现金", "Bitcoin Cash"], "BCHUSDT"),
    (&["DOT", "波卡", "Polkadot"], "DOTUSDT"),
    (&["TRX", "波场", "Tron"], "TRXUSDT"),
    (&["ZEC", "Zcash", "大零币"], "ZECUSDT"),
    (&["SUI"], "SUIUSDT"),
    (&["TON", "Toncoin"], "TONUSDT"),
    (&["ARB", "Arbitrum"], "ARBUSDT"),
    (&["OP", "Optimism"], "OPUSDT"),
    (&["HYPE", "Hyperliquid"], "HYPEUSDT"),
    (&["TSLA", "特斯拉", "Tesla"], "TSLAUSDT"),
    (&["NVDA", "英伟达", "Nvidia"], "NVDAUSDT"),
    (&["AAPL", "苹果", "Apple"], "AAPLUSDT"),
    (&["MSFT", "微软", "Microsoft"], "MSFTUSDT"),
    (&["AMZN", "亚马逊", "Amazon"], "AMZNUSDT"),
    (&["GOOGL", "谷歌", "Google", "Alphabet"], "GOOGLUSDT"),
    (&["META", "Meta", "Facebook"], "METAUSDT"),
    (&["COIN", "Coinbase"], "COINUSDT"),
    (&["MSTR", "MicroStrategy", "Strategy"], "MSTRUSDT"),
    (&["SPY", "标普500"], "SPYUSDT"),
    (&["QQQ", "纳指100"], "QQQUSDT"),
    (&["TQQQ"], "TQQQUSDT"),
    (&["AVGO", "博通", "Broadcom"], "AVGOUSDT"),
    (&["MRVL", "Marvell"], "MRVLUSDT"),
    (&["MRNA", "Moderna"], "MRNAUSDT"),
    (&["OPENAI", "OpenAI"], "OPENAIUSDT"),
];

fn contains_ascii_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let hay = haystack.to_ascii_lowercase();
    let tok = token.to_ascii_lowercase();
    let bytes = hay.as_bytes();
    let mut start = 0;
    while let Some(pos) = hay[start..].find(&tok) {
        let index = start + pos;
        let before_ok = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        let end = index + tok.len();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = index + 1;
    }
    false
}

fn matches_alias(haystack: &str, alias: &str) -> bool {
    if alias.is_ascii() {
        contains_ascii_token(haystack, alias)
    } else {
        haystack.contains(alias)
    }
}

fn explicit_symbols(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for raw in text.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        let upper = raw.to_ascii_uppercase();
        if upper.len() > 4 && upper.ends_with("USDT") {
            let base = &upper[..upper.len() - 4];
            if base.chars().all(|ch| ch.is_ascii_alphanumeric())
                && !found.iter().any(|item| item == &upper)
            {
                found.push(upper);
            }
        }
    }
    found
}

fn push_unique(out: &mut Vec<String>, symbol: &str) {
    if !symbol.is_empty() && !out.iter().any(|item| item == symbol) {
        out.push(symbol.to_string());
    }
}

/// 从标题/摘要/标签中推断交易对；只对上游 symbols 为空的消息调用。
/// `enabled_symbols` 是当前启用标的池，池内标的的基础代码（如 OPENAI）也会作为别名。
pub fn infer_symbols(
    title: &str,
    summary: &str,
    tags: &[String],
    enabled_symbols: &[String],
) -> Vec<String> {
    let text = format!("{title}\n{summary}");
    let mut out = Vec::new();
    for symbol in explicit_symbols(&text) {
        push_unique(&mut out, &symbol);
    }
    for tag in tags {
        let trimmed = tag.trim().trim_start_matches('#');
        if trimmed.len() > 4 && trimmed.to_ascii_uppercase().ends_with("USDT") {
            push_unique(&mut out, &trimmed.to_ascii_uppercase());
        }
    }
    for (aliases, symbol) in ALIASES {
        if aliases.iter().any(|alias| matches_alias(&text, alias)) {
            push_unique(&mut out, symbol);
        }
    }
    for symbol in enabled_symbols {
        let upper = symbol.to_ascii_uppercase();
        let Some(base) = upper.strip_suffix("USDT") else {
            continue;
        };
        if base.len() >= 3 && base.chars().any(|ch| ch.is_ascii_alphabetic()) {
            if matches_alias(&text, base) {
                push_unique(&mut out, &upper);
            }
        }
    }
    for tag in tags {
        let trimmed = tag.trim().trim_start_matches('#');
        if trimmed.is_empty() {
            continue;
        }
        for (aliases, symbol) in ALIASES {
            if aliases.iter().any(|alias| matches_alias(trimmed, alias)) {
                push_unique(&mut out, symbol);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_removes_replacement_chars_and_controls() {
        assert_eq!(
            sanitize_text("铜、\u{FFFD}\u{FFFD}\u{FFFD}特币"),
            "铜、特币"
        );
        assert_eq!(sanitize_text("a\u{0000}b\u{001f}c\nok"), "abc\nok");
        assert_eq!(sanitize_text("正常文本"), "正常文本");
    }

    #[test]
    fn sanitize_list_drops_empty_items() {
        assert_eq!(
            sanitize_list(&["#利好".into(), "\u{FFFD}".into(), " ".into()]),
            vec!["#利好".to_string()]
        );
    }

    #[test]
    fn infer_symbols_from_title_summary_and_tags() {
        let found = infer_symbols(
            "彭博分析师称铜和比特币或均值回归",
            "比特币价格波动",
            &[],
            &[],
        );
        assert!(found.contains(&"BTCUSDT".to_string()));
        let found = infer_symbols(
            "RedStone测试抗量子签名",
            "在以太坊Sepolia测试网",
            &["#ETH".into(), "#OpenAI插件".into()],
            &["OPENAIUSDT".to_string()],
        );
        assert!(found.contains(&"ETHUSDT".to_string()));
        assert!(found.contains(&"OPENAIUSDT".to_string()));
        let found = infer_symbols("Zcash NU8 升级", "ZEC 主网", &[], &[]);
        assert!(found.contains(&"ZECUSDT".to_string()));
    }

    #[test]
    fn infer_symbols_avoids_substring_false_positives() {
        let found = infer_symbols("MetaMask 集成", "Tether 储备", &[], &[]);
        assert!(!found.contains(&"METAUSDT".to_string()));
        assert!(!found.contains(&"ETHUSDT".to_string()));
    }

    #[test]
    fn infer_symbols_reads_explicit_pair() {
        let found = infer_symbols("SPYUSDT 盘前上涨", "", &[], &[]);
        assert_eq!(found.first().map(String::as_str), Some("SPYUSDT"));
    }
}
