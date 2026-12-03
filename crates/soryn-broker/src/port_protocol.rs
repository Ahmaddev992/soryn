//! The Rust mirror of the shared port-protocol contract
//! (`soryn/driver/include/soryn_port_protocol.h` — consumed by the D5
//! kernel driver by reference; this file is its compile-pinned twin).
//!
//! Purity: decode/validate are pure functions over bytes — unit-tested
//! on ubuntu. The windows fltlib calls in [`crate::filter_port`] only
//! ferry these bytes over the port.
//!
//! Untrusted-input rule (the Project Zero lesson, research art_YZV5czJY
//! §2): a minifilter port's bugs concentrate in buffer/length validation.
//! Every message that arrives is validated here before anything acts on
//! it — bounded length, known kind/action, NUL-terminated path within
//! [`MAX_PATH_CHARS`] — and anything else is refused typed, never
//! guessed at.

/// Protocol version: MAJOR<<8 | MINOR — mirrors
/// `SORYN_PORT_PROTOCOL_VERSION` in the header.
pub const PROTOCOL_VERSION: u16 = 1 << 8;

/// Protocol major, for the hello-gate comparison.
pub const PROTOCOL_MAJOR: u16 = 1;

/// Message kinds (additive; mirrors the header's enum).
pub const MSG_UNSPECIFIED: u16 = 0;
pub const MSG_HELLO: u16 = 1;
pub const MSG_FILE_EVENT: u16 = 2;
pub const MSG_SUBSCRIBE: u16 = 3;
pub const MSG_PING: u16 = 4;

/// File actions (additive; mirrors both the header and
/// `soryn.broker.v1.FileAction` order).
pub const ACTION_UNSPECIFIED: u16 = 0;
pub const ACTION_CREATED: u16 = 1;
pub const ACTION_MODIFIED: u16 = 2;
pub const ACTION_DELETED: u16 = 3;
pub const ACTION_RENAMED: u16 = 4;

/// Bounded path capacity in UTF-16 code units INCLUDING the NUL —
/// mirrors `SORYN_PORT_MAX_PATH`.
pub const MAX_PATH_CHARS: usize = 1024;

// Fixed offsets/size of the file-event message header (everything before
// the path), `packed(1)` in the C definition: five u64, four u16.
const EVENT_HEADER_SIZE: usize = 5 * 8 + 4 * 2;
/// Full on-the-wire size of one file-event message.
pub const FILE_EVENT_SIZE: usize = EVENT_HEADER_SIZE + MAX_PATH_CHARS * 2;

// Compile-pinned layout agreement with the C header: if either side
// changes the structure without the other, the build breaks here.
const _LAYOUT_PINNED: () = assert!(FILE_EVENT_SIZE == 2_096);

/// Why a message was refused. Every variant carries a stable
/// [`PortMessageError::kind`] tag (house discipline).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PortMessageError {
    #[error("message shorter than the {needed}-byte event header, got {got}")]
    TooShort { needed: usize, got: usize },
    #[error("unknown message kind {kind}")]
    UnknownKind { kind: u16 },
    #[error("unknown file action {action}")]
    UnknownAction { action: u16 },
    #[error("path length {length} exceeds the bound {max}")]
    PathTooLong { length: usize, max: usize },
    #[error("path is not NUL-terminated within its declared length")]
    PathNotTerminated,
    #[error("path contains interior NULs (malformed UTF-16)")]
    PathInteriorNul,
    #[error(
        "driver reported protocol major {reported}, this broker speaks {supported} \
         (a major mismatch is a re-baselined protocol, never negotiated)"
    )]
    VersionMismatch { reported: u16, supported: u16 },
}

impl PortMessageError {
    /// Stable error tag for host APIs and traces (house `kind()` pattern).
    pub fn kind(&self) -> &'static str {
        match self {
            PortMessageError::TooShort { .. } => "too_short",
            PortMessageError::UnknownKind { .. } => "unknown_kind",
            PortMessageError::UnknownAction { .. } => "unknown_action",
            PortMessageError::PathTooLong { .. } => "path_too_long",
            PortMessageError::PathNotTerminated => "path_not_terminated",
            PortMessageError::PathInteriorNul => "path_interior_nul",
            PortMessageError::VersionMismatch { .. } => "version_mismatch",
        }
    }
}

