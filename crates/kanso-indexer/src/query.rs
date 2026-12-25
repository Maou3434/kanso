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
    FLAG_HIDDEN, FLAG_IS_DIR, FLAG_METADATA_STALE, FLAG_SYSTEM, FLAG_TOMBSTONE, FileIndex,
    MetadataProvider, ROOT_PARENT,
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

/// Splits a raw query string into tokens while respecting double-quoted spans
/// (e.g. `path:"Program Files"`, `"my report"`, `!"skip me"`, `~"foo bar"`).
/// Unclosed trailing quotes are handled gracefully without panicking.
fn tokenize_query(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut saw_quote = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                saw_quote = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                saw_quote = false;
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() || (saw_quote && !current.is_empty()) {
        tokens.push(current);
    }
    tokens
}

impl ParsedQuery {
    /// Parses a user query string into structured filters and search terms.
    #[must_use]
    pub fn parse(raw: &str, now_unix_secs: u32) -> Self {
        let mut parsed = Self {
            raw_trimmed: raw.trim().to_owned(),
            ..Self::default()
        };

        for token in tokenize_query(raw) {
            if let Some(neg) = token.strip_prefix('!') {
                if !neg.is_empty() {
                    parsed.exclude_terms_lower.push(neg.to_lowercase());
                }
                continue;
            }
            if let Some(fuzzy) = token.strip_prefix('~') {
                parsed.force_fuzzy = true;
                if !fuzzy.is_empty() {
                    parsed.terms_lower.push(fuzzy.to_lowercase());
                }
                continue;
            }
            if let Some((k, v)) = token.split_once(':') {
                let kl = k.to_ascii_lowercase();
                let vl = v.to_lowercase();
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
                    "type" => match vl.as_str() {
                        "dir" | "folder" | "d" => {
                            parsed.only_dirs = Some(true);
                            continue;
                        }
                        "file" | "f" => {
                            parsed.only_dirs = Some(false);
                            continue;
                        }
                        _ => {}
                    },
                    "path" | "in" => {
                        let normalized = vl.replace('/', "\\");
                        let trimmed = normalized.trim_end_matches('\\');
                        if !trimmed.is_empty() {
                            parsed.path_terms_lower.push(trimmed.to_owned());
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

            let lower = token.to_lowercase();
            if lower.contains('\\') || lower.contains('/') {
                let normalized = lower.replace('/', "\\");
                if let Some((dir_part, file_part)) = normalized.rsplit_once('\\') {
                    let dir_trimmed = dir_part.trim_end_matches('\\');
                    if !dir_trimmed.is_empty() {
                        parsed.path_terms_lower.push(dir_trimmed.to_owned());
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
    // Parse YYYY-MM-DD strictly with calendar-day and year-range validation via Howard Hinnant's formula.
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() == 3 {
        let y: i64 = parts[0].parse().ok()?;
        let m: i64 = parts[1].parse().ok()?;
        let d: i64 = parts[2].parse().ok()?;
        if !(1..=9999).contains(&y) || !(1..=12).contains(&m) {
            return None;
        }
        let max_day = match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
                    29
                } else {
                    28
                }
            }
            _ => return None,
        };
        if !(1..=max_day).contains(&d) {
            return None;
        }
        let y_adj = y - i64::from(m <= 2);
        let era = y_adj.div_euclid(400);
        let yoe = y_adj - era * 400;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        let secs = days.saturating_mul(86_400).clamp(0, u32::MAX as i64) as u32;
        return Some(MtimeFilter {
            cmp,
            unix_secs: secs,
        });
    }
    None
}

/// Boundary-aware subsequence fuzzy scorer over lowercased UTF-8 strings.
///
/// Uses a zero-allocation ASCII fast path and `char`-level matching for non-ASCII UTF-8 so
/// multi-byte codepoints can never falsely match across split bytes.
#[inline]
#[must_use]
pub fn fuzzy_score(lower_name: &[u8], lower_query: &[u8]) -> Option<i32> {
    if lower_query.is_empty() {
        return Some(0);
    }
    if lower_query.len() > lower_name.len() {
        return None;
    }

    if lower_name.is_ascii() && lower_query.is_ascii() {
        let mut qi = 0usize;
        let mut score: i32 = 0;
        let mut prev_match_idx: Option<usize> = None;
        let mut streak = 0i32;

        for (ni, &nb) in lower_name.iter().enumerate() {
            if nb == lower_query[qi] {
                score = score.saturating_add(16);
                if ni == 0 {
                    score = score.saturating_add(24);
                } else {
                    let prev = lower_name[ni - 1];
                    if matches!(prev, b'_' | b'-' | b'.' | b' ') {
                        score = score.saturating_add(18);
                    }
                }
                if let Some(pm) = prev_match_idx {
                    if ni == pm + 1 {
                        streak = (streak + 1).min(16);
                        score = score.saturating_add(12 + streak * 4);
                    } else {
                        streak = 0;
                        score = score.saturating_sub(ni.saturating_sub(pm + 1).min(8) as i32);
                    }
                }
                prev_match_idx = Some(ni);
                qi += 1;
                if qi == lower_query.len() {
                    let tail_penalty =
                        lower_name.len().saturating_sub(lower_query.len()).min(32) as i32;
                    return Some(score.saturating_sub(tail_penalty));
                }
            }
        }
        return None;
    }

    // Unicode-safe `char`-boundary matching.
    let name_str = std::str::from_utf8(lower_name).ok()?;
    let query_str = std::str::from_utf8(lower_query).ok()?;
    let mut query_chars = query_str.chars();
    let mut target = query_chars.next()?;
    let mut query_len_chars = 1usize;
    let mut name_len_chars = 0usize;
    let mut score: i32 = 0;
    let mut prev_match_idx: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    let mut streak = 0i32;
    let mut matched_all = false;

    for (ni, nc) in name_str.chars().enumerate() {
        name_len_chars += 1;
        if !matched_all && nc == target {
            score = score.saturating_add(16);
            if ni == 0 {
                score = score.saturating_add(24);
            } else if matches!(prev_char, Some('_' | '-' | '.' | ' ')) {
                score = score.saturating_add(18);
            }
            if let Some(pm) = prev_match_idx {
                if ni == pm + 1 {
                    streak = (streak + 1).min(16);
                    score = score.saturating_add(12 + streak * 4);
                } else {
                    streak = 0;
                    score = score.saturating_sub(ni.saturating_sub(pm + 1).min(8) as i32);
                }
            }
            prev_match_idx = Some(ni);
            if let Some(next_q) = query_chars.next() {
                target = next_q;
                query_len_chars += 1;
            } else {
                matched_all = true;
            }
        }
        prev_char = Some(nc);
    }

    if matched_all {
        let tail_penalty = name_len_chars.saturating_sub(query_len_chars).min(32) as i32;
        Some(score.saturating_sub(tail_penalty))
    } else {
        None
    }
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
    /// `true` when the parallel worker pool reported a worker panic during execution.
    pub pool_failed: bool,
}

/// Stateful search session retaining a persistent [`SearchPool`] and incremental prefix cache.
pub struct SearchSession {
    pool: SearchPool,
    last_query: String,
    last_mode: SearchMode,
    last_index_id: u64,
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
            last_index_id: 0,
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
        self.last_index_id = 0;
        self.last_index_version = 0;
        self.last_query.clear();
        self.last_matches.clear();
    }

    /// Clears the prefix cache AND frees retained heap capacity back to 0 B (used when
    /// Quick Search is dismissed so broad 1-char queries never pin megabytes while idle).
    pub fn release_cache_memory(&mut self) {
        self.has_cache = false;
        self.last_index_id = 0;
        self.last_index_version = 0;
        self.last_query = String::new();
        self.last_matches = Vec::new();
    }

    #[cfg(test)]
    pub(crate) fn cached_matches_capacity(&self) -> usize {
        self.last_matches.capacity()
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
        // Keyed by BOTH globally unique `index.id()` and `index.version()` so reusing a
        // `SearchSession` across reloaded/reconciled/distinct `FileIndex` instances can never
        // dereference stale slot indices from another index.
        let can_use_cache = self.has_cache
            && self.last_index_id == index.id()
            && self.last_index_version == index.version()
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
        let lnk_ext_id = index.ext_table.lookup("lnk");

        if can_use_cache {
            let finder = (!primary_bytes.is_empty()).then(|| memmem::Finder::new(primary_bytes));
            let mut next_matches = Vec::with_capacity(self.last_matches.len() / 2 + 16);
            let mut scored = Vec::with_capacity(self.last_matches.len() / 2 + 16);
            let sig_mask = query_substring_mask(primary_bytes);
            let mut cancelled = false;
            let mut scanned = 0usize;

            for (iter_idx, &slot) in self.last_matches.iter().enumerate() {
                if (iter_idx & 1023) == 0 {
                    if let Some((gen_atom, expected)) = generation {
                        if gen_atom.load(Ordering::Relaxed) != expected {
                            cancelled = true;
                            break;
                        }
                    }
                }
                scanned += 1;
                let idx = slot as usize;
                let flags = index
                    .flags
                    .get(idx)
                    .copied()
                    .map(u16::from)
                    .unwrap_or(FLAG_TOMBSTONE);
                if (flags & FLAG_TOMBSTONE) != 0 {
                    continue;
                }
                if (index.sig_masks[idx] & sig_mask) != sig_mask {
                    continue;
                }
                let name = index.lower_name_bytes(slot);
                let bonus = score_entry_bonuses(flags, index.name_spans[idx].ext_id, lnk_ext_id);
                if let Some(ref f) = finder {
                    if let Some(pos) = f.find(name) {
                        let score = score_substring(name, primary_bytes, pos).saturating_add(bonus);
                        next_matches.push(slot);
                        scored.push((slot, score));
                    }
                } else {
                    next_matches.push(slot);
                    scored.push((slot, bonus));
                }
            }

            if !cancelled {
                self.last_query = parsed.terms_lower[0].clone();
                self.last_matches = next_matches;
            }

            return finalize_report(
                index, scored, scanned, scanned, true, cancelled, 0, sort, limit, start,
            );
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

        let chunks =
            match self
                .pool
                .try_execute_chunks(index.len(), 32_768, |start_idx, end_idx| {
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
                    let primary_finder = (effective_mode != SearchMode::Fuzzy
                        && !primary_bytes.is_empty())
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
                        let flags = u16::from(index.flags[idx]);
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
                            if !eval_cmp_u64(index.size_at(idx), sf.cmp, sf.bytes) {
                                continue;
                            }
                        }
                        if let Some(mf) = parsed.mtime_filter {
                            if is_stale {
                                stale_skipped += 1;
                                continue;
                            }
                            if !eval_cmp_u64(
                                u64::from(index.mtimes[idx]),
                                mf.cmp,
                                u64::from(mf.unix_secs),
                            ) {
                                continue;
                            }
                        }
                        if let Some(ref bits) = ancestor_bits {
                            let p = index.parents[idx];
                            let self_match = bitset_get(bits, idx);
                            let parent_match = p != ROOT_PARENT
                                && (p as usize) < index.len()
                                && bitset_get(bits, p as usize);
                            if !self_match && !parent_match {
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
                                score = score.saturating_add(fs);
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

                        let bonus =
                            score_entry_bonuses(flags, index.name_spans[idx].ext_id, lnk_ext_id);
                        score = score.saturating_add(bonus);
                        hits.push((slot, score));
                    }

                    ChunkOut {
                        hits,
                        sig_passed,
                        cancelled,
                        stale_skipped,
                    }
                }) {
                Ok(chunks) => chunks,
                Err(_) => {
                    self.invalidate_cache();
                    return SearchReport {
                        elapsed_us: start.elapsed().as_micros() as u64,
                        pool_failed: true,
                        ..SearchReport::default()
                    };
                }
            };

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
            self.last_index_id = index.id();
            self.last_index_version = index.version();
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
        } else if lower_name.get(needle.len()) == Some(&b'.') {
            s += 55;
        }
    } else if matches!(lower_name[match_pos - 1], b'_' | b'-' | b'.' | b' ') {
        s += 30;
    }
    s.saturating_sub(lower_name.len().saturating_sub(needle.len()).min(40) as i32)
}

#[inline]
fn score_entry_bonuses(flags: u16, ext_id: u16, lnk_ext_id: Option<u16>) -> i32 {
    let mut bonus = 0i32;
    if (flags & FLAG_IS_DIR) != 0 {
        bonus += 8;
    } else if lnk_ext_id == Some(ext_id) {
        bonus += 25;
    }
    if (flags & FLAG_HIDDEN) != 0 {
        bonus -= 45;
    }
    if (flags & FLAG_SYSTEM) != 0 {
        bonus -= 60;
    }
    bonus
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
            SortOrder::SizeDesc => Reverse(index.size_at(a.0 as usize))
                .cmp(&Reverse(index.size_at(b.0 as usize)))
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
            name: index.display_name(slot).into_owned(),
            full_path: path_buf.clone(),
            size: index.size_at(idx),
            mtime_unix_secs: index.mtimes[idx],
            is_dir: (u16::from(index.flags[idx]) & FLAG_IS_DIR) != 0,
            metadata_stale: (u16::from(index.flags[idx]) & FLAG_METADATA_STALE) != 0,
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
        pool_failed: false,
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
    let words = index.len().div_ceil(64);
    let mut direct_match = vec![0u64; words];
    let mut ancestor_match = vec![0u64; words];

    // Pre-extract the trailing non-empty segment of each path filter so we only reconstruct full
    // paths for directories whose leaf actually matches the final path segment (skips ~99% of dirs!).
    let leaf_gates: Vec<&str> = path_terms_lower
        .iter()
        .map(|t| {
            let trimmed = t.trim_end_matches('\\');
            trimmed.rsplit('\\').next().unwrap_or(trimmed)
        })
        .collect();
    let single_leaf_only = path_terms_lower.len() == 1 && !path_terms_lower[0].contains('\\');

    let mut path_buf = String::with_capacity(128);
    for slot in 0..index.len() {
        let flags = u16::from(index.flags[slot]);
        if (flags & FLAG_IS_DIR) == 0 || (flags & FLAG_TOMBSTONE) != 0 {
            continue;
        }
        let parent = index.parents[slot];
        if parent != ROOT_PARENT
            && (parent as usize) < index.len()
            && bitset_get(&ancestor_match, parent as usize)
        {
            bitset_set(&mut ancestor_match, slot);
            continue;
        }
        let leaf = std::str::from_utf8(index.lower_name_bytes(slot as u32)).unwrap_or("");
        let matched = if single_leaf_only {
            leaf.contains(leaf_gates[0])
        } else if leaf_gates.iter().any(|g| g.is_empty() || leaf.contains(g)) {
            index.resolve_path(slot as u32, &mut path_buf);
            let lower_path = if path_buf.is_ascii() {
                path_buf.make_ascii_lowercase();
                std::borrow::Cow::Borrowed(path_buf.as_str())
            } else {
                std::borrow::Cow::Owned(path_buf.to_lowercase())
            };
            path_terms_lower
                .iter()
                .all(|t| lower_path.contains(t.as_str()))
        } else {
            false
        };

        if matched {
            bitset_set(&mut direct_match, slot);
            bitset_set(&mut ancestor_match, slot);
        }
    }

    // Second pass handles trees where child directory slots preceded parent directory slots
    // (e.g. MFT order), memoizing negative results so each directory is visited at most once.
    let mut known_miss = vec![0u64; words];
    let mut trail: Vec<usize> = Vec::with_capacity(32);
    for slot in 0..index.len() {
        let flags = u16::from(index.flags[slot]);
        if (flags & FLAG_IS_DIR) == 0 || (flags & FLAG_TOMBSTONE) != 0 {
            continue;
        }
        if bitset_get(&ancestor_match, slot) || bitset_get(&known_miss, slot) {
            continue;
        }
        trail.clear();
        trail.push(slot);
        let mut cur = index.parents[slot];
        let mut matched = false;
        let max_hops = index.len();
        while cur != ROOT_PARENT && (cur as usize) < index.len() && trail.len() <= max_hops {
            let cu = cur as usize;
            if bitset_get(&direct_match, cu) || bitset_get(&ancestor_match, cu) {
                matched = true;
                break;
            }
            if bitset_get(&known_miss, cu) {
                break;
            }
            trail.push(cu);
            cur = index.parents[cu];
        }
        if matched {
            for &s in &trail {
                bitset_set(&mut ancestor_match, s);
            }
        } else {
            for &s in &trail {
                bitset_set(&mut known_miss, s);
            }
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

        let r1 = session.search(
            &idx,
            "config ext:rs",
            SearchMode::Auto,
            SortOrder::Relevance,
            25,
            None,
        );
        assert!(r1.total_matches > 0);
        assert!(
            r1.results
                .iter()
                .all(|r| r.name.to_ascii_lowercase().ends_with(".rs"))
        );

        let r2 = session.search(
            &idx,
            "size:>10mb !log",
            SearchMode::Auto,
            SortOrder::SizeDesc,
            20,
            None,
        );
        assert!(r2.total_matches > 0);
        assert!(
            r2.results
                .iter()
                .all(|r| r.size > 10 * 1024 * 1024 && !r.name.contains("log"))
        );

        let r3 = session.search(
            &idx,
            "type:dir shaders",
            SearchMode::Auto,
            SortOrder::Relevance,
            20,
            None,
        );
        assert!(r3.total_matches > 0);
        assert!(r3.results.iter().all(|r| r.is_dir));

        let r4 = session.search(
            &idx,
            "path:ML_Projects ext:toml",
            SearchMode::Auto,
            SortOrder::Relevance,
            20,
            None,
        );
        assert!(r4.total_matches > 0);
        assert!(
            r4.results
                .iter()
                .all(|r| r.full_path.contains("ML_Projects"))
        );

        let r5 = session.search(
            &idx,
            "~lpptsk",
            SearchMode::Auto,
            SortOrder::Relevance,
            20,
            None,
        );
        assert!(r5.total_matches > 0);
        assert!(r5.results[0].name.starts_with("LappyTaskbar"));
    }

    #[test]
    fn incremental_prefix_cache_matches_uncached_results_exactly() {
        let idx = FileIndex::generate_synthetic(15_000);
        let mut cached_session = SearchSession::with_workers(2);
        let mut fresh_session = SearchSession::with_workers(2);

        let _ = cached_session.search(
            &idx,
            "c",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        let _ = cached_session.search(
            &idx,
            "co",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        let r_cached = cached_session.search(
            &idx,
            "conf",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert!(r_cached.used_prefix_cache);

        let r_fresh = fresh_session.search(
            &idx,
            "conf",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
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

    #[test]
    fn prefix_cache_does_not_collide_across_distinct_or_smaller_indexes() {
        let big_idx = FileIndex::generate_synthetic(2_000);
        let mut small_idx = FileIndex::new();
        let root = small_idx
            .try_push_entry(ROOT_PARENT, "C:", 0, 0, FLAG_IS_DIR)
            .expect("push root");
        let _ = small_idx
            .try_push_entry(root, "config_fresh.toml", 42, 100, 0)
            .expect("push config");
        let _ = small_idx
            .try_push_entry(root, "console.log", 12, 100, 0)
            .expect("push console");
        // Both indexes start at version 1, or small_idx was mutated; also test equal version=1.
        let hydrated_small = FileIndex::generate_synthetic(10);
        assert_eq!(big_idx.version(), hydrated_small.version());
        assert_ne!(big_idx.id(), hydrated_small.id());

        let mut session = SearchSession::with_workers(2);
        let r1 = session.search(
            &big_idx,
            "co",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert!(r1.total_matches > 0);
        assert!(!r1.used_prefix_cache);

        // Reusing session on a much smaller FileIndex with the SAME version=1 must NOT hit
        // the prefix cache (previously caused OOB panic indexing `index.flags[slot]`).
        let r2 = session.search(
            &hydrated_small,
            "con",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert!(!r2.used_prefix_cache);

        let mut fresh = SearchSession::with_workers(2);
        let expected = fresh.search(
            &hydrated_small,
            "con",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert_eq!(r2.total_matches, expected.total_matches);
        assert_eq!(r2.results, expected.results);

        // Cloned indexes also receive distinct IDs so diverging mutations never collide.
        let cloned = big_idx.clone();
        assert_ne!(big_idx.id(), cloned.id());
        let r3 = session.search(
            &small_idx,
            "conf",
            SearchMode::Substring,
            SortOrder::Relevance,
            20,
            None,
        );
        assert_eq!(r3.total_matches, 1);
        assert_eq!(r3.results[0].name, "config_fresh.toml");
    }

    #[test]
    fn prefix_cache_honors_cooperative_cancellation_without_corrupting_cache() {
        let idx = FileIndex::generate_synthetic(10_000);
        let mut session = SearchSession::with_workers(2);

        let r1 = session.search(
            &idx,
            "c",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert!(r1.total_matches > 0);

        let generation = AtomicU64::new(9);
        let cancelled = session.search(
            &idx,
            "co",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            Some((&generation, 1)),
        );
        assert!(cancelled.used_prefix_cache);
        assert!(cancelled.cancelled);

        // Subsequent uncancelled search for "co" must still return the complete match set
        // (cancelled run must not have overwritten `last_query`/`last_matches`).
        let complete = session.search(
            &idx,
            "co",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        let mut fresh = SearchSession::with_workers(2);
        let expected = fresh.search(
            &idx,
            "co",
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        assert!(!complete.cancelled);
        assert_eq!(complete.total_matches, expected.total_matches);
        assert_eq!(complete.results, expected.results);
    }

    #[test]
    fn path_forward_slashes_trailing_backslashes_dates_and_unicode_work() {
        let mut idx = FileIndex::new();
        let root = idx
            .try_push_entry(ROOT_PARENT, "C:", 0, 0, FLAG_IS_DIR)
            .unwrap();
        let src = idx.try_push_entry(root, "src", 0, 0, FLAG_IS_DIR).unwrap();
        let sub = idx.try_push_entry(src, "Sub", 0, 0, FLAG_IS_DIR).unwrap();
        let _ = idx
            .try_push_entry(sub, "Über.txt", 128, 1_740_000_000, 0)
            .unwrap();
        let _ = idx
            .try_push_entry(sub, "à©.txt", 64, 1_740_000_000, 0)
            .unwrap();

        let mut session = SearchSession::with_workers(1);

        // 1. `path:` / `in:` with forward slashes and trailing backslashes (matches dir itself + children).
        let r_fwd = session.search(
            &idx,
            "path:src/sub",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(r_fwd.total_matches, 3);
        assert!(r_fwd.results.iter().any(|r| r.is_dir && r.name == "Sub"));

        let r_fwd_files = session.search(
            &idx,
            "type:file path:src/sub",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(r_fwd_files.total_matches, 2);

        let r_trail = session.search(
            &idx,
            "path:C:\\",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert!(r_trail.total_matches >= 2);

        let r_in = session.search(
            &idx,
            "in:\\src\\sub\\",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(r_in.total_matches, 3);

        // 2. Unicode case-folding: "über" matches "Über.txt" and display_name preserves "Über.txt".
        let r_uni = session.search(
            &idx,
            "über",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(r_uni.total_matches, 1);
        assert_eq!(r_uni.results[0].name, "Über.txt");

        // 3. Multi-byte UTF-8 fuzzy matching must NOT match split UTF-8 bytes ("é" vs "à©").
        assert!(fuzzy_score("à©.txt".as_bytes(), "é".as_bytes()).is_none());
        assert!(fuzzy_score("über.txt".as_bytes(), "übt".as_bytes()).is_some());

        // 4. `dm:` extreme years and invalid calendar dates must be rejected without overflow/panic.
        let p_overflow = ParsedQuery::parse("dm:999999999999999-01-01", 1_750_000_000);
        assert!(p_overflow.mtime_filter.is_none());
        let p_bad_feb = ParsedQuery::parse("dm:2025-02-31", 1_750_000_000);
        assert!(p_bad_feb.mtime_filter.is_none());
        let p_non_leap = ParsedQuery::parse("dm:2025-02-29", 1_750_000_000);
        assert!(p_non_leap.mtime_filter.is_none());
        let p_leap = ParsedQuery::parse("dm:2024-02-29", 1_750_000_000);
        assert!(p_leap.mtime_filter.is_some());
    }

    #[test]
    fn issue88_fuzzy_score_handles_40k_byte_inputs_without_overflow() {
        let ascii = "a".repeat(40_000);
        let s_ascii = fuzzy_score(ascii.as_bytes(), ascii.as_bytes())
            .expect("40k identical ASCII fuzzy match must succeed");
        assert!(s_ascii > 0);

        let unicode = "é".repeat(40_000);
        let s_uni = fuzzy_score(unicode.as_bytes(), unicode.as_bytes())
            .expect("40k identical Unicode fuzzy match must succeed");
        assert!(s_uni > 0);
    }

    #[test]
    fn issue52_build_ancestor_bitset_handles_mft_reversed_directory_chains() {
        use kanso_win32::{NTFS_ROOT_RECORD_ID, RawFileRecord};

        // Child directories appear BEFORE their parent directory (MFT scan order).
        let records = vec![
            RawFileRecord {
                file_id: 30,
                parent_id: 20,
                name: "leaf_hit".to_owned(),
                size: 0,
                mtime_unix_secs: 0,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 31,
                parent_id: 30,
                name: "target.rs".to_owned(),
                size: 10,
                mtime_unix_secs: 0,
                flags: 0,
            },
            RawFileRecord {
                file_id: 20,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "match_root".to_owned(),
                size: 0,
                mtime_unix_secs: 0,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 40,
                parent_id: 41,
                name: "deep_miss".to_owned(),
                size: 0,
                mtime_unix_secs: 0,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 41,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "other_root".to_owned(),
                size: 0,
                mtime_unix_secs: 0,
                flags: FLAG_IS_DIR,
            },
        ];
        let idx = FileIndex::from_mft_records('C', records, None);
        let bits = build_ancestor_bitset(&idx, &["match_root".to_owned()]);
        let hit_dir = idx.slot_for_file_id(0, 30).unwrap() as usize;
        let miss_dir = idx.slot_for_file_id(0, 40).unwrap() as usize;
        assert!(bitset_get(&bits, hit_dir));
        assert!(!bitset_get(&bits, miss_dir));
    }

    #[test]
    fn quoted_queries_path_self_match_and_ranking_bonuses() {
        let mut idx = FileIndex::new();
        let root = idx
            .try_push_entry(ROOT_PARENT, "C:", 0, 0, FLAG_IS_DIR)
            .unwrap();
        let pf = idx
            .try_push_entry(root, "Program Files", 0, 0, FLAG_IS_DIR)
            .unwrap();
        let _ = idx.try_push_entry(pf, "my report.txt", 10, 0, 0).unwrap();
        let _ = idx
            .try_push_entry(pf, "my report skip me.txt", 10, 0, 0)
            .unwrap();
        // Exact-stem vs prefix-match, .lnk boost, and hidden/system demotion.
        let _ = idx
            .try_push_entry(root, "config_extra.toml", 10, 0, 0)
            .unwrap();
        let _ = idx.try_push_entry(root, "config.toml", 10, 0, 0).unwrap();
        let _ = idx
            .try_push_entry(root, "config.toml", 10, 0, FLAG_HIDDEN)
            .unwrap();
        let _ = idx
            .try_push_entry(root, "config.toml", 10, 0, FLAG_SYSTEM)
            .unwrap();
        let _ = idx.try_push_entry(root, "config.lnk", 10, 0, 0).unwrap();

        let mut session = SearchSession::with_workers(1);

        // Quoted path + phrase + exclude.
        let r_quoted = session.search(
            &idx,
            r#"path:"Program Files" "my report" !"skip me""#,
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(r_quoted.total_matches, 1);
        assert_eq!(r_quoted.results[0].name, "my report.txt");

        // Unclosed quote and quoted fuzzy parse cleanly without panicking.
        let p_unclosed = ParsedQuery::parse(r#"~"foo bar" "trailing"#, 0);
        assert!(p_unclosed.force_fuzzy);
        assert!(p_unclosed.terms_lower.contains(&"foo bar".to_owned()));
        assert!(p_unclosed.terms_lower.contains(&"trailing".to_owned()));

        // Ranking: exact-stem .lnk > exact-stem normal > prefix; hidden/system demoted below normal.
        let r_rank = session.search(
            &idx,
            "config",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        let names: Vec<&str> = r_rank.results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names[0], "config.lnk");
        assert_eq!(names[1], "config.toml");
        let idx_normal = r_rank
            .results
            .iter()
            .position(|r| r.name == "config.toml")
            .unwrap();
        let idx_prefix = r_rank
            .results
            .iter()
            .position(|r| r.name == "config_extra.toml")
            .unwrap();
        assert!(idx_normal < idx_prefix, "exact-stem must outrank prefix");
        // Among the three `config.toml` rows (normal, hidden, system), scores must strictly decrease.
        let toml_scores: Vec<i32> = r_rank
            .results
            .iter()
            .filter(|r| r.name == "config.toml")
            .map(|r| r.score)
            .collect();
        assert_eq!(toml_scores.len(), 3);
        assert!(toml_scores[0] - toml_scores[1] == 45);
        assert!(toml_scores[0] - toml_scores[2] == 60);
    }

    #[test]
    fn issue131_release_cache_memory_frees_last_matches_capacity() {
        let idx = FileIndex::generate_synthetic(5_000);
        let mut session = SearchSession::with_workers(1);
        let rep = session.search(
            &idx,
            "a",
            SearchMode::Substring,
            SortOrder::Relevance,
            25,
            None,
        );
        assert!(rep.total_matches > 0);
        assert!(session.cached_matches_capacity() > 0);
        session.release_cache_memory();
        assert_eq!(session.cached_matches_capacity(), 0);
    }
}
