//! Matter index: candidate lookup for `same_matter` without scanning
//! every judgment per target.
//!
//! `same_matter(a, b)` is true only when the normalized names are
//! equal, or both names split into parties whose last tokens match
//! pairwise (in either orientation). So every true match for a
//! target lives in one of three buckets: the target's normalized
//! name, or the last token of either target party. The index
//! collects those buckets and runs the full `same_matter` check on
//! the candidates only — semantics identical to a full scan, cost
//! proportional to bucket size instead of corpus size.
//!
//! Without this, resolution was quadratic in (edges × judgments):
//! at 48k edges × 36k judgments a single Ask spun a CPU core for
//! 12+ minutes inside `resolve_below` (2026-12-09 live stack:
//! `same_matter → split_parties`).

use std::collections::HashMap;

use crate::normalize::{normalize_name, same_matter, split_parties};
use crate::types::Judgment;

fn last_token(party: &str) -> &str {
    party.split(' ').last().unwrap_or("")
}

/// Index over a judgment slice for same-matter candidate lookup.
pub struct MatterIndex<'a> {
    judgments: &'a [Judgment],
    by_normalized: HashMap<String, Vec<usize>>,
    by_last_token: HashMap<String, Vec<usize>>,
    by_id: HashMap<&'a str, usize>,
}

impl<'a> MatterIndex<'a> {
    pub fn new(judgments: &'a [Judgment]) -> Self {
        let mut by_normalized: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_last_token: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_id: HashMap<&'a str, usize> = HashMap::new();
        for (i, j) in judgments.iter().enumerate() {
            by_id.entry(j.id.as_str()).or_insert(i);
            by_normalized
                .entry(normalize_name(&j.case_name))
                .or_default()
                .push(i);
            if let Some((p1, p2)) = split_parties(&j.case_name) {
                for tok in [last_token(&p1), last_token(&p2)] {
                    if !tok.is_empty() {
                        by_last_token.entry(tok.to_string()).or_default().push(i);
                    }
                }
            }
        }
        Self {
            judgments,
            by_normalized,
            by_last_token,
            by_id,
        }
    }

    pub fn by_id(&self, id: &str) -> Option<&'a Judgment> {
        self.by_id.get(id).map(|&i| &self.judgments[i])
    }

    /// Every judgment with `same_matter(target, j.case_name)`, in
    /// original slice order (deterministic; identical result to
    /// filtering the whole slice).
    pub fn matching(&self, target: &str) -> Vec<&'a Judgment> {
        let mut idx: Vec<usize> = Vec::new();
        if let Some(v) = self.by_normalized.get(&normalize_name(target)) {
            idx.extend(v.iter().copied());
        }
        if let Some((t1, t2)) = split_parties(target) {
            for tok in [last_token(&t1), last_token(&t2)] {
                if let Some(v) = self.by_last_token.get(tok) {
                    idx.extend(v.iter().copied());
                }
            }
        }
        idx.sort_unstable();
        idx.dedup();
        idx.into_iter()
            .map(|i| &self.judgments[i])
            .filter(|j| same_matter(target, &j.case_name))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Forum;

    fn j(id: &str, name: &str) -> Judgment {
        Judgment::new(id, name, Forum::SupremeCourt)
    }

    #[test]
    fn matching_equals_full_scan() {
        let js = vec![
            j("1", "Kumar v. State of Bihar"),
            j("2", "State of Bihar v. Kumar"),
            j("3", "Sharma v. State of Bihar"),
            j("4", "Kesavananda Bharati v. State of Kerala"),
            j("5", "State v. Kumar"),
            j("6", "Union of India v. R. Gandhi"),
            j("7", "In re: Special Courts Bill"),
        ];
        let idx = MatterIndex::new(&js);
        for target in [
            "Kumar v. State of Bihar",
            "State of Bihar v. Kumar",
            "Kumar v. State",
            "Sharma v. State of Bihar",
            "Kesavananda Bharati v. State of Kerala",
            "Union of India v. Gandhi",
            "In re: Special Courts Bill",
            "Nonexistent v. Nobody",
        ] {
            let via_index: Vec<&str> = idx.matching(target).iter().map(|j| j.id.as_str()).collect();
            let via_scan: Vec<&str> = js
                .iter()
                .filter(|j| same_matter(target, &j.case_name))
                .map(|j| j.id.as_str())
                .collect();
            assert_eq!(via_index, via_scan, "target {target}");
        }
    }
}
