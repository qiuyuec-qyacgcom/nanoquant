use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::replay::StrategyMetric;
use crate::strategy::{Strategy, StrategyRegistry};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DuplicateMember {
    pub id: String,
    pub code: String,
    pub weight: f64,
    pub score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DuplicateCluster {
    pub family: String,
    pub similarity: f64,
    pub keep: DuplicateMember,
    pub archive: Vec<DuplicateMember>,
}

fn tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            out.insert(normalize_token(&current));
            current.clear();
        }
    }
    if !current.is_empty() {
        out.insert(normalize_token(&current));
    }
    out
}

fn normalize_token(token: &str) -> String {
    if token.chars().all(|c| c.is_ascii_digit() || c == '.') {
        "#".into()
    } else {
        token.to_string()
    }
}

pub fn similarity(a: &Strategy, b: &Strategy) -> f64 {
    if a.family != b.family {
        return 0.0;
    }
    let ta = tokens(&format!(
        "{} {} {}",
        a.long_when,
        a.short_when,
        a.filters.join(" ")
    ));
    let tb = tokens(&format!(
        "{} {} {}",
        b.long_when,
        b.short_when,
        b.filters.join(" ")
    ));
    if ta.is_empty() && tb.is_empty() {
        return 1.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

pub fn clusters(registry: &StrategyRegistry, threshold: f64) -> Vec<Vec<String>> {
    let items: Vec<&Strategy> = registry.iter().collect();
    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], x: usize) -> usize {
        if parent[x] != x {
            let root = find(parent, parent[x]);
            parent[x] = root;
        }
        parent[x]
    }
    for i in 0..n {
        for j in i + 1..n {
            if similarity(items[i], items[j]) >= threshold {
                let ri = find(&mut parent, i);
                let rj = find(&mut parent, j);
                if ri != rj {
                    parent[rj] = ri;
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (i, item) in items.iter().enumerate() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(item.id.clone());
    }
    groups.into_values().filter(|g| g.len() > 1).collect()
}

pub fn plan(
    registry: &StrategyRegistry,
    metrics: &BTreeMap<String, StrategyMetric>,
    threshold: f64,
) -> Vec<DuplicateCluster> {
    let mut out = Vec::new();
    for ids in clusters(registry, threshold) {
        let mut members: Vec<DuplicateMember> = ids
            .iter()
            .filter_map(|id| {
                let metric = metrics.get(id)?;
                if metric.trades == 0 {
                    return None;
                }
                registry.get(id).map(|s| DuplicateMember {
                    id: s.id.clone(),
                    code: s.code.clone(),
                    weight: s.weight,
                    score: metric.score,
                })
            })
            .collect();
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.weight
                        .partial_cmp(&a.weight)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        let keep = members.remove(0);
        let family = registry
            .get(&keep.id)
            .map(|s| s.family.clone())
            .unwrap_or_default();
        let a = registry.get(&keep.id).unwrap();
        let b = registry.get(&members[0].id).unwrap();
        out.push(DuplicateCluster {
            family,
            similarity: similarity(a, b),
            keep,
            archive: members,
        });
    }
    out
}
