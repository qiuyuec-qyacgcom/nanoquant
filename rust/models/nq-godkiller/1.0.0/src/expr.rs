use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use nanoquant_model_sdk::{Bar, SymbolFeatures};

use crate::error::{Error, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Num(f64),
    Bool(bool),
    Str(String),
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Self::Bool(v) => *v,
            Self::Num(v) => v.is_finite() && *v != 0.0,
            Self::Str(v) => !v.is_empty(),
        }
    }
    pub fn num(&self) -> Result<f64> {
        match self {
            Self::Num(v) => Ok(*v),
            Self::Bool(v) => Ok(if *v { 1.0 } else { 0.0 }),
            Self::Str(_) => Err(Error::Evaluation("字符串不能参与数值运算".into())),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Ident(String),
    Call(String, Vec<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
}

#[derive(Clone, Copy, Debug)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
    And,
    Or,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Num(f64),
    Str(String),
    Ident(String),
    Op(String),
    LParen,
    RParen,
    Comma,
}

fn lex(input: &str) -> Result<Vec<Token>> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
        {
            let start = i;
            let mut seen_dot = false;
            while i < chars.len() {
                let d = chars[i];
                if d.is_ascii_digit() {
                    i += 1;
                } else if d == '.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            let text: String = chars[start..i].iter().collect();
            let n = text
                .parse::<f64>()
                .map_err(|_| Error::Evaluation(format!("数字无效: {text}")))?;
            out.push(Token::Num(n));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            out.push(Token::Ident(chars[start..i].iter().collect()));
            continue;
        }
        if c == '"' || c == '\'' {
            let quote = c;
            i += 1;
            let mut text = String::new();
            while i < chars.len() && chars[i] != quote {
                text.push(chars[i]);
                i += 1;
            }
            if i >= chars.len() {
                return Err(Error::Evaluation("字符串未闭合".into()));
            }
            i += 1;
            out.push(Token::Str(text));
            continue;
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        if matches!(two.as_str(), ">=" | "<=" | "==" | "!=" | "&&" | "||") {
            out.push(Token::Op(two));
            i += 2;
            continue;
        }
        match c {
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '>' | '<' | '+' | '-' | '*' | '/' | '&' | '|' | '!' => {
                out.push(Token::Op(c.to_string()));
                i += 1;
            }
            _ => return Err(Error::Evaluation(format!("未知字符: {c}"))),
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(input: &str) -> Result<Self> {
        Ok(Self {
            tokens: lex(input)?,
            pos: 0,
        })
    }
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }
    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        t
    }
    fn eat_op(&mut self, op: &str) -> bool {
        let hit = match self.peek() {
            Some(Token::Op(v)) => v == op,
            Some(Token::Ident(v)) => v == op,
            Some(Token::LParen) => op == "(",
            Some(Token::RParen) => op == ")",
            Some(Token::Comma) => op == ",",
            _ => false,
        };
        if hit {
            self.pos += 1;
        }
        hit
    }
    fn parse(mut self) -> Result<Expr> {
        let e = self.or()?;
        if self.pos != self.tokens.len() {
            return Err(Error::Evaluation("表达式尾部有多余 token".into()));
        }
        Ok(e)
    }
    fn or(&mut self) -> Result<Expr> {
        let mut left = self.and()?;
        loop {
            if self.eat_op("or") || self.eat_op("||") || self.eat_op("|") {
                let right = self.and()?;
                left = Expr::Binary(BinOp::Or, Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }
    fn and(&mut self) -> Result<Expr> {
        let mut left = self.not()?;
        loop {
            if self.eat_op("and") || self.eat_op("&&") || self.eat_op("&") {
                let right = self.not()?;
                left = Expr::Binary(BinOp::And, Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }
    fn not(&mut self) -> Result<Expr> {
        if self.eat_op("not") || self.eat_op("!") {
            Ok(Expr::Unary(UnOp::Not, Box::new(self.not()?)))
        } else {
            self.cmp()
        }
    }
    fn cmp(&mut self) -> Result<Expr> {
        let left = self.add()?;
        let op = match self.peek() {
            Some(Token::Op(v)) if matches!(v.as_str(), ">" | ">=" | "<" | "<=" | "==" | "!=") => {
                let v = v.clone();
                self.pos += 1;
                v
            }
            _ => return Ok(left),
        };
        let right = self.add()?;
        let op = match op.as_str() {
            ">" => BinOp::Gt,
            ">=" => BinOp::Ge,
            "<" => BinOp::Lt,
            "<=" => BinOp::Le,
            "==" => BinOp::Eq,
            "!=" => BinOp::Ne,
            _ => unreachable!(),
        };
        Ok(Expr::Binary(op, Box::new(left), Box::new(right)))
    }
    fn add(&mut self) -> Result<Expr> {
        let mut left = self.mul()?;
        loop {
            let op = if self.eat_op("+") {
                BinOp::Add
            } else if self.eat_op("-") {
                BinOp::Sub
            } else {
                break;
            };
            let right = self.mul()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }
    fn mul(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat_op("*") {
                BinOp::Mul
            } else if self.eat_op("/") {
                BinOp::Div
            } else {
                break;
            };
            let right = self.unary()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }
    fn unary(&mut self) -> Result<Expr> {
        if self.eat_op("-") {
            Ok(Expr::Unary(UnOp::Neg, Box::new(self.unary()?)))
        } else if self.eat_op("+") {
            self.unary()
        } else {
            self.primary()
        }
    }
    fn primary(&mut self) -> Result<Expr> {
        match self.next() {
            Some(Token::Num(v)) => Ok(Expr::Num(v)),
            Some(Token::Str(v)) => Ok(Expr::Str(v)),
            Some(Token::Ident(name)) => {
                if name == "true" {
                    return Ok(Expr::Bool(true));
                }
                if name == "false" {
                    return Ok(Expr::Bool(false));
                }
                if self.eat_op("(") {
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        loop {
                            args.push(self.or()?);
                            if self.eat_op(",") {
                                continue;
                            }
                            break;
                        }
                    }
                    if !self.eat_op(")") {
                        return Err(Error::Evaluation(format!("函数 {name} 缺少 )")));
                    }
                    Ok(Expr::Call(name, args))
                } else {
                    Ok(Expr::Ident(name))
                }
            }
            Some(Token::LParen) => {
                let e = self.or()?;
                if !self.eat_op(")") {
                    return Err(Error::Evaluation("缺少 )".into()));
                }
                Ok(e)
            }
            other => Err(Error::Evaluation(format!("意外的 token: {other:?}"))),
        }
    }
}

impl Expr {
    pub fn parse(input: &str) -> Result<Self> {
        Parser::new(input)?.parse()
    }
    pub fn eval(&self, ctx: &EvalContext<'_>) -> Result<Value> {
        match self {
            Self::Num(v) => Ok(Value::Num(*v)),
            Self::Str(v) => Ok(Value::Str(v.clone())),
            Self::Bool(v) => Ok(Value::Bool(*v)),
            Self::Ident(name) => ctx.field(name),
            Self::Unary(UnOp::Neg, e) => Ok(Value::Num(-e.eval(ctx)?.num()?)),
            Self::Unary(UnOp::Not, e) => Ok(Value::Bool(!e.eval(ctx)?.truthy())),
            Self::Binary(BinOp::And, a, b) => {
                Ok(Value::Bool(a.eval(ctx)?.truthy() && b.eval(ctx)?.truthy()))
            }
            Self::Binary(BinOp::Or, a, b) => {
                Ok(Value::Bool(a.eval(ctx)?.truthy() || b.eval(ctx)?.truthy()))
            }
            Self::Binary(op, a, b) => {
                let av = a.eval(ctx)?;
                let bv = b.eval(ctx)?;
                match op {
                    BinOp::Add => Ok(Value::Num(av.num()? + bv.num()?)),
                    BinOp::Sub => Ok(Value::Num(av.num()? - bv.num()?)),
                    BinOp::Mul => Ok(Value::Num(av.num()? * bv.num()?)),
                    BinOp::Div => Ok(Value::Num(av.num()? / bv.num()?)),
                    BinOp::Gt => Ok(Value::Bool(av.num()? > bv.num()?)),
                    BinOp::Ge => Ok(Value::Bool(av.num()? >= bv.num()?)),
                    BinOp::Lt => Ok(Value::Bool(av.num()? < bv.num()?)),
                    BinOp::Le => Ok(Value::Bool(av.num()? <= bv.num()?)),
                    BinOp::Eq => Ok(Value::Bool(av == bv)),
                    BinOp::Ne => Ok(Value::Bool(av != bv)),
                    BinOp::And | BinOp::Or => unreachable!(),
                }
            }
            Self::Call(name, args) => ctx.call(name, args),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MarketExtras {
    #[serde(default)]
    pub values: BTreeMap<String, BTreeMap<String, f64>>,
    #[serde(default)]
    pub news_sentiment: BTreeMap<String, f64>,
}

impl MarketExtras {
    pub fn get(&self, symbol: &str, field: &str) -> Option<f64> {
        if field == "news_sentiment" {
            return self.news_sentiment.get(symbol).copied();
        }
        self.values.get(field).and_then(|m| m.get(symbol)).copied()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CrossSection {
    pub rank: BTreeMap<String, BTreeMap<String, f64>>,
    pub z: BTreeMap<String, BTreeMap<String, f64>>,
}

impl CrossSection {
    pub fn rank_of(&self, field: &str, symbol: &str) -> Option<f64> {
        self.rank.get(field).and_then(|m| m.get(symbol)).copied()
    }
    pub fn z_of(&self, field: &str, symbol: &str) -> Option<f64> {
        self.z.get(field).and_then(|m| m.get(symbol)).copied()
    }
}

pub struct EvalContext<'a> {
    pub symbol: &'a SymbolFeatures,
    pub regime: &'a str,
    pub extras: &'a MarketExtras,
    pub cross: &'a CrossSection,
    pub params: &'a BTreeMap<String, f64>,
}

impl<'a> EvalContext<'a> {
    fn candles(&self) -> &'a [Bar] {
        if self.symbol.candles_1h.is_empty() {
            &self.symbol.candles_4h
        } else {
            &self.symbol.candles_1h
        }
    }
    fn field(&self, name: &str) -> Result<Value> {
        if name == "regime" {
            return Ok(Value::Str(self.regime.to_string()));
        }
        if name == "symbol" {
            return Ok(Value::Str(self.symbol.symbol.clone()));
        }
        if let Some(v) = self.params.get(name) {
            return Ok(Value::Num(*v));
        }
        if let Some(v) = self.extras.get(&self.symbol.symbol, name) {
            return Ok(Value::Num(v));
        }
        let v = match name {
            "close" => last_close(self.candles()),
            "open" => self.candles().last().map(|b| b.open),
            "high" => self.candles().last().map(|b| b.high),
            "low" => self.candles().last().map(|b| b.low),
            "volume" => self.candles().last().map(|b| b.volume),
            "quote_volume" => self.symbol.quote_volume_24h,
            "funding_rate" => self.symbol.funding_rate,
            "funding_percentile" => self.symbol.funding_percentile,
            "open_interest" => self.symbol.open_interest,
            "oi_change_pct" => self.symbol.oi_change_pct,
            "book_imbalance" => self.symbol.book_imbalance,
            "taker_delta" => self.symbol.taker_buy_sell_delta,
            "cvd_usd" => self.symbol.cvd_usd,
            "spread_pct" => self.symbol.spread_pct,
            "depth_usd" => self.symbol.depth_usd,
            "cross_section_rank" => self.symbol.cross_section_rank,
            "cross_section_zscore" => self.symbol.cross_section_zscore,
            "listing_age_days" => self.symbol.listing_age_days.map(|v| v as f64),
            _ => None,
        };
        Ok(Value::Num(v.unwrap_or(f64::NAN)))
    }
    fn call(&self, name: &str, args: &[Expr]) -> Result<Value> {
        let n = |idx: usize| -> Result<f64> {
            args.get(idx)
                .ok_or_else(|| Error::Evaluation(format!("{name} 缺少参数")))?
                .eval(self)?
                .num()
        };
        let name_arg = |idx: usize| -> Result<String> {
            match args.get(idx) {
                Some(Expr::Ident(v)) | Some(Expr::Str(v)) => Ok(v.clone()),
                _ => Err(Error::Evaluation(format!(
                    "{name} requires a field-name argument"
                ))),
            }
        };
        let closes = closes(self.candles());
        let num = match name {
            "abs" => n(0)?.abs(),
            "sqrt" => n(0)?.max(0.0).sqrt(),
            "log" => n(0)?.max(1e-12).ln(),
            "min" => n(0)?.min(n(1)?),
            "max" => n(0)?.max(n(1)?),
            "clamp" => n(0)?.max(n(1)?).min(n(2)?),
            "sign" => n(0)?.signum(),
            "sma" => sma_last(&closes, n(0)? as usize),
            "ema" => ema_last(&closes, n(0)? as usize),
            "rsi" => rsi_last(&closes, n(0)? as usize),
            "atr_pct" => atr_pct(self.candles(), n(0)? as usize),
            "ret" => ret(&closes, n(0)? as usize),
            "vol" => vol(&closes, n(0)? as usize),
            "highest" => highest(self.candles(), n(0)? as usize),
            "lowest" => lowest(self.candles(), n(0)? as usize),
            "highest_prev" => highest_prev(self.candles(), n(0)? as usize),
            "lowest_prev" => lowest_prev(self.candles(), n(0)? as usize),
            "vwap" => vwap(self.candles(), n(0)? as usize),
            "sma4" => sma_last(&bars_closes(&self.symbol.candles_4h), n(0)? as usize),
            "ema4" => ema_last(&bars_closes(&self.symbol.candles_4h), n(0)? as usize),
            "rsi4" => rsi_last(&bars_closes(&self.symbol.candles_4h), n(0)? as usize),
            "ret4" => ret(&bars_closes(&self.symbol.candles_4h), n(0)? as usize),
            "xrank" => {
                let field = name_arg(0)?;
                self.cross
                    .rank_of(&field, &self.symbol.symbol)
                    .unwrap_or(f64::NAN)
            }
            "xz" => {
                let field = name_arg(0)?;
                self.cross
                    .z_of(&field, &self.symbol.symbol)
                    .unwrap_or(f64::NAN)
            }
            _ => return Err(Error::Evaluation(format!("未知函数: {name}"))),
        };
        Ok(Value::Num(num))
    }
}

fn last_close(bars: &[Bar]) -> Option<f64> {
    bars.last().map(|b| b.close)
}
fn bars_closes(bars: &[Bar]) -> Vec<f64> {
    bars.iter().map(|b| b.close).collect()
}
fn closes(bars: &[Bar]) -> Vec<f64> {
    bars.iter().map(|b| b.close).collect()
}

fn sma_last(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() < period {
        return f64::NAN;
    }
    values[values.len() - period..].iter().sum::<f64>() / period as f64
}

fn ema_last(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() < period {
        return f64::NAN;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut out = values[values.len() - period];
    for v in &values[values.len() - period + 1..] {
        out = alpha * *v + (1.0 - alpha) * out;
    }
    out
}

fn rsi_last(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() <= period {
        return f64::NAN;
    }
    let mut gains = 0.0;
    let mut losses = 0.0;
    for pair in values.windows(2).rev().take(period) {
        let d = pair[1] - pair[0];
        if d >= 0.0 {
            gains += d;
        } else {
            losses -= d;
        }
    }
    if losses == 0.0 {
        return 100.0;
    }
    let rs = gains / losses;
    100.0 - 100.0 / (1.0 + rs)
}

fn atr_pct(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() <= period {
        return f64::NAN;
    }
    let mut sum = 0.0;
    for i in bars.len() - period..bars.len() {
        let prev = bars[i - 1].close;
        let b = &bars[i];
        sum += (b.high - b.low)
            .max((b.high - prev).abs())
            .max((b.low - prev).abs());
    }
    let close = bars.last().map(|b| b.close).unwrap_or(f64::NAN);
    if close <= 0.0 {
        f64::NAN
    } else {
        sum / period as f64 / close
    }
}

fn highest(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() < period {
        return f64::NAN;
    }
    bars[bars.len() - period..]
        .iter()
        .map(|b| b.high)
        .fold(f64::NEG_INFINITY, f64::max)
}

fn lowest(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() < period {
        return f64::NAN;
    }
    bars[bars.len() - period..]
        .iter()
        .map(|b| b.low)
        .fold(f64::INFINITY, f64::min)
}

fn highest_prev(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() <= period {
        return f64::NAN;
    }
    let end = bars.len() - 1;
    bars[end - period..end]
        .iter()
        .map(|b| b.high)
        .fold(f64::NEG_INFINITY, f64::max)
}

fn lowest_prev(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() <= period {
        return f64::NAN;
    }
    let end = bars.len() - 1;
    bars[end - period..end]
        .iter()
        .map(|b| b.low)
        .fold(f64::INFINITY, f64::min)
}

fn vwap(bars: &[Bar], period: usize) -> f64 {
    if period == 0 || bars.len() < period {
        return f64::NAN;
    }
    let slice = &bars[bars.len() - period..];
    let volume: f64 = slice
        .iter()
        .map(|b| b.volume)
        .filter(|v| v.is_finite())
        .sum();
    if volume <= 0.0 {
        return f64::NAN;
    }
    let notional: f64 = slice
        .iter()
        .map(|b| ((b.high + b.low + b.close) / 3.0) * b.volume)
        .filter(|v| v.is_finite())
        .sum();
    notional / volume
}

fn ret(values: &[f64], period: usize) -> f64 {
    if period == 0 || values.len() <= period {
        return f64::NAN;
    }
    let prev = values[values.len() - 1 - period];
    if prev <= 0.0 {
        f64::NAN
    } else {
        values[values.len() - 1] / prev - 1.0
    }
}

fn vol(values: &[f64], period: usize) -> f64 {
    if period < 2 || values.len() <= period {
        return f64::NAN;
    }
    let rets: Vec<f64> = values
        .windows(2)
        .rev()
        .take(period)
        .map(|p| p[1] / p[0] - 1.0)
        .collect();
    let mean = rets.iter().sum::<f64>() / rets.len() as f64;
    (rets.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / rets.len() as f64).sqrt()
}
