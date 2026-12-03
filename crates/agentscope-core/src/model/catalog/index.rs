//! On-disk index beside the normalized snapshot (`catalog.v1.idx`).
//!
//! Parsing `catalog.v1.json` (~8 MB, ~10k models) costs ~17 MB of resident heap, and that parse used
//! to happen lazily, right before `session/new` lists models -- after which the table was released
//! and the next `session/new` paid it again. The index is built once, immediately after a download
//! (the refresh path already holds the fully indexed table in memory), and a later process answers
//! the same lookups from ~1 MB of fixed tables plus one small record read per descriptor.
//!
//! Layout (little endian; every offset is absolute in the file):
//!
//! ```text
//! [0..4)    "ASCX" | fmt_version:u16 | flags:u16
//! [8..12)   entry_count:u32 | schema_version:u32
//! [16..24)  generation:u64
//! [24..64)  reserved (zero)
//! [64..)    section directory: 8 x (kind:u32, reserved:u32, offset:u64, len:u64)
//! sections: META | PROVIDERS | SUMMARIES | BARE | CANON | STRINGS | RECORDS | BLOBS
//! ```
//!
//! - `SUMMARIES` is sorted by `(provider, id)` and doubles as the exact-key table: a record index
//!   is its position, so the other tables never repeat the key.
//! - `BARE` / `CANON` are `(string_off, string_len, rec)` triples sorted by the lowercased id, so a
//!   bare-id lookup is a contiguous range.
//! - `RECORDS` is `(blob_off, blob_len)` per record; the bytes stay on disk and are read on demand.
//!   `BLOBS` holds each descriptor as the same JSON the snapshot file uses -- no hand-written codec,
//!   so a new field cannot silently fail to round-trip.
//!
//! A missing, truncated, or version-mismatched file is a cache miss: callers fall back to parsing
//! the snapshot and rebuilding the index (`catalog::store`).

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::types::{
    CatalogSnapshot, ModalitySet, ModelDescriptor, ModelKind, ModelStatus, SourceInfo,
    CATALOG_SCHEMA_VERSION,
};

const MAGIC: [u8; 4] = *b"ASCX";
const FMT_VERSION: u16 = 1;
const HEADER_LEN: usize = 64;
const SECTION_LEN: usize = 24;
const SEC_META: usize = 0;
const SEC_PROVIDERS: usize = 1;
const SEC_SUMMARIES: usize = 2;
const SEC_BARE: usize = 3;
const SEC_CANON: usize = 4;
const SEC_STRINGS: usize = 5;
const SEC_RECORDS: usize = 6;
const SEC_BLOBS: usize = 7;
const SECTION_COUNT: usize = 8;

/// Fixed-size row of `SUMMARIES`: provider, kind, status, modality bits, id range in `STRINGS`.
const SUMMARY_LEN: usize = 16;
/// `(string_off, string_len, rec)` row of `BARE` / `CANON`.
const LOOKUP_LEN: usize = 12;
/// `(name_off, name_len)` row of `PROVIDERS`.
const PROVIDER_LEN: usize = 8;
/// `(blob_off, blob_len)` row of `RECORDS`.
const RECORD_LEN: usize = 8;

/// Descriptors kept parsed per index; a session binds a handful of models at a time, so this is
/// what turns repeated capability questions into hash lookups.
const CACHE_CAPACITY: usize = 256;

const MOD_TEXT: u8 = 1;
const MOD_IMAGE: u8 = 2;
const MOD_AUDIO: u8 = 4;
const MOD_VIDEO: u8 = 8;
const MOD_PDF: u8 = 16;
/// A modality this index does not know; callers then read the record instead of trusting the bits.
const MOD_OTHER: u8 = 128;

/// One row of the summary table, in the shape the listing paths need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRef<'a> {
    pub rec: usize,
    pub provider: &'a str,
    pub id: &'a str,
    pub kind: ModelKind,
    pub status: ModelStatus,
}

/// A catalog index mapped into memory, plus one open handle for on-demand records.
#[derive(Debug)]
pub struct CatalogIndex {
    file: File,
    blobs_offset: u64,
    entry_count: usize,
    meta: CatalogSnapshot,
    providers: Vec<u8>,
    summaries: Vec<u8>,
    bare: Vec<u8>,
    canon: Vec<u8>,
    strings: Vec<u8>,
    records: Vec<u8>,
    cache: Mutex<DescriptorCache>,
}

