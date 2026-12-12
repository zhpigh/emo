//! 4-Layer Structured Cognitive Memory & Sub-Millisecond O(1) Token-Budgeted Context Assembler.
//!
//! Architecture:
//! - Layer 1 (`UserSelf`): owner's persistent preferences, tone, working hours, decision rules.
//! - Layer 2 (`Role`): persistent Bot or specialist Agent instructions, rules, and distilled lessons.
//! - Layer 3 (`Entity`): cross-channel Contact / Group distilled facts & commitments (zero when `incognito`).
//! - Layer 4 (`RamTurn`): pure-RAM ephemeral recent conversation turns (wrapped in `Zeroizing`, NEVER persisted!).
//!
//! Performance North Star:
//! Whether a conversation has 5 messages or 50,000 messages and thousands of stored facts,
//! `assemble_context` performs zero per-memory heap allocations in the scoring hot path,
//! slices `ram_recent_turns` in O(1), maintains tiny fixed-cap top-K heaps per layer, and
//! emits a strictly token-bounded prompt block in sub-millisecond time.

use std::collections::HashSet;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::CoreError;

/// Maximum Unicode characters allowed per distilled cognitive fact.
pub const MAX_FACT_SUMMARY_CHARS: usize = 280;

/// Maximum Unicode characters allowed per normalized `fact_key`.
pub const MAX_FACT_KEY_CHARS: usize = 96;

/// Milliseconds in one day for recency decay and commitment TTL computation.
const MS_PER_DAY: f32 = 86_400_000.0;
const MS_PER_DAY_I64: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLayer {
    UserSelf,
    Entity,
    Role,
}

impl MemoryLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserSelf => "user_self",
            Self::Entity => "entity",
            Self::Role => "role",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user_self" | "user" => Some(Self::UserSelf),
            "entity" | "contact" | "group" => Some(Self::Entity),
            "role" | "bot" | "agent" => Some(Self::Role),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Preference,
    Fact,
    Decision,
    Commitment,
    Rule,
    Lesson,
}

impl MemoryCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Decision => "decision",
            Self::Commitment => "commitment",
            Self::Rule => "rule",
            Self::Lesson => "lesson",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "preference" => Some(Self::Preference),
            "fact" => Some(Self::Fact),
            "decision" => Some(Self::Decision),
            "commitment" => Some(Self::Commitment),
            "rule" => Some(Self::Rule),
            "lesson" => Some(Self::Lesson),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceKind {
    HumanEdit,
    AiExtracted,
    AgentRollup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Archived,
    PendingReview,
}

/// Pure-domain structured cognitive memory item (mirrors `emo-store`'s `CognitiveMemoryRecord`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryItem {
    pub id: String,
    pub account_id: String,
    pub layer: MemoryLayer,
    pub owner_id: String,
    pub category: MemoryCategory,
    pub fact_key: String,
    #[serde(alias = "fact_digest")]
    pub fact_summary: String,
    pub tags: Vec<String>,
    pub confidence: f32,
    pub importance: u8,
    pub source_kind: MemorySourceKind,
    pub status: MemoryStatus,
    pub expires_at_ms: Option<i64>,
    pub hit_count: u32,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Layer 4 ephemeral live conversation turn kept strictly in RAM (NEVER persisted).
pub struct RamTurn {
    pub speaker: String,
    pub channel: Option<String>,
    pub timestamp_ms: i64,
    pub text: Zeroizing<String>,
}

impl RamTurn {
    pub fn new(
        speaker: impl Into<String>,
        channel: Option<String>,
        timestamp_ms: i64,
        text: impl Into<String>,
    ) -> Self {
        Self {
            speaker: speaker.into(),
            channel,
            timestamp_ms,
            text: Zeroizing::new(text.into()),
        }
    }
}

/// Constant O(1) output bounds for context assembly regardless of conversation length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudget {
    pub max_est_tokens: usize,
    pub max_total_chars: usize,
    pub max_user_facts: usize,
    pub max_role_rules: usize,
    pub max_entity_facts: usize,
    pub max_ram_turns: usize,
    pub max_chars_per_ram_turn: usize,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            max_est_tokens: 1200,
            max_total_chars: 3600,
            max_user_facts: 5,
            max_role_rules: 5,
            max_entity_facts: 6,
            max_ram_turns: 8,
            max_chars_per_ram_turn: 280,
        }
    }
}

