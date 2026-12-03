//! Ring layout — the only bytes a mapping ever contains.
//!
//! A mapping is one [`RingHeader`] followed by `capacity` bytes of record
//! storage. Everything in here is plain fixed-width integers, serialized
//! field by field through primitives only (`u32`/`u64`): a pointer cannot
//! be written without a new field, and a new field cannot be added without
//! tripping the compile-time size assert or the runtime no-pointer scan
//! (see `layout_no_pointer_scan` in `mod.rs`).
//!
//! Record framing in the storage area, 8-byte aligned throughout:
//!
//! ```text
//! [u32 payload_len][u32 schema_id][payload bytes][pad to 8]
//! ```
//!
//! `payload_len == END_MARK` is a wrap marker: the rest of the ring from
//! the marker to the end holds no record; the reader skips to index 0.
//! Positions are monotonic `u64` byte counters (index = `pos % capacity`),
//! so free-space arithmetic never depends on where a record landed.

use crate::abi::IpcError;

/// Magic at the head of every soryn ring mapping (`"SRYN"`).
pub const RING_MAGIC: u32 = 0x5352_594E;

/// Version of this byte layout. Bumped only for a breaking change; a
/// mismatched mapping is a fault, never a reinterpretation.
pub const RING_LAYOUT_VERSION: u32 = 1;

/// Bytes the header occupies at offset 0 of every mapping. The reserved
/// tail leaves room for additive fields without moving the storage area.
pub const HEADER_SIZE: usize = 128;

/// Wrap marker: no record starts before the next index-0 wrap.
pub const END_MARK: u32 = u32::MAX;

/// Smallest frame a record can occupy: length plus schema id.
pub const MIN_FRAME: u64 = 8;

/// The shared-memory contract stage 1 speaks: one schema id per record
/// frame, resolved through the schemas under `soryn/schemas/`.
pub mod schema_id {
    /// Generic FlatBuffers envelope (see `soryn/schemas/payload.fbs`).
    pub const ENVELOPE: u32 = 1;
    /// Search request/response payload (see `soryn/schemas/search.fbs`).
    pub const SEARCH: u32 = 2;
    /// Lab bulk tensor batch, stage-2 D4 (see `soryn/schemas/lab_tensor.fbs`).
    /// Bulk lab data rides the shm rings; `soryn.lab.v1` gRPC stays
    /// control-rate only (one job per channel).
    pub const LAB_TENSOR: u32 = 3;

    /// Whether `id` is a schema this build knows how to name.
    pub fn known(id: u32) -> bool {
        matches!(id, ENVELOPE | SEARCH | LAB_TENSOR)
    }

    /// Human-readable name for logs and tests; `unknown` for ids the
    /// reader does not know (the bytes stay opaque — passthrough).
    pub fn name(id: u32) -> &'static str {
        match id {
            ENVELOPE => "payload.Envelope",
            SEARCH => "search",
            LAB_TENSOR => "soryn.lab.TensorBatch",
            _ => "unknown",
        }
    }
}

/// Typed mirror of the header bytes at offset 0 of a mapping.
///
/// Instances are produced only by [`read_header`] — a plain copy out of the
/// mapping, no borrow of the region held. Shared immutable fields (magic,
/// layout, geometry) and snapshots of the mutable ones live here; the
/// mutable fields are *ordered* through the atomics in `mod.rs`, and this
/// struct only fixes where each field sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct RingHeader {
    pub magic: u32,
    pub layout_version: u32,
    /// Generation/epoch stamp. Bumped on every re-arm; views attached to an
    /// older generation reject reads instead of trusting stale bytes.
    pub generation: u64,
    /// 1 while a producer is attached; graceful drops clear it.
    pub producer_alive: u32,
    /// Backpressure policy tag ([`super::RingPolicy`] tags).
    pub policy: u32,
    /// Monotonic heartbeat counter, bumped on attach and every push.
    pub heartbeat: u64,
    /// Monotonic bytes enqueued (index = value % capacity).
    pub producer_pos: u64,
    /// Monotonic bytes dequeued (index = value % capacity).
    pub consumer_pos: u64,
    /// Physical record-storage bytes; 8-aligned, fixed at creation.
    pub capacity: u64,
    /// Maximum payload bytes per record — the stream MTU.
    pub slot_size: u64,
    /// Wait-policy deadline in milliseconds, stamped at creation so a
    /// cross-process peer enforces the identical backpressure deadline.
    pub wait_timeout_ms: u64,
}

