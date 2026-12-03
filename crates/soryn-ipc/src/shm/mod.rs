//! Shared-memory SPSC rings — the stage-1 bulk path.
//!
//! One ring per channel, created by [`crate::control::ControlState`] behind
//! the `OpenChannel` grant and attached by the peers through the mapping
//! name. Hand-rolled because nothing off the shelf speaks cross-process
//! SPSC with epoch/generation stamps and a producer heartbeat (`ringbuf`
//! is thread-only; the shm crates on crates.io are unaudited 0.1.x —
//! locked decision, stage-1 spec).
//!
//! Safety model, in one place:
//! - **Single producer, single consumer.** Exactly one [`RingProducer`] and
//!   one [`RingConsumer`] per ring; enforced by construction — the control
//!   plane hands each out at most once per channel.
//! - **No pointers in a mapping.** Every byte is written field by field
//!   through primitives (see [`layout`]); the compile-time size/align
//!   asserts and the runtime [`RingCore::assert_no_pointers`] scan back
//!   the contract up. A pointer-valued word inside the mapping is a
//!   fault, never a dereference.
//! - **Stale generations are rejected, not trusted.** A consumer attached
//!   at generation *g* refuses every read once the header says a newer
//!   generation: a killed producer's ring is re-armed at *g+1* and the
//!   old view errors instead of reading half-rewritten bytes.
//!
//! Payloads are opaque byte records framed with a schema id (see
//! [`layout::schema_id`] and the FlatBuffers schemas under `soryn/schemas/`).

mod layout;
mod mapping;

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use layout::{schema_id, RingHeader, RING_LAYOUT_VERSION, RING_MAGIC};
pub use mapping::ShmMapping;

use crate::abi::IpcError;
use layout::{
    frame_size, is_end_mark, read_frame_header, read_header, read_record, round_capacity,
    skip_end_mark, write_init_header, write_record, HEADER_SIZE, MIN_FRAME,
};

/// Default stream MTU (maximum record payload bytes) for channels opened
/// without an explicit slot size.
pub const DEFAULT_SLOT_SIZE: u64 = 4096;

/// The largest slot size a ring of `capacity` bytes can honor. The grant
/// and the ring must agree on this — the control plane uses it to stamp
/// the grant with the geometry the ring actually carries.
pub fn effective_slot_size(capacity: u64, requested: u64) -> u64 {
    requested
        .min(capacity.saturating_sub(MIN_FRAME))
        .max(MIN_FRAME)
}

/// Per-stream backpressure: what a producer does when the ring is full.
///
/// The policy is stamped into the header at ring creation and enforced on
/// every push — different streams may carry different policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingPolicy {
    /// The push fails with [`IpcError::RingFull`]: the newest record is
    /// refused, the stream's history stays intact.
    RejectNewest,
    /// The push sleeps until space frees up, failing with
    /// [`IpcError::RingTimeout`] once the deadline passes.
    Wait { timeout: Duration },
}

impl RingPolicy {
    /// Header tag for [`RingPolicy::RejectNewest`].
    pub const TAG_REJECT_NEWEST: u32 = 0;
    /// Header tag for [`RingPolicy::Wait`].
    pub const TAG_WAIT: u32 = 1;

    fn tag(self) -> u32 {
        match self {
            RingPolicy::RejectNewest => Self::TAG_REJECT_NEWEST,
            RingPolicy::Wait { .. } => Self::TAG_WAIT,
        }
    }

    fn from_tag(tag: u32, wait_timeout_ms: u64) -> Self {
        match tag {
            Self::TAG_WAIT => RingPolicy::Wait {
                timeout: Duration::from_millis(wait_timeout_ms),
            },
            _ => RingPolicy::RejectNewest,
        }
    }
}

/// Everything needed to arm a fresh ring.
#[derive(Debug, Clone)]
pub struct RingOptions {
    /// Logical record-storage capacity in bytes (the grant's `mapping_size`).
    pub capacity: u64,
    /// Maximum payload bytes per record — the stream MTU.
    pub slot_size: u64,
    /// Backpressure policy enforced on every push.
    pub policy: RingPolicy,
    /// Initial generation stamp (the control plane passes
    /// [`next_generation`]).
    pub generation: u64,
}

/// Process-wide generation counter for freshly created rings. Re-arms bump
/// the stamp in place; a fresh process restarts at 1, which is acceptable
/// for the single-desktop stage-1 trust model (documented in the spec).
pub fn next_generation() -> u64 {
    static GEN: AtomicU64 = AtomicU64::new(0);
    GEN.fetch_add(1, Ordering::Relaxed) + 1
}

