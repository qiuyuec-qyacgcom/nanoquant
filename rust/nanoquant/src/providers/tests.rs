use super::*;

#[tokio::test]
async fn demo_provider_returns_deterministic_market_and_account_snapshot() {
    let provider = DemoProvider::new();
    let snapshot = provider.snapshot().await.unwrap();
    assert_eq!(snapshot.markets[0].symbol, "BTCUSDT");
    assert!(snapshot.markets[0].mark_price > 0.0);
    assert_eq!(snapshot.account.equity, 10_000.0);
    assert!(snapshot.positions.is_empty());
}

#[tokio::test]
async fn demo_provider_exposes_sufficient_closed_candles_for_cycle() {
    let snapshot = DemoProvider::new().snapshot().await.unwrap();
    let market = &snapshot.markets[0];
    assert!(market.candles.len() >= 34);
    assert!(market
        .candles
        .windows(2)
        .all(|pair| pair[0].close_time < pair[1].close_time));
    assert!(market
        .candles
        .iter()
        .all(|candle| candle.close_time < market.timestamp * 1_000));
}

#[test]
fn oi_4h_change_uses_oldest_and_latest_rows() {
    let rows = vec![
        serde_json::json!({"sumOpenInterest":"100"}),
        serde_json::json!({"sumOpenInterest":"105"}),
        serde_json::json!({"sumOpenInterest":"110"}),
        serde_json::json!({"sumOpenInterest":"115"}),
        serde_json::json!({"sumOpenInterest":"120"}),
    ];
    assert!((parse_open_interest_change_pct(&rows, 4).unwrap() - 20.0).abs() < 1e-9);
    assert_eq!(
        parse_open_interest_change_pct(&rows, 6),
        None,
        "不足 4h+1 根时必须返回 None，不能拿不完整窗口硬算"
    );
}

#[test]
fn top_position_ratio_reports_current_value_and_percentile() {
    let mut rows = Vec::new();
    for index in 0..24 {
        rows.push(serde_json::json!({
            "timestamp": index,
            "longShortRatio": if index == 23 { "2.0" } else { "1.0" }
        }));
    }
    let (ratio, percentile) = parse_top_position_ratio(&rows).unwrap();
    assert!((ratio - 2.0).abs() < 1e-9);
    assert!((percentile.unwrap() - 1.0).abs() < 1e-9);

    let (ratio, percentile) = parse_top_position_ratio(&rows[..10]).unwrap();
    assert!((ratio - 1.0).abs() < 1e-9);
    assert!(percentile.is_none(), "样本不足 24 根时只给当前值");
    assert!(parse_top_position_ratio(&[]).is_none());
}

#[test]
fn latest_ratio_accepts_string_and_numeric_rows() {
    let rows = serde_json::json!([
        {"longShortRatio": "1.0"},
        {"longShortRatio": "1.75"}
    ]);
    assert!((parse_latest_ratio(&rows, "longShortRatio").unwrap() - 1.75).abs() < 1e-9);

    let rows = serde_json::json!([{"buySellRatio": 1.2}]);
    assert!((parse_latest_ratio(&rows, "buySellRatio").unwrap() - 1.2).abs() < 1e-9);

    assert!(parse_latest_ratio(&serde_json::json!([]), "longShortRatio").is_none());
    assert!(parse_latest_ratio(
        &serde_json::json!([{"longShortRatio": "0"}]),
        "longShortRatio"
    )
    .is_none());
    assert!(parse_latest_ratio(
        &serde_json::json!([{"longShortRatio": "bad"}]),
        "longShortRatio"
    )
    .is_none());
}

#[tokio::test]
async fn provider_rejects_non_finite_snapshot_values() {
    let provider = DemoProvider::with_mark_price(f64::NAN);
    let error = provider.snapshot().await.unwrap_err();
    assert!(matches!(error, ProviderError::InvalidData(_)));
}

#[test]
fn depth_parser_counts_only_levels_inside_the_band() {
    let value = serde_json::json!({
        "bids": [["100.0","2.0"],["99.5","3.0"],["90.0","100.0"]],
        "asks": [["100.2","1.0"],["101.0","2.0"],["120.0","100.0"]],
        "lastUpdateId": 1
    });
    let depth = parse_depth_usd(&value, 100.0).unwrap();
    assert!((depth - 800.7).abs() < 1e-6, "{depth}");
    assert!(parse_depth_usd(&serde_json::json!({"bids": [], "asks": []}), 100.0).is_err());
    assert!(parse_depth_usd(&value, 0.0).is_err());
}

