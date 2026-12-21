#!/usr/bin/env python3
"""Build NQ-Godkiller replay frames from Binance USDT-M public klines.

Example:
  python scripts/replay_binance.py --symbols BTCUSDT,ETHUSDT,SOLUSDT \
    --out ../../../../.tmp/godkiller_replay_frames.jsonl
"""
import argparse
import json
import time
import urllib.request
from pathlib import Path

API = "https://fapi.binance.com/fapi/v1/klines"

def fetch(symbol, interval, limit):
    url = f"{API}?symbol={symbol}&interval={interval}&limit={limit}"
    last = None
    for _ in range(3):
        try:
            with urllib.request.urlopen(url, timeout=30) as response:
                return json.load(response)
        except Exception as error:  # noqa: BLE001
            last = error
            time.sleep(1)
    raise RuntimeError(f"fetch failed {symbol} {interval}: {last}")

def bar(raw):
    return {
        "open_time": int(raw[0]), "close_time": int(raw[6]),
        "open": float(raw[1]), "high": float(raw[2]), "low": float(raw[3]),
        "close": float(raw[4]), "volume": float(raw[5]),
    }

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--symbols", default="BTCUSDT,ETHUSDT,SOLUSDT,BNBUSDT,XRPUSDT,DOGEUSDT")
    parser.add_argument("--frames", type=int, default=181)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    symbols = [s.strip().upper() for s in args.symbols.split(",") if s.strip()]
    data = {}
    for symbol in symbols:
        h1 = fetch(symbol, "1h", 500)
        h4 = fetch(symbol, "4h", 200)
        data[symbol] = {"h1": [bar(x) for x in h1], "h4": [bar(x) for x in h4], "qv": [float(x[7]) for x in h1]}
    base = data[symbols[0]]["h1"]
    start = 120
    end = min(len(base) - 1, start + args.frames - 1)
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    count = 0
    with out.open("w", encoding="utf-8") as handle:
        for i in range(start, end + 1):
            as_of = base[i]["close_time"]
            btc_ret = base[i]["close"] / base[i - 24]["close"] - 1 if i >= 24 else 0.0
            regime = "trend_up" if btc_ret > 0.01 else ("trend_down" if btc_ret < -0.01 else "range")
            rows = []
            for symbol in symbols:
                h1 = [b for b in data[symbol]["h1"] if b["close_time"] <= as_of][-120:]
                h4 = [b for b in data[symbol]["h4"] if b["close_time"] <= as_of][-60:]
                if len(h1) < 120 or len(h4) < 60:
                    continue
                rows.append({
                    "symbol": symbol, "candles_1h": h1, "candles_4h": h4, "candles_1d": [],
                    "funding_rate": None, "funding_percentile": None, "open_interest": None,
                    "oi_change_pct": None, "book_imbalance": None, "taker_buy_sell_delta": None,
                    "cvd_usd": None, "spread_bps": 2.0, "depth_usd": None,
                    "quote_volume_24h": sum(data[symbol]["qv"][max(0, i - 23):i + 1]),
                    "listing_age_days": None, "cross_section_rank": None,
                    "cross_section_zscore": None,
                })
            if len(rows) < 3:
                continue
            frame = {
                "as_of": as_of, "mode": "replay", "symbols": rows,
                "market": {"regime": regime, "btc_return_24h": btc_ret,
                           "universe_size": len(rows), "median_spread_bps": 2.0},
                "extras": {}, "footprints": {},
            }
            handle.write(json.dumps(frame, separators=(",", ":")) + "\n")
            count += 1
    print(f"frames={count} symbols={len(symbols)} out={out}")

if __name__ == "__main__":
    main()
