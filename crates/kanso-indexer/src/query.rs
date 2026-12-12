//! Multi-strategy sub-millisecond query engine over [`FileIndex`].
//!
//! Combines:
//! - Structured query parsing (`ext:`, `size:`, `dm:`, `type:`, `path:`, `!exclude`, `~fuzzy`)
//! - Directory-first ancestor bitset pre-filtering for path-scoped queries
//! - AVX2 64-bit signature pre-filtering + parallel `memchr::memmem` / boundary-aware fuzzy scoring
//! - Incremental keystroke prefix caching (< 50 µs refinements)
//! - Top-K partial selection (`select_nth_unstable_by`) + lazy path reconstruction
//! - Cooperative atomic cancellation (`AtomicU64`) per chunk

use crate::pool::SearchPool;
use crate::signature::{filter_signatures_indices, query_char_mask, query_substring_mask};
use crate::store::{
    FLAG_IS_DIR, FLAG_METADATA_STALE, FLAG_TOMBSTONE, FileIndex, MetadataProvider, ROOT_PARENT,
};
use memchr::memmem;
use std::cmp::Reverse;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Matching strategy for name/path queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Auto,
    Substring,
    Fuzzy,
}

/// Result sort order for the top `K` displayed rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Relevance,
    NameAsc,
    SizeDesc,
    ModifiedDesc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumCmp {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeFilter {
    pub cmp: NumCmp,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MtimeFilter {
    pub cmp: NumCmp,
    pub unix_secs: u32,
}

/// Structured query parsed from user input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub raw_trimmed: String,
    pub terms_lower: Vec<String>,
    pub exclude_terms_lower: Vec<String>,
    pub path_terms_lower: Vec<String>,
    pub extensions_lower: Vec<String>,
    pub only_dirs: Option<bool>,
    pub size_filter: Option<SizeFilter>,
    pub mtime_filter: Option<MtimeFilter>,
    pub force_fuzzy: bool,
}

impl ParsedQuery {
    /// Parses a user query string into structured filters and search terms.
    #[must_use]
    pub fn parse(raw: &str, now_unix_secs: u32) -> Self {
        let mut parsed = Self {
            raw_trimmed: raw.trim().to_owned(),
            ..Self::default()
        };

        for token in raw.split_whitespace() {
            if let Some(neg) = token.strip_prefix('!') {
                if !neg.is_empty() {
                    parsed.exclude_terms_lower.push(neg.to_ascii_lowercase());
                }
                continue;
            }
            if let Some(fuzzy) = token.strip_prefix('~') {
                parsed.force_fuzzy = true;
                if !fuzzy.is_empty() {
                    parsed.terms_lower.push(fuzzy.to_ascii_lowercase());
                }
                continue;
            }
            if let Some((k, v)) = token.split_once(':') {
                let kl = k.to_ascii_lowercase();
                let vl = v.to_ascii_lowercase();
                match kl.as_str() {
                    "ext" => {
                        for ext in vl.split([';', ',']) {
                            let clean = ext.trim_start_matches('.').trim();
                            if !clean.is_empty() {
                                parsed.extensions_lower.push(clean.to_owned());
                            }
                        }
                        continue;
                    }
                    "type" => {
                        match vl.as_str() {
                            "dir" | "folder" | "d" => {
                                parsed.only_dirs = Some(true);
                                continue;
                            }
                            "file" | "f" => {
                                parsed.only_dirs = Some(false);
                                continue;
                            }
                            _ => {}
                        }
                    }
                    "path" | "in" => {
                        if !vl.is_empty() {
                            parsed.path_terms_lower.push(vl);
                        }
                        continue;
                    }
                    "size" => {
                        if let Some(sf) = parse_size_filter(&vl) {
                            parsed.size_filter = Some(sf);
                            continue;
                        }
                    }
                    "dm" | "modified" => {
                        if let Some(mf) = parse_mtime_filter(&vl, now_unix_secs) {
                            parsed.mtime_filter = Some(mf);
                            continue;
                        }
                    }
                    _ => {}
                }
            }

            let lower = token.to_ascii_lowercase();
            if lower.contains('\\') || lower.contains('/') {
                let normalized = lower.replace('/', "\\");
                if let Some((dir_part, file_part)) = normalized.rsplit_once('\\') {
                    if !dir_part.is_empty() {
                        parsed.path_terms_lower.push(dir_part.to_owned());
                    }
                    if !file_part.is_empty() {
                        parsed.terms_lower.push(file_part.to_owned());
                    }
                    continue;
                }
            }
            parsed.terms_lower.push(lower);
        }

        // Longest positive term becomes primary term at index 0 for best AVX2 selectivity.
        if parsed.terms_lower.len() > 1 {
            if let Some((best_idx, _)) = parsed
                .terms_lower
                .iter()
                .enumerate()
                .max_by_key(|(_, s)| s.len())
            {
                parsed.terms_lower.swap(0, best_idx);
            }
        }

        parsed
    }

    #[inline]
    fn is_prefix_cacheable(&self) -> bool {
        self.exclude_terms_lower.is_empty()
            && self.path_terms_lower.is_empty()
            && self.extensions_lower.is_empty()
            && self.size_filter.is_none()
            && self.mtime_filter.is_none()
            && self.only_dirs.is_none()
            && self.terms_lower.len() == 1
    }
}

fn parse_cmp_prefix(s: &str) -> (NumCmp, &str) {
    if let Some(rest) = s.strip_prefix(">=") {
        (NumCmp::Ge, rest)
    } else if let Some(rest) = s.strip_prefix("<=") {
        (NumCmp::Le, rest)
    } else if let Some(rest) = s.strip_prefix('>') {
        (NumCmp::Gt, rest)
    } else if let Some(rest) = s.strip_prefix('<') {
        (NumCmp::Lt, rest)
    } else if let Some(rest) = s.strip_prefix('=') {
        (NumCmp::Eq, rest)
    } else {
        (NumCmp::Ge, s)
    }
}

#[inline]
fn eval_cmp_u64(val: u64, cmp: NumCmp, target: u64) -> bool {
    match cmp {
        NumCmp::Gt => val > target,
        NumCmp::Ge => val >= target,
        NumCmp::Lt => val < target,
        NumCmp::Le => val <= target,
        NumCmp::Eq => val == target,
    }
}

fn parse_size_filter(s: &str) -> Option<SizeFilter> {
    let (cmp, rest) = parse_cmp_prefix(s);
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let split = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let num: u64 = rest[..split].parse().ok()?;
    let unit = rest[split..].trim();
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        _ => return None,
    };
    Some(SizeFilter {
        cmp,
        bytes: num.saturating_mul(mult),
    })
}

