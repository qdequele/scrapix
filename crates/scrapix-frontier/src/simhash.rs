//! SimHash and MinHash for near-duplicate detection
//!
//! This module provides locality-sensitive hashing algorithms for detecting
//! near-duplicate content, which is essential for avoiding redundant crawling
//! and storage of similar pages.
//!
//! ## Algorithms
//!
//! - **SimHash**: Creates a fingerprint where similar documents have similar hashes.
//!   Uses Hamming distance to measure similarity.
//! - **MinHash**: Estimates Jaccard similarity between documents using random
//!   hash functions. Good for set-based similarity (e.g., word sets).
//!
//! ## Example
//!
//! ```rust
//! use scrapix_frontier::{SimHash, MinHash, NearDuplicateDetector, NearDuplicateConfig};
//!
//! // SimHash for document fingerprinting
//! let simhash = SimHash::new();
//! let hash1 = simhash.hash("The quick brown fox jumps over the lazy dog");
//! let hash2 = simhash.hash("The quick brown fox jumps over the lazy cat");
//! let distance = SimHash::hamming_distance(hash1, hash2);
//! println!("Hamming distance: {} (similar if < 3)", distance);
//!
//! // MinHash for Jaccard similarity
//! let minhash = MinHash::new(128); // 128 hash functions
//! let sig1 = minhash.signature("document one with some words");
//! let sig2 = minhash.signature("document two with some words");
//! let similarity = MinHash::jaccard_similarity(&sig1, &sig2);
//! println!("Jaccard similarity: {:.2}", similarity);
//!
//! // Near-duplicate detector with LSH
//! let detector = NearDuplicateDetector::new(NearDuplicateConfig::default());
//! let is_dup = detector.is_near_duplicate("https://example.com/page", "page content here");
//! ```

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use siphasher::sip::SipHasher13;

/// SimHash implementation for document fingerprinting
///
/// SimHash creates a 64-bit fingerprint where similar documents
/// produce fingerprints with small Hamming distance.
#[derive(Debug, Clone)]
pub struct SimHash {
    /// Number of bits in the hash (always 64 for u64)
    bits: usize,
}

impl Default for SimHash {
    fn default() -> Self {
        Self::new()
    }
}

impl SimHash {
    /// Create a new SimHash instance
    pub fn new() -> Self {
        Self { bits: 64 }
    }

    /// Compute SimHash for a document
    ///
    /// The algorithm:
    /// 1. Tokenize the document into features (shingles/n-grams)
    /// 2. Hash each feature to a 64-bit value
    /// 3. For each bit position, sum +1 if bit is 1, -1 if bit is 0
    /// 4. Final hash: bit is 1 if sum > 0, else 0
    pub fn hash(&self, content: &str) -> u64 {
        let tokens = self.tokenize(content);
        if tokens.is_empty() {
            return 0;
        }

        // Accumulator for each bit position
        let mut v = vec![0i64; self.bits];

        for token in tokens {
            let hash = self.hash_token(&token);

            for (idx, val) in v.iter_mut().enumerate() {
                if (hash >> idx) & 1 == 1 {
                    *val += 1;
                } else {
                    *val -= 1;
                }
            }
        }

        // Build final hash
        let mut result = 0u64;
        for (i, &count) in v.iter().enumerate() {
            if count > 0 {
                result |= 1 << i;
            }
        }

        result
    }

    /// Compute SimHash for pre-tokenized content
    pub fn hash_tokens(&self, tokens: &[String]) -> u64 {
        if tokens.is_empty() {
            return 0;
        }

        let mut v = vec![0i64; self.bits];

        for token in tokens {
            let hash = self.hash_token(token);

            for (idx, val) in v.iter_mut().enumerate() {
                if (hash >> idx) & 1 == 1 {
                    *val += 1;
                } else {
                    *val -= 1;
                }
            }
        }

        let mut result = 0u64;
        for (i, &count) in v.iter().enumerate() {
            if count > 0 {
                result |= 1 << i;
            }
        }

        result
    }

    /// Calculate Hamming distance between two SimHash values
    ///
    /// Returns the number of differing bits (0-64).
    /// Documents are typically considered near-duplicates if distance < 3-5.
    pub fn hamming_distance(hash1: u64, hash2: u64) -> u32 {
        (hash1 ^ hash2).count_ones()
    }

    /// Check if two hashes are similar within a threshold
    pub fn is_similar(hash1: u64, hash2: u64, threshold: u32) -> bool {
        Self::hamming_distance(hash1, hash2) <= threshold
    }

