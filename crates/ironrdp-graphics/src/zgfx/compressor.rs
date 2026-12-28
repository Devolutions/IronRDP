//! ZGFX (RDP8) LZ77 compression.
//!
//! Implements the compression side of the ZGFX codec defined in
//! [\[MS-RDPEGFX\] 2.2.1.1.1]. Uses a hash table mapping 3-byte prefixes to
//! history positions for O(1) match candidate lookup against the 2.5 MB
//! sliding window.
//!
//! [\[MS-RDPEGFX\] 2.2.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/

use core::hash::{BuildHasher, Hasher};
use std::collections::HashMap;
use std::collections::hash_map::{Entry, RandomState};
use std::io::Write as _;
use std::sync::LazyLock;

use super::{FixedCircularBuffer, HISTORY_SIZE, TOKEN_TABLE, TokenType, ZgfxError};

const MIN_MATCH_LENGTH: usize = 3;
const MAX_MATCH_LENGTH: usize = 65535;
/// Maximum back-reference distance (last token in MS-RDPEGFX table)
const MAX_MATCH_DISTANCE: usize = 2_097_152;

/// Cap stored positions per prefix, which bounds both the memory and the candidates of a lookup.
const MAX_POSITIONS_PER_PREFIX: usize = 16;

/// Trigger hash table compaction when entry count exceeds this
const MAX_HASH_TABLE_ENTRIES: usize = 50_000;

/// Compaction evicts down to this low watermark, so it runs at most once per
/// `MAX_HASH_TABLE_ENTRIES - COMPACT_TARGET_ENTRIES` inserted prefixes
const COMPACT_TARGET_ENTRIES: usize = MAX_HASH_TABLE_ENTRIES / 2;

/// ZGFX compressor maintaining a 2.5 MB history buffer and prefix hash table.
pub struct Compressor {
    history: History,
    /// 3-byte prefix → absolute stream positions, for O(1) match candidate lookup.
    /// Positions are never rebased; candidates that have fallen out of reach are
    /// skipped at lookup time.
    match_table: HashMap<u32, Positions, PrefixHashKey>,
}

impl Compressor {
    pub fn new() -> Self {
        Self {
            history: History::new(),
            match_table: HashMap::default(),
        }
    }

    /// Compress `input` into raw ZGFX segment data (without segment headers).
    pub fn compress(&mut self, input: &[u8]) -> Result<Vec<u8>, ZgfxError> {
        let mut bit_writer = BitWriter::new();
        let mut pos = 0;

        while pos < input.len() {
            let best_match = self.find_best_match(input, pos);

            if let Some(m) = best_match {
                if m.length >= MIN_MATCH_LENGTH {
                    Self::encode_match(&mut bit_writer, m.distance, m.length);
                    self.add_to_history(&input[pos..pos + m.length]);
                    pos += m.length;
                    continue;
                }
            }

            let byte = input[pos];
            Self::encode_literal(&mut bit_writer, byte);
            self.add_to_history(&[byte]);
            pos += 1;
        }

        Ok(bit_writer.finish())
    }

    /// Record `bytes` in the history without searching them for matches, for
    /// data the caller sends in an uncompressed segment instead of passing it
    /// to [`Compressor::compress`].
    ///
    /// MS-RDPEGFX 3.1.9.1.2 requires every output byte, including the bytes of
    /// segments sent uncompressed, to be recorded in the history; the receiver
    /// does so, and skipping them here would make later back-references point
    /// at the wrong bytes. The bytes are not bulk indexed, so the search that
    /// compression would spend on already entropy coded data is skipped. The
    /// last two recorded bytes can still start a match, because the next
    /// append indexes the positions that straddle the boundary.
    pub(crate) fn record_uncompressed(&mut self, bytes: &[u8]) {
        self.history.push(bytes);
    }

    /// Extend the sliding window; the ring overwrites the oldest bytes once full.
    fn add_to_history(&mut self, bytes: &[u8]) {
        let base_pos = self.history.total();
        self.history.push(bytes);

        // For large chunks (match replays), sample every 4th position to keep
        // the hash table manageable without sacrificing much compression ratio
        let step_size = if bytes.len() > 256 { 4 } else { 1 };

        for i in (0..bytes.len().saturating_sub(MIN_MATCH_LENGTH - 1)).step_by(step_size) {
            self.record_position([bytes[i], bytes[i + 1], bytes[i + 2]], base_pos + as_u64(i));
        }

        if self.match_table.len() > MAX_HASH_TABLE_ENTRIES {
            self.compact_hash_table();
        }

        // Index positions spanning the old/new data boundary so matches
        // that straddle the append point can be found
        for offset in [2u64, 1] {
            let Some(pos) = base_pos.checked_sub(offset) else {
                continue;
            };
            let Some(prefix) = self.history.prefix_at(pos) else {
                continue;
            };
            self.record_position(prefix, pos);
        }
    }