/// A ring attached to a mapping: header atomics plus record storage.
///
/// Cheap to share (`Arc`): the control plane keeps one per open channel,
/// and the producer/consumer handles clone it. All cross-thread and
/// cross-process ordering flows through the header atomics.
#[derive(Debug)]
pub struct RingCore {
    mapping: ShmMapping,
}

impl RingCore {
    /// Create and arm a fresh ring for `name` with `options`.
    pub fn create(name: &str, options: &RingOptions) -> Result<Arc<Self>, IpcError> {
        let capacity = round_capacity(options.capacity);
        // The MTU can never exceed what a frame can occupy in the ring;
        // grants carry this same clamped value (see
        // `effective_slot_size`).
        let slot_size = effective_slot_size(capacity, options.slot_size);
        let mut mapping = ShmMapping::create(name, HEADER_SIZE as u64 + capacity)?;
        {
            let bytes = mapping.as_bytes_mut();
            // SAFETY: a fresh, exclusively-owned, page-aligned region with
            // at least HEADER_SIZE bytes.
            unsafe {
                write_init_header(
                    bytes.as_mut_ptr(),
                    options.generation,
                    options.policy.tag(),
                    capacity,
                    slot_size,
                    match options.policy {
                        RingPolicy::RejectNewest => 0,
                        RingPolicy::Wait { timeout } => {
                            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
                        }
                    },
                )
            };
        }
        Ok(Arc::new(RingCore { mapping }))
    }

    /// Attach to an existing ring by mapping name — the cross-process
    /// entry point a peer uses after receiving the grant.
    pub fn open(name: &str) -> Result<Arc<Self>, IpcError> {
        let mapping = ShmMapping::open(name)?;
        let ring = Arc::new(RingCore { mapping });
        ring.validate_header()?;
        Ok(ring)
    }

    fn validate_header(&self) -> Result<(), IpcError> {
        let header = self.header();
        if header.magic != RING_MAGIC {
            return Err(IpcError::MappingFault("not a soryn ring mapping"));
        }
        if header.layout_version != RING_LAYOUT_VERSION {
            return Err(IpcError::MappingFault("ring layout version mismatch"));
        }
        if header.capacity == 0 || !header.capacity.is_multiple_of(8) || header.slot_size == 0 {
            return Err(IpcError::MappingFault("ring geometry out of range"));
        }
        Ok(())
    }

    /// Snapshot of the header, read field by field. Geometry fields are
    /// immutable after init; the mutable ones are snapshots — order
    /// through the atomics when a decision depends on them.
    fn header(&self) -> RingHeader {
        // SAFETY: the mapping outlives `&self` and is page-aligned with
        // at least HEADER_SIZE bytes.
        unsafe { read_header(self.mapping.as_mut_ptr()) }
    }

    // Header atomics. Offsets are inside the header and aligned per the
    // layout; the mapping outlives every handle cloned from the `Arc`.
    fn a_generation(&self) -> &AtomicU64 {
        // SAFETY: offset 8 of the header, 8-aligned.
        unsafe { AtomicU64::from_ptr(self.mapping.as_mut_ptr().add(8).cast()) }
    }

    fn a_alive(&self) -> &AtomicU32 {
        // SAFETY: offset 16 of the header, 4-aligned.
        unsafe { AtomicU32::from_ptr(self.mapping.as_mut_ptr().add(16).cast()) }
    }

    fn a_policy(&self) -> &AtomicU32 {
        // SAFETY: offset 20 of the header, 4-aligned.
        unsafe { AtomicU32::from_ptr(self.mapping.as_mut_ptr().add(20).cast()) }
    }

    fn a_heartbeat(&self) -> &AtomicU64 {
        // SAFETY: offset 24 of the header, 8-aligned.
        unsafe { AtomicU64::from_ptr(self.mapping.as_mut_ptr().add(24).cast()) }
    }

    fn a_producer_pos(&self) -> &AtomicU64 {
        // SAFETY: offset 32 of the header, 8-aligned.
        unsafe { AtomicU64::from_ptr(self.mapping.as_mut_ptr().add(32).cast()) }
    }

    fn a_consumer_pos(&self) -> &AtomicU64 {
        // SAFETY: offset 40 of the header, 8-aligned.
        unsafe { AtomicU64::from_ptr(self.mapping.as_mut_ptr().add(40).cast()) }
    }