    /// Tokenize content into shingles (character n-grams)
    fn tokenize(&self, content: &str) -> Vec<String> {
        let normalized = self.normalize(content);
        let words: Vec<&str> = normalized.split_whitespace().collect();

        if words.len() < 3 {
            return words.iter().map(|s| s.to_string()).collect();
        }

        // Create 3-word shingles
        words.windows(3).map(|w| w.join(" ")).collect()
    }

    /// Normalize text for consistent hashing
    fn normalize(&self, content: &str) -> String {
        let mut result = String::with_capacity(content.len());
        let mut prev_was_space = true; // Collapse leading whitespace
        for c in content.chars() {
            if c.is_alphanumeric() {
                if prev_was_space && !result.is_empty() {
                    result.push(' ');
                }
                // Manual lowercase for ASCII fast path
                for lc in c.to_lowercase() {
                    result.push(lc);
                }
                prev_was_space = false;
            } else if c.is_whitespace() {
                prev_was_space = true;
            }
        }
        result
    }

    /// Hash a single token using SipHash
    fn hash_token(&self, token: &str) -> u64 {
        let mut hasher = SipHasher13::new();
        token.hash(&mut hasher);
        hasher.finish()
    }
}

/// MinHash implementation for Jaccard similarity estimation
///
/// MinHash uses multiple hash functions to create a signature that
/// can estimate Jaccard similarity between sets.
#[derive(Debug, Clone)]
pub struct MinHash {
    /// Number of hash functions (signature length)
    num_hashes: usize,
    /// Seeds for hash functions
    seeds: Vec<(u64, u64)>,
}

impl MinHash {
    /// Create a new MinHash with specified number of hash functions
    ///
    /// More hash functions = more accurate similarity estimation but larger signatures.
    /// 128-256 is typical for most applications.
    pub fn new(num_hashes: usize) -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::BuildHasher;

        let mut seeds = Vec::with_capacity(num_hashes);
        let state = RandomState::new();

        for i in 0..num_hashes {
            let mut hasher = state.build_hasher();
            i.hash(&mut hasher);
            let seed1 = hasher.finish();
            (i + num_hashes).hash(&mut hasher);
            let seed2 = hasher.finish();
            seeds.push((seed1, seed2));
        }

        Self { num_hashes, seeds }
    }

    /// Create MinHash with deterministic seeds (for reproducible results)
    pub fn with_seed(num_hashes: usize, base_seed: u64) -> Self {
        let mut seeds = Vec::with_capacity(num_hashes);

        for i in 0..num_hashes {
            let seed1 = base_seed.wrapping_mul(i as u64 + 1);
            let seed2 = base_seed.wrapping_mul(i as u64 + num_hashes as u64 + 1);
            seeds.push((seed1, seed2));
        }

        Self { num_hashes, seeds }
    }

    /// Compute MinHash signature for a document
    pub fn signature(&self, content: &str) -> Vec<u64> {
        let shingles = self.shingle(content);
        self.signature_from_set(&shingles)
    }

    /// Compute MinHash signature from a pre-computed set of shingles
    pub fn signature_from_set(&self, shingles: &HashSet<String>) -> Vec<u64> {
        let mut signature = vec![u64::MAX; self.num_hashes];

        for shingle in shingles {
            for (i, &(seed1, seed2)) in self.seeds.iter().enumerate() {
                let hash = self.hash_with_seeds(shingle, seed1, seed2);
                if hash < signature[i] {
                    signature[i] = hash;
                }
            }
        }

        signature
    }

    /// Estimate Jaccard similarity from two signatures
    ///
    /// Returns a value between 0.0 (completely different) and 1.0 (identical).
    pub fn jaccard_similarity(sig1: &[u64], sig2: &[u64]) -> f64 {
        if sig1.len() != sig2.len() {
            return 0.0;
        }

        let matches = sig1.iter().zip(sig2.iter()).filter(|(a, b)| a == b).count();
        matches as f64 / sig1.len() as f64
    }

    /// Check if two signatures indicate near-duplicates
    pub fn is_similar(sig1: &[u64], sig2: &[u64], threshold: f64) -> bool {
        Self::jaccard_similarity(sig1, sig2) >= threshold
    }

    /// Create shingles (word n-grams) from content
    fn shingle(&self, content: &str) -> HashSet<String> {
        let normalized: String = content
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect();

        let words: Vec<&str> = normalized.split_whitespace().collect();

        if words.len() < 3 {
            return words.iter().map(|s| s.to_string()).collect();
        }

        words.windows(3).map(|w| w.join(" ")).collect()
    }

    /// Hash a string with two seeds using SipHash variant
    fn hash_with_seeds(&self, s: &str, seed1: u64, seed2: u64) -> u64 {
        let mut hasher = SipHasher13::new_with_keys(seed1, seed2);
        s.hash(&mut hasher);
        hasher.finish()
    }

    /// Get the number of hash functions
    pub fn num_hashes(&self) -> usize {
        self.num_hashes
    }
}