    /// Remember that `prefix` occurs at the absolute stream position `pos`, dropping the
    /// prefix's oldest position when it already has `MAX_POSITIONS_PER_PREFIX`.
    ///
    /// INVARIANT: no position is recorded twice. A position is recorded when its third byte
    /// arrives: the main loop covers the positions whose three bytes are all in the new chunk,
    /// and the boundary loop the two positions that straddle the append point, so no position
    /// is in both. Bytes added with `record_uncompressed` are not indexed, apart from the
    /// positions that straddle their end, which the next append indexes.
    fn record_position(&mut self, prefix: [u8; 3], pos: u64) {
        match self.match_table.entry(prefix_key(prefix)) {
            Entry::Occupied(mut positions) => {
                debug_assert!(positions.get().newest != pos);
                positions.get_mut().push(pos);
            }
            Entry::Vacant(entry) => {
                entry.insert(Positions::new(pos));
            }
        }
    }

    /// Evict whole prefixes down to `COMPACT_TARGET_ENTRIES`, keeping the most
    /// recently seen ones.
    ///
    /// INVARIANT: the table holds at most `MAX_HASH_TABLE_ENTRIES` prefixes on
    /// return. Incompressible input yields a near-unique prefix per byte, so
    /// trimming position lists alone never lowers the prefix count; without
    /// evicting whole prefixes the table would stay above the threshold and the
    /// caller would re-run compaction on every literal byte at O(table) cost.
    /// Evicting to a lower watermark amortizes that cost to O(1) per byte.
    fn compact_hash_table(&mut self) {
        if self.match_table.len() <= COMPACT_TARGET_ENTRIES {
            return;
        }

        // Keep the most-recently-seen prefixes; older ones point further back
        // than a fresh match can reach, and distance is capped at
        // MAX_MATCH_DISTANCE regardless. Each history position belongs to a
        // single prefix, so these newest positions are distinct and the cutoff
        // retains exactly COMPACT_TARGET_ENTRIES entries.
        let mut newest: Vec<u64> = self.match_table.values().map(|positions| positions.newest).collect();
        let cutoff_index = newest.len() - COMPACT_TARGET_ENTRIES;
        let cutoff = *newest.select_nth_unstable(cutoff_index).1;
        self.match_table.retain(|_, positions| cutoff <= positions.newest);
    }

    /// Search hash table for the longest match at `input[pos..]`.
    fn find_best_match(&self, input: &[u8], pos: usize) -> Option<Match> {
        let remaining = input.len() - pos;
        if remaining < MIN_MATCH_LENGTH {
            return None;
        }

        let prefix = prefix_key([input[pos], input[pos + 1], input[pos + 2]]);
        let candidates = self.match_table.get(&prefix)?;

        let max_match_len = remaining.min(MAX_MATCH_LENGTH);
        let mut best_match: Option<Match> = None;
        let search_limit = as_u64(self.history.len().min(MAX_MATCH_DISTANCE));
        let total = self.history.total();

        // Most recent candidates first — better locality, often longer matches
        for hist_pos in candidates.newest_first() {
            // Positions are absolute, so one older than the reachable window is skipped.
            let Some(distance) = total.checked_sub(hist_pos).filter(|d| *d <= search_limit) else {
                continue;
            };
            let distance = usize::try_from(distance).expect("distance is at most MAX_MATCH_DISTANCE");

            // INVARIANT: the match is no longer than `distance`, so it reads only bytes already in the history.
            let limit = max_match_len.min(distance);
            let match_len = self.history.common_prefix(distance, &input[pos..pos + limit]);

            if best_match.as_ref().is_none_or(|b| match_len > b.length) {
                best_match = Some(Match {
                    distance,
                    length: match_len,
                });
            }

            // Good enough — diminishing returns from longer searches
            if match_len >= 32 {
                break;
            }
        }

        best_match
    }