// Compile-time layout gate: the mirror struct covers exactly the field
// area of the reserved 128-byte header (the tail stays reserved), is
// 8-aligned, and a plain copyable value with nothing to drop. Adding a
// field forces these asserts to be revisited; adding a pointer field gets
// no serializer below, so it can never reach a mapping — and the runtime
// scan (`RingCore::assert_no_pointers`) is the backstop.
const _: () = assert!(HEADER_SIZE == 128);
const _: () = assert!(std::mem::size_of::<RingHeader>() == 72);
const _: () = assert!(std::mem::align_of::<RingHeader>() == 8);
const _: () = assert!(!std::mem::needs_drop::<RingHeader>());

// Field offsets — the byte contract between the read/write helpers below
// and the atomics in `mod.rs`.
const OFF_MAGIC: usize = 0;
const OFF_LAYOUT_VERSION: usize = 4;
const OFF_GENERATION: usize = 8;
const OFF_ALIVE: usize = 16;
const OFF_POLICY: usize = 20;
const OFF_HEARTBEAT: usize = 24;
const OFF_PROD_POS: usize = 32;
const OFF_CONS_POS: usize = 40;
const OFF_CAPACITY: usize = 48;
const OFF_SLOT_SIZE: usize = 56;
const OFF_WAIT_TIMEOUT: usize = 64;

/// Read the header of a mapping region, field by field.
///
/// # Safety
/// `region` must point at `HEADER_SIZE` readable bytes, 8-aligned (an
/// mmapped region qualifies: mmap returns page alignment).
pub unsafe fn read_header(region: *const u8) -> RingHeader {
    // SAFETY: per the contract above, every field read below stays inside
    // the region.
    unsafe {
        RingHeader {
            magic: read_u32(region.add(OFF_MAGIC)),
            layout_version: read_u32(region.add(OFF_LAYOUT_VERSION)),
            generation: read_u64(region.add(OFF_GENERATION)),
            producer_alive: read_u32(region.add(OFF_ALIVE)),
            policy: read_u32(region.add(OFF_POLICY)),
            heartbeat: read_u64(region.add(OFF_HEARTBEAT)),
            producer_pos: read_u64(region.add(OFF_PROD_POS)),
            consumer_pos: read_u64(region.add(OFF_CONS_POS)),
            capacity: read_u64(region.add(OFF_CAPACITY)),
            slot_size: read_u64(region.add(OFF_SLOT_SIZE)),
            wait_timeout_ms: read_u64(region.add(OFF_WAIT_TIMEOUT)),
        }
    }
}

/// Write the initial header of a fresh mapping, field by field.
///
/// # Safety
/// `region` must point at `HEADER_SIZE` writable, 8-aligned bytes with no
/// concurrent access (a freshly created mapping qualifies).
pub unsafe fn write_init_header(
    region: *mut u8,
    generation: u64,
    policy: u32,
    capacity: u64,
    slot_size: u64,
    wait_timeout_ms: u64,
) {
    // SAFETY: per the contract above.
    unsafe {
        write_u32(region.add(OFF_MAGIC), RING_MAGIC);
        write_u32(region.add(OFF_LAYOUT_VERSION), RING_LAYOUT_VERSION);
        write_u64(region.add(OFF_GENERATION), generation);
        write_u32(region.add(OFF_ALIVE), 0);
        write_u32(region.add(OFF_POLICY), policy);
        write_u64(region.add(OFF_HEARTBEAT), 0);
        write_u64(region.add(OFF_PROD_POS), 0);
        write_u64(region.add(OFF_CONS_POS), 0);
        write_u64(region.add(OFF_CAPACITY), capacity);
        write_u64(region.add(OFF_SLOT_SIZE), slot_size);
        write_u64(region.add(OFF_WAIT_TIMEOUT), wait_timeout_ms);
        // Reserved tail stays zeroed from the fresh mapping.
    }
}