impl CatalogIndex {
    /// Encodes `snapshot` into the index format. Runs where the table is already resident (the
    /// refresh path), so it costs one serialization pass and no parsing.
    pub fn build(snapshot: &CatalogSnapshot) -> crate::Result<Vec<u8>> {
        let entries: Vec<&Arc<ModelDescriptor>> = snapshot.entries.values().collect();

        // Provider ids are indices into a sorted name table; every summary row carries one.
        let mut names: Vec<&str> = entries.iter().map(|d| d.provider.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        if names.len() > u16::MAX as usize {
            return Err(crate::Error::Io(io::Error::other(
                "catalog index: too many providers",
            )));
        }
        let provider_of: HashMap<&str, u16> = names
            .iter()
            .enumerate()
            .map(|(index, name)| (*name, index as u16))
            .collect();

        // The summary table is the key table: sorting it by (provider, id) makes the exact-key
        // lookup a binary search and the record index its position.
        let mut ordered = entries;
        ordered.sort_by(|left, right| {
            provider_of[left.provider.as_str()]
                .cmp(&provider_of[right.provider.as_str()])
                .then_with(|| left.id.cmp(&right.id))
                .then_with(|| left.key.cmp(&right.key))
        });

        let mut pool = StringPool::default();
        let mut providers = Vec::with_capacity(names.len() * PROVIDER_LEN);
        for name in &names {
            let (off, len) = pool.intern(name);
            push_u32(&mut providers, off);
            push_u32(&mut providers, len);
        }

        let mut summaries = Vec::with_capacity(ordered.len() * SUMMARY_LEN);
        let mut records = Vec::with_capacity(ordered.len() * RECORD_LEN);
        let mut blobs: Vec<u8> = Vec::new();
        let mut bare: Vec<(u32, u32, u32)> = Vec::with_capacity(ordered.len());
        let mut canon: Vec<(u32, u32, u32)> = Vec::new();

        for (rec, descriptor) in ordered.iter().enumerate() {
            let (id_off, id_len) = pool.intern(&descriptor.id);
            let (lower_off, lower_len) = pool.intern(&descriptor.id.to_ascii_lowercase());
            bare.push((lower_off, lower_len, rec as u32));
            if let Some(canonical) = &descriptor.canonical {
                let (off, len) = pool.intern(&canonical.to_ascii_lowercase());
                canon.push((off, len, rec as u32));
            }

            summaries.extend_from_slice(&provider_of[descriptor.provider.as_str()].to_le_bytes());
            summaries.push(kind_code(descriptor.kind));
            summaries.push(status_code(descriptor.status));
            summaries.push(modality_bits(&descriptor.input_modalities));
            summaries.push(modality_bits(&descriptor.output_modalities));
            summaries.extend_from_slice(&[0, 0]);
            push_u32(&mut summaries, id_off);
            push_u32(&mut summaries, id_len);

            let descriptor: &ModelDescriptor = descriptor;
            let blob = serde_json::to_vec(descriptor)?;
            push_u32(&mut records, blobs.len() as u32);
            push_u32(&mut records, blob.len() as u32);
            blobs.extend_from_slice(&blob);
        }

        // Same order the in-memory indices use: grouped by the lowercased string, then by catalog
        // key (not by provider index: `a-token-plan` and `a-token-plan-cn` compare by `/` vs `-`).
        bare.sort_by(|left, right| {
            pool_bytes(&pool, *left)
                .cmp(pool_bytes(&pool, *right))
                .then_with(|| {
                    ordered[left.2 as usize]
                        .key
                        .cmp(&ordered[right.2 as usize].key)
                })
        });
        canon.sort_by(|left, right| {
            pool_bytes(&pool, *left)
                .cmp(pool_bytes(&pool, *right))
                .then_with(|| {
                    ordered[left.2 as usize]
                        .key
                        .cmp(&ordered[right.2 as usize].key)
                })
        });
        let bare_bytes = encode_lookups(&bare);
        let canon_bytes = encode_lookups(&canon);

        let meta = serde_json::to_vec(&SnapshotMeta {
            schema_version: snapshot.schema_version,
            generation: snapshot.generation,
            sources: &snapshot.sources,
            provider_api: &snapshot.provider_api,
            provider_env: &snapshot.provider_env,
            fetched_at: &snapshot.fetched_at,
        })?;

        let parts: [&[u8]; SECTION_COUNT] = [
            &meta,
            &providers,
            &summaries,
            &bare_bytes,
            &canon_bytes,
            &pool.bytes,
            &records,
            &blobs,
        ];
        let mut out = vec![0u8; HEADER_LEN + SECTION_COUNT * SECTION_LEN];
        let mut sections = [(0u64, 0u64); SECTION_COUNT];
        for (index, part) in parts.iter().enumerate() {
            sections[index] = (out.len() as u64, part.len() as u64);
            out.extend_from_slice(part);
        }

        out[..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&FMT_VERSION.to_le_bytes());
        out[8..12].copy_from_slice(&(ordered.len() as u32).to_le_bytes());
        out[12..16].copy_from_slice(&snapshot.schema_version.to_le_bytes());
        out[16..24].copy_from_slice(&snapshot.generation.to_le_bytes());
        for (index, (offset, len)) in sections.iter().enumerate() {
            let at = HEADER_LEN + index * SECTION_LEN;
            out[at..at + 4].copy_from_slice(&(index as u32).to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            out[at + 16..at + 24].copy_from_slice(&len.to_le_bytes());
        }
        Ok(out)
    }

    /// Opens an index. Any inconsistency -- magic, format version, schema version, table sizes --
    /// is a cache miss, never a partial table.
    pub fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();
        let head_len = (HEADER_LEN + SECTION_COUNT * SECTION_LEN) as u64;
        if file_len < head_len {
            return None;
        }
        let mut head = [0u8; HEADER_LEN + SECTION_COUNT * SECTION_LEN];
        read_at(&file, &mut head, 0).ok()?;
        if head[..4] != MAGIC || u16_at(&head, 4) != FMT_VERSION {
            return None;
        }
        let entry_count = u32_at(&head, 8) as usize;
        if u32_at(&head, 12) != CATALOG_SCHEMA_VERSION {
            return None;
        }
        let generation = u64_at(&head, 16);

        let dir = &head[HEADER_LEN..];
        let mut sections = [(0u64, 0u64); SECTION_COUNT];
        for (index, slot) in sections.iter_mut().enumerate() {
            let at = index * SECTION_LEN;
            if u32_at(dir, at) as usize != index {
                return None;
            }
            let offset = u64_at(dir, at + 8);
            let len = u64_at(dir, at + 16);
            if offset.checked_add(len)? > file_len {
                return None;
            }
            *slot = (offset, len);
        }
        if sections[SEC_SUMMARIES].1 as usize != entry_count * SUMMARY_LEN
            || sections[SEC_RECORDS].1 as usize != entry_count * RECORD_LEN
            || sections[SEC_BARE].1 as usize % LOOKUP_LEN != 0
            || sections[SEC_CANON].1 as usize % LOOKUP_LEN != 0
            || sections[SEC_PROVIDERS].1 as usize % PROVIDER_LEN != 0
        {
            return None;
        }

        let section = |index: usize| -> Option<Vec<u8>> {
            let (offset, len) = sections[index];
            let mut buffer = vec![0u8; len as usize];
            read_at(&file, &mut buffer, offset).ok()?;
            Some(buffer)
        };
        let meta: CatalogSnapshot = serde_json::from_slice(&section(SEC_META)?).ok()?;
        if meta.schema_version != CATALOG_SCHEMA_VERSION || meta.generation != generation {
            return None;
        }
        let providers = section(SEC_PROVIDERS)?;
        let summaries = section(SEC_SUMMARIES)?;
        let strings = section(SEC_STRINGS)?;
        let bare = section(SEC_BARE)?;
        let canon = section(SEC_CANON)?;
        // A record range outside the blob section means a torn write; refuse the whole table.
        let records = section(SEC_RECORDS)?;
        let blobs_len = sections[SEC_BLOBS].1;
        for index in 0..entry_count {
            let at = index * RECORD_LEN;
            let end = u32_at(&records, at) as u64 + u32_at(&records, at + 4) as u64;
            if end > blobs_len {
                return None;
            }
        }

        Some(Self {
            file,
            blobs_offset: sections[SEC_BLOBS].0,
            entry_count,
            meta,
            providers,
            bare,
            canon,
            strings,
            records,
            summaries,
            cache: Mutex::new(DescriptorCache::default()),
        })
    }

    /// Snapshot scaffolding (sources, provider tables, generation) without any descriptor.
    pub fn meta(&self) -> &CatalogSnapshot {
        &self.meta
    }

    pub fn entry_count(&self) -> usize {
        self.entry_count
    }

    pub fn generation(&self) -> u64 {
        self.meta.generation
    }

    /// Every entry in table order (provider, then id): what a model list needs.
    pub fn entries(&self) -> impl Iterator<Item = EntryRef<'_>> {
        (0..self.entry_count).map(move |rec| self.entry_ref(rec))
    }