    fn encode_literal(writer: &mut BitWriter, byte: u8) {
        let code = CODES.literals[usize::from(byte)];
        writer.write_bits(code.bits, code.len);
    }

    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "the distance is at most MAX_MATCH_DISTANCE, which fits u32"
    )]
    fn encode_match(writer: &mut BitWriter, distance: usize, length: usize) {
        let distance = distance as u32;
        let token = CODES
            .matches
            .iter()
            .find(|token| distance <= token.last_distance)
            .expect("the last token reaches beyond MAX_MATCH_DISTANCE");

        writer.write_bits(token.code.bits, token.code.len);
        writer.write_bits(distance - token.first_distance, token.distance_bits);

        Self::encode_match_length(writer, length);
    }

    /// Encode match length using the variable-length scheme from the spec.
    ///
    /// Length 3 is a special case (single zero bit). All other lengths use
    /// unary-coded token size: `token_size` one-bits, a zero bit, then
    /// `token_size + 1` value bits, where `length = 2^(token_size+1) + value`.
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "length bounded by MAX_MATCH_LENGTH (u16), ilog2 result fits u32/usize"
    )]
    fn encode_match_length(writer: &mut BitWriter, length: usize) {
        if length == 3 {
            writer.write_bits(0, 1);
        } else {
            let token_size = length.ilog2() - 1;
            let value = length - (1 << (token_size + 1));

            // The code is `token_size` one-bits followed by a zero bit.
            writer.write_bits((1 << (token_size + 1)) - 2, token_size + 1);
            writer.write_bits(value as u32, token_size + 1);
        }
    }
}

impl Default for Compressor {
    fn default() -> Self {
        Self::new()
    }
}

/// Three consecutive bytes of the stream as the key under which their positions are found again.
fn prefix_key([a, b, c]: [u8; 3]) -> u32 {
    u32::from_le_bytes([a, b, c, 0])
}

/// The secret multiplier that a compressor hashes its prefixes with.
///
/// The compressed data decides which prefixes the table holds.
/// Whoever controls what's on the screen, such as the author of a web page, can choose that data.
/// With a multiplier that's known beforehand, it could be made to put all the prefixes in the same few places, and each
/// lookup would then search through many of them.
struct PrefixHashKey(u64);

impl Default for PrefixHashKey {
    fn default() -> Self {
        Self(RandomState::new().hash_one(0) | 1)
    }
}

impl BuildHasher for PrefixHashKey {
    type Hasher = PrefixHasher;

    fn build_hasher(&self) -> PrefixHasher {
        PrefixHasher { key: self.0, hash: 0 }
    }
}

/// Spreads the 24 bits of a prefix over the word with one multiplication.
///
/// The table takes both the lowest and the highest bits of the hash, so the high half is folded into the low one.
struct PrefixHasher {
    key: u64,
    hash: u64,
}

impl Hasher for PrefixHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u32(u32::from(*byte));
        }
    }

    fn write_u32(&mut self, i: u32) {
        let product = (self.hash ^ u64::from(i)).wrapping_mul(self.key);
        self.hash = product ^ (product >> 32);
    }

    fn finish(&self) -> u64 {
        self.hash
    }
}

/// How many positions of a prefix are stored besides the last one.
const OLDER_POSITIONS: usize = MAX_POSITIONS_PER_PREFIX - 1;

/// The last `MAX_POSITIONS_PER_PREFIX` positions recorded for a prefix.
///
/// The older ones are stored by how far each lies before the next, which takes half the space.
struct Positions {
    newest: u64,
    /// How far each older position lies before the next one, in a ring.
    ///
    /// A gap is negative where the positions across an append point are recorded after those of the appended bytes.
    /// A gap that doesn't fit is stored as `i32::MAX`, about a thousand times `MAX_MATCH_DISTANCE`.
    /// The positions before it then come out newer than they are, but still far out of reach.
    /// A wrong position would only cost a comparison, since `find_best_match` compares the bytes in the history.
    gaps: [i32; OLDER_POSITIONS],
    /// The place in `gaps` to write next.
    ///
    /// INVARIANT: `next < OLDER_POSITIONS`.
    next: u8,
    /// How many places of `gaps` are in use.
    ///
    /// INVARIANT: `len <= OLDER_POSITIONS`.
    len: u8,
}

impl Positions {
    fn new(pos: u64) -> Self {
        Self {
            newest: pos,
            gaps: [0; OLDER_POSITIONS],
            next: 0,
            len: 0,
        }
    }