// Only primitive integers ever cross into mapping bytes — the whole
// no-pointer story rests on these four functions being the only writers
// and readers of header fields.
fn read_u32(p: *const u8) -> u32 {
    // SAFETY: caller contracts above guarantee 4 readable aligned bytes.
    unsafe { u32::from_ne_bytes([*p, *p.add(1), *p.add(2), *p.add(3)]) }
}

fn read_u64(p: *const u8) -> u64 {
    // SAFETY: caller contracts above guarantee 8 readable aligned bytes.
    unsafe {
        u64::from_ne_bytes([
            *p,
            *p.add(1),
            *p.add(2),
            *p.add(3),
            *p.add(4),
            *p.add(5),
            *p.add(6),
            *p.add(7),
        ])
    }
}

fn write_u32(p: *mut u8, v: u32) {
    // SAFETY: caller contracts above guarantee 4 writable aligned bytes.
    unsafe {
        let bytes = v.to_ne_bytes();
        *p = bytes[0];
        *p.add(1) = bytes[1];
        *p.add(2) = bytes[2];
        *p.add(3) = bytes[3];
    }
}

fn write_u64(p: *mut u8, v: u64) {
    // SAFETY: caller contracts above guarantee 8 writable aligned bytes.
    unsafe {
        let bytes = v.to_ne_bytes();
        for (i, byte) in bytes.iter().enumerate() {
            *p.add(i) = *byte;
        }
    }
}

/// Total bytes a record frame occupies once padded to the 8-byte grid.
pub fn frame_size(payload_len: usize) -> u64 {
    pad8(8 + payload_len as u64)
}

/// Round up to the 8-byte grid the whole layout moves on.
pub fn pad8(n: u64) -> u64 {
    n.div_ceil(8) * 8
}

/// Round a ring capacity up to the layout's alignment floor.
pub fn round_capacity(capacity: u64) -> u64 {
    pad8(capacity.max(MIN_FRAME))
}

/// Write one record frame at `pos` into `storage`.
///
/// Returns the number of bytes consumed. When the frame would straddle the
/// end of the ring, an [`END_MARK`] wrap marker is written instead and the
/// whole tail is consumed, so both sides stay on the 8-byte grid and the
/// next write starts at index 0. Callers must have confirmed the frame
/// fits somewhere (`frame_size(payload.len()) <= capacity`).
pub fn write_record(
    storage: &mut [u8],
    pos: u64,
    schema_id: u32,
    payload: &[u8],
) -> Result<u64, IpcError> {
    let capacity = storage.len() as u64;
    let index = pos % capacity;
    let tail = capacity - index;
    let frame = frame_size(payload.len());
    let mtu = mtu_of(capacity);

    if payload.len() as u64 > mtu {
        return Err(payload_too_large(payload.len(), mtu));
    }

    if frame > tail {
        // The frame cannot land before the wrap: mark the tail dead and
        // hand the span back. The caller retries at index 0, where the
        // frame provably fits (checked on entry).
        write_end_mark(storage, index);
        return Ok(tail);
    }

    let at = index as usize;
    storage[at..at + 4].copy_from_slice(&(payload.len() as u32).to_ne_bytes());
    storage[at + 4..at + 8].copy_from_slice(&schema_id.to_ne_bytes());
    storage[at + 8..at + 8 + payload.len()].copy_from_slice(payload);
    // Padding is zeroed: fresh mappings start zeroed and this keeps bytes
    // deterministic for the no-pointer scan.
    let pad_end = at + frame as usize;
    for byte in &mut storage[at + 8 + payload.len()..pad_end] {
        *byte = 0;
    }
    Ok(frame)
}

/// Read one record frame at `pos` from `storage`.
///
/// Returns `(bytes_consumed, schema_id, payload)`; a wrap marker resolves
/// to `consumed == skip_end_mark(storage, pos)` and an empty payload — the
/// caller can also pre-check with [`is_end_mark`].
pub fn read_record(storage: &[u8], pos: u64) -> Result<(u64, u32, Vec<u8>), IpcError> {
    let capacity = storage.len() as u64;
    let index = pos % capacity;
    let tail = capacity - index;
    if tail < MIN_FRAME {
        return Err(corrupt("record header straddles the ring end"));
    }
    let at = index as usize;
    let len = u32::from_ne_bytes(storage[at..at + 4].try_into().unwrap());
    if len == END_MARK {
        return Ok((tail, 0, Vec::new()));
    }
    let schema_id = u32::from_ne_bytes(storage[at + 4..at + 8].try_into().unwrap());
    let mtu = mtu_of(capacity);
    if len as u64 > mtu {
        return Err(corrupt("record length exceeds the ring MTU"));
    }
    let frame = frame_size(len as usize);
    if frame > tail {
        return Err(corrupt("record frame straddles the ring end"));
    }
    let payload = storage[at + 8..at + 8 + len as usize].to_vec();
    Ok((frame, schema_id, payload))
}