fn parse_mtime_filter(s: &str, now_unix_secs: u32) -> Option<MtimeFilter> {
    let (cmp, rest) = parse_cmp_prefix(s);
    let rest = rest.trim();
    if let Some(days_str) = rest.strip_suffix('d') {
        let days: u32 = days_str.parse().ok()?;
        let threshold = now_unix_secs.saturating_sub(days.saturating_mul(86_400));
        return Some(MtimeFilter {
            cmp,
            unix_secs: threshold,
        });
    }
    if let Some(hours_str) = rest.strip_suffix('h') {
        let hours: u32 = hours_str.parse().ok()?;
        let threshold = now_unix_secs.saturating_sub(hours.saturating_mul(3_600));
        return Some(MtimeFilter {
            cmp,
            unix_secs: threshold,
        });
    }
    // Parse YYYY-MM-DD roughly to Unix epoch seconds via Howard Hinnant's civil-from-days formula.
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() == 3 {
        let y: i64 = parts[0].parse().ok()?;
        let m: i64 = parts[1].parse().ok()?;
        let d: i64 = parts[2].parse().ok()?;
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            let y_adj = y - i64::from(m <= 2);
            let era = y_adj.div_euclid(400);
            let yoe = y_adj - era * 400;
            let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            let days = era * 146_097 + doe - 719_468;
            let secs = (days * 86_400).clamp(0, u32::MAX as i64) as u32;
            return Some(MtimeFilter {
                cmp,
                unix_secs: secs,
            });
        }
    }
    None
}