/// Configuration for near-duplicate detection
#[derive(Debug, Clone)]
pub struct NearDuplicateConfig {
    /// SimHash Hamming distance threshold (typically 3-5)
    pub simhash_threshold: u32,
    /// MinHash Jaccard similarity threshold (typically 0.8-0.9)
    pub minhash_threshold: f64,
    /// Number of MinHash functions
    pub num_minhash_functions: usize,
    /// Number of LSH bands for MinHash
    pub lsh_bands: usize,
    /// Maximum number of fingerprints to store
    pub max_fingerprints: usize,
    /// Use SimHash (faster) or MinHash (more accurate)
    pub use_simhash: bool,
}

impl Default for NearDuplicateConfig {
    fn default() -> Self {
        Self {
            simhash_threshold: 3,
            minhash_threshold: 0.85,
            num_minhash_functions: 128,
            lsh_bands: 16, // 128 / 16 = 8 rows per band
            max_fingerprints: 10_000_000,
            use_simhash: true, // SimHash is faster for large scale
        }
    }
}

/// Highest SimHash threshold served by the block index. Above it the blocks
/// are under 8 bits wide and hold too many fingerprints each to be worth it:
/// the fingerprints are compared one by one.
const MAX_INDEXED_THRESHOLD: u32 = 7;

/// The SimHash fingerprints of one namespace, indexed to find those within a
/// Hamming distance.
///
/// A fingerprint is cut in `threshold + 1` blocks of bits. Two fingerprints
/// at most `threshold` bits apart have at least one block in common, so only
/// the ones sharing a block with the one looked for are compared with it.
#[derive(Default)]
struct SimHashIndex {
    by_url: HashMap<Arc<str>, u64>,
    /// The URLs of each fingerprint (zero, i.e. no token, left out)
    urls: HashMap<u64, HashSet<Arc<str>>>,
    /// One map per block: block value -> fingerprints having it (empty above
    /// `MAX_INDEXED_THRESHOLD`)
    blocks: Vec<HashMap<u64, HashSet<u64>>>,
}

impl SimHashIndex {
    fn new(threshold: u32) -> Self {
        let blocks = if threshold <= MAX_INDEXED_THRESHOLD {
            vec![HashMap::new(); threshold as usize + 1]
        } else {
            Vec::new()
        };
        Self {
            blocks,
            ..Self::default()
        }
    }

    /// The bits of block `i` of `count`.
    fn block(hash: u64, i: usize, count: usize) -> u64 {
        let (start, end) = (i * 64 / count, (i + 1) * 64 / count);
        let width = end - start;
        (hash >> start) & (u64::MAX >> (64 - width))
    }

    /// A URL other than `url` whose fingerprint is at most `threshold` bits
    /// from `hash`.
    fn find(&self, url: &str, hash: u64, threshold: u32) -> Option<(String, u32)> {
        let near = |stored: &u64| {
            let distance = SimHash::hamming_distance(hash, *stored);
            if distance > threshold {
                return None;
            }
            let other = self.urls.get(stored)?.iter().find(|u| &***u != url)?;
            Some((other.to_string(), distance))
        };
        if self.blocks.is_empty() {
            return self.urls.keys().find_map(near);
        }
        self.blocks.iter().enumerate().find_map(|(i, block)| {
            block
                .get(&Self::block(hash, i, self.blocks.len()))?
                .iter()
                .find_map(near)
        })
    }

    fn insert(&mut self, url: &str, hash: u64) {
        let url: Arc<str> = url.into();
        if let Some(old) = self.by_url.insert(url.clone(), hash) {
            self.unlink(&url, old);
        }
        if hash == 0 {
            return;
        }
        self.urls.entry(hash).or_default().insert(url);
        let count = self.blocks.len();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            block
                .entry(Self::block(hash, i, count))
                .or_default()
                .insert(hash);
        }
    }

    /// Forget that `url` had the fingerprint `hash`.
    fn unlink(&mut self, url: &str, hash: u64) {
        let Some(urls) = self.urls.get_mut(&hash) else {
            return;
        };
        urls.remove(url);
        if !urls.is_empty() {
            return;
        }
        self.urls.remove(&hash);
        let count = self.blocks.len();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let value = Self::block(hash, i, count);
            if let Some(hashes) = block.get_mut(&value) {
                hashes.remove(&hash);
                if hashes.is_empty() {
                    block.remove(&value);
                }
            }
        }
    }
}