/// Read one record frame's header at `pos` — no payload copy.
///
/// Returns `(bytes_consumed, schema_id, payload_len)` with the same
/// framing [`read_record`] speaks: a wrap marker resolves to
/// `consumed == skip_end_mark(storage, pos)`, schema `0`, len `0`. The
/// payload lives at `pos % capacity + 8` for the `payload_len` bytes that
/// follow — the zero-copy reader (`shm::ZeroCopyFrame`) borrows it from
/// exactly there.
pub fn read_frame_header(storage: &[u8], pos: u64) -> Result<(u64, u32, usize), IpcError> {
    let capacity = storage.len() as u64;
    let index = pos % capacity;
    let tail = capacity - index;
    if tail < MIN_FRAME {
        return Err(corrupt("record header straddles the ring end"));
    }
    let at = index as usize;
    let len = u32::from_ne_bytes(storage[at..at + 4].try_into().unwrap());
    if len == END_MARK {
        return Ok((tail, 0, 0));
    }
    let schema_id = u32::from_ne_bytes(storage[at + 4..at + 8].try_into().unwrap());
    let mtu = mtu_of(capacity);
    if len as u64 > mtu {
        return Err(corrupt("record length exceeds the ring MTU"));
    }
    let frame = frame_size(len as usize);
    if frame > tail {
        return Err(corrupt("record frame straddles the ring end"));
    }
    Ok((frame, schema_id, len as usize))
}

/// Whether a wrap marker sits at `pos` (call only when a record is known
/// to be there — the positions say the ring is not drained).
pub fn is_end_mark(storage: &[u8], pos: u64) -> bool {
    let capacity = storage.len() as u64;
    let index = pos % capacity;
    if capacity - index < 4 {
        return false;
    }
    u32::from_ne_bytes(
        storage[index as usize..index as usize + 4]
            .try_into()
            .unwrap(),
    ) == END_MARK
}

/// Bytes a wrap marker consumes: everything from `pos` to the ring end.
pub fn skip_end_mark(storage: &[u8], pos: u64) -> u64 {
    storage.len() as u64 - pos % storage.len() as u64
}

fn write_end_mark(storage: &mut [u8], index: u64) {
    let at = index as usize;
    storage[at..at + 4].copy_from_slice(&END_MARK.to_ne_bytes());
}

/// Maximum payload a record can carry in a ring of `capacity` bytes.
fn mtu_of(capacity: u64) -> u64 {
    capacity.saturating_sub(MIN_FRAME)
}

fn payload_too_large(len: usize, mtu: u64) -> IpcError {
    IpcError::RingPayloadTooLarge {
        len,
        max: mtu as usize,
    }
}