    fn a_wait_timeout(&self) -> &AtomicU64 {
        // SAFETY: offset 64 of the header, 8-aligned.
        unsafe { AtomicU64::from_ptr(self.mapping.as_mut_ptr().add(64).cast()) }
    }

    /// Current generation stamp.
    pub fn generation(&self) -> u64 {
        self.a_generation().load(Ordering::Acquire)
    }

    /// The ring's enforced backpressure policy (tag and wait deadline
    /// both read from the header).
    pub fn policy(&self) -> RingPolicy {
        RingPolicy::from_tag(
            self.a_policy().load(Ordering::Acquire),
            self.a_wait_timeout().load(Ordering::Acquire),
        )
    }

    /// Physical record-storage capacity in bytes.
    pub fn capacity(&self) -> u64 {
        self.header().capacity
    }

    /// Stream MTU (maximum record payload bytes).
    pub fn slot_size(&self) -> u64 {
        self.header().slot_size
    }

    /// Whether a producer handle is attached. Graceful drops clear the
    /// flag; killed producers leave it set while the heartbeat freezes —
    /// see [`Self::heartbeat`].
    pub fn producer_alive(&self) -> bool {
        self.a_alive().load(Ordering::Acquire) == 1
    }

    /// Last heartbeat value the producer published.
    pub fn heartbeat(&self) -> u64 {
        self.a_heartbeat().load(Ordering::Acquire)
    }

    /// Re-arm the ring after producer death: bump the generation, reset
    /// positions and heartbeat. Every stale attached view is rejected
    /// from that point; a fresh pair starts clean.
    ///
    /// The control plane calls this only once the producer is confirmed
    /// gone — alive flag cleared or heartbeat frozen. A mid-read re-arm
    /// would be a data race, and refusing to pretend otherwise is the
    /// point of the single-consumer contract.
    pub fn rearm(&self) -> u64 {
        // fetch_add returns the PREVIOUS value — exactly the old
        // generation every stale view is attached at.
        let old = self.a_generation().fetch_add(1, Ordering::AcqRel);
        self.a_producer_pos().store(0, Ordering::Release);
        self.a_consumer_pos().store(0, Ordering::Release);
        self.a_heartbeat().store(0, Ordering::Release);
        old
    }

    /// Attach the single producer: marks the ring live and publishes the
    /// first heartbeat.
    pub fn create_producer(self: &Arc<Self>) -> RingProducer {
        self.a_alive().store(1, Ordering::Release);
        self.a_heartbeat().fetch_add(1, Ordering::AcqRel);
        RingProducer { ring: self.clone() }
    }

    /// Attach the single consumer, stamped with the current generation.
    pub fn create_consumer(self: &Arc<Self>) -> RingConsumer {
        RingConsumer {
            ring: self.clone(),
            attached_generation: self.generation(),
        }
    }

    /// The record-storage slice of the mapping (everything past the
    /// header).
    ///
    /// `&self -> &mut [u8]` is deliberate and sound: the SPSC contract is
    /// the synchronization — the single producer writes only at
    /// `producer_pos`, the single consumer only at `consumer_pos`, and
    /// they never touch the same frame.
    #[allow(clippy::mut_from_ref)]
    fn storage(&self) -> &mut [u8] {
        // SAFETY: the mapping outlives `&self`; the storage area is
        // HEADER_SIZE..len of the region.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.mapping.as_mut_ptr().add(HEADER_SIZE),
                self.mapping.len() - HEADER_SIZE,
            )
        }
    }

    /// Test-only: write a raw 8-byte word into the region at `offset`.
    /// The no-pointer scan's negative control needs a way to plant a
    /// pointer-sized value through the ring handle.
    #[cfg(test)]
    fn plant_word(&self, offset: usize, value: u64) {
        // SAFETY: test instrumentation into this ring's own region; the
        // tests that call it are single-threaded at the write site.
        unsafe {
            (self.mapping.as_mut_ptr().add(offset) as *mut u64).write_unaligned(value);
        }
    }

    /// Runtime half of the no-pointer gate: scan every 8-byte word of the
    /// region and fail if any word points inside the mapping itself, plus
    /// sanity-range the header geometry. Zero-copy record reads stay safe
    /// only while no address is ever stored in the mapping — this scan is
    /// the test that the guarantee survives edits.
    pub fn assert_no_pointers(&self) -> Result<(), IpcError> {
        let base = self.mapping.as_mut_ptr() as usize;
        let len = self.mapping.len();
        for word in self.mapping.as_bytes().chunks_exact(8) {
            let value = usize::from_ne_bytes(word.try_into().unwrap());
            if (base..base + len).contains(&value) {
                return Err(IpcError::MappingFault(
                    "pointer-sized word found inside the mapping",
                ));
            }
        }
        let header = self.header();
        let used = header.producer_pos.saturating_sub(header.consumer_pos);
        let valid = header.magic == RING_MAGIC
            && header.layout_version == RING_LAYOUT_VERSION
            && header.capacity > 0
            && header.capacity.is_multiple_of(8)
            && header.slot_size > 0
            && used <= header.capacity;
        if !valid {
            return Err(IpcError::MappingFault("header fields out of range"));
        }
        Ok(())
    }
}