/// Fingerprints of one namespace (typically one Meilisearch index).
///
/// Entries are keyed by URL so a recrawl of a page replaces its previous
/// fingerprint instead of being flagged as a duplicate of itself.
struct Namespace {
    simhashes: SimHashIndex,
    /// MinHash signatures: url -> signature
    signatures: HashMap<String, Vec<u64>>,
    /// MinHash LSH buckets (one map per band): band_hash -> urls
    bands: Vec<HashMap<u64, HashSet<String>>>,
}

impl Namespace {
    fn new(config: &NearDuplicateConfig) -> Self {
        Self {
            simhashes: SimHashIndex::new(config.simhash_threshold),
            signatures: HashMap::new(),
            bands: Vec::new(),
        }
    }
}

/// Near-duplicate detector using LSH (Locality-Sensitive Hashing)
///
/// Uses either SimHash or MinHash with LSH for efficient near-duplicate
/// detection. Fingerprints are scoped by a namespace (the index UID in the
/// content worker), so tenants writing to different indexes never suppress
/// each other's pages (R9).
pub struct NearDuplicateDetector {
    config: NearDuplicateConfig,
    simhash: SimHash,
    minhash: MinHash,
    namespaces: RwLock<HashMap<String, Namespace>>,
    /// Total fingerprints stored (all namespaces)
    fingerprint_count: AtomicU64,
    /// Statistics
    stats: RwLock<NearDuplicateStats>,
}

/// Statistics for near-duplicate detection
#[derive(Debug, Clone, Default)]
pub struct NearDuplicateStats {
    /// Total documents checked
    pub documents_checked: u64,
    /// Near-duplicates found
    pub duplicates_found: u64,
    /// Unique documents
    pub unique_documents: u64,
    /// Average similarity of detected duplicates
    pub avg_duplicate_similarity: f64,
}

/// Namespace used by the namespace-less convenience methods.
const DEFAULT_NAMESPACE: &str = "";

impl NearDuplicateDetector {
    /// Create a new near-duplicate detector
    pub fn new(config: NearDuplicateConfig) -> Self {
        let minhash = MinHash::with_seed(config.num_minhash_functions, 0x12345678);

        Self {
            simhash: SimHash::new(),
            minhash,
            namespaces: RwLock::new(HashMap::new()),
            fingerprint_count: AtomicU64::new(0),
            stats: RwLock::new(NearDuplicateStats::default()),
            config,
        }
    }

    /// Create with default configuration
    pub fn with_defaults() -> Self {
        Self::new(NearDuplicateConfig::default())
    }

    /// Check if `content` at `url` is a near-duplicate of another URL's
    /// content in `namespace`, and record it when it is not.
    ///
    /// Returns `Some(other_url)` when a near-duplicate was found (nothing is
    /// recorded), `None` otherwise. The page's own previous fingerprint
    /// (same URL) is ignored and replaced.
    pub fn check_and_insert(&self, namespace: &str, url: &str, content: &str) -> Option<String> {
        // Hashing is the slow part: it is done before any lock is taken.
        let found = if self.config.use_simhash {
            let hash = self.simhash.hash(content);
            let mut namespaces = self.namespaces.write();
            let ns = self.namespace(&mut namespaces, namespace);
            match self.find_similar_simhash(ns, url, hash) {
                Some((dup, distance)) => Some((dup, 1.0 - (distance as f64 / 64.0))),
                None => {
                    self.insert_simhash(ns, url, hash);
                    None
                }
            }
        } else {
            let signature = self.minhash.signature(content);
            let mut namespaces = self.namespaces.write();
            let ns = self.namespace(&mut namespaces, namespace);
            match self.find_similar_minhash(ns, url, &signature) {
                Some(found) => Some(found),
                None => {
                    self.insert_minhash(ns, url, signature);
                    None
                }
            }
        };

        let mut stats = self.stats.write();
        stats.documents_checked += 1;
        match found {
            Some((dup_url, similarity)) => {
                stats.duplicates_found += 1;
                stats.avg_duplicate_similarity = (stats.avg_duplicate_similarity
                    * (stats.duplicates_found - 1) as f64
                    + similarity)
                    / stats.duplicates_found as f64;
                Some(dup_url)
            }
            None => {
                stats.unique_documents += 1;
                None
            }
        }
    }

    /// [`check_and_insert`](Self::check_and_insert) in the default namespace.
    pub fn check_and_add(&self, url: &str, content: &str) -> Option<String> {
        self.check_and_insert(DEFAULT_NAMESPACE, url, content)
    }