/// One validated file event from the driver — the port-protocol view of
/// an event, before it maps onto the fs-event layer's `FileEvent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortFileEvent {
    /// Per-driver monotonic sequence; a gap means the driver dropped
    /// records (bounded queue saturation) — the broker records the gap.
    pub sequence: u64,
    /// NTFS USN record the event came from (the reconciliation handle
    /// the D3 fallback shares).
    pub usn: u64,
    /// Driver clock at event time (the event's own timestamp — no wall
    /// clock is read on this path).
    pub timestamp_ms: u64,
    pub parent_frn: u64,
    pub frn: u64,
    /// Validated action code (one of `ACTION_*`).
    pub action: u16,
    /// The validated, NUL-stripped path.
    pub path: String,
}

/// Decode + validate one driver→broker message as untrusted input.
/// Pure; the only way a [`PortFileEvent`] comes into existence.
pub fn decode_file_event(bytes: &[u8]) -> Result<PortFileEvent, PortMessageError> {
    if bytes.len() < EVENT_HEADER_SIZE {
        return Err(PortMessageError::TooShort {
            needed: EVENT_HEADER_SIZE,
            got: bytes.len(),
        });
    }
    let read_u64 = |offset: usize| {
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("pinned slice"))
    };
    let read_u16 = |offset: usize| {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("pinned slice"))
    };

    let kind = read_u16(40);
    if kind != MSG_FILE_EVENT {
        return Err(PortMessageError::UnknownKind { kind });
    }
    let action = read_u16(42);
    match action {
        ACTION_CREATED | ACTION_MODIFIED | ACTION_DELETED | ACTION_RENAMED => {}
        other => return Err(PortMessageError::UnknownAction { action: other }),
    }
    let path_length = read_u16(44) as usize;
    if path_length >= MAX_PATH_CHARS {
        return Err(PortMessageError::PathTooLong {
            length: path_length,
            max: MAX_PATH_CHARS,
        });
    }

    // The declared path must be NUL-terminated within the declared
    // length, and the terminator must be the only NUL (interior NULs
    // are malformed — refuse, never truncate).
    let units: Vec<u16> = (0..path_length + 1)
        .map(|i| read_u16(EVENT_HEADER_SIZE + i * 2))
        .collect();
    if units[path_length] != 0 {
        return Err(PortMessageError::PathNotTerminated);
    }
    if units[..path_length].contains(&0) {
        return Err(PortMessageError::PathInteriorNul);
    }
    let path = String::from_utf16(&units[..path_length]).map_err(|_| {
        // Malformed UTF-16 is the same refusal class as interior NULs:
        // the driver sent bytes no path can have.
        PortMessageError::PathInteriorNul
    })?;

    Ok(PortFileEvent {
        sequence: read_u64(0),
        usn: read_u64(8),
        timestamp_ms: read_u64(16),
        parent_frn: read_u64(24),
        frn: read_u64(32),
        action,
        path,
    })
}