/// One record read off the ring: schema id plus opaque payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub schema_id: u32,
    pub payload: Vec<u8>,
}

/// The single producer handle for a ring.
///
/// Attach marks the ring live and publishes heartbeats; a graceful drop
/// clears the alive flag. A producer that dies without dropping (killed
/// process) leaves the flag set and the heartbeat frozen — the consumer
/// and the control plane detect that, and the re-arm path stamps the ring
/// with a fresh generation.
pub struct RingProducer {
    ring: Arc<RingCore>,
}

impl RingProducer {
    /// Enqueue one record under the ring's backpressure policy.
    pub fn push(&self, schema_id: u32, payload: &[u8]) -> Result<(), IpcError> {
        let capacity = self.ring.capacity();
        let frame = frame_size(payload.len());
        if frame > capacity {
            return Err(IpcError::RingPayloadTooLarge {
                len: payload.len(),
                max: (capacity - MIN_FRAME) as usize,
            });
        }

        let policy = self.ring.policy();
        let deadline = match policy {
            RingPolicy::Wait { timeout } => Some(Instant::now() + timeout),
            RingPolicy::RejectNewest => None,
        };

        loop {
            let producer_pos = self.ring.a_producer_pos().load(Ordering::Relaxed);
            let consumer_pos = self.ring.a_consumer_pos().load(Ordering::Acquire);
            let used = producer_pos - consumer_pos;
            let free = capacity - used;

            // A record that straddles the physical end costs the dead tail
            // (an end mark the reader skips) plus the frame at index 0.
            let tail = capacity - producer_pos % capacity;
            let needed = if tail < frame { tail + frame } else { frame };

            if free < needed {
                // Backpressure: the record cannot fit without overlapping
                // unread data. Enforce the stream's policy.
                match policy {
                    RingPolicy::RejectNewest => return Err(IpcError::RingFull),
                    RingPolicy::Wait { .. } => {
                        if Instant::now() >= deadline.unwrap_or_else(Instant::now) {
                            return Err(IpcError::RingTimeout);
                        }
                        std::thread::sleep(Duration::from_micros(100));
                        continue;
                    }
                }
            }

            // Space is reserved for `frame` bytes; writing is safe. A
            // returned tail means a wrap marker was laid down instead —
            // those bytes were free, so just advance and retry at index 0.
            let consumed = write_record(self.ring.storage(), producer_pos, schema_id, payload)?;
            let advanced = if consumed == frame {
                frame
            } else {
                consumed // wrap mark; the payload lands on the next lap
            };

            // Publish: payload bytes are already written; the release
            // store of producer_pos makes them visible to the reader.
            self.ring.a_heartbeat().fetch_add(1, Ordering::AcqRel);
            self.ring
                .a_producer_pos()
                .store(producer_pos + advanced, Ordering::Release);

            if advanced != frame {
                continue; // retry the record at index 0
            }
            return Ok(());
        }
    }
}

impl Drop for RingProducer {
    fn drop(&mut self) {
        self.ring.a_alive().store(0, Ordering::Release);
    }
}

/// The single consumer handle for a ring, stamped with the generation it
/// attached at.
pub struct RingConsumer {
    ring: Arc<RingCore>,
    attached_generation: u64,
}

impl RingConsumer {
    /// Generation this view was attached at.
    pub fn attached_generation(&self) -> u64 {
        self.attached_generation
    }

