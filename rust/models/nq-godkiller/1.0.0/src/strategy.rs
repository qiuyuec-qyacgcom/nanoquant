use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::expr::Expr;

pub const SCHEMA: &str = "nq-godkiller.strategy/v1";

fn default_true() -> bool {
    true
}
fn default_weight() -> f64 {
    1.0
}
fn default_direction() -> DirectionMode {
    DirectionMode::Both
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectionMode {
    #[default]
    Both,
    LongOnly,
    ShortOnly,
    FlatOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RiskSpec {
    #[serde(default = "default_stop")]
    pub stop_atr: f64,
    #[serde(default = "default_tp")]
    pub take_profit_atr: f64,
    #[serde(default = "default_hold")]
    pub max_hold_hours: i64,
    #[serde(default = "default_rr")]
    pub min_rr: f64,
}
fn default_stop() -> f64 {
    2.0
}
fn default_tp() -> f64 {
    3.0
}
fn default_hold() -> i64 {
    24
}
fn default_rr() -> f64 {
    1.2
}
impl Default for RiskSpec {
    fn default() -> Self {
        Self {
            stop_atr: 2.0,
            take_profit_atr: 3.0,
            max_hold_hours: 24,
            min_rr: 1.2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewsSpec {
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default = "default_veto")]
    pub veto_abs: f64,
    #[serde(default = "default_boost")]
    pub boost: f64,
}
fn default_veto() -> f64 {
    0.7
}
fn default_boost() -> f64 {
    0.2
}
impl Default for NewsSpec {
    fn default() -> Self {
        Self {
            sensitive: false,
            veto_abs: 0.7,
            boost: 0.2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceSpec {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub kind: String,
}
impl Default for SourceSpec {
    fn default() -> Self {
        Self {
            title: String::new(),
            url: String::new(),
            kind: "public_research".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Strategy {
    pub schema: String,
    pub id: String,
    pub name: String,
    pub code: String,
    pub family: String,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default)]
    pub regimes: Vec<String>,
    #[serde(default)]
    pub timeframes: Vec<String>,
    #[serde(default = "default_direction")]
    pub direction: DirectionMode,
    #[serde(default)]
    pub long_when: String,
    #[serde(default)]
    pub short_when: String,
    #[serde(default)]
    pub score: Option<String>,
    #[serde(default)]
    pub edge_pct: Option<String>,
    #[serde(default)]
    pub filters: Vec<String>,
    #[serde(default)]
    pub risk: RiskSpec,
    #[serde(default)]
    pub news: NewsSpec,
    #[serde(default)]
    pub source: SourceSpec,
    #[serde(default)]
    pub notes: String,
    pub compact: String,
    #[serde(default)]
    pub tags: Vec<String>,
}
fn default_version() -> u32 {
    1
}

impl Strategy {
    pub fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err(Error::Validation(format!(
                "{} schema 必须是 {SCHEMA}",
                self.id
            )));
        }
        if !valid_id(&self.id) {
            return Err(Error::Validation(format!("非法 strategy id: {}", self.id)));
        }
        if !valid_code(&self.code) {
            return Err(Error::Validation(format!(
                "非法 code: {}（2-8 位大写字母/数字）",
                self.code
            )));
        }
        if !(0.05..=3.0).contains(&self.weight) {
            return Err(Error::Validation(format!(
                "{} weight 越界: {}",
                self.id, self.weight
            )));
        }
        if self.compact.trim().is_empty() {
            return Err(Error::Validation(format!("{} compact 不能为空", self.id)));
        }
        if self.long_when.trim().is_empty() && self.short_when.trim().is_empty() {
            return Err(Error::Validation(format!(
                "{} 至少要有 long_when 或 short_when",
                self.id
            )));
        }
        for (label, text) in [
            ("long_when", &self.long_when),
            ("short_when", &self.short_when),
            ("score", self.score.as_ref().unwrap_or(&String::new())),
            ("edge_pct", self.edge_pct.as_ref().unwrap_or(&String::new())),
        ] {
            if !text.trim().is_empty() {
                Expr::parse(text)
                    .map_err(|e| Error::Validation(format!("{} {label}: {e}", self.id)))?;
            }
        }
        for filter in &self.filters {
            Expr::parse(filter)
                .map_err(|e| Error::Validation(format!("{} filter: {e}", self.id)))?;
        }
        if let Some(url) = Some(&self.source.url) {
            if !url.trim().is_empty() && !url.starts_with("http") {
                return Err(Error::Validation(format!(
                    "{} source.url 必须是 http(s)",
                    self.id
                )));
            }
        }
        if !self.risk.stop_atr.is_finite() || self.risk.stop_atr <= 0.0 {
            return Err(Error::Validation(format!("{} stop_atr 非法", self.id)));
        }
        Ok(())
    }

    pub fn canonical_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn hash(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(hex(&Sha256::digest(&bytes)))
    }

    pub fn is_regime_allowed(&self, regime: &str) -> bool {
        self.regimes.is_empty()
            || self
                .regimes
                .iter()
                .any(|r| r == "all" || r.eq_ignore_ascii_case(regime))
    }

    pub fn one_line(&self) -> String {
        format!(
            "{}[{}] {} w={:.2} v{}",
            self.code, self.id, self.name, self.weight, self.version
        )
    }
}

fn valid_id(value: &str) -> bool {
    (3..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !value.starts_with('_')
}
fn valid_code(value: &str) -> bool {
    (2..=8).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}
fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyIndexEntry {
    pub id: String,
    pub code: String,
    pub name: String,
    pub family: String,
    pub version: u32,
    pub enabled: bool,
    pub weight: f64,
    pub hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StrategyIndex {
    pub schema: String,
    pub count: usize,
    pub strategies: Vec<StrategyIndexEntry>,
}

#[derive(Clone)]
pub struct StrategyRegistry {
    root: PathBuf,
    items: BTreeMap<String, Strategy>,
}

impl StrategyRegistry {
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        let mut items = BTreeMap::new();
        let mut codes: BTreeSet<String> = BTreeSet::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let path = entry.path();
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
            let text = fs::read_to_string(&path)?;
            let strategy: Strategy = serde_json::from_str(&text)?;
            strategy.validate()?;
            if !codes.insert(strategy.code.clone()) {
                return Err(Error::Validation(format!(
                    "duplicate strategy code: {}",
                    strategy.code
                )));
            }
            if items.insert(strategy.id.clone(), strategy).is_some() {
                return Err(Error::Validation(format!(
                    "重复 strategy id: {}",
                    path.display()
                )));
            }
        }
        Ok(Self { root, items })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn get(&self, id: &str) -> Option<&Strategy> {
        self.items.get(id)
    }
    pub fn iter(&self) -> impl Iterator<Item = &Strategy> {
        self.items.values()
    }
    pub fn enabled(&self) -> impl Iterator<Item = &Strategy> {
        self.items.values().filter(|s| s.enabled)
    }

    pub fn add_json(&mut self, text: &str, overwrite: bool) -> Result<Strategy> {
        let strategy: Strategy = serde_json::from_str(text)?;
        strategy.validate()?;
        if !overwrite && self.items.contains_key(&strategy.id) {
            return Err(Error::Validation(format!(
                "strategy 已存在: {}",
                strategy.id
            )));
        }
        if self
            .items
            .values()
            .any(|s| s.id != strategy.id && s.code == strategy.code)
        {
            return Err(Error::Validation(format!(
                "strategy code already exists: {}",
                strategy.code
            )));
        }
        self.write(&strategy)?;
        self.items.insert(strategy.id.clone(), strategy.clone());
        self.rebuild_index()?;
        Ok(strategy)
    }

    pub fn add(&mut self, strategy: Strategy, overwrite: bool) -> Result<Strategy> {
        self.add_json(&serde_json::to_string(&strategy)?, overwrite)
    }

    pub fn archive(&mut self, id: &str) -> Result<PathBuf> {
        self.items
            .remove(id)
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        let archive_dir = self.root.join("archive");
        fs::create_dir_all(&archive_dir)?;
        let source = self.path_for(id);
        let target = archive_dir.join(format!("{id}.json"));
        if source.exists() {
            fs::rename(source, &target)?;
        }
        let packed = self.root.join("packed").join(format!("{id}.nqg"));
        if packed.exists() {
            let _ = fs::remove_file(packed);
        }
        self.rebuild_index()?;
        Ok(target)
    }

    pub fn remove(&mut self, id: &str) -> Result<Strategy> {
        let strategy = self
            .items
            .remove(id)
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        let path = self.path_for(id);
        if path.exists() {
            fs::remove_file(path)?;
        }
        self.rebuild_index()?;
        Ok(strategy)
    }

    pub fn set_weight(&mut self, id: &str, weight: f64) -> Result<Strategy> {
        if !(0.05..=3.0).contains(&weight) {
            return Err(Error::Validation(format!("weight 越界: {weight}")));
        }
        let mut strategy = self
            .items
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        strategy.weight = weight;
        strategy.version += 1;
        strategy.validate()?;
        self.write(&strategy)?;
        self.items.insert(id.to_string(), strategy.clone());
        self.rebuild_index()?;
        Ok(strategy)
    }

    pub fn apply_patch(&mut self, id: &str, patch: &StrategyPatch) -> Result<Strategy> {
        let mut strategy = self
            .items
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        patch.apply(&mut strategy)?;
        strategy.version += 1;
        if !patch.note.trim().is_empty() {
            if !strategy.notes.is_empty() {
                strategy.notes.push_str(" | ");
            }
            strategy.notes.push_str(&patch.note);
        }
        strategy.validate()?;
        self.write(&strategy)?;
        self.items.insert(id.to_string(), strategy.clone());
        self.rebuild_index()?;
        Ok(strategy)
    }

    pub fn index(&self) -> Result<StrategyIndex> {
        let mut strategies = Vec::new();
        for strategy in self.items.values() {
            strategies.push(StrategyIndexEntry {
                id: strategy.id.clone(),
                code: strategy.code.clone(),
                name: strategy.name.clone(),
                family: strategy.family.clone(),
                version: strategy.version,
                enabled: strategy.enabled,
                weight: strategy.weight,
                hash: strategy.hash()?,
            });
        }
        Ok(StrategyIndex {
            schema: "nq-godkiller.strategy-index/v1".into(),
            count: strategies.len(),
            strategies,
        })
    }

    pub fn rebuild_index(&self) -> Result<()> {
        let index = self.index()?;
        let text = serde_json::to_string_pretty(&index)?;
        atomic_write(&self.root.join("_index.json"), text.as_bytes())
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn write(&self, strategy: &Strategy) -> Result<()> {
        let text = strategy.canonical_json()?;
        atomic_write(&self.path_for(&strategy.id), text.as_bytes())
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, data)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StrategyPatch {
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub long_when: Option<String>,
    #[serde(default)]
    pub short_when: Option<String>,
    #[serde(default)]
    pub score: Option<String>,
    #[serde(default)]
    pub add_filter: Option<String>,
    #[serde(default)]
    pub news_veto_abs: Option<f64>,
    #[serde(default)]
    pub add_tag: Option<String>,
}

impl StrategyPatch {
    fn apply(&self, strategy: &mut Strategy) -> Result<()> {
        if let Some(weight) = self.weight {
            if !(0.05..=3.0).contains(&weight) {
                return Err(Error::Validation("weight 越界".into()));
            }
            strategy.weight = weight;
        }
        if let Some(enabled) = self.enabled {
            strategy.enabled = enabled;
        }
        if let Some(v) = &self.long_when {
            Expr::parse(v)?;
            strategy.long_when = v.clone();
        }
        if let Some(v) = &self.short_when {
            Expr::parse(v)?;
            strategy.short_when = v.clone();
        }
        if let Some(v) = &self.score {
            Expr::parse(v)?;
            strategy.score = Some(v.clone());
        }
        if let Some(v) = &self.add_filter {
            Expr::parse(v)?;
            strategy.filters.push(v.clone());
        }
        if let Some(v) = self.news_veto_abs {
            strategy.news = NewsSpec {
                sensitive: true,
                veto_abs: v,
                ..strategy.news.clone()
            };
        }
        if let Some(v) = &self.add_tag {
            if !strategy.tags.contains(v) {
                strategy.tags.push(v.clone());
            }
        }
        Ok(())
    }
}