#[test]
fn depth_levels_parser_keeps_price_and_quantity() {
    let value = serde_json::json!({
        "bids": [["100.0","2.0"],["99.5","3.0"],["bad","1.0"]],
        "asks": [["100.2","1.0"],["101.0","2.0"]]
    });
    let (bids, asks) = parse_depth_levels(&value).unwrap();
    assert_eq!(bids, vec![(100.0, 2.0), (99.5, 3.0)]);
    assert_eq!(asks, vec![(100.2, 1.0), (101.0, 2.0)]);
    assert!(parse_depth_levels(&serde_json::json!({"bids": [], "asks": []})).is_none());
}

#[test]
fn funding_history_interval_uses_adjacent_settlement_times() {
    let hour = 3_600_000_i64;
    let base = 1_700_000_000_000_i64;
    let value = serde_json::json!([
        {"fundingTime": base + 4 * hour, "fundingRate": "0.0001"},
        {"fundingTime": base, "fundingRate": "0.0001"}
    ]);
    let points = parse_funding_history(&value);
    assert_eq!(points.len(), 2);
    assert!(points[0].ts < points[1].ts, "解析后必须按时间升序");
    assert_eq!(parse_funding_interval_ms(&value), Some(4 * hour));
    let eight = serde_json::json!([
        {"fundingTime": base, "fundingRate": "0.0001"},
        {"fundingTime": base + 8 * hour, "fundingRate": "0.0001"}
    ]);
    assert_eq!(parse_funding_interval_ms(&eight), Some(8 * hour));
    let one = serde_json::json!([
        {"fundingTime": base, "fundingRate": "0.0001"},
        {"fundingTime": base + hour, "fundingRate": "0.0001"}
    ]);
    assert_eq!(parse_funding_interval_ms(&one), Some(hour));
    assert_eq!(parse_funding_interval_ms(&serde_json::json!([])), None);
}

#[test]
fn funding_percentile_normalizes_each_settlement_period_before_ranking() {
    let hour = 3_600_000_i64;
    let now = crate::now_millis();
    // 30 期 4h 历史（raw 0.0002 → 8h 0.0004），最后一期缩到 1h（raw 0.0001 → 8h 0.0008）。
    let mut rows = Vec::new();
    for index in 0..30_i64 {
        rows.push(serde_json::json!({
            "fundingTime": now - 2 * hour - (29 - index) * 4 * hour,
            "fundingRate": "0.0002"
        }));
    }
    rows.push(serde_json::json!({
        "fundingTime": now - hour,
        "fundingRate": "0.0001"
    }));
    let value = serde_json::Value::Array(rows);
    let percentile = parse_funding_percentile(&value).expect("31 期应给分位");
    assert!(
        (percentile - 1.0).abs() < 1e-9,
        "现价折算后 0.0008 高于 4h 历史的 0.0004，分位应为 1；旧口径按 raw 比会给 1/31"
    );

    // 最近 30 天窗口内不足 30 期：更早的一期不能凑数。
    let mut sparse = Vec::new();
    for index in 0..29_i64 {
        sparse.push(serde_json::json!({
            "fundingTime": now - (29 - index) * 4 * hour,
            "fundingRate": "0.0002"
        }));
    }
    sparse.push(serde_json::json!({
        "fundingTime": now - 31 * 24 * hour,
        "fundingRate": "0.0001"
    }));
    assert!(
        parse_funding_percentile(&serde_json::Value::Array(sparse)).is_none(),
        "30 天时间窗内不足 30 期不得给分位"
    );
    assert!(parse_funding_percentile(&serde_json::json!([])).is_none());
    assert!(parse_funding_percentile(&serde_json::json!([
        {"fundingTime": now - hour, "fundingRate": "0.0001"}
    ]))
    .is_none());
}

#[test]
fn sane_available_falls_back_for_outlier_against_margin_used() {
    assert_eq!(sane_available(113.86, 2.03, 0.0), 113.86);
    assert!((sane_available(113.86, 2.03, 50.0) - 63.86).abs() < 1e-9);
    assert!((sane_available(113.86, 0.0, 50.0) - 63.86).abs() < 1e-9);
    assert_eq!(sane_available(113.86, 50.0, 50.0), 50.0);
    assert_eq!(sane_available(113.86, f64::NAN, 0.0), 113.86);
}