    fn push(&mut self, pos: u64) {
        let next = usize::from(self.next);
        self.gaps[next] = i32::try_from(pos.wrapping_sub(self.newest).cast_signed()).unwrap_or(i32::MAX);
        self.newest = pos;
        self.next = if next + 1 == OLDER_POSITIONS { 0 } else { self.next + 1 };
        if usize::from(self.len) < OLDER_POSITIONS {
            self.len += 1;
        }
    }

    fn newest_first(&self) -> impl Iterator<Item = u64> + '_ {
        let (before, after) = self.gaps.split_at(usize::from(self.next));
        let gaps = before
            .iter()
            .rev()
            .chain(after.iter().rev())
            .take(usize::from(self.len));
        core::iter::once(self.newest).chain(gaps.scan(self.newest, |pos, gap| {
            *pos = pos.wrapping_add_signed(-i64::from(*gap));
            Some(*pos)
        }))
    }
}

/// The low `len` bits of `bits`, sent from the highest of them down.
#[derive(Clone, Copy)]
struct Code {
    bits: u32,
    len: u32,
}

struct MatchToken {
    code: Code,
    distance_bits: u32,
    first_distance: u32,
    last_distance: u32,
}

/// [`TOKEN_TABLE`], arranged for writing.
struct Codes {
    literals: [Code; 256],
    /// INVARIANT: by growing distance, and each range starts right after the one before it.
    matches: Vec<MatchToken>,
}

static CODES: LazyLock<Codes> = LazyLock::new(|| {
    // A byte without a token of its own is a zero bit and the byte.
    let mut literals = core::array::from_fn(|byte| Code {
        bits: u32::try_from(byte).expect("there are 256 bytes"),
        len: 9,
    });
    let mut matches: Vec<MatchToken> = Vec::new();

    for token in TOKEN_TABLE.iter() {
        let code = token.prefix.iter().fold(Code { bits: 0, len: 0 }, |code, bit| Code {
            bits: (code.bits << 1) | u32::from(*bit),
            len: code.len + 1,
        });
        match token.ty {
            TokenType::NullLiteral => {}
            TokenType::Literal { literal_value } => literals[usize::from(literal_value)] = code,
            TokenType::Match {
                distance_value_size,
                distance_base,
            } => {
                debug_assert_eq!(distance_base, matches.last().map_or(0, |token| token.last_distance + 1));
                let distance_bits = u32::try_from(distance_value_size).expect("at most 24 bits");
                matches.push(MatchToken {
                    code,
                    distance_bits,
                    first_distance: distance_base,
                    last_distance: distance_base + (1 << distance_bits) - 1,
                });
            }
        }
    }

    Codes { literals, matches }
});

fn as_u64(value: usize) -> u64 {
    u64::try_from(value).expect("usize fits in u64")
}

/// The last `HISTORY_SIZE` bytes of the stream, kept in a fixed ring so that
/// appending never moves existing bytes.
struct History {
    ring: FixedCircularBuffer,
    /// Bytes appended since the compressor was created; the absolute stream
    /// position of the next byte.
    total: u64,
}

impl History {
    fn new() -> Self {
        Self {
            ring: FixedCircularBuffer::new(HISTORY_SIZE),
            total: 0,
        }
    }

    /// Number of valid bytes in the ring, at most `HISTORY_SIZE`.
    fn len(&self) -> usize {
        usize::try_from(self.total.min(as_u64(HISTORY_SIZE))).expect("at most HISTORY_SIZE")
    }

    fn total(&self) -> u64 {
        self.total
    }

    fn push(&mut self, bytes: &[u8]) {
        // The ring keeps only the last HISTORY_SIZE bytes of an input larger than itself.
        self.ring.write_all(bytes).expect("writing to the ring cannot fail");
        self.total += as_u64(bytes.len());
    }

    /// The byte `distance` positions before the end of the stream.
    ///
    /// INVARIANT: `0 < distance <= self.len()`.
    /// `prefix_at` checks the window before it reads, so this is a `debug_assert!` and not another branch.
    fn byte_back(&self, distance: usize) -> u8 {
        debug_assert!(0 < distance && distance <= self.len());
        self.ring.byte_back(distance)
    }