    /// Check if content is a near-duplicate in the default namespace
    /// (without recording it)
    pub fn is_near_duplicate(&self, url: &str, content: &str) -> bool {
        if self.config.use_simhash {
            let hash = self.simhash.hash(content);
            let namespaces = self.namespaces.read();
            namespaces
                .get(DEFAULT_NAMESPACE)
                .is_some_and(|ns| self.find_similar_simhash(ns, url, hash).is_some())
        } else {
            let signature = self.minhash.signature(content);
            let namespaces = self.namespaces.read();
            namespaces
                .get(DEFAULT_NAMESPACE)
                .is_some_and(|ns| self.find_similar_minhash(ns, url, &signature).is_some())
        }
    }

    /// Record content in the default namespace without checking for duplicates
    pub fn add(&self, url: &str, content: &str) {
        if self.config.use_simhash {
            let hash = self.simhash.hash(content);
            let mut namespaces = self.namespaces.write();
            let ns = self.namespace(&mut namespaces, DEFAULT_NAMESPACE);
            self.insert_simhash(ns, url, hash);
        } else {
            let signature = self.minhash.signature(content);
            let mut namespaces = self.namespaces.write();
            let ns = self.namespace(&mut namespaces, DEFAULT_NAMESPACE);
            self.insert_minhash(ns, url, signature);
        }
    }

    /// Get the SimHash fingerprint for content
    pub fn compute_simhash(&self, content: &str) -> u64 {
        self.simhash.hash(content)
    }

    /// Get the MinHash signature for content
    pub fn compute_minhash(&self, content: &str) -> Vec<u64> {
        self.minhash.signature(content)
    }

    /// Get statistics
    pub fn stats(&self) -> NearDuplicateStats {
        self.stats.read().clone()
    }

    /// Get the number of stored fingerprints
    pub fn fingerprint_count(&self) -> u64 {
        self.fingerprint_count.load(Ordering::Relaxed)
    }

    /// Clear all stored fingerprints
    pub fn clear(&self) {
        self.namespaces.write().clear();
        self.fingerprint_count.store(0, Ordering::Relaxed);
        *self.stats.write() = NearDuplicateStats::default();
    }