/// Zero-allocation boundary-aware subsequence fuzzy scorer over lowercased ASCII bytes.
///
/// Rewards prefix matches, consecutive character streaks, and word boundaries (`_`, `-`, `.`, ` `).
#[inline]
#[must_use]
pub fn fuzzy_score(lower_name: &[u8], lower_query: &[u8]) -> Option<i32> {
    if lower_query.is_empty() {
        return Some(0);
    }
    if lower_query.len() > lower_name.len() {
        return None;
    }

    let mut qi = 0usize;
    let mut score: i32 = 0;
    let mut prev_match_idx: Option<usize> = None;
    let mut streak = 0i32;

    for (ni, &nb) in lower_name.iter().enumerate() {
        if nb == lower_query[qi] {
            score += 16;
            if ni == 0 {
                score += 24;
            } else {
                let prev = lower_name[ni - 1];
                if matches!(prev, b'_' | b'-' | b'.' | b' ') {
                    score += 18;
                }
            }
            if let Some(pm) = prev_match_idx {
                if ni == pm + 1 {
                    streak += 1;
                    score += 12 + streak * 4;
                } else {
                    streak = 0;
                    score -= ((ni - pm - 1) as i32).min(8);
                }
            }
            prev_match_idx = Some(ni);
            qi += 1;
            if qi == lower_query.len() {
                // Prefer tighter / shorter filenames on equal boundary scores.
                let tail_penalty = (lower_name.len() - lower_query.len()) as i32;
                return Some(score - tail_penalty.min(32));
            }
        }
    }
    None
}

/// Single search result row hydrated lazily for the top `K` matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult {
    pub slot: u32,
    pub score: i32,
    pub name: String,
    pub full_path: String,
    pub size: u64,
    pub mtime_unix_secs: u32,
    pub is_dir: bool,
    /// `true` if size/mtime was invalidated by a USN event and has not yet been refreshed.
    pub metadata_stale: bool,
}

/// Summary and metrics returned by [`SearchSession::search`].
#[derive(Clone, Debug, Default)]
pub struct SearchReport {
    pub results: Vec<SearchResult>,
    pub total_matches: usize,
    pub scanned_candidates: usize,
    pub sig_passed: usize,
    pub used_prefix_cache: bool,
    pub cancelled: bool,
    pub elapsed_us: u64,
    /// Number of candidate entries skipped from metadata-dependent filters (`size:`/`dm:`)
    /// because their metadata was marked [`FLAG_METADATA_STALE`].
    pub stale_metadata_encountered: usize,
}

/// Stateful search session retaining a persistent [`SearchPool`] and incremental prefix cache.
pub struct SearchSession {
    pool: SearchPool,
    last_query: String,
    last_mode: SearchMode,
    last_index_version: u64,
    last_matches: Vec<u32>,
    has_cache: bool,
}