    pub fn entry_ref(&self, rec: usize) -> EntryRef<'_> {
        let at = rec * SUMMARY_LEN;
        EntryRef {
            rec,
            provider: self.provider_name(rec),
            id: self.id_str(rec),
            kind: kind_from_code(self.summaries[at + 2]),
            status: status_from_code(self.summaries[at + 3]),
        }
    }

    pub fn provider_name(&self, rec: usize) -> &str {
        let index = u16_at(&self.summaries, rec * SUMMARY_LEN) as usize;
        let at = index * PROVIDER_LEN;
        self.string(u32_at(&self.providers, at), u32_at(&self.providers, at + 4))
    }

    pub fn has_provider(&self, provider: &str) -> bool {
        self.provider_index(provider).is_some()
    }

    /// Exact `(provider, id)` lookup -- the provider-exact step of resolution.
    pub fn get(&self, provider: &str, id: &str) -> Option<Arc<ModelDescriptor>> {
        self.descriptor(self.find_rec(provider, id)?)
    }

    /// Exact catalog-key lookup; a provider id never contains `/`, so the first one splits it.
    pub fn get_key(&self, key: &str) -> Option<Arc<ModelDescriptor>> {
        let (provider, id) = key.split_once('/')?;
        self.get(provider, id)
    }

    /// Descriptors whose lowercased id matches, in catalog-key order.
    pub fn bare_candidates(&self, model_id: &str) -> Vec<Arc<ModelDescriptor>> {
        let lower = model_id.to_ascii_lowercase();
        self.lookup_recs(&self.bare, &lower)
            .into_iter()
            .filter_map(|rec| self.descriptor(rec))
            .collect()
    }

    /// Record indices whose lowercased canonical id matches.
    pub fn canonical_recs(&self, canonical: &str) -> Vec<usize> {
        self.lookup_recs(&self.canon, &canonical.to_ascii_lowercase())
    }

    /// Every entry of one provider, in id order (the summary table is sorted that way).
    pub fn provider_models(&self, provider: &str) -> Vec<Arc<ModelDescriptor>> {
        let Some(provider) = self.provider_index(provider) else {
            return Vec::new();
        };
        (0..self.entry_count)
            .filter(|rec| u16_at(&self.summaries, rec * SUMMARY_LEN) == provider)
            .filter_map(|rec| self.descriptor(rec))
            .collect()
    }

    /// Records whose lowercased id is prefixed by `normalized`, or is a prefix of it -- both
    /// halves of the prefix-consensus rule, without scanning the whole table.
    pub fn prefix_scan(&self, normalized: &str) -> Vec<usize> {
        let count = self.bare.len() / LOOKUP_LEN;
        let probe = normalized.as_bytes();
        let mut recs = Vec::new();
        // `id.starts_with(normalized)`: one contiguous run in the sorted table.
        let mut cursor = lower_bound(count, |index| self.lookup_row(&self.bare, index).cmp(probe));
        while cursor < count {
            if !self.lookup_row(&self.bare, cursor).starts_with(probe) {
                break;
            }
            recs.push(self.lookup_rec(&self.bare, cursor));
            cursor += 1;
        }
        // `normalized.starts_with(id)`: at most one lookup per proper prefix.
        for (index, _) in normalized.char_indices().skip(1) {
            recs.extend(self.lookup_recs(&self.bare, &normalized[..index]));
        }
        recs
    }

    /// Union of `input_modalities` over every entry whose id matches, dropping leading namespace
    /// segments -- the same answer `CatalogSnapshot::modalities_by_model_id` gives, without
    /// parsing a single descriptor unless the bits are incomplete.
    pub fn modalities_by_model_id(&self, model_id: &str) -> Option<ModalitySet> {
        let mut id = model_id.trim();
        loop {
            let lower = id.to_ascii_lowercase();
            let recs = self.lookup_recs(&self.bare, &lower);
            if !recs.is_empty() {
                let mut set = ModalitySet::new();
                let mut incomplete = false;
                for rec in &recs {
                    let bits = self.summaries[*rec * SUMMARY_LEN + 4];
                    extend_modalities(&mut set, bits);
                    incomplete |= bits & MOD_OTHER != 0;
                }
                if incomplete {
                    for rec in &recs {
                        if let Some(descriptor) = self.descriptor(*rec) {
                            set.extend(descriptor.input_modalities.iter().cloned());
                        }
                    }
                }
                if !set.is_empty() {
                    return Some(set);
                }
            }
            match id.split_once('/') {
                Some((_, rest)) if !rest.is_empty() => id = rest,
                _ => return None,
            }
        }
    }

    /// Parses one descriptor, through the cache.
    pub fn descriptor(&self, rec: usize) -> Option<Arc<ModelDescriptor>> {
        if rec >= self.entry_count {
            return None;
        }
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(hit) = cache.get(rec) {
            return Some(hit);
        }
        let at = rec * RECORD_LEN;
        let offset = u32_at(&self.records, at) as u64;
        let len = u32_at(&self.records, at + 4) as usize;
        let mut bytes = vec![0u8; len];
        read_at(&self.file, &mut bytes, self.blobs_offset + offset).ok()?;
        let descriptor = Arc::new(serde_json::from_slice::<ModelDescriptor>(&bytes).ok()?);
        cache.insert(rec, Arc::clone(&descriptor));
        Some(descriptor)
    }

    fn provider_index(&self, provider: &str) -> Option<u16> {
        let count = self.providers.len() / PROVIDER_LEN;
        let probe = provider.as_bytes();
        let name = |index: usize| -> &[u8] {
            let at = index * PROVIDER_LEN;
            let start = u32_at(&self.providers, at) as usize;
            &self.strings[start..start + u32_at(&self.providers, at + 4) as usize]
        };
        let found = lower_bound(count, |index| name(index).cmp(probe));
        (found < count && name(found) == probe).then_some(found as u16)
    }

    fn find_rec(&self, provider: &str, id: &str) -> Option<usize> {
        let provider = self.provider_index(provider)?;
        let probe = id.as_bytes();
        let compare = |rec: usize| -> Ordering {
            u16_at(&self.summaries, rec * SUMMARY_LEN)
                .cmp(&provider)
                .then_with(|| self.id_bytes(rec).cmp(probe))
        };
        let found = lower_bound(self.entry_count, compare);
        (found < self.entry_count && compare(found) == Ordering::Equal).then_some(found)
    }

    fn id_bytes(&self, rec: usize) -> &[u8] {
        let at = rec * SUMMARY_LEN;
        let start = u32_at(&self.summaries, at + 8) as usize;
        &self.strings[start..start + u32_at(&self.summaries, at + 12) as usize]
    }

    fn id_str(&self, rec: usize) -> &str {
        std::str::from_utf8(self.id_bytes(rec)).unwrap_or_default()
    }

    fn string(&self, offset: u32, len: u32) -> &str {
        let start = offset as usize;
        let end = start + len as usize;
        std::str::from_utf8(&self.strings[start..end]).unwrap_or_default()
    }

    /// Half-open range of table rows whose string equals `probe`.
    fn lookup_range(&self, table: &[u8], probe: &str) -> Range<usize> {
        let count = table.len() / LOOKUP_LEN;
        let probe = probe.as_bytes();
        let first = lower_bound(count, |index| self.lookup_row(table, index).cmp(probe));
        let last = upper_bound(count, |index| self.lookup_row(table, index).cmp(probe));
        first..last
    }

    fn lookup_row(&self, table: &[u8], index: usize) -> &[u8] {
        let at = index * LOOKUP_LEN;
        let start = u32_at(table, at) as usize;
        &self.strings[start..start + u32_at(table, at + 4) as usize]
    }

    fn lookup_rec(&self, table: &[u8], index: usize) -> usize {
        u32_at(table, index * LOOKUP_LEN + 8) as usize
    }

    fn lookup_recs(&self, table: &[u8], probe: &str) -> Vec<usize> {
        self.lookup_range(table, probe)
            .map(|index| self.lookup_rec(table, index))
            .collect()
    }
}