#[test]
fn candle_metrics_use_previous_close_and_include_latest_volume() {
    let candle = |close, high, low, volume| CandleSnapshot {
        close_time: 0,
        open: close,
        high,
        low,
        close,
        volume,
        quote_volume: 0.0,
        taker_buy_quote_volume: 0.0,
    };
    let mut candles = vec![candle(100.0, 101.0, 99.0, 10.0); 19];
    candles.push(candle(110.0, 112.0, 108.0, 30.0));
    let metrics = candle_metrics(&candles, 2).unwrap();
    assert_eq!(metrics.atr_pct, 6.3636);
    assert_eq!(metrics.vol_ratio, 2.7273);
    assert!(candle_metrics(&candles[..2], 2).is_none());
}

#[test]
fn binance_provider_requires_credentials() {
    assert!(matches!(
        BinanceProvider::new("https://example", "BTCUSDT", String::new(), "secret".into()),
        Err(ProviderError::Unavailable(_))
    ));
}

#[tokio::test]
async fn malformed_position_rejects_entire_snapshot() {
    let app = axum::Router::new()
            .route("/fapi/v1/premiumIndex", axum::routing::get(|uri: axum::http::Uri| async move {
                let symbol = uri.query().and_then(|query| query.strip_prefix("symbol=")).unwrap_or("unknown");
                axum::Json(serde_json::json!({"symbol":symbol,"markPrice":"100","lastFundingRate":"0.0001","time":crate::now_millis()}))
            }))
            .route("/fapi/v1/ticker/bookTicker", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"symbol":"BTCUSDT","bidPrice":"99","askPrice":"101"}))
            }))
            .route("/futures/data/openInterestHist", axum::routing::get(|| async {
                axum::Json(serde_json::json!([
                    {"sumOpenInterest":"1000"},
                    {"sumOpenInterest":"1100"}
                ]))
            }))
            .route("/fapi/v1/ticker/24hr", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"symbol":"BTCUSDT","quoteVolume":"5000000"}))
            }))
            .route("/fapi/v1/klines", axum::routing::get(|| async {
                let close = latest_closed_close_time(crate::now_millis(), 4 * 3_600_000);
                axum::Json(serde_json::json!([[
                    close - 4 * 3_600_000 + 1,
                    "100",
                    "110",
                    "95",
                    "105",
                    "8",
                    close
                ]]))
            }))
            .route("/fapi/v3/account", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"totalMarginBalance":"125","availableBalance":"75"}))
            }))
            .route("/fapi/v3/positionRisk", axum::routing::get(|| async {
                axum::Json(serde_json::json!([{"symbol":"BTCUSDT","positionAmt":"invalid"}]))
            }))
            .route("/fapi/v1/openOrders", axum::routing::get(|| async {
                axum::Json(serde_json::json!([]))
            }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = BinanceProvider::new(
        url,
        "BTCUSDT",
        "fixture-key".into(),
        "fixture-secret".into(),
    )
    .unwrap();
    let result = provider.snapshot().await;
    server.abort();
    assert!(
        matches!(result, Err(ProviderError::InvalidData(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn open_interest_failure_degrades_instead_of_failing_snapshot() {
    let app = axum::Router::new()
            .route(
                "/fapi/v1/premiumIndex",
                axum::routing::get(|uri: axum::http::Uri| async move {
                    let symbol = uri
                        .query()
                        .and_then(|query| query.strip_prefix("symbol="))
                        .unwrap_or("unknown");
                    axum::Json(serde_json::json!({"symbol":symbol,"markPrice":"100","lastFundingRate":"0.0001","time":crate::now_millis()}))
                }),
            )
            .route(
                "/fapi/v1/ticker/bookTicker",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"symbol":"BTCUSDT","bidPrice":"99","askPrice":"101"}))
                }),
            )
            .route(
                "/futures/data/openInterestHist",
                axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                "/fapi/v1/ticker/24hr",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"symbol":"BTCUSDT","quoteVolume":"5000000"}))
                }),
            )
            .route(
                "/fapi/v1/klines",
                axum::routing::get(|| async {
                    let close =
                        latest_closed_close_time(crate::now_millis(), 4 * 3_600_000);
                    axum::Json(serde_json::json!([[
                        close - 4 * 3_600_000 + 1,
                        "100",
                        "110",
                        "95",
                        "105",
                        "8",
                        close
                    ]]))
                }),
            )
            .route(
                "/fapi/v3/account",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"totalMarginBalance":"125","availableBalance":"75"}))
                }),
            )
            .route(
                "/fapi/v3/positionRisk",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/fapi/v1/openOrders",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = BinanceProvider::new(
        url,
        "BTCUSDT",
        "fixture-key".into(),
        "fixture-secret".into(),
    )
    .unwrap();
    let result = provider.snapshot().await;
    server.abort();
    let snapshot = result.expect("OI 失败不应拖垮整轮快照");
    let market = &snapshot.markets[0];
    assert_eq!(market.mark_price, 100.0);
    assert!(!market.candles.is_empty());
    assert_eq!(market.open_interest, 0.0);
    assert!(
        market.open_interest_change_pct.is_nan(),
        "OI 不可用必须以 NaN 标记，融合模型才能跳过该因子"
    );
}