impl Default for SearchSession {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchSession {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pool: SearchPool::default(),
            last_query: String::new(),
            last_mode: SearchMode::Auto,
            last_index_version: 0,
            last_matches: Vec::new(),
            has_cache: false,
        }
    }

    #[must_use]
    pub fn with_workers(workers: usize) -> Self {
        Self {
            pool: SearchPool::new(workers),
            ..Self::new()
        }
    }

    /// Clears the incremental prefix result cache.
    pub fn invalidate_cache(&mut self) {
        self.has_cache = false;
        self.last_query.clear();
        self.last_matches.clear();
    }

    /// Executes a query against `index`, refreshing any stale metadata via `provider` first when
    /// the query depends on `size:`, `dm:`, `SizeDesc`, or `ModifiedDesc`.
    pub fn search_fresh(
        &mut self,
        index: &mut FileIndex,
        raw_query: &str,
        mode: SearchMode,
        sort: SortOrder,
        limit: usize,
        generation: Option<(&AtomicU64, u64)>,
        provider: &dyn MetadataProvider,
    ) -> SearchReport {
        if index.stale_metadata_count() > 0 {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32);
            let parsed = ParsedQuery::parse(raw_query, now_secs);
            let needs_meta = parsed.size_filter.is_some()
                || parsed.mtime_filter.is_some()
                || matches!(sort, SortOrder::SizeDesc | SortOrder::ModifiedDesc);
            if needs_meta {
                let _ = index.refresh_stale_metadata(provider);
            }
        }
        self.search(index, raw_query, mode, sort, limit, generation)
    }

    /// Executes a query against `index` and returns up to `limit` hydrated [`SearchResult`]s.
    pub fn search(
        &mut self,
        index: &FileIndex,
        raw_query: &str,
        mode: SearchMode,
        sort: SortOrder,
        limit: usize,
        generation: Option<(&AtomicU64, u64)>,
    ) -> SearchReport {
        let start = Instant::now();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32);
        let parsed = ParsedQuery::parse(raw_query, now_secs);

        let effective_mode = match mode {
            SearchMode::Auto => {
                if parsed.force_fuzzy {
                    SearchMode::Fuzzy
                } else {
                    SearchMode::Substring
                }
            }
            other => other,
        };

        // Resolve interned extension IDs up front (O(1) integer match during scan).
        let ext_ids: Option<Vec<u16>> = if parsed.extensions_lower.is_empty() {
            None
        } else {
            let ids: Vec<u16> = parsed
                .extensions_lower
                .iter()
                .filter_map(|e| index.ext_table.lookup(e))
                .collect();
            if ids.is_empty() {
                return SearchReport {
                    elapsed_us: start.elapsed().as_micros() as u64,
                    ..SearchReport::default()
                };
            }
            Some(ids)
        };

        // Check incremental prefix cache hit (e.g. `c` -> `co` -> `con` -> `conf`).
        let can_use_cache = self.has_cache
            && self.last_index_version == index.version
            && self.last_mode == effective_mode
            && effective_mode == SearchMode::Substring
            && parsed.is_prefix_cacheable()
            && !self.last_query.is_empty()
            && parsed.terms_lower[0].starts_with(&self.last_query)
            && !parsed.terms_lower[0].contains(char::is_whitespace);

        let primary_bytes = parsed
            .terms_lower
            .first()
            .map(String::as_bytes)
            .unwrap_or(&[]);

        if can_use_cache {
            let finder = (!primary_bytes.is_empty()).then(|| memmem::Finder::new(primary_bytes));
            let mut next_matches = Vec::with_capacity(self.last_matches.len() / 2 + 16);
            let mut scored = Vec::with_capacity(self.last_matches.len() / 2 + 16);
            let sig_mask = query_substring_mask(primary_bytes);

            for &slot in &self.last_matches {
                let idx = slot as usize;
                if (index.flags[idx] & FLAG_TOMBSTONE) != 0 {
                    continue;
                }
                if (index.sig_masks[idx] & sig_mask) != sig_mask {
                    continue;
                }
                let name = index.lower_name_bytes(slot);
                if let Some(ref f) = finder {
                    if let Some(pos) = f.find(name) {
                        let mut score = score_substring(name, primary_bytes, pos);
                        if (index.flags[idx] & FLAG_IS_DIR) != 0 {
                            score += 8;
                        }
                        next_matches.push(slot);
                        scored.push((slot, score));
                    }
                } else {
                    let score = if (index.flags[idx] & FLAG_IS_DIR) != 0 {
                        8
                    } else {
                        0
                    };
                    next_matches.push(slot);
                    scored.push((slot, score));
                }
            }

            let scanned = self.last_matches.len();
            self.last_query = parsed.terms_lower[0].clone();
            self.last_matches = next_matches;

            return finalize_report(index, scored, scanned, scanned, true, false, 0, sort, limit, start);
        }

        // Build directory-first ancestor bitset if any `path:` filter is present.
        let ancestor_bits = if parsed.path_terms_lower.is_empty() {
            None
        } else {
            Some(build_ancestor_bitset(index, &parsed.path_terms_lower))
        };

        let sig_mask = match effective_mode {
            SearchMode::Substring | SearchMode::Auto => query_substring_mask(primary_bytes),
            SearchMode::Fuzzy => query_char_mask(primary_bytes),
        };

        struct ChunkOut {
            hits: Vec<(u32, i32)>,
            sig_passed: usize,
            cancelled: bool,
            stale_skipped: usize,
        }

        let chunks = self.pool.execute_chunks(index.len(), 32_768, |start_idx, end_idx| {
            let chunk_len = end_idx - start_idx;
            let mut candidates = Vec::with_capacity((chunk_len / 16).max(64));

            if sig_mask != 0 {
                filter_signatures_indices(
                    &index.sig_masks[start_idx..end_idx],
                    start_idx as u32,
                    sig_mask,
                    &mut candidates,
                );
            } else {
                candidates.extend(start_idx as u32..end_idx as u32);
            }

            let sig_passed = candidates.len();
            let primary_finder =
                (effective_mode != SearchMode::Fuzzy && !primary_bytes.is_empty())
                    .then(|| memmem::Finder::new(primary_bytes));
            let extra_finders: Vec<memmem::Finder<'_>> = parsed
                .terms_lower
                .iter()
                .skip(1)
                .map(|t| memmem::Finder::new(t.as_bytes()))
                .collect();
            let exclude_finders: Vec<memmem::Finder<'_>> = parsed
                .exclude_terms_lower
                .iter()
                .map(|t| memmem::Finder::new(t.as_bytes()))
                .collect();

            let mut hits = Vec::with_capacity(sig_passed.min(2048));
            let mut cancelled = false;
            let mut stale_skipped = 0usize;

            for (iter_idx, &slot) in candidates.iter().enumerate() {
                if (iter_idx & 4095) == 0 {
                    if let Some((gen_atom, expected)) = generation {
                        if gen_atom.load(Ordering::Relaxed) != expected {
                            cancelled = true;
                            break;
                        }
                    }
                }

                let idx = slot as usize;
                let flags = index.flags[idx];
                if (flags & FLAG_TOMBSTONE) != 0 {
                    continue;
                }
                if let Some(want_dir) = parsed.only_dirs {
                    let is_dir = (flags & FLAG_IS_DIR) != 0;
                    if is_dir != want_dir {
                        continue;
                    }
                }
                if let Some(ref ids) = ext_ids {
                    let ext_id = index.name_spans[idx].ext_id;
                    if !ids.contains(&ext_id) {
                        continue;
                    }
                }
                let is_stale = (flags & FLAG_METADATA_STALE) != 0;
                if let Some(sf) = parsed.size_filter {
                    if is_stale {
                        stale_skipped += 1;
                        continue;
                    }
                    if !eval_cmp_u64(index.sizes[idx], sf.cmp, sf.bytes) {
                        continue;
                    }
                }
                if let Some(mf) = parsed.mtime_filter {
                    if is_stale {
                        stale_skipped += 1;
                        continue;
                    }
                    if !eval_cmp_u64(u64::from(index.mtimes[idx]), mf.cmp, u64::from(mf.unix_secs))
                    {
                        continue;
                    }
                }
                if let Some(ref bits) = ancestor_bits {
                    let p = index.parents[idx];
                    if p == ROOT_PARENT || !bitset_get(bits, p as usize) {
                        continue;
                    }
                }

                let name = index.lower_name_bytes(slot);
                let mut score: i32 = 0;

                if effective_mode == SearchMode::Fuzzy {
                    if !primary_bytes.is_empty() {
                        let Some(fs) = fuzzy_score(name, primary_bytes) else {
                            continue;
                        };
                        score = fs;
                    }
                    let mut all_ok = true;
                    for extra in parsed.terms_lower.iter().skip(1) {
                        let Some(fs) = fuzzy_score(name, extra.as_bytes()) else {
                            all_ok = false;
                            break;
                        };
                        score += fs;
                    }
                    if !all_ok {
                        continue;
                    }
                } else {
                    if let Some(ref f) = primary_finder {
                        let Some(pos) = f.find(name) else {
                            continue;
                        };
                        score = score_substring(name, primary_bytes, pos);
                    }
                    let mut all_ok = true;
                    for f in &extra_finders {
                        if f.find(name).is_none() {
                            all_ok = false;
                            break;
                        }
                    }
                    if !all_ok {
                        continue;
                    }
                }

                let mut excluded = false;
                for ef in &exclude_finders {
                    if ef.find(name).is_some() {
                        excluded = true;
                        break;
                    }
                }
                if excluded {
                    continue;
                }

                if (flags & FLAG_IS_DIR) != 0 {
                    score += 8;
                }
                hits.push((slot, score));
            }

            ChunkOut {
                hits,
                sig_passed,
                cancelled,
                stale_skipped,
            }
        });

        let mut total_sig_passed = 0usize;
        let mut total_stale_skipped = 0usize;
        let mut any_cancelled = false;
        let total_hits: usize = chunks.iter().map(|c| c.hits.len()).sum();
        let mut merged = Vec::with_capacity(total_hits);

        for c in chunks {
            total_sig_passed += c.sig_passed;
            total_stale_skipped += c.stale_skipped;
            any_cancelled |= c.cancelled;
            merged.extend(c.hits);
        }

        if !any_cancelled && effective_mode == SearchMode::Substring && parsed.is_prefix_cacheable()
        {
            self.has_cache = true;
            self.last_query = parsed.terms_lower[0].clone();
            self.last_mode = effective_mode;
            self.last_index_version = index.version;
            self.last_matches = merged.iter().map(|&(slot, _)| slot).collect();
        } else {
            self.invalidate_cache();
        }

        finalize_report(
            index,
            merged,
            index.len(),
            total_sig_passed,
            false,
            any_cancelled,
            total_stale_skipped,
            sort,
            limit,
            start,
        )
    }
}