    /// Dequeue one record, or `Ok(None)` when the ring is drained.
    ///
    /// Rejects the view with [`IpcError::StaleGeneration`] once the ring
    /// was re-armed after attach — the killed-producer case.
    pub fn read(&self) -> Result<Option<Record>, IpcError> {
        let current = self.ring.generation();
        if current != self.attached_generation {
            return Err(IpcError::StaleGeneration {
                attached: self.attached_generation,
                current,
            });
        }

        let capacity = self.ring.capacity();
        let storage = self.ring.storage();

        loop {
            let producer_pos = self.ring.a_producer_pos().load(Ordering::Acquire);
            let consumer_pos = self.ring.a_consumer_pos().load(Ordering::Relaxed);
            if consumer_pos == producer_pos {
                return Ok(None);
            }

            if is_end_mark(storage, consumer_pos) {
                // Wrap mark: skip the dead tail and continue at index 0.
                let tail = skip_end_mark(storage, consumer_pos);
                self.ring
                    .a_consumer_pos()
                    .store(consumer_pos + tail, Ordering::Release);
                continue;
            }

            let (consumed, schema, payload) = read_record(storage, consumer_pos)?;
            self.ring
                .a_consumer_pos()
                .store(consumer_pos + consumed, Ordering::Release);
            debug_assert!(consumed <= capacity);
            return Ok(Some(Record {
                schema_id: schema,
                payload,
            }));
        }
    }

    /// Dequeue one record **in place**: the payload is borrowed from the
    /// mapping and never copied — the zero-copy path the D4 copy-path
    /// measurements adopt for workloads where the copy is the bottleneck.
    ///
    /// Stale-generation and framing rules are [`RingConsumer::read`]'s
    /// exactly. The frame must be [`ZeroCopyFrame::commit`]ted to consume
    /// it; dropping it un-committed leaves the record in place, readable
    /// again. While the frame lives, the consumer is frozen (the borrow
    /// enforces SPSC single-reader); the producer cannot overwrite the
    /// frame because `consumer_pos` has not advanced.
    pub fn read_in_place(&self) -> Result<Option<ZeroCopyFrame<'_>>, IpcError> {
        let current = self.ring.generation();
        if current != self.attached_generation {
            return Err(IpcError::StaleGeneration {
                attached: self.attached_generation,
                current,
            });
        }

        loop {
            let producer_pos = self.ring.a_producer_pos().load(Ordering::Acquire);
            let consumer_pos = self.ring.a_consumer_pos().load(Ordering::Relaxed);
            if consumer_pos == producer_pos {
                return Ok(None);
            }

            let storage = self.ring.storage();
            if is_end_mark(storage, consumer_pos) {
                // Wrap mark: skip the dead tail and continue at index 0.
                let tail = skip_end_mark(storage, consumer_pos);
                self.ring
                    .a_consumer_pos()
                    .store(consumer_pos + tail, Ordering::Release);
                continue;
            }

            let (consumed, schema, payload_len) = read_frame_header(storage, consumer_pos)?;
            let capacity = self.ring.capacity();
            let payload_offset = (consumer_pos % capacity) as usize + 8;
            return Ok(Some(ZeroCopyFrame {
                ring: &self.ring,
                start: consumer_pos,
                consumed,
                schema,
                payload_offset,
                payload_len,
            }));
        }
    }
}

/// One record read in place: schema id plus a borrow of the payload
/// bytes, straight from the ring's mapping — no copy.
///
/// Borrow ties the frame to the consumer (`SPSC`: one reader at a time).
/// Consume with [`ZeroCopyFrame::commit`]; drop to leave the record in
/// place for a re-read. The borrow is safe because the producer can never
/// write into a frame the consumer has not committed (`consumer_pos` has
/// not advanced), and the control plane re-arms a ring only after the
/// consumer side is gone — a mid-frame re-arm would be an SPSC contract
/// violation, the very race the generation stamp exists to catch.
pub struct ZeroCopyFrame<'a> {
    ring: &'a RingCore,
    /// Monotonic position the frame was read at.
    start: u64,
    /// Total frame bytes — header, payload, padding (the wrap-skip case
    /// never reaches a frame: it loops inside `read_in_place`).
    consumed: u64,
    schema: u32,
    /// Payload offset within the record storage area.
    payload_offset: usize,
    payload_len: usize,
}

impl<'a> ZeroCopyFrame<'a> {
    /// Schema id the record was pushed under.
    pub fn schema_id(&self) -> u32 {
        self.schema
    }