#[tokio::test]
async fn reads_multiple_markets_and_authenticates_account_requests() {
    use axum::{
        http::{HeaderMap, Uri},
        routing::get,
        Json, Router,
    };
    use serde_json::json;

    fn assert_signed(headers: &HeaderMap, uri: &Uri) {
        assert_eq!(headers["X-MBX-APIKEY"], "fixture-key");
        let (query, signature) = uri.query().unwrap().rsplit_once("&signature=").unwrap();
        assert!(query.starts_with("timestamp="));
        assert!(query.ends_with("&recvWindow=5000"));
        assert_eq!(signature, crate::sign::sign_hmac("fixture-secret", query));
    }

    let app = Router::new()
            .route(
                "/fapi/v1/premiumIndex",
                get(|headers: HeaderMap, uri: Uri| async move {
                    assert!(!headers.contains_key("X-MBX-APIKEY"));
                    let (symbol, mark) = match uri.query() {
                        Some("symbol=BTCUSDT") => ("BTCUSDT", "100"),
                        Some("symbol=ETHUSDT") => ("ETHUSDT", "50"),
                        _ => panic!("unexpected trading symbol"),
                    };
                    Json(json!({"symbol":symbol,"markPrice":mark,"lastFundingRate":"0.001","time":crate::now_millis()}))
                }),
            )
            .route(
                "/fapi/v1/ticker/bookTicker",
                get(|uri: Uri| async move {
                    let symbol = uri.query().unwrap().strip_prefix("symbol=").unwrap();
                    let (bid, ask) = match symbol {
                        "BTCUSDT" => ("99.99", "100.01"),
                        "ETHUSDT" => ("49.995", "50.005"),
                        _ => panic!("unexpected book symbol"),
                    };
                    Json(json!({"symbol":symbol,"bidPrice":bid,"askPrice":ask}))
                }),
            )
            .route(
                "/fapi/v1/openInterest",
                get(|uri: Uri| async move {
                    let symbol = uri.query().unwrap().strip_prefix("symbol=").unwrap();
                    Json(json!({"symbol":symbol,"openInterest":"1000"}))
                }),
            )
            .route(
                "/futures/data/openInterestHist",
                get(|uri: Uri| async move {
                    assert!(
                        uri.query().unwrap().contains("period=15m"),
                        "OI 历史周期必须与 K 线周期一致"
                    );
                    assert!(uri.query().unwrap().contains("limit=2"));
                    Json(json!([
                        {"sumOpenInterest":"1000"},
                        {"sumOpenInterest":"1100"}
                    ]))
                }),
            )
            .route(
                "/fapi/v1/klines",
                get(|headers: HeaderMap, uri: Uri| async move {
                    assert!(!headers.contains_key("X-MBX-APIKEY"));
                    assert!(matches!(uri.query(), Some("symbol=BTCUSDT&interval=15m&limit=250" | "symbol=ETHUSDT&interval=15m&limit=250")));
                    let close = latest_closed_close_time(crate::now_millis(), 900_000);
                    Json(json!([
                        [close - 899_999, "100", "110", "95", "105", "8", close],
                        [close + 1, "105", "999", "100", "990", "999", close + 900_000]
                    ]))
                }),
            )
            .route("/fapi/v1/ticker/24hr", get(|headers: HeaderMap, uri: Uri| async move {
                assert!(!headers.contains_key("X-MBX-APIKEY"));
                let symbol = uri.query().unwrap().strip_prefix("symbol=").unwrap();
                Json(json!({"symbol":symbol,"quoteVolume":"5000000"}))
            }))
            .route(
                "/fapi/v1/fundingRate",
                get(|uri: Uri| async move {
                    let query = uri.query().unwrap();
                    assert!(
                        query.starts_with("symbol=") && query.contains("&limit=2"),
                        "结算周期推断应只取最近两期历史: {query}"
                    );
                    let base = 1_700_000_000_000_i64;
                    Json(json!([
                        {"fundingTime": base + 4 * 3_600_000_i64, "fundingRate": "0.0005"},
                        {"fundingTime": base, "fundingRate": "0.0005"}
                    ]))
                }),
            )
            .route(
                "/fapi/v3/account",
                get(|headers: HeaderMap, uri: Uri| async move {
                    assert_signed(&headers, &uri);
                    Json(json!({"totalMarginBalance":"125","availableBalance":"75"}))
                }),
            )
            .route(
                "/fapi/v3/positionRisk",
                get(|headers: HeaderMap, uri: Uri| async move {
                    assert_signed(&headers, &uri);
                    Json(json!([]))
                }),
            )
            .route(
                "/fapi/v1/openOrders",
                get(|headers: HeaderMap, uri: Uri| async move {
                    assert_signed(&headers, &uri);
                    Json(json!([{"symbol":"ETHUSDT","orderId":15,"clientOrderId":"fixture-order","side":"SELL","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"2","executedQty":"1","price":"60","stopPrice":"0","reduceOnly":true}]))
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = BinanceProvider::with_symbols(
        url,
        vec!["BTCUSDT".into(), "ETHUSDT".into()],
        "fixture-key".into(),
        "fixture-secret".into(),
    )
    .unwrap()
    .with_timeframe("15m")
    .unwrap();
    let result = provider.snapshot().await;
    server.abort();
    let snapshot = result.unwrap();
    let market = serde_json::to_value(&snapshot.markets[0]).unwrap();
    assert_eq!(market["quote_volume"], 5_000_000.0);
    assert_eq!(market["candles"].as_array().unwrap().len(), 1);
    assert_eq!(market["candles"][0]["close"], 105.0);
    assert_eq!(
        snapshot.markets[0].open_interest_change_pct, 10.0,
        "新建 provider 也必须从 OI 历史算出变化，不能依赖进程内上一轮缓存"
    );
    assert_eq!(
        snapshot
            .markets
            .iter()
            .map(|m| (m.symbol.as_str(), m.mark_price))
            .collect::<Vec<_>>(),
        vec![("BTCUSDT", 100.0), ("ETHUSDT", 50.0)]
    );
    assert!(
        snapshot
            .markets
            .iter()
            .all(|market| (market.funding_rate - 0.002).abs() < 1e-12),
        "4h 结算的 lastFundingRate 0.001 必须折算成 8h 的 0.002"
    );
    assert_eq!(
        snapshot.account,
        AccountSnapshot {
            equity: 125.0,
            wallet: 125.0,
            available_balance: 75.0
        }
    );
    assert!(snapshot.positions.is_empty());
    assert_eq!(snapshot.open_orders.len(), 1);
    assert_eq!(snapshot.open_orders[0].order_id, 15);
    assert_eq!(snapshot.open_orders[0].status, "PARTIALLY_FILLED");
    assert_eq!(snapshot.open_orders[0].executed_qty, 1.0);
    assert!(snapshot.open_orders[0].reduce_only);
}

#[test]
fn kline_cache_reuses_bars_until_the_next_close() {
    let raw = serde_json::json!([[
        1_700_000_000_000_i64,
        "100",
        "110",
        "95",
        "105",
        "8",
        1_700_000_900_000_i64
    ]]);
    let key = "cache-test|15m|BTCUSDT|250".to_string();
    store_klines(key.clone(), &raw, 1_700_000_900_000 + 900_000);

    assert!(
        cached_klines(&key, 1_700_000_900_001).is_some(),
        "下一根 bar 收盘前应复用缓存"
    );
    assert!(
        cached_klines(&key, 1_700_000_900_000 + 900_000).is_none(),
        "跨过下一根收盘必须失效"
    );
}

#[test]
fn kline_cache_expiry_ignores_the_unclosed_bar() {
    // 第一根已收盘（close=900_000），第二根还在走（close=1_800_000）。
    // 缓存只能活到第一根的下一根收盘，否则第二根的部分成交量会被当成完整 bar。
    let raw = serde_json::json!([
        [0_i64, "100", "110", "95", "105", "8", 900_000_i64],
        [900_000_i64, "105", "115", "100", "110", "2", 1_800_000_i64]
    ]);
    let expiry = kline_cache_expiry_ms(&raw, 1_000_000, 900_000).expect("应能算出过期时间");
    assert_eq!(
        expiry, 1_800_000,
        "缓存必须停在最后一根已收盘 bar 的下一根收盘时刻"
    );
}

#[test]
fn parses_signed_numeric_fields_and_ignores_zero_positions() {
    let account = serde_json::json!({"totalMarginBalance":"12.5","availableBalance":"8.25"});
    assert_eq!(number(&account, "totalMarginBalance").unwrap(), 12.5);
    assert_eq!(
        parse_position(&serde_json::json!({"symbol":"BTCUSDT","positionAmt":"0","entryPrice":"1"}))
            .unwrap(),
        None
    );
    let position = parse_position(
        &serde_json::json!({"symbol":"BTCUSDT","positionAmt":"-2","entryPrice":"100"}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(position.side, "short");
    assert_eq!(position.qty, 2.0);
}

#[test]
fn parses_full_market_tickers_and_book_tops() {
    let tickers = parse_tickers_24h(&serde_json::json!([
        {"symbol": "BTCUSDT", "quoteVolume": "12345.6"}
    ]))
    .unwrap();
    assert_eq!(tickers[0].symbol, "BTCUSDT");
    assert_eq!(tickers[0].quote_volume, 12345.6);

    let tops = parse_book_tops(&serde_json::json!([
        {"symbol": "BTCUSDT", "bidPrice": "100", "askPrice": "101"}
    ]))
    .unwrap();
    assert_eq!(tops[0].symbol, "BTCUSDT");
    assert!(
        (tops[0].spread_bps - 99.0).abs() < 1.0,
        "spread 应为约 99bp"
    );
}

#[test]
fn full_market_parsers_reject_non_array_payloads() {
    for payload in [
        serde_json::json!({"symbol": "BTCUSDT"}),
        serde_json::json!("oops"),
    ] {
        assert!(
            matches!(
                parse_tickers_24h(&payload),
                Err(ProviderError::InvalidData(_))
            ),
            "24 小时行情非数组必须拒绝: {payload:?}"
        );
        assert!(
            matches!(
                parse_book_tops(&payload),
                Err(ProviderError::InvalidData(_))
            ),
            "盘口行情非数组必须拒绝: {payload:?}"
        );
    }
}

#[test]
fn full_market_parsers_skip_invalid_rows_and_keep_valid_ones() {
    let tickers = parse_tickers_24h(&serde_json::json!([
        {"symbol": "BTCUSDT", "quoteVolume": "12345.6"},
        {"quoteVolume": "1"},
        {"symbol": "", "quoteVolume": "1"},
        {"symbol": "NEGUSDT", "quoteVolume": "-1"},
        {"symbol": "NANUSDT", "quoteVolume": "NaN"}
    ]))
    .unwrap();
    assert_eq!(tickers.len(), 1, "非法行应跳过，仅保留合法行");
    assert_eq!(tickers[0].symbol, "BTCUSDT");
    assert_eq!(tickers[0].quote_volume, 12345.6);

    let tops = parse_book_tops(&serde_json::json!([
        {"symbol": "BTCUSDT", "bidPrice": "100", "askPrice": "101"},
        {"bidPrice": "100", "askPrice": "101"},
        {"symbol": "", "bidPrice": "100", "askPrice": "101"},
        {"symbol": "CROSSUSDT", "bidPrice": "101", "askPrice": "100"},
        {"symbol": "ZEROUSDT", "bidPrice": "0", "askPrice": "1"},
        {"symbol": "NEGUSDT", "bidPrice": "-1", "askPrice": "1"}
    ]))
    .unwrap();
    assert_eq!(tops.len(), 1, "非法盘口应跳过，仅保留合法行");
    assert_eq!(tops[0].symbol, "BTCUSDT");
    assert!(
        (tops[0].spread_bps - 99.0).abs() < 1.0,
        "spread 应为约 99bp"
    );
}

#[test]
fn full_market_parsers_reject_payloads_without_valid_rows() {
    for payload in [
        serde_json::json!([]),
        serde_json::json!([{"quoteVolume": "1"}]),
        serde_json::json!([{"symbol": "", "quoteVolume": "1"}]),
        serde_json::json!([{"symbol": "BTCUSDT"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "quoteVolume": "-1"}]),
    ] {
        assert!(
            matches!(
                parse_tickers_24h(&payload),
                Err(ProviderError::InvalidData(_))
            ),
            "24 小时行情无有效行必须拒绝: {payload:?}"
        );
    }

    for payload in [
        serde_json::json!([]),
        serde_json::json!([{"bidPrice": "100", "askPrice": "101"}]),
        serde_json::json!([{"symbol": "", "bidPrice": "100", "askPrice": "101"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "askPrice": "101"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "bidPrice": "100"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "bidPrice": "101", "askPrice": "100"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "bidPrice": "0", "askPrice": "1"}]),
        serde_json::json!([{"symbol": "BTCUSDT", "bidPrice": "1", "askPrice": "0"}]),
    ] {
        assert!(
            matches!(
                parse_book_tops(&payload),
                Err(ProviderError::InvalidData(_))
            ),
            "盘口行情无有效行必须拒绝: {payload:?}"
        );
    }
}

#[tokio::test]
async fn klines_rejects_limit_out_of_range() {
    let provider = BinanceProvider::public("http://127.0.0.1:1").unwrap();
    for limit in [0_usize, 1_501] {
        assert!(
            matches!(
                provider.klines("BTCUSDT", limit).await,
                Err(ProviderError::InvalidData(_))
            ),
            "K 线条数 {limit} 越界必须拒绝"
        );
    }
}

#[tokio::test]
async fn public_provider_rejects_signed_endpoints() {
    let provider = BinanceProvider::public("http://127.0.0.1:1").unwrap();
    for error in [
        provider.positions_only().await.unwrap_err(),
        provider.mark_price("BTCUSDT").await.unwrap_err(),
    ] {
        match error {
            ProviderError::Unavailable(message) => assert!(
                message.contains("未配置交易所 API 凭证"),
                "签名接口应提示缺少凭证: {message}"
            ),
            other => panic!("公开 provider 调用签名接口应为 Unavailable: {other:?}"),
        }
    }
}

#[test]
fn with_backups_filters_empty_duplicate_and_primary() {
    let provider = BinanceProvider::public("https://primary.example")
        .unwrap()
        .with_backups(vec![
            " https://backup-a.example/ ".into(),
            "https://backup-a.example".into(),
            "   ".into(),
            "".into(),
            "https://primary.example".into(),
            "https://backup-b.example".into(),
        ]);
    assert_eq!(
        provider.backup_urls,
        vec![
            "https://backup-a.example".to_string(),
            "https://backup-b.example".to_string()
        ]
    );
}

#[tokio::test]
async fn get_json_falls_back_to_backup() {
    let app = axum::Router::new().route(
        "/fapi/v1/ping",
        axum::routing::get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = BinanceProvider::public("http://127.0.0.1:1")
        .unwrap()
        .with_backups(vec![backup]);
    let value = provider.get_json("/fapi/v1/ping", &[], false).await;
    server.abort();
    assert_eq!(value.unwrap()["ok"], true);
}

#[tokio::test]
async fn get_json_does_not_fallback_on_4xx() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let backup_hits = Arc::new(AtomicUsize::new(0));
    let hits = backup_hits.clone();
    let backup_app = axum::Router::new().route(
        "/fapi/v1/ping",
        axum::routing::get(move || {
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({"ok": true}))
            }
        }),
    );
    let backup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup = format!("http://{}", backup_listener.local_addr().unwrap());
    let backup_server =
        tokio::spawn(async move { axum::serve(backup_listener, backup_app).await.unwrap() });

    let primary_app = axum::Router::new().route(
        "/fapi/v1/ping",
        axum::routing::get(|| async { axum::http::StatusCode::BAD_REQUEST }),
    );
    let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary = format!("http://{}", primary_listener.local_addr().unwrap());
    let primary_server =
        tokio::spawn(async move { axum::serve(primary_listener, primary_app).await.unwrap() });

    let provider = BinanceProvider::public(primary)
        .unwrap()
        .with_backups(vec![backup]);
    let result = provider.get_json("/fapi/v1/ping", &[], false).await;
    backup_server.abort();
    primary_server.abort();
    match result {
        Err(ProviderError::Unavailable(message)) => {
            assert!(message.contains("HTTP 400"), "{message}");
        }
        other => panic!("4xx 必须立即失败: {other:?}"),
    }
    assert_eq!(
        backup_hits.load(Ordering::SeqCst),
        0,
        "4xx 是认证/参数错误，不应重试备用域名"
    );
}

#[test]
fn configured_backup_urls_follows_mode() {
    let data = serde_json::json!({
        "backup_base_urls": ["https://live-backup.example"],
        "demo_backup_urls": ["https://demo-backup.example"]
    });
    assert_eq!(
        configured_backup_urls(&data, "live"),
        vec!["https://live-backup.example".to_string()]
    );
    assert_eq!(
        configured_backup_urls(&data, "demo"),
        vec!["https://demo-backup.example".to_string()]
    );
    assert!(configured_backup_urls(&serde_json::json!({}), "live").is_empty());
}

#[test]
fn http_418_cooldown_respects_retry_after_and_bounds() {
    assert_eq!(cooldown_seconds(None), 900, "缺省冷却 15 分钟");
    assert_eq!(cooldown_seconds(Some(1)), 60, "过短的 Retry-After 抬到 60s");
    assert_eq!(cooldown_seconds(Some(120)), 120);
    assert_eq!(
        cooldown_seconds(Some(86_400)),
        21_600,
        "最长冷却 6 小时，避免永久锁死"
    );
    assert_eq!(rate_limit_seconds(None), 600, "429 缺省冷却 10 分钟");
    assert_eq!(
        rate_limit_seconds(Some(1)),
        60,
        "过短的 Retry-After 抬到 60s"
    );
    assert_eq!(
        rate_limit_seconds(Some(86_400)),
        3600,
        "429 最长冷却 1 小时"
    );
}

#[test]
fn parse_closed_candles_reads_quote_and_taker_volume() {
    let now = 1_800_000_000_000_i64;
    let close_time = now - 1_000;
    let open_time = close_time - 3_600_000;
    let row = serde_json::json!([
        [open_time, "100", "110", "95", "105", "8", close_time,
         "840.0", 100, "42.0", "470.0", "0"]
    ]);
    let candles = parse_closed_candles(&row, now).unwrap();
    assert_eq!(candles.len(), 1);
    assert_eq!(candles[0].quote_volume, 840.0);
    assert_eq!(candles[0].taker_buy_quote_volume, 470.0);

    let legacy = serde_json::json!([[open_time, "100", "110", "95", "105", "8", close_time]]);
    let candles = parse_closed_candles(&legacy, now).unwrap();
    assert_eq!(candles[0].quote_volume, 0.0);
    assert_eq!(candles[0].taker_buy_quote_volume, 0.0);

    let negative = serde_json::json!([
        [open_time, "100", "110", "95", "105", "8", close_time,
         "-1", 100, "42.0", "470.0", "0"]
    ]);
    assert!(matches!(
        parse_closed_candles(&negative, now),
        Err(ProviderError::InvalidData(_))
    ));
}

#[test]
fn candles_are_fresh_requires_the_latest_closed_bar() {
    let interval = 3_600_000;
    let now = 1_800_000_000_000_i64;
    let latest = latest_closed_close_time(now, interval);
    let candle = |close_time| CandleSnapshot {
        close_time,
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close: 100.0,
        volume: 1.0,
        quote_volume: 0.0,
        taker_buy_quote_volume: 0.0,
    };
    assert!(candles_are_fresh(&[candle(latest)], interval, now));
    assert!(
        !candles_are_fresh(&[candle(latest - interval)], interval, now),
        "缺最新一根已收盘 bar 必须判过期"
    );
    assert!(!candles_are_fresh(&[], interval, now));
    assert!(
        !candles_are_fresh(&[candle(now + 1)], interval, now),
        "未收盘/未来 bar 不能当成已收盘数据"
    );
}