/// Snapshot scaffolding written into `META`; deserializes back into a `CatalogSnapshot` with an
/// empty `entries` map (`#[serde(default)]`).
#[derive(Serialize)]
struct SnapshotMeta<'a> {
    schema_version: u32,
    generation: u64,
    sources: &'a [SourceInfo],
    provider_api: &'a HashMap<String, String>,
    provider_env: &'a HashMap<String, Vec<String>>,
    fetched_at: &'a DateTime<Utc>,
}

/// String pool built once per index: descriptors repeat provider names, ids, and canonical ids.
#[derive(Default)]
struct StringPool {
    bytes: Vec<u8>,
    seen: HashMap<String, (u32, u32)>,
}

impl StringPool {
    fn intern(&mut self, value: &str) -> (u32, u32) {
        if let Some(slot) = self.seen.get(value) {
            return *slot;
        }
        let offset = self.bytes.len() as u32;
        self.bytes.extend_from_slice(value.as_bytes());
        let slot = (offset, value.len() as u32);
        self.seen.insert(value.to_string(), slot);
        slot
    }
}

fn pool_bytes(pool: &StringPool, slot: (u32, u32, u32)) -> &[u8] {
    let start = slot.0 as usize;
    &pool.bytes[start..start + slot.1 as usize]
}