/// Inputs to the O(1) bounded context assembler.
pub struct ContextAssemblyRequest<'a> {
    pub account_id: &'a str,
    pub role_id: &'a str,
    pub role_name: &'a str,
    pub role_mission: &'a str,
    pub entity_id: Option<&'a str>,
    pub entity_display_name: Option<&'a str>,
    /// Cross-channel aliases (e.g. `wechat:wxid_1`, `feishu:ou_2`, `email:a@b.com`).
    pub entity_aliases: &'a [String],
    /// When `true`, returns zero persisted entity memories ("无痕模式").
    pub entity_incognito: bool,
    pub query_text: &'a str,
    pub memories: &'a [MemoryItem],
    /// Pure-RAM live conversation history (may contain 5 or 50,000 turns; only tail is sliced in O(1)).
    pub ram_recent_turns: &'a [RamTurn],
    pub now_ms: i64,
}

/// Output of `assemble_context`: strictly bounded, ready for ANY downstream CLI or API.
pub struct AssembledContext {
    pub prompt_block: Zeroizing<String>,
    pub est_tokens: usize,
    pub total_chars: usize,
    pub selected_user_memory_ids: Vec<String>,
    pub selected_role_memory_ids: Vec<String>,
    pub selected_entity_memory_ids: Vec<String>,
    pub selected_ram_turns: usize,
    pub scanned_memories: usize,
    pub scanned_ram_turns: usize,
    pub entity_incognito_applied: bool,
    pub assembly_us: u64,
}

/// Fast single-pass token estimator tuned for mixed CJK + English prompts.
///
/// - CJK ideographs / full-width punctuation count as ~1 token each.
/// - ASCII characters count as ~1 token per 4 characters (ceil).
/// - Other Unicode characters count as ~1 token per 2 characters (ceil).
pub fn estimate_tokens(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else if is_cjk_char(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + ascii.div_ceil(4) + other.div_ceil(2)
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
            | 0xFF00..=0xFFEF
    )
}

struct QueryMatcher {
    ascii_terms: Vec<Vec<u8>>,
    cjk_bigrams: Vec<(char, char)>,
    cjk_unigrams: Vec<char>,
    cjk_first_mask: u64,
}

impl QueryMatcher {
    fn is_empty(&self) -> bool {
        self.ascii_terms.is_empty() && self.cjk_bigrams.is_empty() && self.cjk_unigrams.is_empty()
    }
}

#[inline]
fn char_mask_bit(ch: char) -> u64 {
    1u64 << ((ch as u32) & 63)
}

/// Extracts up to 24 high-signal query terms (lowercase ASCII words + CJK bigrams/unigrams)
/// with a 64-bit first-char bitmask for single-pass O(n) zero-allocation scoring.
fn extract_query_terms(query: &str) -> QueryMatcher {
    const MAX_ASCII: usize = 12;
    const MAX_CJK: usize = 16;
    let mut ascii_terms: Vec<Vec<u8>> = Vec::with_capacity(MAX_ASCII);
    let mut cjk_bigrams: Vec<(char, char)> = Vec::with_capacity(MAX_CJK);
    let mut cjk_unigrams: Vec<char> = Vec::new();
    let mut cjk_first_mask = 0u64;

    // 1. ASCII alphanumeric words (len >= 2).
    let mut word = Vec::with_capacity(16);
    for &b in query.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            word.push(b.to_ascii_lowercase());
        } else if !word.is_empty() {
            if word.len() >= 2
                && ascii_terms.len() < MAX_ASCII
                && !ascii_terms.iter().any(|w| w == &word)
            {
                ascii_terms.push(word.clone());
            }
            word.clear();
        }
    }
    if word.len() >= 2 && ascii_terms.len() < MAX_ASCII && !ascii_terms.iter().any(|w| w == &word) {
        ascii_terms.push(word);
    }

    // 2. CJK bigrams (highest precision for Chinese/Japanese/Korean) + fallback single-char runs.
    let mut prev_cjk: Option<char> = None;
    let mut run_len = 0usize;
    for ch in query.chars() {
        if is_cjk_char(ch) && !matches!(ch as u32, 0x3000..=0x303F | 0xFF00..=0xFFEF) {
            if let Some(p) = prev_cjk {
                let pair = (p, ch);
                if cjk_bigrams.len() < MAX_CJK && !cjk_bigrams.contains(&pair) {
                    cjk_bigrams.push(pair);
                    cjk_first_mask |= char_mask_bit(p);
                }
            }
            prev_cjk = Some(ch);
            run_len += 1;
        } else {
            if run_len == 1
                && let Some(single) = prev_cjk
                && cjk_unigrams.len() < 4
                && !cjk_unigrams.contains(&single)
            {
                cjk_unigrams.push(single);
                cjk_first_mask |= char_mask_bit(single);
            }
            prev_cjk = None;
            run_len = 0;
        }
    }
    if run_len == 1
        && let Some(single) = prev_cjk
        && cjk_unigrams.len() < 4
        && !cjk_unigrams.contains(&single)
    {
        cjk_unigrams.push(single);
        cjk_first_mask |= char_mask_bit(single);
    }

    QueryMatcher {
        ascii_terms,
        cjk_bigrams,
        cjk_unigrams,
        cjk_first_mask,
    }
}