#[inline]
fn score_substring(lower_name: &[u8], needle: &[u8], match_pos: usize) -> i32 {
    let mut s = 100i32;
    if match_pos == 0 {
        s += 60;
        if lower_name.len() == needle.len() {
            s += 80;
        }
    } else if matches!(lower_name[match_pos - 1], b'_' | b'-' | b'.' | b' ') {
        s += 30;
    }
    s - (lower_name.len().saturating_sub(needle.len()) as i32).min(40)
}

#[allow(clippy::too_many_arguments)]
fn finalize_report(
    index: &FileIndex,
    mut hits: Vec<(u32, i32)>,
    scanned_candidates: usize,
    sig_passed: usize,
    used_prefix_cache: bool,
    cancelled: bool,
    stale_metadata_encountered: usize,
    sort: SortOrder,
    limit: usize,
    start: Instant,
) -> SearchReport {
    let total_matches = hits.len();
    let keep = limit.min(total_matches);

    if keep > 0 {
        let cmp_fn = |a: &(u32, i32), b: &(u32, i32)| match sort {
            SortOrder::Relevance => b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)),
            SortOrder::NameAsc => index
                .lower_name_bytes(a.0)
                .cmp(index.lower_name_bytes(b.0))
                .then_with(|| a.0.cmp(&b.0)),
            SortOrder::SizeDesc => Reverse(index.sizes[a.0 as usize])
                .cmp(&Reverse(index.sizes[b.0 as usize]))
                .then_with(|| a.0.cmp(&b.0)),
            SortOrder::ModifiedDesc => Reverse(index.mtimes[a.0 as usize])
                .cmp(&Reverse(index.mtimes[b.0 as usize]))
                .then_with(|| a.0.cmp(&b.0)),
        };

        if keep < total_matches {
            hits.select_nth_unstable_by(keep - 1, cmp_fn);
            hits.truncate(keep);
        }
        hits.sort_unstable_by(cmp_fn);
    } else {
        hits.clear();
    }

    let mut results = Vec::with_capacity(hits.len());
    let mut path_buf = String::with_capacity(128);
    for (slot, score) in hits {
        let _ = index.resolve_path(slot, &mut path_buf);
        let idx = slot as usize;
        results.push(SearchResult {
            slot,
            score,
            name: index.display_name(slot).to_owned(),
            full_path: path_buf.clone(),
            size: index.sizes[idx],
            mtime_unix_secs: index.mtimes[idx],
            is_dir: (index.flags[idx] & FLAG_IS_DIR) != 0,
            metadata_stale: (index.flags[idx] & FLAG_METADATA_STALE) != 0,
        });
    }

    SearchReport {
        results,
        total_matches,
        scanned_candidates,
        sig_passed,
        used_prefix_cache,
        cancelled,
        elapsed_us: start.elapsed().as_micros() as u64,
        stale_metadata_encountered,
    }
}