    /// How many bytes of `other` equal the history from `distance` bytes before the end of the stream on.
    ///
    /// INVARIANT: `other.len() <= distance <= self.len()`.
    /// `find_best_match` only keeps candidates within the window and limits the match to `distance`.
    fn common_prefix(&self, distance: usize, other: &[u8]) -> usize {
        debug_assert!(other.len() <= distance && distance <= self.len());
        let (first, second) = self.ring.last(distance);
        let (head, tail) = other.split_at(first.len().min(other.len()));
        let equal = common_prefix(first, head);
        if equal < head.len() {
            return equal;
        }
        equal + common_prefix(second, tail)
    }

    /// The three bytes starting at absolute position `pos`, or `None` when they
    /// are not all in the ring: fewer than three bytes follow `pos`, or `pos`
    /// has fallen out of the window.
    fn prefix_at(&self, pos: u64) -> Option<[u8; 3]> {
        let distance = usize::try_from(self.total.checked_sub(pos)?).ok()?;
        if !(MIN_MATCH_LENGTH..=self.len()).contains(&distance) {
            return None;
        }
        Some([
            self.byte_back(distance),
            self.byte_back(distance - 1),
            self.byte_back(distance - 2),
        ])
    }
}

#[derive(Debug, Clone, Copy)]
struct Match {
    distance: usize,
    length: usize,
}

/// The length of the common start of `a` and `b`, compared eight bytes at a time.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let mut equal = 0;
    while let (Some(x), Some(y)) = (a[equal..].first_chunk(), b[equal..].first_chunk()) {
        let difference = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if difference != 0 {
            return equal + usize::try_from(difference.trailing_zeros() / 8).expect("at most seven bytes");
        }
        equal += 8;
    }
    equal + a[equal..].iter().zip(&b[equal..]).take_while(|(x, y)| x == y).count()
}