/// Zero-allocation case-insensitive ASCII substring search.
#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.len();
    if n == 0 || n > h.len() {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let limit = h.len() - n;
    let mut i = 0usize;
    while i <= limit {
        let b = h[i];
        if b == first || b == first_upper {
            let mut matched = true;
            let mut j = 1usize;
            while j < n {
                if h[i + j].to_ascii_lowercase() != needle_lower[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Single-pass bitmask-accelerated CJK term hit counter over UTF-8 bytes (zero heap allocations).
#[inline]
fn count_cjk_hits(haystack: &str, matcher: &QueryMatcher) -> u32 {
    if matcher.cjk_bigrams.is_empty() && matcher.cjk_unigrams.is_empty() {
        return 0;
    }
    let bytes = haystack.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut hits_mask = 0u32;
    let mut prev: u32 = 0;

    while i < len {
        let b0 = bytes[i];
        if b0 < 0x80 {
            prev = 0;
            i += 1;
        } else if (0xE0..=0xEF).contains(&b0) && i + 2 < len {
            let cp = (u32::from(b0 & 0x0F) << 12)
                | (u32::from(bytes[i + 1] & 0x3F) << 6)
                | u32::from(bytes[i + 2] & 0x3F);
            if prev != 0 && (matcher.cjk_first_mask & (1u64 << (prev & 63))) != 0 {
                for (idx, &(a, b)) in matcher.cjk_bigrams.iter().enumerate() {
                    if a as u32 == prev && b as u32 == cp {
                        hits_mask |= 1u32 << idx;
                    }
                }
            }
            if !matcher.cjk_unigrams.is_empty()
                && (matcher.cjk_first_mask & (1u64 << (cp & 63))) != 0
            {
                for (idx, &u) in matcher.cjk_unigrams.iter().enumerate() {
                    if u as u32 == cp {
                        hits_mask |= 1u32 << (16 + idx);
                    }
                }
            }
            prev = cp;
            i += 3;
        } else if b0 >= 0xF0 {
            prev = 0;
            i += 4;
        } else {
            prev = 0;
            i += 2;
        }
    }
    hits_mask.count_ones()
}

#[inline]
fn fast_hit_boost(hit_count: u32) -> f32 {
    match hit_count {
        0 => 0.0,
        1 => 0.055_45,
        2 => 0.087_89,
        3 => 0.110_90,
        4 => 0.128_75,
        _ => ((hit_count as f32) + 1.0).ln() * 0.08,
    }
}

/// Zero-allocation BM25-inspired term overlap + recency decay + importance + authority scorer.
fn score_memory(item: &MemoryItem, matcher: &QueryMatcher, now_ms: i64) -> f32 {
    let mut weighted_hits = 0.0f32;
    if !matcher.is_empty() {
        for term in &matcher.ascii_terms {
            if contains_ascii_icase(&item.fact_key, term) {
                weighted_hits += 1.6;
            } else if contains_ascii_icase(&item.fact_summary, term) {
                weighted_hits += 1.0;
            } else if item.tags.iter().any(|t| contains_ascii_icase(t, term)) {
                weighted_hits += 1.2;
            }
        }
        let sum_cjk = count_cjk_hits(&item.fact_summary, matcher);
        if sum_cjk > 0 {
            weighted_hits += sum_cjk as f32;
        }
        let key_cjk = count_cjk_hits(&item.fact_key, matcher);
        if key_cjk > 0 {
            weighted_hits += (key_cjk as f32) * 1.4;
        }
    }

    // BM25-style length-normalized term saturation (k1 = 1.2, b = 0.5, avg_dl = 64 bytes).
    let dl_norm = 0.5 + 0.5 * ((item.fact_summary.len() as f32) / 64.0).clamp(0.4, 2.5);
    let lexical_score = if weighted_hits > 0.0 {
        (weighted_hits * 2.2) / (weighted_hits + 1.2 * dl_norm)
    } else {
        0.0
    };

    // Smooth hyperbolic recency decay (half-life ~30 days).
    let age_days = ((now_ms - item.updated_at_ms).max(0) as f32) / MS_PER_DAY;
    let recency_score = 1.0 / (1.0 + age_days / 30.0);

    let importance_score = f32::from(item.importance.clamp(1, 5)) * 0.35;
    let confidence_score = item.confidence.clamp(0.0, 1.0) * 0.40;
    let source_boost = match item.source_kind {
        MemorySourceKind::HumanEdit => 0.35,
        MemorySourceKind::AgentRollup => 0.12,
        MemorySourceKind::AiExtracted => 0.0,
    };
    let hit_boost = fast_hit_boost(item.hit_count);

    lexical_score * 2.5
        + recency_score
        + importance_score
        + confidence_score
        + source_boost
        + hit_boost
}

/// Fixed-capacity top-K collector that avoids sorting thousands of low-scoring candidates.
struct TopK {
    cap: usize,
    items: Vec<(f32, usize)>,
    min_pos: usize,
    min_score: f32,
}

impl TopK {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            items: Vec::with_capacity(cap),
            min_pos: 0,
            min_score: f32::INFINITY,
        }
    }

    #[inline]
    fn push(&mut self, score: f32, idx: usize) {
        if self.cap == 0 {
            return;
        }
        if self.items.len() < self.cap {
            let pos = self.items.len();
            self.items.push((score, idx));
            if score < self.min_score {
                self.min_score = score;
                self.min_pos = pos;
            }
            return;
        }
        if score <= self.min_score {
            return;
        }
        self.items[self.min_pos] = (score, idx);
        // Recompute min over tiny cap (<= 16 entries).
        let mut new_min_pos = 0;
        let mut new_min = self.items[0].0;
        for (i, &(s, _)) in self.items.iter().enumerate().skip(1) {
            if s < new_min {
                new_min = s;
                new_min_pos = i;
            }
        }
        self.min_pos = new_min_pos;
        self.min_score = new_min;
    }

    fn into_sorted_indices(mut self, memories: &[MemoryItem]) -> Vec<usize> {
        self.items.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| {
                    memories[b.1]
                        .updated_at_ms
                        .cmp(&memories[a.1].updated_at_ms)
                })
                .then_with(|| memories[a.1].id.cmp(&memories[b.1].id))
        });
        self.items.into_iter().map(|(_, idx)| idx).collect()
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(s.len()));
    let mut chars = 0usize;
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if chars >= max_chars {
            break;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                chars += 1;
                prev_ws = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            chars += 1;
            prev_ws = false;
        }
    }
    out.trim_end().to_string()
}