fn bitset_set(bits: &mut [u64], idx: usize) {
    bits[idx >> 6] |= 1u64 << (idx & 63);
}

#[inline]
fn bitset_get(bits: &[u64], idx: usize) -> bool {
    (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
}

/// Evaluates `path:` terms by scanning ONLY directories (~8–12% of entries) and propagating
/// matching parent status down the dense tree.
fn build_ancestor_bitset(index: &FileIndex, path_terms_lower: &[String]) -> Vec<u64> {
    let words = (index.len() + 63) / 64;
    let mut direct_match = vec![0u64; words];
    let mut ancestor_match = vec![0u64; words];

    // Pre-extract the trailing segment of each path filter so we only reconstruct full paths
    // for directories whose leaf actually matches the final path segment (skips ~99% of dirs!).
    let leaf_gates: Vec<&str> = path_terms_lower
        .iter()
        .map(|t| t.rsplit('\\').next().unwrap_or(t.as_str()))
        .collect();
    let single_leaf_only = path_terms_lower.len() == 1 && !path_terms_lower[0].contains('\\');

    let mut path_buf = String::with_capacity(128);
    for slot in 0..index.len() {
        let flags = index.flags[slot];
        if (flags & FLAG_IS_DIR) == 0 || (flags & FLAG_TOMBSTONE) != 0 {
            continue;
        }
        let parent = index.parents[slot];
        if parent != ROOT_PARENT && bitset_get(&ancestor_match, parent as usize) {
            bitset_set(&mut ancestor_match, slot);
            continue;
        }
        let leaf = std::str::from_utf8(index.lower_name_bytes(slot as u32)).unwrap_or("");
        let matched = if single_leaf_only {
            leaf.contains(leaf_gates[0])
        } else if leaf_gates.iter().any(|g| !g.is_empty() && leaf.contains(g)) {
            index.resolve_path(slot as u32, &mut path_buf);
            path_buf.make_ascii_lowercase();
            path_terms_lower.iter().all(|t| path_buf.contains(t.as_str()))
        } else {
            false
        };

        if matched {
            bitset_set(&mut direct_match, slot);
            bitset_set(&mut ancestor_match, slot);
        }
    }

    // Second pass handles trees where child directory slots preceded parent directory slots (e.g. MFT order).
    for slot in 0..index.len() {
        let flags = index.flags[slot];
        if (flags & FLAG_IS_DIR) == 0 || (flags & FLAG_TOMBSTONE) != 0 {
            continue;
        }
        if bitset_get(&ancestor_match, slot) {
            continue;
        }
        let mut cur = index.parents[slot];
        let mut hops = 0usize;
        let max_hops = index.len();
        while cur != ROOT_PARENT && (cur as usize) < index.len() && hops < max_hops {
            if bitset_get(&direct_match, cur as usize) {
                bitset_set(&mut ancestor_match, slot);
                break;
            }
            cur = index.parents[cur as usize];
            hops += 1;
        }
    }

    ancestor_match
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_substring_ext_size_dir_path_and_fuzzy_queries() {
        let idx = FileIndex::generate_synthetic(10_000);
        let mut session = SearchSession::with_workers(2);

        let r1 = session.search(&idx, "config ext:rs", SearchMode::Auto, SortOrder::Relevance, 25, None);
        assert!(r1.total_matches > 0);
        assert!(r1.results.iter().all(|r| r.name.to_ascii_lowercase().ends_with(".rs")));

        let r2 = session.search(&idx, "size:>10mb !log", SearchMode::Auto, SortOrder::SizeDesc, 20, None);
        assert!(r2.total_matches > 0);
        assert!(r2.results.iter().all(|r| r.size > 10 * 1024 * 1024 && !r.name.contains("log")));

        let r3 = session.search(&idx, "type:dir shaders", SearchMode::Auto, SortOrder::Relevance, 20, None);
        assert!(r3.total_matches > 0);
        assert!(r3.results.iter().all(|r| r.is_dir));

        let r4 = session.search(&idx, "path:ML_Projects ext:toml", SearchMode::Auto, SortOrder::Relevance, 20, None);
        assert!(r4.total_matches > 0);
        assert!(r4.results.iter().all(|r| r.full_path.contains("ML_Projects")));

        let r5 = session.search(&idx, "~lpptsk", SearchMode::Auto, SortOrder::Relevance, 20, None);
        assert!(r5.total_matches > 0);
        assert!(r5.results[0].name.starts_with("LappyTaskbar"));
    }

    #[test]
    fn incremental_prefix_cache_matches_uncached_results_exactly() {
        let idx = FileIndex::generate_synthetic(15_000);
        let mut cached_session = SearchSession::with_workers(2);
        let mut fresh_session = SearchSession::with_workers(2);

        let _ = cached_session.search(&idx, "c", SearchMode::Substring, SortOrder::Relevance, 50, None);
        let _ = cached_session.search(&idx, "co", SearchMode::Substring, SortOrder::Relevance, 50, None);
        let r_cached = cached_session.search(&idx, "conf", SearchMode::Substring, SortOrder::Relevance, 50, None);
        assert!(r_cached.used_prefix_cache);

        let r_fresh = fresh_session.search(&idx, "conf", SearchMode::Substring, SortOrder::Relevance, 50, None);
        assert!(!r_fresh.used_prefix_cache);
        assert_eq!(r_cached.total_matches, r_fresh.total_matches);
        assert_eq!(r_cached.results, r_fresh.results);
    }

    #[test]
    fn cooperative_cancellation_aborts_stale_generation() {
        let idx = FileIndex::generate_synthetic(80_000);
        let mut session = SearchSession::with_workers(2);
        let generation = AtomicU64::new(2);
        let r = session.search(
            &idx,
            "config",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            Some((&generation, 1)),
        );
        assert!(r.cancelled);
    }
}