fn corrupt(why: &'static str) -> IpcError {
    IpcError::MappingFault(why)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Zeroed header bytes round-trip every field exactly.
    #[test]
    fn header_round_trips_field_by_field() {
        let mut region = [0u8; HEADER_SIZE];
        // SAFETY: test-owned aligned region of exactly the header size.
        unsafe { write_init_header(region.as_mut_ptr(), 7, 1, 4096, 4096, 250) };
        // SAFETY: same region, still alive and aligned.
        let header = unsafe { read_header(region.as_ptr()) };
        assert_eq!(header.magic, RING_MAGIC);
        assert_eq!(header.layout_version, RING_LAYOUT_VERSION);
        assert_eq!(header.generation, 7);
        assert_eq!(header.producer_alive, 0);
        assert_eq!(header.policy, 1);
        assert_eq!(header.heartbeat, 0);
        assert_eq!(header.producer_pos, 0);
        assert_eq!(header.consumer_pos, 0);
        assert_eq!(header.capacity, 4096);
        assert_eq!(header.slot_size, 4096);
        assert_eq!(header.wait_timeout_ms, 250);
    }

    /// The compile-time gate: header size, alignment, and copyability are
    /// asserted at build time (see the `const _` asserts above); this test
    /// pins the same numbers at runtime so a silent change shows here.
    #[test]
    fn header_layout_is_pinned() {
        // The field area is 72 bytes inside the 128-byte reserved header;
        // the tail stays reserved for additive fields.
        assert_eq!(std::mem::size_of::<RingHeader>(), 72);
        assert!(std::mem::size_of::<RingHeader>() <= HEADER_SIZE);
        assert_eq!(std::mem::align_of::<RingHeader>(), 8);
        assert!(!std::mem::needs_drop::<RingHeader>());
    }

    /// Frame sizes stay on the 8-byte grid, including the empty record.
    #[test]
    fn frames_are_8_byte_aligned() {
        for len in [0usize, 1, 7, 8, 9, 63, 64, 4096] {
            assert_eq!(frame_size(len) % 8, 0, "frame for len {len}");
        }
        assert_eq!(frame_size(0), 8);
        assert_eq!(frame_size(1), 16);
    }

    /// A record is written and read back with schema and payload intact.
    #[test]
    fn record_round_trip() {
        let mut storage = vec![0u8; 64];
        let used = write_record(&mut storage, 0, schema_id::ENVELOPE, b"soryn").unwrap();
        assert_eq!(used, 16); // 8 + 5, padded to the grid
        let (consumed, schema, payload) = read_record(&storage, 0).unwrap();
        assert_eq!(consumed, 16);
        assert_eq!(schema, schema_id::ENVELOPE);
        assert_eq!(payload, b"soryn");
        assert!(!is_end_mark(&storage, 0));
    }

    /// A frame that would straddle the end becomes a wrap marker and the
    /// next record lands at index 0.
    #[test]
    fn record_wraps_with_end_mark() {
        let mut storage = vec![0u8; 32];
        // Consumes 16 bytes; a 24-byte frame no longer fits in the tail.
        write_record(&mut storage, 0, schema_id::ENVELOPE, &[0u8; 8]).unwrap();
        let used = write_record(&mut storage, 16, schema_id::ENVELOPE, &[0u8; 16]).unwrap();
        assert_eq!(used, 16); // tail consumed as a wrap mark
        assert!(is_end_mark(&storage, 16));
        // The mark skips the reader to the ring end.
        let (consumed, _, payload) = read_record(&storage, 16).unwrap();
        assert_eq!(consumed, 16);
        assert!(payload.is_empty());
        assert_eq!(skip_end_mark(&storage, 16), 16);
        // Past the wrap, the first record is intact.
        let (consumed, schema, payload) = read_record(&storage, 32).unwrap();
        assert_eq!(consumed, 16);
        assert_eq!(schema, schema_id::ENVELOPE);
        assert_eq!(payload, vec![0u8; 8]);
    }

    /// Payloads over the ring MTU are refused, not silently truncated.
    #[test]
    fn oversized_payload_is_refused() {
        let mut storage = vec![0u8; 32];
        let err = write_record(&mut storage, 0, schema_id::ENVELOPE, &[0u8; 25]).unwrap_err();
        assert!(matches!(
            err,
            IpcError::RingPayloadTooLarge { len: 25, max: 24 }
        ));
    }

    /// A length field pointing past the MTU is a fault, not a hang.
    #[test]
    fn corrupted_length_is_a_fault() {
        let mut storage = vec![0u8; 32];
        storage[0..4].copy_from_slice(&5_000u32.to_ne_bytes());
        assert!(matches!(
            read_record(&storage, 0),
            Err(IpcError::MappingFault(_))
        ));
    }

    /// Schema ids resolve; unknown ids stay opaque but nameable.
    #[test]
    fn schema_ids_are_known_and_named() {
        assert!(schema_id::known(schema_id::ENVELOPE));
        assert!(schema_id::known(schema_id::SEARCH));
        // Stage-2 D4: lab bulk tensors ride the rings with their own id.
        assert!(schema_id::known(schema_id::LAB_TENSOR));
        assert_eq!(
            schema_id::name(schema_id::LAB_TENSOR),
            "soryn.lab.TensorBatch"
        );
        assert!(!schema_id::known(999));
        assert_eq!(schema_id::name(999), "unknown");
    }
}