    /// The payload bytes, borrowed from the mapping — never copied.
    pub fn payload(&self) -> &'a [u8] {
        // SAFETY: the mapping outlives the ring borrow (`'a`); the frame
        // was validated by `read_frame_header` (length inside the MTU,
        // frame does not straddle the ring end), so the span below lies
        // inside the record storage area. The producer cannot touch these
        // bytes until `consumer_pos` advances (commit), and the borrow
        // keeps any second reader out.
        unsafe {
            std::slice::from_raw_parts(
                self.ring
                    .mapping
                    .as_mut_ptr()
                    .add(HEADER_SIZE + self.payload_offset),
                self.payload_len,
            )
        }
    }

    /// Consume the record: publish the new consumer position so the
    /// producer may reuse the frame's bytes.
    pub fn commit(self) {
        self.ring
            .a_consumer_pos()
            .store(self.start + self.consumed, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh ring per test; unique mapping names keep tests independent.
    fn ring(tag: &str, capacity: u64, policy: RingPolicy) -> Arc<RingCore> {
        let name = format!("soryn::test::{tag}:{}", std::process::id());
        RingCore::create(
            &name,
            &RingOptions {
                capacity,
                slot_size: 4096,
                policy,
                generation: next_generation(),
            },
        )
        .expect("create ring")
    }

    /// A pushed record comes back with schema and payload intact.
    #[test]
    fn push_pop_round_trip() {
        let ring = ring("round-trip", 256, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        producer.push(schema_id::ENVELOPE, b"hello shm").unwrap();
        let record = consumer.read().expect("read").expect("a record");
        assert_eq!(record.schema_id, schema_id::ENVELOPE);
        assert_eq!(record.payload, b"hello shm");

        // A drained ring reads empty, not error.
        assert!(consumer.read().expect("drained").is_none());
    }

    /// Records survive wrapping around the physical end: the ring is
    /// pushed and drained in turn (positions keep advancing, so writes
    /// wrap), then a backlog that fits is pushed and drained in order.
    #[test]
    fn records_survive_the_wrap() {
        let ring = ring("wrap", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        // Push/drain pairs: total written far exceeds the 128-byte ring,
        // so producer writes wrap many times over.
        for seq in 0u32..24 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
            let record = consumer.read().expect("read").expect("a record");
            assert_eq!(record.payload, seq.to_be_bytes());
        }
        // A bounded backlog (5 × 16-byte frames = 80 ≤ 128) drains in order.
        for seq in 0u32..5 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
        }
        for seq in 0u32..5 {
            let record = consumer.read().expect("read").expect("a record");
            assert_eq!(record.payload, seq.to_be_bytes());
        }
        assert!(consumer.read().expect("drained").is_none());
    }

    /// Mixed record sizes still wrap and read back in order, including a
    /// backlog that forces a wrapping write mid-stream.
    #[test]
    fn mixed_sizes_survive_the_wrap() {
        let ring = ring("mixed", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        // Interleaved: frames of varying size, writes wrap, reads stay
        // in order.
        for seq in 0u32..12 {
            let len = (seq as usize * 7) % 40;
            producer
                .push(schema_id::ENVELOPE, &vec![seq as u8; len])
                .unwrap();
            let record = consumer.read().expect("read").expect("a record");
            assert_eq!(record.payload, vec![seq as u8; len]);
        }
        // Backlog whose total frame size crosses the physical end: lens
        // 0,7,14,21 → frames 8+16+24+32 = 80, pushed from a position where
        // the tail runs out mid-frame.
        for seq in 0u32..4 {
            let len = (seq as usize * 7) % 40;
            producer
                .push(schema_id::ENVELOPE, &vec![seq as u8; len])
                .unwrap();
        }
        for seq in 0u32..4 {
            let len = (seq as usize * 7) % 40;
            let record = consumer.read().expect("read").expect("a record");
            assert_eq!(record.payload, vec![seq as u8; len]);
        }
        assert!(consumer.read().expect("drained").is_none());
    }

    /// RejectNewest refuses the newest record when the ring is full; the
    /// stream's history stays readable.
    #[test]
    fn reject_newest_policy_refuses_when_full() {
        let ring = ring("reject-full", 64, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        // 64-byte ring: 8-byte payloads cost 16-byte frames, so exactly
        // four records fill it.
        for seq in 0u32..4 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
        }
        assert!(matches!(
            producer.push(schema_id::ENVELOPE, b"one too many"),
            Err(IpcError::RingFull)
        ));

        // History intact: the four accepted records read back in order.
        for seq in 0u32..4 {
            let record = consumer.read().expect("read").expect("a record");
            assert_eq!(record.payload, seq.to_be_bytes());
        }
    }

    /// Wait policy blocks until a consumer drains, then succeeds.
    #[test]
    fn wait_policy_blocks_until_space_frees() {
        let ring = ring(
            "wait-drain",
            64,
            RingPolicy::Wait {
                timeout: Duration::from_secs(10),
            },
        );
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        // Fill the ring (4 × 16-byte frames = 64 bytes exactly).
        for seq in 0u32..4 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
        }

        // From another thread, a Wait-policy push must eventually succeed
        // where Reject would fail — the main thread drains to free space.
        let producer_thread = {
            let ring = ring.clone();
            std::thread::spawn(move || {
                let producer = ring.create_producer();
                producer
                    .push(schema_id::ENVELOPE, b"late arrival")
                    .expect("wait-policy push succeeds once space frees")
            })
        };
        let mut drained = Vec::new();
        for _ in 0..5 {
            match consumer.read().expect("read") {
                Some(record) => drained.push(record),
                None => std::thread::sleep(Duration::from_micros(500)),
            }
        }
        producer_thread.join().expect("producer thread");
        // "late arrival" (12 bytes, 24-byte frame) needs two drained
        // records' worth of space; whatever the interleaving, it must be
        // in the ring or already drained.
        let seen_late = drained.iter().any(|r| r.payload == b"late arrival");
        assert!(seen_late || drained.len() < 5, "drain made progress");
    }

    /// Wait policy with no consumer and a short deadline fails loudly.
    #[test]
    fn wait_policy_times_out() {
        let ring = ring(
            "wait-timeout",
            64,
            RingPolicy::Wait {
                timeout: Duration::from_millis(50),
            },
        );
        let producer = ring.create_producer();
        for seq in 0u32..4 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
        }
        assert!(matches!(
            producer.push(schema_id::ENVELOPE, b"blocked"),
            Err(IpcError::RingTimeout)
        ));
    }

    /// Policies are per stream: two rings, two behaviors.
    #[test]
    fn policies_are_per_stream() {
        let rejecting = ring("policy-reject", 64, RingPolicy::RejectNewest);
        let waiting = ring(
            "policy-wait",
            64,
            RingPolicy::Wait {
                timeout: Duration::from_millis(50),
            },
        );
        assert_eq!(rejecting.policy(), RingPolicy::RejectNewest);
        assert_eq!(
            waiting.policy(),
            RingPolicy::Wait {
                timeout: Duration::from_millis(50)
            }
        );
    }

    /// A killed producer (no drop) leaves stale views rejected after a
    /// re-arm: the consumer's generation no longer matches the ring's.
    #[test]
    fn killed_producer_rearm_rejects_stale_generation() {
        let ring = ring("stale-gen", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();
        let attached = consumer.attached_generation();
        assert_eq!(attached, ring.generation());

        producer.push(schema_id::ENVELOPE, b"dying words").unwrap();

        // The producer is killed — not dropped: forget it, leaking the
        // handle exactly as an abrupt process death would.
        std::mem::forget(producer);
        assert!(
            ring.producer_alive(),
            "a killed producer never cleared the alive flag"
        );
        let heartbeat_at_death = ring.heartbeat();
        assert!(
            heartbeat_at_death >= 2,
            "attach and push both published heartbeats"
        );

        // The control plane confirms the death and re-arms the ring.
        let old_generation = ring.rearm();
        assert_eq!(old_generation, attached);
        assert_eq!(ring.generation(), attached + 1);

        // The stale view refuses every read instead of trusting the ring.
        assert!(matches!(
            consumer.read(),
            Err(IpcError::StaleGeneration { attached, current })
                if attached == old_generation && current == old_generation + 1
        ));

        // A fresh consumer attaches at the new generation and reads clean.
        let fresh = ring.create_consumer();
        assert!(fresh.read().expect("fresh view").is_none());

        // The heartbeat froze at death; the re-arm reset it together with
        // the positions — a fresh pair starts with a clean pulse.
        assert_eq!(ring.heartbeat(), 0);
    }

    /// A graceful producer drop clears the alive flag; the heartbeat
    /// stays readable for forensics.
    #[test]
    fn graceful_producer_drop_clears_alive() {
        let ring = ring("graceful-drop", 128, RingPolicy::RejectNewest);
        {
            let producer = ring.create_producer();
            assert!(ring.producer_alive());
            producer.push(schema_id::ENVELOPE, b"x").unwrap();
            assert!(ring.heartbeat() >= 2); // attach + push
        }
        assert!(!ring.producer_alive());
    }

    /// Payloads over the MTU are refused through the producer surface.
    #[test]
    fn producer_enforces_the_mtu() {
        let ring = ring("mtu", 64, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        assert!(matches!(
            producer.push(schema_id::ENVELOPE, &[0u8; 100]),
            Err(IpcError::RingPayloadTooLarge { .. })
        ));
    }

    /// The runtime no-pointer scan passes on a healthy ring and catches a
    /// planted pointer-sized word aimed into the mapping.
    #[test]
    fn layout_no_pointer_scan() {
        let ring = ring("no-pointers", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();
        producer.push(schema_id::ENVELOPE, b"scan me").unwrap();
        let _ = consumer.read().expect("read");
        ring.assert_no_pointers()
            .expect("no pointers in a healthy ring");

        // Control: plant a word pointing into the mapping itself — the
        // scan must catch it, proving it can actually fail.
        let base = ring.mapping.as_mut_ptr() as usize;
        ring.plant_word(80, (base + 64) as u64);
        assert!(matches!(
            ring.assert_no_pointers(),
            Err(IpcError::MappingFault(_))
        ));
    }

    /// A mapping that is not a soryn ring is refused at attach.
    #[test]
    fn attach_rejects_non_ring_mappings() {
        let name = format!("soryn::test::not-a-ring:{}", std::process::id());
        let mut mapping = ShmMapping::create(&name, 256).expect("create plain mapping");
        mapping.as_bytes_mut()[0..4].copy_from_slice(&0xFFFF_FFFFu32.to_ne_bytes());
        // Open validates the header itself: a non-ring mapping is refused.
        assert!(matches!(
            RingCore::open(&name),
            Err(IpcError::MappingFault(_))
        ));
    }

    /// Zero-copy read: the payload borrowed from the mapping is byte-for-
    /// byte what was pushed, and commit consumes the record.
    #[test]
    fn zero_copy_read_round_trip() {
        let ring = ring("zero-copy", 256, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        let payload: Vec<u8> = (0..100u32).map(|i| (i * 7 % 251) as u8).collect();
        producer.push(schema_id::SEARCH, &payload).unwrap();

        let frame = consumer.read_in_place().expect("read").expect("a frame");
        assert_eq!(frame.schema_id(), schema_id::SEARCH);
        assert_eq!(frame.payload(), &payload[..]);
        frame.commit();

        // Committed: the ring drains, not re-serves.
        assert!(consumer.read().expect("drained").is_none());
        assert!(consumer.read_in_place().expect("empty").is_none());
    }

    /// A zero-copy frame dropped without commit leaves the record in
    /// place: the next read returns it again.
    #[test]
    fn uncommitted_zero_copy_frame_is_re_readable() {
        let ring = ring("uncommitted", 256, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        producer.push(schema_id::ENVELOPE, b"still here").unwrap();
        {
            let frame = consumer.read_in_place().expect("read").expect("frame");
            assert_eq!(frame.payload(), b"still here");
            // Dropped without commit.
        }

        let record = consumer.read().expect("read").expect("a record");
        assert_eq!(record.payload, b"still here");
    }

    /// After commit the next record (if any) is read in order.
    #[test]
    fn zero_copy_frames_read_in_order() {
        let ring = ring("zc-order", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();

        for seq in 0u32..5 {
            producer
                .push(schema_id::ENVELOPE, &seq.to_be_bytes())
                .unwrap();
        }
        for seq in 0u32..5 {
            let frame = consumer.read_in_place().expect("read").expect("frame");
            assert_eq!(frame.payload(), seq.to_be_bytes());
            frame.commit();
        }
        assert!(consumer.read_in_place().expect("drained").is_none());
    }

    /// A consumer attached before a re-arm rejects zero-copy reads with
    /// the same typed staleness the copied read path uses.
    #[test]
    fn zero_copy_read_rejects_stale_generation() {
        let ring = ring("zc-stale", 128, RingPolicy::RejectNewest);
        let producer = ring.create_producer();
        let consumer = ring.create_consumer();
        let attached = consumer.attached_generation();

        std::mem::forget(producer);
        ring.rearm();

        match consumer.read_in_place() {
            Err(IpcError::StaleGeneration {
                attached: observed, ..
            }) => {
                assert_eq!(
                    observed, attached,
                    "rejection cites the generation the view attached at"
                );
            }
            Err(other) => panic!("expected stale-generation rejection, got {other}"),
            Ok(Some(_)) => panic!("expected stale-generation rejection, got a frame"),
            Ok(None) => panic!("expected stale-generation rejection, got an empty ring"),
        }
    }
}