/// Assembles a strictly token-bounded, relevance-ranked, O(1)-sized context prompt block
/// across all 4 layers (`UserSelf`, `Role`, `Entity`, and RAM-only `RamTurn` tail).
pub fn assemble_context(
    req: &ContextAssemblyRequest<'_>,
    budget: &ContextBudget,
) -> AssembledContext {
    let start = Instant::now();
    let query_terms = extract_query_terms(req.query_text);

    // Collect top-2x per layer to allow clean deduplication before capping to exact budget counts.
    let mut user_top = TopK::new(budget.max_user_facts.saturating_mul(2).min(32));
    let mut role_top = TopK::new(budget.max_role_rules.saturating_mul(2).min(32));
    let mut entity_top = TopK::new(if req.entity_incognito {
        0
    } else {
        budget.max_entity_facts.saturating_mul(2).min(32)
    });

    for (idx, mem) in req.memories.iter().enumerate() {
        if mem.status != MemoryStatus::Active || mem.account_id != req.account_id {
            continue;
        }
        if mem.expires_at_ms.is_some_and(|exp| exp <= req.now_ms) {
            continue;
        }
        match mem.layer {
            MemoryLayer::UserSelf => {
                if mem.owner_id == req.account_id {
                    let s = score_memory(mem, &query_terms, req.now_ms);
                    user_top.push(s, idx);
                }
            }
            MemoryLayer::Role => {
                if mem.owner_id == req.role_id {
                    let s = score_memory(mem, &query_terms, req.now_ms);
                    role_top.push(s, idx);
                }
            }
            MemoryLayer::Entity => {
                if req.entity_incognito {
                    continue;
                }
                let owner_match = req.entity_id == Some(mem.owner_id.as_str())
                    || req.entity_aliases.iter().any(|a| a == &mem.owner_id);
                if owner_match {
                    let s = score_memory(mem, &query_terms, req.now_ms);
                    entity_top.push(s, idx);
                }
            }
        }
    }

    let mut seen_fact_keys: HashSet<String> = HashSet::with_capacity(32);
    let mut seen_summaries: HashSet<String> = HashSet::with_capacity(32);

    let dedup_pick = |indices: Vec<usize>,
                      limit: usize,
                      seen_keys: &mut HashSet<String>,
                      seen_sums: &mut HashSet<String>|
     -> Vec<usize> {
        let mut chosen = Vec::with_capacity(limit);
        for idx in indices {
            if chosen.len() >= limit {
                break;
            }
            let m = &req.memories[idx];
            let norm_sum = m.fact_summary.trim().to_ascii_lowercase();
            let dedup_k = format!("{}:{}", m.layer.as_str(), m.fact_key);
            if seen_keys.insert(dedup_k) && seen_sums.insert(norm_sum) {
                chosen.push(idx);
            }
        }
        chosen
    };

    let user_indices = dedup_pick(
        user_top.into_sorted_indices(req.memories),
        budget.max_user_facts,
        &mut seen_fact_keys,
        &mut seen_summaries,
    );
    let role_indices = dedup_pick(
        role_top.into_sorted_indices(req.memories),
        budget.max_role_rules,
        &mut seen_fact_keys,
        &mut seen_summaries,
    );
    let entity_indices = if req.entity_incognito {
        Vec::new()
    } else {
        dedup_pick(
            entity_top.into_sorted_indices(req.memories),
            budget.max_entity_facts,
            &mut seen_fact_keys,
            &mut seen_summaries,
        )
    };

    // Assemble prompt block under strict char & token budget invariant.
    let mut buf = String::with_capacity(budget.max_total_chars.min(4096));
    let mut cur_chars = 0usize;
    let mut cur_tokens = 0usize;

    let try_append =
        |buf: &mut String, cur_chars: &mut usize, cur_tokens: &mut usize, line: &str| -> bool {
            let line_chars = line.chars().count();
            let line_tokens = estimate_tokens(line);
            if *cur_chars + line_chars > budget.max_total_chars
                || *cur_tokens + line_tokens > budget.max_est_tokens
            {
                return false;
            }
            buf.push_str(line);
            *cur_chars += line_chars;
            *cur_tokens += line_tokens;
            true
        };

    // Header: Role identity & mission.
    let role_header = format!(
        "[Role] {}: {}\n",
        collapse_single_line(req.role_name, 64),
        collapse_single_line(req.role_mission, 160)
    );
    if !try_append(&mut buf, &mut cur_chars, &mut cur_tokens, &role_header) {
        // Fit within ultra-tight custom budgets by trimming header cleanly.
        let mut trimmed = truncate_chars(&role_header, budget.max_total_chars);
        while !trimmed.is_empty() && estimate_tokens(&trimmed) > budget.max_est_tokens {
            trimmed.pop();
        }
        cur_chars = trimmed.chars().count();
        cur_tokens = estimate_tokens(&trimmed);
        buf.push_str(&trimmed);
    }

    // Layer 1: UserSelf
    let mut selected_user_memory_ids = Vec::new();
    if !user_indices.is_empty() && try_append(&mut buf, &mut cur_chars, &mut cur_tokens, "[User]\n")
    {
        for idx in user_indices {
            let m = &req.memories[idx];
            let line = format!(
                "- [{}] {}\n",
                m.category.as_str(),
                collapse_single_line(&m.fact_summary, MAX_FACT_SUMMARY_CHARS)
            );
            if try_append(&mut buf, &mut cur_chars, &mut cur_tokens, &line) {
                selected_user_memory_ids.push(m.id.clone());
            } else {
                break;
            }
        }
    }

    // Layer 2: Role (Bot / Agent)
    let mut selected_role_memory_ids = Vec::new();
    if !role_indices.is_empty()
        && try_append(&mut buf, &mut cur_chars, &mut cur_tokens, "[Role Rules]\n")
    {
        for idx in role_indices {
            let m = &req.memories[idx];
            let line = format!(
                "- [{}] {}\n",
                m.category.as_str(),
                collapse_single_line(&m.fact_summary, MAX_FACT_SUMMARY_CHARS)
            );
            if try_append(&mut buf, &mut cur_chars, &mut cur_tokens, &line) {
                selected_role_memory_ids.push(m.id.clone());
            } else {
                break;
            }
        }
    }

    // Layer 3: Entity (Contact / Group cross-channel memory; strictly empty when incognito)
    let mut selected_entity_memory_ids = Vec::new();
    if !req.entity_incognito && !entity_indices.is_empty() {
        let label = req
            .entity_display_name
            .or(req.entity_id)
            .unwrap_or("Contact");
        let section_hdr = format!("[Entity: {}]\n", collapse_single_line(label, 48));
        if try_append(&mut buf, &mut cur_chars, &mut cur_tokens, &section_hdr) {
            for idx in entity_indices {
                let m = &req.memories[idx];
                let line = format!(
                    "- [{}] {}\n",
                    m.category.as_str(),
                    collapse_single_line(&m.fact_summary, MAX_FACT_SUMMARY_CHARS)
                );
                if try_append(&mut buf, &mut cur_chars, &mut cur_tokens, &line) {
                    selected_entity_memory_ids.push(m.id.clone());
                } else {
                    break;
                }
            }
        }
    }

    // Layer 4: O(1) tail slice of RAM-only recent turns (newest prioritized under tight budget).
    let tail_start = req
        .ram_recent_turns
        .len()
        .saturating_sub(budget.max_ram_turns);
    let ram_tail = &req.ram_recent_turns[tail_start..];
    let mut selected_ram_turns = 0usize;
    if !ram_tail.is_empty() {
        let hdr = "[Recent Context]\n";
        let hdr_chars = hdr.chars().count();
        let hdr_tokens = estimate_tokens(hdr);
        if cur_chars + hdr_chars <= budget.max_total_chars
            && cur_tokens + hdr_tokens <= budget.max_est_tokens
        {
            // Select newest turns that fit, then emit in chronological order.
            let mut rem_chars = budget.max_total_chars - (cur_chars + hdr_chars);
            let mut rem_tokens = budget.max_est_tokens - (cur_tokens + hdr_tokens);
            let mut chosen_lines: Vec<String> = Vec::with_capacity(ram_tail.len());
            for turn in ram_tail.iter().rev() {
                let speaker = collapse_single_line(&turn.speaker, 32);
                let body = collapse_single_line(turn.text.as_str(), budget.max_chars_per_ram_turn);
                if body.is_empty() {
                    continue;
                }
                let line = format!("- {speaker}: {body}\n");
                let lc = line.chars().count();
                let lt = estimate_tokens(&line);
                if lc <= rem_chars && lt <= rem_tokens {
                    rem_chars -= lc;
                    rem_tokens -= lt;
                    chosen_lines.push(line);
                } else {
                    break;
                }
            }
            if !chosen_lines.is_empty() {
                buf.push_str(hdr);
                chosen_lines.reverse();
                selected_ram_turns = chosen_lines.len();
                for line in chosen_lines {
                    buf.push_str(&line);
                }
            }
        }
    }

    // Recompute exact whole-string token & char counts (guarantees invariant even across boundary rounding).
    let mut final_chars = buf.chars().count();
    let mut final_tokens = estimate_tokens(&buf);
    while !buf.is_empty()
        && (final_chars > budget.max_total_chars || final_tokens > budget.max_est_tokens)
    {
        buf.pop();
        final_chars = buf.chars().count();
        final_tokens = estimate_tokens(&buf);
    }

    AssembledContext {
        prompt_block: Zeroizing::new(buf),
        est_tokens: final_tokens,
        total_chars: final_chars,
        selected_user_memory_ids,
        selected_role_memory_ids,
        selected_entity_memory_ids,
        selected_ram_turns,
        scanned_memories: req.memories.len(),
        scanned_ram_turns: ram_tail.len(),
        entity_incognito_applied: req.entity_incognito,
        assembly_us: start.elapsed().as_micros() as u64,
    }
}