/// Small LRU: a session binds a handful of models, so 256 parsed descriptors cover every repeat.
#[derive(Debug, Default)]
struct DescriptorCache {
    entries: HashMap<usize, Arc<ModelDescriptor>>,
    order: VecDeque<usize>,
}

impl DescriptorCache {
    fn get(&mut self, rec: usize) -> Option<Arc<ModelDescriptor>> {
        let hit = self.entries.get(&rec).cloned()?;
        if let Some(position) = self.order.iter().position(|candidate| *candidate == rec) {
            self.order.remove(position);
        }
        self.order.push_back(rec);
        Some(hit)
    }

    fn insert(&mut self, rec: usize, descriptor: Arc<ModelDescriptor>) {
        if self.entries.insert(rec, descriptor).is_none() {
            self.order.push_back(rec);
        }
        if self.order.len() > CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

fn encode_lookups(rows: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * LOOKUP_LEN);
    for (offset, len, rec) in rows {
        push_u32(&mut out, *offset);
        push_u32(&mut out, *len);
        push_u32(&mut out, *rec);
    }
    out
}

fn modality_bits(modalities: &ModalitySet) -> u8 {
    let mut bits = 0u8;
    for modality in modalities {
        bits |= match modality.as_str() {
            "text" => MOD_TEXT,
            "image" => MOD_IMAGE,
            "audio" => MOD_AUDIO,
            "video" => MOD_VIDEO,
            "pdf" => MOD_PDF,
            // A modality the summary cannot carry; the record has the full set.
            _ => MOD_OTHER,
        };
    }
    bits
}

fn extend_modalities(set: &mut ModalitySet, bits: u8) {
    for (bit, name) in [
        (MOD_TEXT, "text"),
        (MOD_IMAGE, "image"),
        (MOD_AUDIO, "audio"),
        (MOD_VIDEO, "video"),
        (MOD_PDF, "pdf"),
    ] {
        if bits & bit != 0 {
            set.insert(name.to_string());
        }
    }
}

fn kind_code(kind: ModelKind) -> u8 {
    match kind {
        ModelKind::Chat => 0,
        ModelKind::Embedding => 1,
        ModelKind::Image => 2,
        ModelKind::Speech => 3,
        ModelKind::Transcription => 4,
        ModelKind::Reranking => 5,
        ModelKind::Video => 6,
        ModelKind::Realtime => 7,
        ModelKind::Decision => 8,
        ModelKind::Other => 255,
    }
}

fn kind_from_code(code: u8) -> ModelKind {
    match code {
        0 => ModelKind::Chat,
        1 => ModelKind::Embedding,
        2 => ModelKind::Image,
        3 => ModelKind::Speech,
        4 => ModelKind::Transcription,
        5 => ModelKind::Reranking,
        6 => ModelKind::Video,
        7 => ModelKind::Realtime,
        8 => ModelKind::Decision,
        _ => ModelKind::Other,
    }
}

fn status_code(status: ModelStatus) -> u8 {
    match status {
        ModelStatus::Active => 0,
        ModelStatus::Beta => 1,
        ModelStatus::Alpha => 2,
        ModelStatus::Deprecated => 3,
    }
}

fn status_from_code(code: u8) -> ModelStatus {
    match code {
        1 => ModelStatus::Beta,
        2 => ModelStatus::Alpha,
        3 => ModelStatus::Deprecated,
        _ => ModelStatus::Active,
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(raw)
}

/// First index whose entry is not less than the probe.
fn lower_bound(count: usize, mut compare: impl FnMut(usize) -> Ordering) -> usize {
    let (mut low, mut high) = (0, count);
    while low < high {
        let mid = (low + high) / 2;
        if compare(mid) == Ordering::Less {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

/// First index whose entry is greater than the probe.
fn upper_bound(count: usize, mut compare: impl FnMut(usize) -> Ordering) -> usize {
    let (mut low, mut high) = (0, count);
    while low < high {
        let mid = (low + high) / 2;
        if compare(mid) == Ordering::Greater {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let mut read = 0;
        while read < buf.len() {
            let n = file.read_at(&mut buf[read..], offset + read as u64)?;
            if n == 0 {
                return Err(short_read());
            }
            read += n;
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut read = 0;
        while read < buf.len() {
            let n = file.seek_read(&mut buf[read..], offset + read as u64)?;
            if n == 0 {
                return Err(short_read());
            }
            read += n;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

fn short_read() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "catalog index: short read")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn descriptor(provider: &str, id: &str, canonical: Option<&str>) -> ModelDescriptor {
        ModelDescriptor {
            key: format!("{provider}/{id}"),
            provider: provider.into(),
            id: id.into(),
            name: format!("{provider} {id}"),
            description: None,
            family: None,
            kind: ModelKind::Chat,
            context_window: 128_000,
            max_output: 8_192,
            input_modalities: BTreeSet::from(["text".to_string()]),
            output_modalities: BTreeSet::from(["text".to_string()]),
            attachment: false,
            reasoning: false,
            reasoning_options: Vec::new(),
            interleaved_field: None,
            tool_call: true,
            structured_output: None,
            temperature: true,
            status: ModelStatus::Active,
            open_weights: false,
            cost: None,
            canonical: canonical.map(ToString::to_string),
            use_cases: BTreeSet::new(),
            fingerprint: 0,
        }
    }

    fn snapshot(entries: Vec<ModelDescriptor>) -> CatalogSnapshot {
        let mut snapshot = CatalogSnapshot::empty();
        for entry in entries {
            snapshot.entries.insert(entry.key.clone(), Arc::new(entry));
        }
        snapshot.generation = 7;
        snapshot
            .provider_api
            .insert("openai".into(), "https://api.openai.com/v1".into());
        snapshot
            .provider_env
            .insert("openai".into(), vec!["OPENAI_API_KEY".into()]);
        snapshot.rebuild_indices();
        snapshot
    }

    fn fixture() -> (CatalogSnapshot, PathBuf) {
        let mut shared = descriptor("openai", "shared", None);
        shared.input_modalities = BTreeSet::from(["text".to_string(), "image".to_string()]);
        let snapshot = snapshot(vec![
            descriptor("openai", "gpt-x", Some("vendor/gpt-x")),
            shared,
            descriptor("other", "shared", None),
            descriptor("other", "solo", None),
        ]);
        let path =
            std::env::temp_dir().join(format!("agentscope-catalog-index-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, CatalogIndex::build(&snapshot).unwrap()).unwrap();
        (snapshot, path)
    }

    #[test]
    fn every_lookup_round_trips_through_the_file() {
        let (snapshot, path) = fixture();
        let index = CatalogIndex::open(&path).expect("index opens");
        assert_eq!(index.entry_count(), 4);
        assert_eq!(index.generation(), 7);
        assert_eq!(index.meta().provider_api, snapshot.provider_api);
        assert_eq!(index.meta().provider_env, snapshot.provider_env);
        assert!(index.meta().entries.is_empty());

        // Exact key: the descriptor comes back byte-for-byte equivalent.
        let exact = index.get_key("openai/gpt-x").expect("exact key");
        assert_eq!(
            serde_json::to_value(exact.as_ref()).unwrap(),
            serde_json::to_value(&snapshot.entries["openai/gpt-x"]).unwrap()
        );
        assert!(index.get("openai", "gpt-x").is_some());
        assert!(index.get("openai", "solo").is_none());
        assert!(index.get_key("missing/gpt-x").is_none());

        // Bare id spans providers, in catalog-key order.
        let bare: Vec<String> = index
            .bare_candidates("SHARED")
            .iter()
            .map(|descriptor| descriptor.key.clone())
            .collect();
        assert_eq!(bare, ["openai/shared", "other/shared"]);

        // Canonical ids are indexed lowercase.
        assert_eq!(index.canonical_recs("Vendor/GPT-X").len(), 1);
        assert!(index.canonical_recs("vendor/none").is_empty());

        // Provider table doubles as the listing order.
        assert!(index.has_provider("other"));
        assert!(!index.has_provider("nope"));
        let listing: Vec<String> = index
            .entries()
            .map(|entry| format!("{}/{}", entry.provider, entry.id))
            .collect();
        assert_eq!(
            listing,
            [
                "openai/gpt-x",
                "openai/shared",
                "other/shared",
                "other/solo"
            ]
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_duplicated_id_unions_modalities_and_strips_the_namespace() {
        let (_snapshot, path) = fixture();
        let index = CatalogIndex::open(&path).expect("index opens");
        // `shared` exists twice; one carries `image`, so the union has it.
        assert_eq!(
            index.modalities_by_model_id("gateway/shared"),
            Some(BTreeSet::from(["image".to_string(), "text".to_string()]))
        );
        assert_eq!(
            index.modalities_by_model_id("solo"),
            Some(BTreeSet::from(["text".to_string()]))
        );
        assert!(index.modalities_by_model_id("unknown-model").is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn truncated_or_foreign_files_are_a_cache_miss() {
        let (snapshot, path) = fixture();
        let bytes = std::fs::read(&path).unwrap();

        let truncated = path.with_extension("truncated");
        std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
        assert!(CatalogIndex::open(&truncated).is_none());

        let mut foreign = bytes.clone();
        foreign[..4].copy_from_slice(b"XXXX");
        let renamed = path.with_extension("foreign");
        std::fs::write(&renamed, &foreign).unwrap();
        assert!(CatalogIndex::open(&renamed).is_none());

        // A file claiming another schema version is not trusted either.
        let mut other_schema = bytes.clone();
        other_schema[12..16].copy_from_slice(&0u32.to_le_bytes());
        let bad_version = path.with_extension("version");
        std::fs::write(&bad_version, &other_schema).unwrap();
        assert!(CatalogIndex::open(&bad_version).is_none());

        // Sanity: the untouched file still opens.
        assert_eq!(CatalogIndex::open(&path).unwrap().entry_count(), 4);
        assert_eq!(snapshot.entries.len(), 4);

        for path in [path, truncated, renamed, bad_version] {
            std::fs::remove_file(path).ok();
        }
    }

    /// Bytes a process keeps after `open`: every section except the descriptor blobs.
    fn resident_table_bytes(bytes: &[u8]) -> usize {
        (0..SECTION_COUNT)
            .filter(|index| *index != SEC_BLOBS)
            .map(|index| u64_at(bytes, HEADER_LEN + index * SECTION_LEN + 16) as usize)
            .sum()
    }

    /// Offline diagnostic: builds the index from the real catalog file, checks every lookup
    /// against the in-memory snapshot, and reports what a reader would keep resident.
    #[test]
    #[ignore = "offline diagnostic: reads the real catalog file"]
    fn real_file_lookups_match_the_in_memory_snapshot() {
        let config = crate::model::catalog::CatalogConfig::from_env();
        let storage = crate::model::catalog::CatalogStorage::new(config.cache_dir.clone());
        let Some(snapshot) = storage.read_snapshot() else {
            eprintln!(
                "[index] no snapshot at {}",
                storage.snapshot_path().display()
            );
            return;
        };
        let bytes = CatalogIndex::build(&snapshot).unwrap();
        let path =
            std::env::temp_dir().join(format!("agentscope-catalog-real-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, &bytes).unwrap();
        let index = CatalogIndex::open(&path).expect("real index opens");

        println!(
            "[index] snapshot={} entries | file={} bytes ({:.2}MB) | resident={} bytes ({:.2}MB)",
            snapshot.entries.len(),
            bytes.len(),
            bytes.len() as f64 / (1024.0 * 1024.0),
            resident_table_bytes(&bytes),
            resident_table_bytes(&bytes) as f64 / (1024.0 * 1024.0),
        );
        assert_eq!(index.entry_count(), snapshot.entries.len());
        assert_eq!(index.generation(), snapshot.generation);

        let mut listing: Vec<(String, String)> = index
            .entries()
            .map(|entry| (entry.provider.to_string(), entry.id.to_string()))
            .collect();
        listing.sort();
        let mut expected: Vec<(String, String)> = snapshot
            .entries
            .values()
            .map(|descriptor| (descriptor.provider.clone(), descriptor.id.clone()))
            .collect();
        expected.sort();
        assert_eq!(listing, expected, "listing");

        let keys: Vec<String> = snapshot.entries.keys().cloned().collect();
        let step = (keys.len() / 500).max(1);
        let mut checked = 0usize;
        for key in keys.iter().step_by(step) {
            let descriptor = &snapshot.entries[key];
            let found = index
                .get(&descriptor.provider, &descriptor.id)
                .unwrap_or_else(|| panic!("exact lookup {key}"));
            assert_eq!(
                serde_json::to_value(found.as_ref()).unwrap(),
                serde_json::to_value(descriptor).unwrap(),
                "descriptor {key}"
            );
            let expected_bare: Vec<String> = snapshot
                .by_bare
                .get(&descriptor.id.to_ascii_lowercase())
                .map(|candidates| candidates.iter().map(|entry| entry.key.clone()).collect())
                .unwrap_or_default();
            let found_bare: Vec<String> = index
                .bare_candidates(&descriptor.id)
                .iter()
                .map(|entry| entry.key.clone())
                .collect();
            assert_eq!(found_bare, expected_bare, "bare candidates for {key}");
            assert_eq!(
                index.modalities_by_model_id(&descriptor.id),
                snapshot.modalities_by_model_id(&descriptor.id),
                "modalities for {key}"
            );
            checked += 1;
        }
        println!("[index] checked {checked} sampled ids");
        std::fs::remove_file(&path).ok();
    }
}
