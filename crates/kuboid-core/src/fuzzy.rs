//! Fuzzy matcher for the command palette, the type switcher and the sidebar search.
//!
//! A case-insensitive subsequence match scored by dynamic programming (the fzf scheme, reduced):
//! every matched character scores, characters at the start of a word (after a separator, or a
//! camelCase hump) and characters contiguous with the previous match score extra, and every gap
//! costs a flat penalty (flat, so acronym-style queries such as `pvc` or `sa` are not punished
//! for the length of the words they abbreviate).
//! Prefix and exact matches get a flat bonus on top so they always outrank scattered ones, and
//! shorter candidates win ties. Whitespace in the query is ignored.
//!
//! Scratch buffers live in a thread-local, so matching allocates only for the returned ranges
//! (inline up to four runs).

use std::cell::RefCell;
use std::ops::Range;

use smallvec::SmallVec;

/// A successful match of a query against a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// Higher is better. Only comparable between matches of the same query.
    pub score: i32,
    /// Byte ranges of the candidate to highlight: ascending, non-overlapping, on char boundaries.
    pub ranges: SmallVec<[Range<usize>; 4]>,
}

const MATCH: i32 = 16;
const BONUS_BOUNDARY: i32 = 10;
const BONUS_CAMEL: i32 = 9;
/// Bonus for a match directly after the previous one. At least the boundary bonus, so a
/// contiguous run is never broken up to chase a word start.
const BONUS_CONSECUTIVE: i32 = 10;
const GAP: i32 = 4;
/// Cap on the penalty for unmatched characters before the first match.
const MAX_LEADING_PENALTY: i32 = 6;
const BONUS_PREFIX: i32 = 24;
const BONUS_EXACT: i32 = 40;
/// Cap on the penalty for candidate characters the query did not cover.
const MAX_LENGTH_PENALTY: i32 = 16;
/// Above this many DP cells the matcher falls back to a greedy leftmost match.
const MAX_CELLS: usize = 1 << 18;
const UNREACHABLE: i32 = i32::MIN / 2;

#[derive(Clone, Copy)]
struct Ch {
    /// Byte offset in the candidate.
    at: u32,
    lower: char,
    bonus: i32,
}

#[derive(Default)]
struct Scratch {
    query: Vec<char>,
    cand: Vec<Ch>,
    score: Vec<i32>,
    /// For each DP cell, the candidate index the previous query char was matched at.
    prev: Vec<u32>,
    positions: Vec<u32>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

fn lower(c: char) -> char {
    if c.is_ascii() { c.to_ascii_lowercase() } else { c.to_lowercase().next().unwrap_or(c) }
}

/// Matches `query` against `candidate`. Returns `None` unless every non-whitespace character of
/// the query occurs in the candidate, in order, ignoring case. An empty query matches everything
/// with score 0 and no ranges.
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<Match> {
    SCRATCH.with_borrow_mut(|scratch| scratch.run(query, candidate))
}

/// Matches every item and returns `(index into items, match)` for those that match, best first.
/// Equal scores keep the order of `items`.
pub fn rank<T>(query: &str, items: &[T], key: impl Fn(&T) -> &str) -> Vec<(usize, Match)> {
    let mut out: Vec<(usize, Match)> =
        items.iter().enumerate().filter_map(|(i, item)| Some((i, fuzzy_match(query, key(item))?))).collect();
    out.sort_by_key(|(_, m)| std::cmp::Reverse(m.score));
    out
}

impl Scratch {
    fn run(&mut self, query: &str, candidate: &str) -> Option<Match> {
        self.query.clear();
        self.query.extend(query.chars().filter(|c| !c.is_whitespace()).map(lower));
        let m = self.query.len();
        if m == 0 {
            return Some(Match { score: 0, ranges: SmallVec::new() });
        }
        if candidate.len() < m || candidate.len() > u32::MAX as usize {
            return None;
        }

        self.cand.clear();
        let mut before: Option<char> = None;
        for (at, c) in candidate.char_indices() {
            let bonus = match before {
                None => BONUS_BOUNDARY,
                Some(p) if !p.is_alphanumeric() => BONUS_BOUNDARY,
                Some(p) if (p.is_lowercase() && c.is_uppercase()) || (!p.is_numeric() && c.is_numeric()) => BONUS_CAMEL,
                Some(_) => 0,
            };
            self.cand.push(Ch { at: at as u32, lower: lower(c), bonus: if c.is_alphanumeric() { bonus } else { 0 } });
            before = Some(c);
        }
        let n = self.cand.len();

        // Cheap rejection (and the greedy positions) before paying for the DP.
        self.positions.clear();
        let mut next = 0;
        for (j, ch) in self.cand.iter().enumerate() {
            if next < m && ch.lower == self.query[next] {
                self.positions.push(j as u32);
                next += 1;
            }
        }
        if next < m {
            return None;
        }

        let mut score = if m.saturating_mul(n) <= MAX_CELLS {
            self.best_alignment(m, n)
        } else {
            let span = (self.positions[m - 1] - self.positions[0]) as i32 + 1;
            MATCH * m as i32 - (span - m as i32)
        };

        let contiguous = self.positions[m - 1] as usize - self.positions[0] as usize == m - 1;
        if contiguous && self.positions[0] == 0 {
            score += BONUS_PREFIX;
            if m == n {
                score += BONUS_EXACT;
            }
        }
        score -= ((n - m) as i32).min(MAX_LENGTH_PENALTY);

        let mut ranges: SmallVec<[Range<usize>; 4]> = SmallVec::new();
        for &p in &self.positions {
            let start = self.cand[p as usize].at as usize;
            let end = self.cand.get(p as usize + 1).map_or(candidate.len(), |c| c.at as usize);
            match ranges.last_mut() {
                Some(last) if last.end == start => last.end = end,
                _ => ranges.push(start..end),
            }
        }
        Some(Match { score, ranges })
    }