// -----------------------------------------------------------------------------
// MemoryDistiller: Structured JSON parser + transcript-dump guard + conflict-overwrite
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistilledMemoryCandidate {
    pub layer: MemoryLayer,
    pub category: MemoryCategory,
    pub fact_key: String,
    #[serde(alias = "fact_digest")]
    pub fact_summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
    #[serde(default = "default_importance")]
    pub importance: u8,
    #[serde(default)]
    pub ttl_days: Option<u32>,
}

fn default_confidence() -> f32 {
    0.85
}

fn default_importance() -> u8 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DistillApplyReport {
    pub inserted: usize,
    pub updated: usize,
    pub skipped: usize,
}

#[derive(Debug, Deserialize)]
struct RawDistillItem {
    layer: String,
    category: String,
    fact_key: String,
    #[serde(alias = "fact_digest")]
    fact_summary: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_confidence")]
    confidence: f32,
    #[serde(default = "default_importance")]
    importance: u8,
    #[serde(default)]
    ttl_days: Option<u32>,
}

/// Pure-Rust structured cognitive memory distiller, validator, and conflict-overwrite engine.
pub struct MemoryDistiller;

impl MemoryDistiller {
    /// Prompt instructions for any downstream Local CLI or External API to emit compact JSON facts.
    pub fn distillation_system_prompt() -> &'static str {
        "Extract ONLY durable, non-redundant structured cognitive facts as a JSON array: \
         [{\"layer\":\"user_self|entity|role\",\"category\":\"preference|fact|decision|commitment|rule|lesson\",\
         \"fact_key\":\"short_snake_key\",\"fact_summary\":\"concise single-line fact <= 280 chars\",\
         \"importance\":1-5,\"ttl_days\":null|integer}]. \
         NEVER copy raw chat transcripts or multi-turn dialogue. Return [] if nothing durable changed."
    }

    /// Normalizes a `fact_key` deterministically for conflict-overwrite matching.
    pub fn normalize_fact_key(raw: &str) -> Result<String, CoreError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput("fact_key must not be empty".into()));
        }
        let mut out = String::with_capacity(trimmed.len().min(MAX_FACT_KEY_CHARS));
        let mut prev_sep = false;
        for ch in trimmed.chars() {
            if ch.is_control() {
                return Err(CoreError::InvalidInput(
                    "fact_key contains control characters".into(),
                ));
            }
            if ch.is_whitespace() || matches!(ch, '/' | '\\' | ':' | '|' | ',' | ';') {
                if !out.is_empty() && !prev_sep {
                    out.push('_');
                    prev_sep = true;
                }
            } else {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
                prev_sep = false;
            }
        }
        while out.ends_with('_') {
            out.pop();
        }
        if out.is_empty() || out.chars().count() > MAX_FACT_KEY_CHARS {
            return Err(CoreError::InvalidInput(
                "fact_key empty or exceeds 96 chars".into(),
            ));
        }
        Ok(out)
    }

    /// Detects raw chat transcript dumps so they are rejected before reaching the memory vault.
    pub fn looks_like_raw_transcript(text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.chars().count() > 420 {
            return true;
        }
        let newline_count = trimmed.matches('\n').count();
        if newline_count >= 1 {
            return true;
        }
        let low = trimmed.to_ascii_lowercase();
        let dialogue_markers = [
            ("user:", "assistant:"),
            ("human:", "ai:"),
            ("me:", "them:"),
            ("问:", "答:"),
            ("我:", "对方:"),
        ];
        for (a, b) in dialogue_markers {
            if low.contains(a) && low.contains(b) {
                return true;
            }
        }
        // Repeated timestamped chat log entries like `[10:21] ... [10:22] ...`
        let bracket_times = trimmed
            .match_indices(':')
            .filter(|&(idx, _)| {
                let bytes = trimmed.as_bytes();
                idx >= 2
                    && idx + 2 < bytes.len()
                    && bytes[idx - 1].is_ascii_digit()
                    && bytes[idx - 2].is_ascii_digit()
                    && bytes[idx + 1].is_ascii_digit()
                    && bytes[idx + 2].is_ascii_digit()
            })
            .count();
        bracket_times >= 2
    }

    /// Parses structured distillation JSON returned by any downstream CLI/API,
    /// rejects raw transcript dumps, enforces the `<= 280` char bound, and deduplicates by `(layer, fact_key)`.
    pub fn parse_llm_json(
        raw_output: &str,
        max_items: usize,
    ) -> Result<Vec<DistilledMemoryCandidate>, CoreError> {
        let json_slice = extract_json_array_slice(raw_output).ok_or_else(|| {
            CoreError::InvalidInput("distillation output did not contain a JSON array".into())
        })?;
        let raw_items: Vec<RawDistillItem> = serde_json::from_str(json_slice)
            .map_err(|e| CoreError::InvalidInput(format!("invalid distillation JSON: {e}")))?;

        let mut dedup_order: Vec<(MemoryLayer, String)> = Vec::new();
        let mut by_key: std::collections::HashMap<(MemoryLayer, String), DistilledMemoryCandidate> =
            std::collections::HashMap::new();

        for item in raw_items {
            let Some(layer) = MemoryLayer::parse(&item.layer) else {
                continue;
            };
            let Some(category) = MemoryCategory::parse(&item.category) else {
                continue;
            };
            let Ok(fact_key) = Self::normalize_fact_key(&item.fact_key) else {
                continue;
            };
            let trimmed_summary = item.fact_summary.trim();
            if trimmed_summary.is_empty() || Self::looks_like_raw_transcript(trimmed_summary) {
                continue;
            }
            let summary = if trimmed_summary.chars().count() > MAX_FACT_SUMMARY_CHARS {
                truncate_chars(trimmed_summary, MAX_FACT_SUMMARY_CHARS)
            } else {
                trimmed_summary.to_string()
            };
            let confidence = if item.confidence.is_finite() {
                item.confidence.clamp(0.0, 1.0)
            } else {
                default_confidence()
            };
            let importance = item.importance.clamp(1, 5);
            let tags: Vec<String> = item
                .tags
                .into_iter()
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty() && t.chars().count() <= 32)
                .take(8)
                .collect();

            let key = (layer, fact_key.clone());
            if !by_key.contains_key(&key) {
                if dedup_order.len() >= max_items {
                    continue;
                }
                dedup_order.push(key.clone());
            }
            by_key.insert(
                key,
                DistilledMemoryCandidate {
                    layer,
                    category,
                    fact_key,
                    fact_summary: summary,
                    tags,
                    confidence,
                    importance,
                    ttl_days: item.ttl_days.filter(|&d| d > 0),
                },
            );
        }

        let mut out = Vec::with_capacity(dedup_order.len());
        for k in dedup_order {
            if let Some(v) = by_key.remove(&k) {
                out.push(v);
            }
        }
        Ok(out)
    }

    /// Converts validated distilled candidates into concrete `MemoryItem`s ready for upsert,
    /// routing each layer to its proper `owner_id` and skipping `Entity` facts when incognito.
    #[allow(clippy::too_many_arguments)]
    pub fn materialize_for_upsert(
        candidates: &[DistilledMemoryCandidate],
        account_id: &str,
        role_id: &str,
        entity_id: Option<&str>,
        entity_incognito: bool,
        source_kind: MemorySourceKind,
        now_ms: i64,
    ) -> Vec<MemoryItem> {
        let mut out = Vec::with_capacity(candidates.len());
        for (idx, c) in candidates.iter().enumerate() {
            let owner_id = match c.layer {
                MemoryLayer::UserSelf => account_id.to_string(),
                MemoryLayer::Role => role_id.to_string(),
                MemoryLayer::Entity => {
                    if entity_incognito {
                        continue;
                    }
                    let Some(eid) = entity_id.filter(|s| !s.trim().is_empty()) else {
                        continue;
                    };
                    eid.to_string()
                }
            };
            let expires_at_ms = c
                .ttl_days
                .map(|days| now_ms.saturating_add(i64::from(days).saturating_mul(MS_PER_DAY_I64)));
            out.push(MemoryItem {
                id: format!("mem_{}_{}_{}", now_ms, idx, c.fact_key),
                account_id: account_id.to_string(),
                layer: c.layer,
                owner_id,
                category: c.category,
                fact_key: c.fact_key.clone(),
                fact_summary: c.fact_summary.clone(),
                tags: c.tags.clone(),
                confidence: c.confidence,
                importance: c.importance,
                source_kind,
                status: MemoryStatus::Active,
                expires_at_ms,
                hit_count: 0,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            });
        }
        out
    }

    /// Deterministic conflict-overwrite upsert in RAM matching SQLite's
    /// `UNIQUE (account_id, layer, owner_id, fact_key)` semantics.
    pub fn apply_conflict_overwrite(
        existing: &mut Vec<MemoryItem>,
        incoming: Vec<MemoryItem>,
    ) -> DistillApplyReport {
        let mut report = DistillApplyReport::default();
        for mut mem in incoming {
            if Self::looks_like_raw_transcript(&mem.fact_summary)
                || mem.fact_summary.trim().is_empty()
            {
                report.skipped += 1;
                continue;
            }
            if mem.fact_summary.chars().count() > MAX_FACT_SUMMARY_CHARS {
                mem.fact_summary = truncate_chars(&mem.fact_summary, MAX_FACT_SUMMARY_CHARS);
            }
            if let Some(pos) = existing.iter().position(|e| {
                e.account_id == mem.account_id
                    && e.layer == mem.layer
                    && e.owner_id == mem.owner_id
                    && e.fact_key == mem.fact_key
            }) {
                let target = &mut existing[pos];
                target.category = mem.category;
                target.fact_summary = mem.fact_summary;
                target.tags = mem.tags;
                target.confidence = mem.confidence;
                target.importance = mem.importance;
                target.source_kind = mem.source_kind;
                target.status = mem.status;
                target.expires_at_ms = mem.expires_at_ms;
                target.updated_at_ms = mem.updated_at_ms;
                report.updated += 1;
            } else {
                existing.push(mem);
                report.inserted += 1;
            }
        }
        report
    }
}

fn extract_json_array_slice(raw: &str) -> Option<&str> {
    let start = raw.find('[')?;
    let end = raw.rfind(']')?;
    if end < start {
        return None;
    }
    Some(&raw[start..=end])
}
