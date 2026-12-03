/*
 * SORYN filter-port protocol (stage-3 D4 — the pinned D5 contract).
 *
 * The single source of truth for the wire format between the D5 kernel
 * minifilter (the communication-port SERVER) and this crate's broker
 * (the filter-port CLIENT). The C driver consumes this header BY
 * REFERENCE — soryn/driver includes it; it is never copied — and the
 * Rust mirror in crates/soryn-broker/src/port_protocol.rs is
 * compile-pinned against it with static size assertions.
 *
 * Message-version rule (additive-only, mirrors the house proto rule):
 * - Field numbers/offsets within a version are immutable. New fields are
 *   appended at the END of a message and the version counter bumps by
 *   one (MINOR).
 * - Any change that moves, removes, or re-types an existing field is a
 *   breaking change: it bumps MAJOR and re-baselines the protocol. The
 *   broker and the driver exchange SORYN_PORT_MESSAGE_VERSION in the
 *   hello exchange and refuse to talk across a MAJOR mismatch (typed
 *   refusal, logged), because a misread kernel message is memory
 *   corruption, not a protocol error.
 * - The driver validates EVERY broker->driver message as untrusted
 *   (bounded lengths, known action codes, NUL-terminated paths). The
 *   broker applies the same discipline to driver->broker messages.
 * - Messages are bounded: the driver's pending queue drops (counted)
 *   rather than growing without bound; the broker treats an unknown
 *   message version by dropping the message and logging, never by
 *   guessing an offset.
 *
 * Kernel rules this contract encodes (spec D5): NonPagedPoolNx for
 * every buffer that crosses the port, PASSIVE_LEVEL-only communication,
 * finite timeouts on every send with timeout/disconnect/cancel treated
 * as normal outcomes, and no CRT.
 */

#ifndef SORYN_PORT_PROTOCOL_H
#define SORYN_PORT_PROTOCOL_H

#ifdef __cplusplus
extern "C" {
#endif

/* Protocol version: MAJOR<<8 | MINOR. Breaking = MAJOR bump (new
 * baseline); appended fields = MINOR bump. The hello exchange refuses
 * a MAJOR mismatch. */
#define SORYN_PORT_PROTOCOL_MAJOR 1
#define SORYN_PORT_PROTOCOL_MINOR 0
#define SORYN_PORT_PROTOCOL_VERSION ((SORYN_PORT_PROTOCOL_MAJOR << 8) | SORYN_PORT_PROTOCOL_MINOR)

/* Message kinds. Additive: new kinds append below, never renumber. */
typedef enum _SORYN_PORT_MESSAGE_KIND {
    SORYN_PORT_MSG_UNSPECIFIED = 0, /* never sent; zero-value discipline */
    SORYN_PORT_MSG_HELLO       = 1, /* driver -> broker, once per connection */
    SORYN_PORT_MSG_FILE_EVENT  = 2, /* driver -> broker, the event stream */
    SORYN_PORT_MSG_SUBSCRIBE   = 3, /* broker -> driver, path filters */
    SORYN_PORT_MSG_PING        = 4  /* either -> other, liveness */
} SORYN_PORT_MESSAGE_KIND;

/* What happened to the file. Mirrors soryn.broker.v1 FileAction
 * (additive in both places, same order); new actions append. */
typedef enum _SORYN_PORT_FILE_ACTION {
    SORYN_PORT_FILE_ACTION_UNSPECIFIED = 0,
    SORYN_PORT_FILE_ACTION_CREATED     = 1,
    SORYN_PORT_FILE_ACTION_MODIFIED    = 2,
    SORYN_PORT_FILE_ACTION_DELETED     = 3,
    SORYN_PORT_FILE_ACTION_RENAMED     = 4
} SORYN_PORT_FILE_ACTION;

/*
 * Bounded path capacity, in characters INCLUDING the NUL terminator.
 * The driver copies the path into nonpaged storage and enforces this
 * bound before sending; the broker refuses any message whose path is
 * not NUL-terminated within the bound (input validated as untrusted).
 * Paths are UTF-16LE, the native NT user-path form.
 */
#define SORYN_PORT_MAX_PATH 1024

/*
 * Driver -> broker file event, packed(1) so the C driver and the Rust
 * mirror agree byte-for-byte over the port. fixed-width fields only:
 * the wire carries no pointers and no long/ssize_t.
 */
#pragma pack(push, 1)
typedef struct _SORYN_PORT_FILE_EVENT {
    unsigned long long Sequence;  /* per-driver monotonic; gaps mean drops */
    unsigned long long Usn;       /* NTFS USN record the event came from */
    unsigned long long TimestampMs;/* driver clock at event time */
    unsigned long long ParentFrn; /* parent file reference number */
    unsigned long long Frn;       /* file reference number (the file id) */
    unsigned short Kind;          /* SORYN_PORT_MESSAGE_KIND, one of the above */
    unsigned short Action;        /* SORYN_PORT_FILE_ACTION */
    unsigned short PathLength;    /* characters (not bytes), excluding NUL */
    unsigned short Reserved;      /* zero; padding discipline */
    unsigned short Path[SORYN_PORT_MAX_PATH]; /* UTF-16LE, NUL-terminated */
} SORYN_PORT_FILE_EVENT, *PSORYN_PORT_FILE_EVENT;
#pragma pack(pop)

/* Compile-time structural assertions (kept in the header so every
 * consumer inherits them). */
typedef char soryn_port_static_assert_path_is_2k[(2 * SORYN_PORT_MAX_PATH) == 2048 ? 1 : -1];

#ifdef __cplusplus
}
#endif

#endif /* SORYN_PORT_PROTOCOL_H */