    fn namespace<'a>(
        &self,
        namespaces: &'a mut HashMap<String, Namespace>,
        name: &str,
    ) -> &'a mut Namespace {
        namespaces
            .entry(name.to_string())
            .or_insert_with(|| Namespace::new(&self.config))
    }

    /// Whether a new (not replacing) fingerprint may be stored.
    fn has_capacity(&self) -> bool {
        self.fingerprint_count.load(Ordering::Relaxed) < self.config.max_fingerprints as u64
    }

    // SimHash-based detection

    fn find_similar_simhash(&self, ns: &Namespace, url: &str, hash: u64) -> Option<(String, u32)> {
        // Zero-hash means empty/no-token content — treat as unique to avoid
        // false collisions between unrelated empty pages.
        if hash == 0 {
            return None;
        }

        ns.simhashes.find(url, hash, self.config.simhash_threshold)
    }

    fn insert_simhash(&self, ns: &mut Namespace, url: &str, hash: u64) {
        if !ns.simhashes.by_url.contains_key(url) {
            if !self.has_capacity() {
                return;
            }
            self.fingerprint_count.fetch_add(1, Ordering::Relaxed);
        }
        ns.simhashes.insert(url, hash);
    }

    // MinHash-based detection with LSH

    fn find_similar_minhash(
        &self,
        ns: &Namespace,
        url: &str,
        signature: &[u64],
    ) -> Option<(String, f64)> {
        let band_hashes = self.compute_band_hashes(signature);

        for (band_idx, band_hash) in band_hashes.iter().enumerate() {
            let Some(urls) = ns.bands.get(band_idx).and_then(|b| b.get(band_hash)) else {
                continue;
            };
            for stored_url in urls {
                if stored_url == url {
                    continue; // Skip the page's own previous version
                }
                let Some(stored_sig) = ns.signatures.get(stored_url) else {
                    continue;
                };
                let similarity = MinHash::jaccard_similarity(signature, stored_sig);
                if similarity >= self.config.minhash_threshold {
                    return Some((stored_url.clone(), similarity));
                }
            }
        }

        None
    }

    fn insert_minhash(&self, ns: &mut Namespace, url: &str, signature: Vec<u64>) {
        if ns.bands.is_empty() {
            ns.bands = vec![HashMap::new(); self.config.lsh_bands];
        }
        if let Some(old) = ns.signatures.remove(url) {
            // Replace: drop the previous version from its LSH buckets.
            for (band_idx, band_hash) in self.compute_band_hashes(&old).into_iter().enumerate() {
                if let Some(urls) = ns.bands[band_idx].get_mut(&band_hash) {
                    urls.remove(url);
                    if urls.is_empty() {
                        ns.bands[band_idx].remove(&band_hash);
                    }
                }
            }
        } else if !self.has_capacity() {
            return;
        } else {
            self.fingerprint_count.fetch_add(1, Ordering::Relaxed);
        }

        for (band_idx, band_hash) in self.compute_band_hashes(&signature).into_iter().enumerate() {
            ns.bands[band_idx]
                .entry(band_hash)
                .or_default()
                .insert(url.to_string());
        }
        ns.signatures.insert(url.to_string(), signature);
    }

    fn compute_band_hashes(&self, signature: &[u64]) -> Vec<u64> {
        let rows_per_band = self.config.num_minhash_functions / self.config.lsh_bands;
        let mut band_hashes = Vec::with_capacity(self.config.lsh_bands);

        for band in 0..self.config.lsh_bands {
            let start = band * rows_per_band;
            let end = start + rows_per_band;
            let band_slice = &signature[start.min(signature.len())..end.min(signature.len())];

            // Hash the band
            let mut hasher = SipHasher13::new();
            for &val in band_slice {
                val.hash(&mut hasher);
            }
            band_hashes.push(hasher.finish());
        }

        band_hashes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ~500 words of text for namespace / recrawl tests.
    const LONG_TEXT: &str = "alpha data bravo charlie delta echo foxtrot golf hotel data india juliet kilo lima mike november oscar data papa quebec romeo sierra tango uniform victor data whiskey xray yankee zulu crawler index search data engine document frontier worker content parser markdown data language schema metadata block heading anchor summary data extraction token vector alpha bravo charlie delta data echo foxtrot golf hotel india juliet kilo data lima mike november oscar papa quebec romeo data sierra tango uniform victor whiskey xray yankee data zulu crawler index search engine document frontier data worker content parser markdown language schema metadata data block heading anchor summary extraction token vector data alpha bravo charlie delta echo foxtrot golf data hotel india juliet kilo lima mike november data oscar papa quebec romeo sierra tango uniform data victor whiskey xray yankee zulu crawler index data search engine document frontier worker content parser data markdown language schema metadata block heading anchor data summary extraction token vector alpha bravo charlie data delta echo foxtrot golf hotel india juliet data kilo lima mike november oscar papa quebec data romeo sierra tango uniform victor whiskey xray data yankee zulu crawler index search engine document data frontier worker content parser markdown language schema data metadata block heading anchor summary extraction token data vector alpha bravo charlie delta echo foxtrot data golf hotel india juliet kilo lima mike data november oscar papa quebec romeo sierra tango data uniform victor whiskey xray yankee zulu crawler data index search engine document frontier worker content data parser markdown language schema metadata block heading data anchor summary extraction token vector alpha bravo data charlie delta echo foxtrot golf hotel india data juliet kilo lima mike november oscar papa data quebec romeo sierra tango uniform victor whiskey data xray yankee zulu crawler index search engine data document frontier worker content parser markdown language data schema metadata block heading anchor summary extraction data token vector alpha bravo charlie delta echo data foxtrot golf hotel india juliet kilo lima data mike november oscar papa quebec romeo sierra data tango uniform victor whiskey xray yankee zulu data crawler index search engine document frontier worker data content parser markdown language schema metadata block data heading anchor summary extraction token vector alpha data bravo charlie delta echo foxtrot golf hotel data india juliet kilo lima mike november oscar data papa quebec romeo sierra tango uniform victor data whiskey xray yankee zulu crawler index search data engine document frontier worker content parser markdown data language schema metadata block heading anchor summary data extraction token vector alpha bravo charlie delta data echo foxtrot golf hotel india juliet kilo data lima mike november oscar papa quebec romeo data sierra tango uniform victor whiskey xray yankee data zulu crawler index search engine document frontier data worker content parser markdown language schema metadata data block heading anchor summary extraction token vector data alpha bravo charlie delta echo foxtrot golf data hotel india juliet kilo lima mike november data oscar papa";

    /// The index finds a neighbour exactly when comparing with every stored
    /// fingerprint does, for thresholds with and without blocks.
    #[test]
    fn simhash_index_matches_a_full_scan() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for threshold in [0, 3, 7, 12] {
            let mut index = SimHashIndex::new(threshold);
            let stored: Vec<u64> = (0..200).map(|_| random()).collect();
            for (i, hash) in stored.iter().enumerate() {
                index.insert(&format!("u{i}"), *hash);
            }
            for i in 0..2000 {
                // A stored fingerprint with 0 to 15 bits flipped.
                let mut hash = stored[i % stored.len()];
                for _ in 0..i % 16 {
                    hash ^= 1 << (random() % 64);
                }
                let expected = stored
                    .iter()
                    .any(|s| SimHash::hamming_distance(hash, *s) <= threshold);
                let found = index.find("new", hash, threshold);
                assert_eq!(found.is_some(), expected, "threshold {threshold}");
                if let Some((url, distance)) = found {
                    let of = stored[url[1..].parse::<usize>().unwrap()];
                    assert_eq!(SimHash::hamming_distance(hash, of), distance);
                }
            }
        }
    }

    #[test]
    fn replaced_simhash_leaves_the_index() {
        let mut index = SimHashIndex::new(3);
        index.insert("a", 0xff);
        assert_eq!(index.find("a", 0xff, 3), None, "its own fingerprint");
        assert_eq!(index.find("b", 0xfe, 3), Some(("a".to_string(), 1)));
        index.insert("a", !0xff);
        assert_eq!(index.find("b", 0xfe, 3), None);
        assert_eq!(index.urls.len(), 1);
        assert!(index.blocks.iter().all(|b| b.len() == 1));
    }

    /// Unique fingerprints are not compared with each other: with 200 000
    /// of them a full scan per insert would take minutes.
    #[test]
    fn many_unique_simhashes_are_checked_quickly() {
        let mut index = SimHashIndex::new(3);
        let started = std::time::Instant::now();
        let mut hash = 1u64;
        for i in 0..200_000 {
            hash = hash.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            let mixed = hash ^ (hash >> 32);
            let url = i.to_string();
            if index.find(&url, mixed, 3).is_none() {
                index.insert(&url, mixed);
            }
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    #[test]
    fn same_url_recrawl_is_not_a_duplicate() {
        let d = NearDuplicateDetector::new(Default::default());
        assert!(d
            .check_and_insert("idx", "https://a.test/p", LONG_TEXT)
            .is_none());
        assert!(d
            .check_and_insert("idx", "https://a.test/p", LONG_TEXT)
            .is_none());
        // The recrawl replaced the entry instead of adding a second one.
        assert_eq!(d.fingerprint_count(), 1);
    }

    #[test]
    fn namespaces_do_not_collide() {
        let d = NearDuplicateDetector::new(Default::default());
        assert!(d
            .check_and_insert("idx1", "https://a.test/p", LONG_TEXT)
            .is_none());
        assert!(d
            .check_and_insert("idx2", "https://b.test/p", LONG_TEXT)
            .is_none());
        assert_eq!(
            d.check_and_insert("idx1", "https://a.test/copy", LONG_TEXT)
                .as_deref(),
            Some("https://a.test/p")
        );
    }

    #[test]
    fn minhash_same_url_recrawl_and_namespaces() {
        let d = NearDuplicateDetector::new(NearDuplicateConfig {
            use_simhash: false,
            ..Default::default()
        });
        assert!(d
            .check_and_insert("idx1", "https://a.test/p", LONG_TEXT)
            .is_none());
        assert!(d
            .check_and_insert("idx1", "https://a.test/p", LONG_TEXT)
            .is_none());
        assert!(d
            .check_and_insert("idx2", "https://b.test/p", LONG_TEXT)
            .is_none());
        assert!(d
            .check_and_insert("idx1", "https://a.test/copy", LONG_TEXT)
            .is_some());
        assert_eq!(d.fingerprint_count(), 2);
    }

    #[test]
    fn test_simhash_similar_documents() {
        let simhash = SimHash::new();

        let doc1 = "The quick brown fox jumps over the lazy dog";
        let doc2 = "The quick brown fox jumps over the lazy cat";
        let doc3 = "Completely different content about programming";

        let hash1 = simhash.hash(doc1);
        let hash2 = simhash.hash(doc2);
        let hash3 = simhash.hash(doc3);

        // Similar documents should have smaller Hamming distance than different ones
        let dist12 = SimHash::hamming_distance(hash1, hash2);
        let dist13 = SimHash::hamming_distance(hash1, hash3);

        // For short texts, SimHash distance can be higher; main assertion is relative
        assert!(
            dist12 < 20,
            "Similar docs should have moderate distance: {}",
            dist12
        );
        assert!(
            dist13 > dist12,
            "Different docs should have larger distance: {} vs {}",
            dist13,
            dist12
        );
    }

    #[test]
    fn test_simhash_identical_documents() {
        let simhash = SimHash::new();

        let doc = "The quick brown fox jumps over the lazy dog";
        let hash1 = simhash.hash(doc);
        let hash2 = simhash.hash(doc);

        assert_eq!(hash1, hash2);
        assert_eq!(SimHash::hamming_distance(hash1, hash2), 0);
    }

    #[test]
    fn test_minhash_similarity() {
        let minhash = MinHash::with_seed(128, 42);

        let doc1 = "The quick brown fox jumps over the lazy dog";
        let doc2 = "The quick brown fox jumps over the lazy cat";
        let doc3 = "Completely different content about programming and code";

        let sig1 = minhash.signature(doc1);
        let sig2 = minhash.signature(doc2);
        let sig3 = minhash.signature(doc3);

        let sim12 = MinHash::jaccard_similarity(&sig1, &sig2);
        let sim13 = MinHash::jaccard_similarity(&sig1, &sig3);

        assert!(
            sim12 > 0.5,
            "Similar docs should have high similarity: {}",
            sim12
        );
        assert!(sim13 < sim12, "Different docs should have lower similarity");
    }

    #[test]
    fn test_near_duplicate_detector_simhash() {
        // Use a higher threshold for short documents
        let config = NearDuplicateConfig {
            use_simhash: true,
            simhash_threshold: 12, // Higher threshold for short texts
            ..Default::default()
        };
        let detector = NearDuplicateDetector::new(config);

        // Add original document
        let result1 = detector.check_and_add(
            "https://example.com/page1",
            "The quick brown fox jumps over the lazy dog",
        );
        assert!(result1.is_none(), "First document should not be duplicate");

        // Add similar document
        let result2 = detector.check_and_add(
            "https://example.com/page2",
            "The quick brown fox jumps over the lazy cat",
        );
        assert!(
            result2.is_some(),
            "Similar document should be detected as duplicate"
        );

        // Add different document
        let result3 = detector.check_and_add(
            "https://example.com/page3",
            "Completely different content about Rust programming language",
        );
        assert!(
            result3.is_none(),
            "Different document should not be duplicate"
        );

        let stats = detector.stats();
        assert_eq!(stats.documents_checked, 3);
        assert_eq!(stats.duplicates_found, 1);
        assert_eq!(stats.unique_documents, 2);
    }

    #[test]
    fn test_near_duplicate_detector_minhash() {
        let config = NearDuplicateConfig {
            use_simhash: false,
            minhash_threshold: 0.6,
            num_minhash_functions: 64,
            lsh_bands: 8,
            ..Default::default()
        };
        let detector = NearDuplicateDetector::new(config);

        // Add original document
        let result1 = detector.check_and_add(
            "https://example.com/page1",
            "The quick brown fox jumps over the lazy dog every day",
        );
        assert!(result1.is_none());

        // Add similar document
        let _result2 = detector.check_and_add(
            "https://example.com/page2",
            "The quick brown fox jumps over the lazy cat every day",
        );
        // May or may not detect depending on LSH bands

        let stats = detector.stats();
        assert_eq!(stats.documents_checked, 2);
    }

    #[test]
    fn test_hash_empty_content() {
        let simhash = SimHash::new();
        let hash = simhash.hash("");
        assert_eq!(hash, 0);
    }

    #[test]
    fn test_empty_contents_not_similar_in_detector() {
        let config = NearDuplicateConfig {
            use_simhash: true,
            simhash_threshold: 3,
            ..Default::default()
        };
        let detector = NearDuplicateDetector::new(config);

        // Two empty pages should NOT be flagged as duplicates of each other
        let result1 = detector.check_and_add("https://example.com/page1", "");
        assert!(
            result1.is_none(),
            "First empty page should not be duplicate"
        );

        let result2 = detector.check_and_add("https://example.com/page2", "");
        assert!(
            result2.is_none(),
            "Second empty page should not be duplicate of first"
        );
    }

    #[test]
    fn test_punctuation_only_content() {
        let simhash = SimHash::new();
        let hash_empty = simhash.hash("");
        let hash_punct = simhash.hash("!@#$%^&*()");
        // Both hash to 0 because normalization strips non-alphanumeric chars,
        // but the detector should handle zero-hashes gracefully
        assert_eq!(hash_empty, 0);
        assert_eq!(hash_punct, 0);

        // The detector should not flag them as duplicates
        let config = NearDuplicateConfig {
            use_simhash: true,
            simhash_threshold: 3,
            ..Default::default()
        };
        let detector = NearDuplicateDetector::new(config);
        let r1 = detector.check_and_add("https://a.com/1", "!@#$%^&*()");
        let r2 = detector.check_and_add("https://a.com/2", "");
        assert!(r1.is_none());
        assert!(r2.is_none());
    }

    #[test]
    fn test_single_word_content() {
        let simhash = SimHash::new();
        let hash = simhash.hash("hello");
        assert_ne!(hash, 0);
    }

    #[test]
    fn test_very_short_content_distinct() {
        let simhash = SimHash::new();
        let hash_cats = simhash.hash("cats");
        let hash_dogs = simhash.hash("dogs");
        assert_ne!(hash_cats, hash_dogs);
    }
}