    /// Fills `positions` with the highest-scoring alignment and returns its score. The caller
    /// has already established that the query is a subsequence of the candidate.
    fn best_alignment(&mut self, m: usize, n: usize) -> i32 {
        self.score.clear();
        self.score.resize(m * n, UNREACHABLE);
        self.prev.clear();
        self.prev.resize(m * n, 0);

        for j in 0..n {
            let ch = self.cand[j];
            if ch.lower == self.query[0] {
                // The first character's bonus counts double: where a match starts matters most.
                self.score[j] = MATCH + 2 * ch.bonus - (j as i32).min(MAX_LEADING_PENALTY);
            }
        }
        for i in 1..m {
            let (above, row) = self.score.split_at_mut(i * n);
            let above = &above[(i - 1) * n..];
            let row = &mut row[..n];
            // Best score for matching the previous query char at some k <= j - 2 (the nearest
            // such k on ties), with the gap penalty already applied.
            let mut gap_best = UNREACHABLE;
            let mut gap_from = 0u32;
            for j in i..n {
                if j >= 2 && above[j - 2] > UNREACHABLE && above[j - 2] - GAP >= gap_best {
                    gap_best = above[j - 2] - GAP;
                    gap_from = (j - 2) as u32;
                }
                let ch = self.cand[j];
                if ch.lower != self.query[i] {
                    continue;
                }
                let adjacent = if above[j - 1] > UNREACHABLE {
                    above[j - 1] + BONUS_CONSECUTIVE.max(ch.bonus)
                } else {
                    UNREACHABLE
                };
                let gapped = if gap_best > UNREACHABLE { gap_best + ch.bonus } else { UNREACHABLE };
                let (best, from) = if adjacent >= gapped { (adjacent, (j - 1) as u32) } else { (gapped, gap_from) };
                if best > UNREACHABLE {
                    row[j] = best + MATCH;
                    self.prev[i * n + j] = from;
                }
            }
        }

        // Earliest end wins ties, so highlights sit as far left as possible.
        let last = &self.score[(m - 1) * n..];
        let mut end = 0;
        for j in 1..n {
            if last[j] > last[end] {
                end = j;
            }
        }
        let best = last[end];
        self.positions.clear();
        self.positions.resize(m, 0);
        let mut j = end as u32;
        for i in (0..m).rev() {
            self.positions[i] = j;
            j = self.prev[i * n + j as usize];
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, candidate: &str) -> i32 {
        fuzzy_match(query, candidate).unwrap_or_else(|| panic!("{query:?} should match {candidate:?}")).score
    }

    fn highlighted(query: &str, candidate: &str) -> Vec<String> {
        fuzzy_match(query, candidate)
            .map(|m| m.ranges.iter().map(|r| candidate[r.clone()].to_owned()).collect())
            .unwrap_or_default()
    }

    fn ranked<'a>(query: &str, items: &[&'a str]) -> Vec<&'a str> {
        rank(query, items, |s| s).into_iter().map(|(i, _)| items[i]).collect()
    }

    #[test]
    fn subsequence_semantics() {
        assert!(fuzzy_match("pod", "pods").is_some());
        assert!(fuzzy_match("POD", "pods").is_some());
        assert!(fuzzy_match("pod", "PodTemplate").is_some());
        assert!(fuzzy_match("pds", "pods").is_some());
        assert!(fuzzy_match("dop", "pods").is_none());
        assert!(fuzzy_match("podss", "pods").is_none());
        assert!(fuzzy_match("x", "").is_none());
        assert!(fuzzy_match("pp", "p").is_none());
        assert_eq!(fuzzy_match("", "anything"), Some(Match { score: 0, ranges: SmallVec::new() }));
        assert_eq!(fuzzy_match("  ", ""), Some(Match { score: 0, ranges: SmallVec::new() }));
        // Whitespace in the query is ignored.
        assert_eq!(highlighted("apps deploy", "apps/v1/deployments"), ["apps", "deploy"]);
    }

    #[test]
    fn ranges_are_merged_byte_ranges() {
        assert_eq!(highlighted("pod", "pods"), ["pod"]);
        assert_eq!(fuzzy_match("pod", "pods").map(|m| m.ranges.to_vec()), Some(vec![Range { start: 0, end: 3 }]));
        assert_eq!(highlighted("cm", "ConfigMap"), ["C", "M"]);
        assert_eq!(fuzzy_match("cm", "ConfigMap").map(|m| m.ranges.to_vec()), Some(vec![0..1, 6..7]));
        // Multi-byte characters: ranges stay on char boundaries.
        assert_eq!(highlighted("éa", "café-àla"), ["é", "a"]);
        assert_eq!(highlighted("ÉL", "café-àla"), ["é", "l"]);
    }

    #[test]
    fn prefers_word_starts_over_earlier_scattered_letters() {
        // `d` then `s`: the word starts, not the first `s` after the first `d`.
        assert_eq!(highlighted("ds", "daemonsets"), ["d", "s"]);
        assert_eq!(highlighted("ds", "DaemonSet"), ["D", "S"]);
        assert_eq!(highlighted("pvc", "PersistentVolumeClaim"), ["P", "V", "C"]);
        assert_eq!(highlighted("hpa", "HorizontalPodAutoscaler"), ["H", "P", "A"]);
        assert_eq!(highlighted("ksys", "kube-system"), ["k", "sys"]);
        assert_eq!(highlighted("v1", "apps/v1"), ["v1"]);
        // A contiguous run beats restarting at a later boundary.
        assert_eq!(highlighted("depl", "deployments"), ["depl"]);
    }

    #[test]
    fn exact_beats_prefix_beats_scattered() {
        let exact = score("pods", "pods");
        let prefix = score("pods", "podsecuritypolicies");
        let boundary = score("pods", "my-pods");
        let inner = score("pods", "tripods");
        let scattered = score("pods", "p-o-d-s");
        let spread = score("pods", "pXoXdXs");
        assert!(exact > prefix, "{exact} {prefix}");
        assert!(prefix > boundary, "{prefix} {boundary}");
        assert!(boundary > inner, "{boundary} {inner}");
        assert!(prefix > scattered, "{prefix} {scattered}");
        assert!(inner > spread, "{inner} {spread}");
        // Case does not matter for exactness.
        assert_eq!(score("PODS", "pods"), exact);
    }

    #[test]
    fn shorter_candidates_win_among_prefixes() {
        assert_eq!(
            ranked("pod", &["podtemplates", "poddisruptionbudgets", "pods"]),
            ["pods", "podtemplates", "poddisruptionbudgets"]
        );
    }

    #[test]
    fn ranking_expectations() {
        let kinds = [
            "ConfigMap",
            "CronJob",
            "CustomResourceDefinition",
            "DaemonSet",
            "Deployment",
            "Endpoints",
            "HorizontalPodAutoscaler",
            "Ingress",
            "Job",
            "Namespace",
            "Node",
            "PersistentVolume",
            "PersistentVolumeClaim",
            "Pod",
            "PodDisruptionBudget",
            "ReplicaSet",
            "Secret",
            "Service",
            "ServiceAccount",
            "StatefulSet",
        ];
        let first = |q: &str| ranked(q, &kinds).first().copied();
        assert_eq!(first("pod"), Some("Pod"));
        assert_eq!(first("dep"), Some("Deployment"));
        assert_eq!(first("pvc"), Some("PersistentVolumeClaim"));
        assert_eq!(first("pv"), Some("PersistentVolume"));
        assert_eq!(first("cm"), Some("ConfigMap"));
        assert_eq!(first("crd"), Some("CustomResourceDefinition"));
        assert_eq!(first("sa"), Some("ServiceAccount"));
        assert_eq!(first("sts"), Some("StatefulSet"));
        assert_eq!(first("svc"), Some("Service"));
        assert_eq!(first("job"), Some("Job"));
        assert_eq!(first("ns"), Some("Namespace"));
        assert_eq!(first("hpa"), Some("HorizontalPodAutoscaler"));
        assert_eq!(first("zzz"), None);
        assert_eq!(ranked("job", &kinds), ["Job", "CronJob"]);
        assert_eq!(first("node"), Some("Node"));
    }

    #[test]
    fn rank_is_stable_and_complete() {
        let items = ["beta", "alpha", "beta", "gamma"];
        // Empty query: everything, original order.
        assert_eq!(rank("", &items, |s| s).iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 1, 2, 3]);
        // Equal candidates keep their relative order.
        assert_eq!(rank("bet", &items, |s| s).iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 2]);
        struct Item {
            label: String,
        }
        let items = [Item { label: "secrets".into() }, Item { label: "services".into() }];
        assert_eq!(rank("serv", &items, |i| &i.label).iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1]);
    }

    /// The DP must agree with brute force over all alignments, scored independently.
    #[test]
    fn alignment_is_optimal() {
        fn brute(query: &[char], cand: &[Ch], qi: usize, from: usize, prev: Option<usize>) -> i32 {
            if qi == query.len() {
                return 0;
            }
            let mut best = UNREACHABLE;
            for j in from..cand.len() {
                if cand[j].lower != query[qi] {
                    continue;
                }
                let here = match prev {
                    None => MATCH + 2 * cand[j].bonus - (j as i32).min(MAX_LEADING_PENALTY),
                    Some(p) if p + 1 == j => MATCH + BONUS_CONSECUTIVE.max(cand[j].bonus),
                    Some(_) => MATCH + cand[j].bonus - GAP,
                };
                let rest = brute(query, cand, qi + 1, j + 1, Some(j));
                if rest > UNREACHABLE {
                    best = best.max(here + rest);
                }
            }
            best
        }

        let candidates = ["aXbaab-abAb", "kube-system-ksys", "ab", "a-b_a.bAB", "aaaa", "abcabcabc", "BaNaNa-band"];
        let queries = ["a", "ab", "aba", "abab", "ks", "ksys", "aa", "abc", "cab", "bnn", "band"];
        let mut scratch = Scratch::default();
        for candidate in candidates {
            for query in queries {
                let Some(found) = scratch.run(query, candidate) else { continue };
                let (m, n) = (scratch.query.len(), scratch.cand.len());
                let mut want = brute(&scratch.query, &scratch.cand, 0, 0, None);
                let positions = scratch.positions.clone();
                if positions[m - 1] as usize - positions[0] as usize == m - 1 && positions[0] == 0 {
                    want += BONUS_PREFIX + if m == n { BONUS_EXACT } else { 0 };
                }
                want -= ((n - m) as i32).min(MAX_LENGTH_PENALTY);
                assert_eq!(found.score, want, "{query:?} in {candidate:?}");
                assert!(positions.windows(2).all(|w| w[0] < w[1]));
                for (i, &p) in positions.iter().enumerate() {
                    assert_eq!(scratch.cand[p as usize].lower, scratch.query[i]);
                }
            }
        }
    }

    #[test]
    fn huge_candidates_fall_back_to_greedy() {
        let candidate = format!("{}needle", "x".repeat(MAX_CELLS));
        let m = fuzzy_match("needle", &candidate);
        assert_eq!(m.map(|m| m.ranges.to_vec()), Some(vec![Range { start: MAX_CELLS, end: MAX_CELLS + 6 }]));
        assert!(fuzzy_match("needles", &candidate).is_none());
    }
}