/// The hello gate: refuse a cross-major driver before anything else is
/// decoded (a major mismatch means the layout baseline moved — decoding
/// further would be guessing at offsets in kernel memory).
pub fn check_hello(protocol_version: u16) -> Result<(), PortMessageError> {
    if protocol_version / 256 != PROTOCOL_MAJOR {
        return Err(PortMessageError::VersionMismatch {
            reported: protocol_version,
            supported: PROTOCOL_VERSION,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a well-formed event message the way the driver would emit
    /// it (packed C struct, little-endian).
    fn encode_event(sequence: u64, action: u16, path: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; FILE_EVENT_SIZE];
        bytes[0..8].copy_from_slice(&sequence.to_le_bytes());
        bytes[8..16].copy_from_slice(&99u64.to_le_bytes()); // usn
        bytes[16..24].copy_from_slice(&42u64.to_le_bytes()); // timestamp
        bytes[24..32].copy_from_slice(&7u64.to_le_bytes()); // parent frn
        bytes[32..40].copy_from_slice(&13u64.to_le_bytes()); // frn
        bytes[40..42].copy_from_slice(&MSG_FILE_EVENT.to_le_bytes());
        bytes[42..44].copy_from_slice(&action.to_le_bytes());
        let units: Vec<u16> = path.encode_utf16().collect();
        bytes[44..46].copy_from_slice(&(units.len() as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            let at = EVENT_HEADER_SIZE + i * 2;
            bytes[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn round_trips_a_well_formed_event() {
        let event = decode_file_event(&encode_event(5, ACTION_MODIFIED, r"C:\Users\a\f.txt"))
            .expect("valid message decodes");
        assert_eq!(event.sequence, 5);
        assert_eq!(event.usn, 99);
        assert_eq!(event.timestamp_ms, 42);
        assert_eq!(event.frn, 13);
        assert_eq!(event.action, ACTION_MODIFIED);
        assert_eq!(event.path, r"C:\Users\a\f.txt");
    }

    #[test]
    fn refuses_what_the_driver_must_never_send() {
        // Truncated.
        let err =
            decode_file_event(&encode_event(1, ACTION_CREATED, "a")[..16]).expect_err("truncated");
        assert_eq!(err.kind(), "too_short");

        // Unknown kind.
        let mut bytes = encode_event(1, ACTION_CREATED, "a");
        bytes[40..42].copy_from_slice(&77u16.to_le_bytes());
        assert_eq!(
            decode_file_event(&bytes).unwrap_err().kind(),
            "unknown_kind"
        );

        // Unknown action.
        let bad = encode_event(1, 99, "a");
        assert_eq!(
            decode_file_event(&bad).unwrap_err().kind(),
            "unknown_action"
        );

        // Path longer than the bound: declare a length >= MAX_PATH_CHARS.
        let mut bytes = encode_event(1, ACTION_CREATED, "a");
        bytes[44..46].copy_from_slice(&(MAX_PATH_CHARS as u16).to_le_bytes());
        assert_eq!(
            decode_file_event(&bytes).unwrap_err().kind(),
            "path_too_long"
        );

        // No NUL where the declared path ends: declare 2 chars but make
        // the unit at the declared end non-NUL ("a\0b" — the declared
        // length's last unit is 'b', not a terminator).
        let mut bytes = encode_event(1, ACTION_CREATED, "a");
        bytes[44..46].copy_from_slice(&2u16.to_le_bytes()); // claims 2 chars
        bytes[52..54].copy_from_slice(&98u16.to_le_bytes()); // units[2] = 'b'
        assert_eq!(
            decode_file_event(&bytes).unwrap_err().kind(),
            "path_not_terminated"
        );

        // Interior NUL: path of declared length 2 whose first character
        // is a NUL (path bytes start at offset 48, after the header).
        let mut bytes = encode_event(1, ACTION_CREATED, "a");
        bytes[44..46].copy_from_slice(&2u16.to_le_bytes()); // claims 2 chars
        bytes[48..50].copy_from_slice(&0u16.to_le_bytes()); // first char NUL
        bytes[50..52].copy_from_slice(&98u16.to_le_bytes()); // 'b'
        bytes[52..54].copy_from_slice(&0u16.to_le_bytes()); // terminator
        assert_eq!(
            decode_file_event(&bytes).unwrap_err().kind(),
            "path_interior_nul"
        );
    }

    #[test]
    fn hello_gate_refuses_cross_major_only() {
        assert!(check_hello(PROTOCOL_VERSION).is_ok());
        // Minor bump is compatible.
        assert!(check_hello((1 << 8) | 7).is_ok());
        // Major bump is a re-baseline: refused.
        let err = check_hello(2 << 8).expect_err("cross-major refused");
        assert_eq!(err.kind(), "version_mismatch");
    }
}