/// MSB-first bit writer for ZGFX token encoding.
struct BitWriter {
    bytes: Vec<u8>,
    /// The bits not yet in `bytes`, in the low `pending_len` bits.
    pending: u64,
    /// INVARIANT: `pending_len < 8` between calls.
    pending_len: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            pending: 0,
            pending_len: 0,
        }
    }

    /// Write the low `len` bits of `value`, the highest of them first.
    ///
    /// INVARIANT: `value < 2^len` and `len <= 32`.
    fn write_bits(&mut self, value: u32, len: u32) {
        debug_assert!(len <= 32 && u64::from(value) < 1 << len);
        self.pending = (self.pending << len) | u64::from(value);
        self.pending_len += len;
        let whole = self.pending_len / 8;
        if whole != 0 {
            self.pending_len %= 8;
            // At most 39 bits are pending, so the whole bytes are among the last five of the word.
            let out = (self.pending >> self.pending_len).to_be_bytes();
            self.bytes
                .extend_from_slice(&out[out.len() - usize::try_from(whole).expect("at most four bytes")..]);
            self.pending &= (1 << self.pending_len) - 1;
        }
    }

    /// Finalize: append partial byte (if any) and the ZGFX-required
    /// trailing byte indicating unused bits in the final data byte.
    fn finish(mut self) -> Vec<u8> {
        let unused_bits = (8 - self.pending_len) % 8;
        self.write_bits(0, unused_bits);
        self.bytes.push(u8::try_from(unused_bits).expect("at most seven bits"));
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_empty() {
        let mut compressor = Compressor::new();
        let compressed = compressor.compress(&[]).unwrap();

        assert_eq!(compressed.len(), 1);
        assert_eq!(compressed[0], 0);
    }

    #[test]
    fn compress_single_byte() {
        let mut compressor = Compressor::new();
        let compressed = compressor.compress(&[0x42]).unwrap();

        // Null literal: "0" + 8 bits + padding = 9 bits = 2 bytes + padding byte
        assert!(compressed.len() >= 2);
    }

    #[test]
    fn compress_round_trip() {
        use super::super::Decompressor;

        let mut compressor = Compressor::new();
        let mut decompressor = Decompressor::new();

        let data = b"Hello, ZGFX compression! This is a test.";
        let compressed = compressor.compress(data).unwrap();

        let mut output = Vec::new();
        decompressor.decompress_segment(&compressed, &mut output).unwrap();

        assert_eq!(&output, data);
    }

    #[test]
    fn compress_repetitive_data() {
        use super::super::Decompressor;

        let mut compressor = Compressor::new();
        let mut decompressor = Decompressor::new();

        let data = b"AAAAAAAAAABBBBBBBBBBCCCCCCCCCC";
        let compressed = compressor.compress(data).unwrap();

        let mut output = Vec::new();
        decompressor.decompress_segment(&compressed, &mut output).unwrap();

        assert_eq!(&output, data);
    }

    #[test]
    fn compress_large_patterned_data() {
        use super::super::Decompressor;

        let mut compressor = Compressor::new();
        let mut decompressor = Decompressor::new();

        let mut data = Vec::new();
        for i in 0..1000 {
            data.extend_from_slice(b"Pattern");
            data.push(u8::try_from(i % 256).unwrap());
        }

        let compressed = compressor.compress(&data).unwrap();

        let mut output = Vec::new();
        decompressor.decompress_segment(&compressed, &mut output).unwrap();

        assert_eq!(output, data);
    }

    #[test]
    fn compress_high_entropy_round_trips_and_bounds_table() {
        use super::super::Decompressor;

        // A near-unique 3-byte prefix per byte is the compactor's worst case:
        // trimming per-prefix position lists frees nothing, so without evicting
        // whole prefixes the table grows past MAX_HASH_TABLE_ENTRIES and
        // compaction re-runs on every literal byte at O(table) cost. A
        // deterministic LCG makes the stream exceed the entry cap reproducibly.
        let mut state: u32 = 0x1234_5678;
        let data: Vec<u8> = core::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            u8::try_from(state >> 24).unwrap()
        })
        .take(100_000)
        .collect();

        let mut compressor = Compressor::new();
        let compressed = compressor.compress(&data).unwrap();

        let mut decompressor = Decompressor::new();
        let mut output = Vec::new();
        decompressor.decompress_segment(&compressed, &mut output).unwrap();
        assert_eq!(output, data);

        assert!(
            compressor.match_table.len() <= MAX_HASH_TABLE_ENTRIES,
            "hash table must stay bounded, got {} entries",
            compressor.match_table.len()
        );
    }

    #[test]
    fn compress_round_trips_across_history_wrap() {
        use super::super::Decompressor;

        // More than twice HISTORY_SIZE through one compressor, in segments that
        // repeat earlier content, so matches reach back across the ring wrap
        // point and the decompressor's history has to agree byte for byte.
        let mut state: u32 = 0x0BAD_F00D;
        let mut next_byte = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            u8::try_from(state >> 24).unwrap()
        };
        let blocks: Vec<Vec<u8>> =
            core::iter::repeat_with(|| core::iter::repeat_with(&mut next_byte).take(4096).collect())
                .take(64)
                .collect();

        let mut compressor = Compressor::new();
        let mut decompressor = Decompressor::new();
        let mut total = 0;
        let mut segment_index = 0usize;
        while total < 2 * HISTORY_SIZE + 100_000 {
            let mut segment = Vec::with_capacity(60_000);
            for k in 0..14 {
                let block = &blocks[(segment_index * 7 + k * 5) % blocks.len()];
                segment.extend_from_slice(block);
                segment.push(next_byte());
            }
            segment_index += 1;

            let compressed = compressor.compress(&segment).unwrap();
            let mut output = Vec::new();
            decompressor.decompress_segment(&compressed, &mut output).unwrap();
            assert_eq!(output, segment, "segment {segment_index} after {total} bytes");
            total += segment.len();
        }
        assert!(compressor.history.total() > u64::try_from(2 * HISTORY_SIZE).unwrap());
    }

    fn oldest_first(compressor: &Compressor, prefix: &[u8; 3]) -> Vec<u64> {
        let mut positions: Vec<u64> = compressor.match_table[&prefix_key(*prefix)].newest_first().collect();
        positions.reverse();
        positions
    }

    // oracle: mutant with one multiplier for every compressor
    #[test]
    fn each_compressor_hashes_with_a_key_of_its_own() {
        let hash = || Compressor::new().match_table.hasher().hash_one(prefix_key(*b"abc"));
        assert_ne!(hash(), hash());
    }

    // oracle: spec MS-RDPEGFX §3.1.9.1.2 (all output bytes are recorded in the history, and a match references them)
    #[test]
    fn a_position_that_left_the_history_is_not_used() {
        use super::super::{Decompressor, wrap_uncompressed_recorded};

        let mut compressor = Compressor::new();
        let mut decompressor = Decompressor::new();
        let marker = b"a line that comes twice";

        let mut output = Vec::new();
        decompressor
            .decompress_segment(&compressor.compress(marker).unwrap(), &mut output)
            .unwrap();
        assert_eq!(output, marker);

        // One byte short of pushing the marker out, then all of it.
        for filler in [HISTORY_SIZE - marker.len(), marker.len()] {
            let sent = wrap_uncompressed_recorded(&vec![0; filler], &mut compressor);
            decompressor.decompress(&sent, &mut Vec::new()).unwrap();
        }

        output.clear();
        decompressor
            .decompress_segment(&compressor.compress(marker).unwrap(), &mut output)
            .unwrap();
        assert_eq!(output, marker);
    }

    // oracle: mutant that evicts the newest prefixes, or another number of them
    #[test]
    fn compaction_evicts_the_oldest_prefixes() {
        let mut compressor = Compressor::new();
        let prefix = |index: usize| {
            let [a, b, c, _] = u32::try_from(index).unwrap().to_le_bytes();
            [a, b, c]
        };
        for index in 0..=MAX_HASH_TABLE_ENTRIES {
            compressor.record_position(prefix(index), as_u64(index));
        }
        compressor.history.push(&vec![0; MAX_HASH_TABLE_ENTRIES + 1]);

        compressor.compact_hash_table();

        let table = &compressor.match_table;
        let oldest_kept = MAX_HASH_TABLE_ENTRIES + 1 - COMPACT_TARGET_ENTRIES;
        assert_eq!(table.len(), COMPACT_TARGET_ENTRIES);
        assert!((oldest_kept..=MAX_HASH_TABLE_ENTRIES).all(|index| table.contains_key(&prefix_key(prefix(index)))));
    }

    // oracle: mutant that keeps another number of positions, or the oldest ones
    #[test]
    fn a_prefix_keeps_only_its_newest_positions() {
        let mut compressor = Compressor::new();
        let recorded = 3 * MAX_POSITIONS_PER_PREFIX + 8;
        for pos in 0..recorded {
            compressor.record_position(*b"abc", as_u64(pos));
        }

        let expected: Vec<u64> = (recorded - MAX_POSITIONS_PER_PREFIX..recorded).map(as_u64).collect();
        assert_eq!(oldest_first(&compressor, b"abc"), expected);
    }

    // oracle: mutant that leaves out the positions across the append point, or records them twice
    #[test]
    fn positions_are_recorded_inside_a_chunk_and_across_the_append_point() {
        let mut compressor = Compressor::new();
        compressor.add_to_history(b"abcd");
        compressor.add_to_history(b"ef");

        // The first chunk holds "abc" at 0 and "bcd" at 1. The second chunk completes "cde" at 2 and
        // "def" at 3, which start before the append point.
        assert_eq!(oldest_first(&compressor, b"abc"), [0]);
        assert_eq!(oldest_first(&compressor, b"bcd"), [1]);
        assert_eq!(oldest_first(&compressor, b"cde"), [2]);
        assert_eq!(oldest_first(&compressor, b"def"), [3]);
        assert_eq!(compressor.match_table.len(), 4);
    }

    #[test]
    fn history_ring_keeps_the_last_bytes_in_order() {
        let mut history = History::new();
        let chunk: Vec<u8> = (0..=255u8).cycle().take(HISTORY_SIZE - 10).collect();
        history.push(&chunk);
        history.push(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);

        assert_eq!(history.len(), HISTORY_SIZE);
        assert_eq!(history.byte_back(1), 15);
        assert_eq!(history.byte_back(15), 1);
        assert_eq!(history.byte_back(16), *chunk.last().unwrap());
        assert_eq!(history.prefix_at(history.total() - 3), Some([13, 14, 15]));
        assert_eq!(
            history.prefix_at(history.total() - 2),
            None,
            "fewer than three bytes follow the position"
        );
        let oldest = history.total() - as_u64(HISTORY_SIZE);
        assert_eq!(
            history.prefix_at(oldest),
            Some([
                history.byte_back(HISTORY_SIZE),
                history.byte_back(HISTORY_SIZE - 1),
                history.byte_back(HISTORY_SIZE - 2),
            ]),
            "the oldest position still in the ring is reachable"
        );
        assert_eq!(
            history.prefix_at(oldest - 1),
            None,
            "one position older has left the ring"
        );

        // A push larger than the ring keeps only its tail.
        let big: Vec<u8> = (0..HISTORY_SIZE + 7).map(|i| u8::try_from(i % 251).unwrap()).collect();
        history.push(&big);
        assert_eq!(history.len(), HISTORY_SIZE);
        assert_eq!(history.byte_back(1), *big.last().unwrap());
        assert_eq!(history.byte_back(HISTORY_SIZE), big[7]);
    }

    proptest::proptest! {
        // oracle: reference a list of whole positions.
        #[test]
        fn positions_agree_with_a_list(
            steps in proptest::collection::vec(
                proptest::prop_oneof![
                    -70_000i64..0,
                    1i64..3_000_000,
                    // Around 2 GiB and 4 GiB.
                    0x7FFF_0000i64..0x8001_0000,
                    0xFFFF_0000i64..0x1_0001_0000,
                ],
                0..60,
            ),
        ) {
            let mut list = vec![1u64 << 40];
            let mut positions = Positions::new(list[0]);
            for step in steps {
                let pos = list[list.len() - 1].checked_add_signed(step).unwrap();
                positions.push(pos);
                list.push(pos);

                let end = list.iter().max().unwrap() + 1;
                let reachable = |pos: &u64| end - *pos <= as_u64(MAX_MATCH_DISTANCE);
                let last = list.iter().rev().take(MAX_POSITIONS_PER_PREFIX).copied();
                let expected: Vec<u64> = last.filter(reachable).collect();
                let actual: Vec<u64> = positions.newest_first().filter(|pos| *pos < end).filter(reachable).collect();
                proptest::prop_assert_eq!(actual, expected);
            }
        }

        // oracle: reference the bits one by one in a string.
        #[test]
        fn bit_writer_agrees_with_single_bits(
            codes in proptest::collection::vec((proptest::num::u32::ANY, 0u32..=32), 0..200),
        ) {
            let mut writer = BitWriter::new();
            let mut expected = String::new();
            for (value, len) in codes {
                let value = u32::try_from(u64::from(value) & ((1 << len) - 1)).unwrap();
                writer.write_bits(value, len);
                for bit in (0..len).rev() {
                    expected.push(if (value >> bit) & 1 == 1 { '1' } else { '0' });
                }
            }
            let bytes = writer.finish();
            let (unused, data) = bytes.split_last().unwrap();
            let mut actual: String = data.iter().map(|byte| format!("{byte:08b}")).collect();
            let padding = actual.split_off(actual.len() - usize::from(*unused));
            proptest::prop_assert_eq!(actual, expected);
            proptest::prop_assert!(*unused < 8 && !padding.contains('1'));
        }

        // oracle: reference a comparison byte by byte, over a history that has wrapped around.
        #[test]
        fn history_common_prefix_agrees_with_single_bytes(
            back in 1usize..60,
            equal in 0usize..60,
            len in 0usize..60,
            past_the_end in 0usize..60,
        ) {
            let mut history = History::new();
            let filler: Vec<u8> = (0..HISTORY_SIZE + past_the_end).map(|i| u8::try_from(i % 251).unwrap()).collect();
            history.push(&filler);
            let mut other: Vec<u8> = (0..len.min(back)).map(|i| history.byte_back(back - i)).collect();
            if let Some(byte) = other.get_mut(equal) {
                *byte ^= 0x80;
            }
            proptest::prop_assert_eq!(history.common_prefix(back, &other), equal.min(other.len()));
        }
    }

    // oracle: spec MS-RDPEGFX §3.1.9.1.2 (the first bit is the highest one, and the last byte counts the unused bits)
    #[test]
    fn bit_writer_basic() {
        let mut writer = BitWriter::new();

        writer.write_bits(1, 1);
        writer.write_bits(0, 1);
        writer.write_bits(1, 1);
        writer.write_bits(0b101, 3);

        let result = writer.finish();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], 0b10110100);
        assert_eq!(result[1], 2);
    }

    // oracle: spec MS-RDPEGFX §3.1.9.1.2 (literal 0x00 is the token 11000, and 000000000 is reserved)
    #[test]
    fn encode_literal_with_token() {
        let mut writer = BitWriter::new();

        Compressor::encode_literal(&mut writer, 0x00);

        assert_eq!(writer.finish(), [0b1100_0000, 3]);
    }

    // oracle: spec MS-RDPEGFX §3.1.9.1.2 (a literal without a token of its own is a zero bit and the byte)
    #[test]
    fn encode_literal_null_prefix() {
        let mut writer = BitWriter::new();

        Compressor::encode_literal(&mut writer, 0x42);

        assert_eq!(writer.finish(), [0b0010_0001, 0, 7]);
    }
}
