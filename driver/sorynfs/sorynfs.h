/*
 * sorynfs.h — internal shared declarations for the SORYN minifilter
 * (stage-3 D5).
 *
 * The driver is the filter-communication-port SERVER; the user-mode
 * broker (D4) is the client. The wire contract is
 * ../include/soryn_port_protocol.h — consumed by reference, never
 * copied (the pinned D4/D5 contract). The Rust mirror lives in
 * crates/soryn-broker/src/port_protocol.rs.
 *
 * Kernel rules (Blueprint toolchain spec): short callbacks, IRQL
 * discipline, NonPagedPoolNx on every buffer elevated-IRQL paths may
 * touch, bounded and versioned messages, no CRT, no exceptions, all
 * broker->driver input validated as untrusted.
 */

#ifndef SORYNFS_INTERNAL_H
#define SORYNFS_INTERNAL_H

#include <fltKernel.h>
#include <dontuse.h>

#include "soryn_port_protocol.h"

/* Pool tag for every driver allocation. */
#define SORYNFS_TAG 'nfrS'

/* Port name the broker connects to by (matches the broker's
 * default filter-port name, soryn-broker crate). */
#define SORYNFS_PORT_NAME L"\\soryn-fs"

/* Pending-queue depth: bounded by construction. Each slot is one
 * SORYN_PORT_FILE_EVENT (~2 KiB) preallocated at DriverEntry from
 * NonPagedPoolNx — enqueue never allocates, so filter callbacks stay
 * short and IRQL-safe. Saturation drops are counted, never silent. */
#define SORYNFS_QUEUE_CAPACITY 256

/* Finite send timeout: 1 second, relative (negative = relative to the
 * current time, in 100 ns units). Every FltSendMessage carries this;
 * timeout, disconnect, and cancel are normal outcomes. */
#define SORYNFS_SEND_TIMEOUT_100NS (((LONGLONG)-1) * 10 * 1000 * 1000)

/* 100 ms, relative — the unload poll interval. */
#define SORYNFS_100MS_100NS (((LONGLONG)-1) * 1000 * 1000)

/* Event-message fixed header: five u64 + four u16 before the path
 * (the packed wire layout the contract pins — see the header's
 * SORYN_PORT_FILE_EVENT). */
#define SORYNFS_EVENT_HEADER_SIZE (5 * 8 + 4 * 2)

/* Driver logging: the WDK's traced print, gated to the IHV driver
 * bucket. No CRT — DbgPrintEx is the sanctioned kernel path. */
#define SOR_LOG(format, ...) \
    DbgPrintEx(DPFLTR_IHVDRIVER_ID, DPFLTR_INFO_LEVEL, "[sorynfs] " format "\n", __VA_ARGS__)

/* Slot lifecycle: Free -> Full (popped by a drain worker) -> InFlight
 * (the send owns it) -> Free. Guarded by QueueLock. */
#define SORYNFS_SLOT_FREE 0
#define SORYNFS_SLOT_FULL 1
#define SORYNFS_SLOT_IN_FLIGHT 2

/* One global state object — a single-instance dev driver. The client
 * port and its connection flag are guarded by ClientMutex (every user
 * runs at PASSIVE_LEVEL); the pending ring by QueueLock. Holding
 * ClientMutex across a bounded FltSendMessage serializes sends against
 * DisconnectNotifyCallback's FltCloseClientPort, so the client-port
 * pointer is never dereferenced after disconnect (the documented
 * lifetime rule) — simple to review, provably race-free. */
typedef struct _SORYNFS_STATE {
    PFLT_FILTER Filter;
    PFLT_PORT ServerPort;
    UNICODE_STRING PortName;

    FAST_MUTEX ClientMutex;
    PFLT_PORT ClientPort;       /* valid only while ClientConnected */
    BOOLEAN ClientConnected;
    volatile LONG Unloading;    /* interlocked: set by unload, read by enqueue */

    KSPIN_LOCK QueueLock;       /* guards Slots/SlotState/NextScan */
    PSORYN_PORT_FILE_EVENT Slots;   /* preallocated, NonPagedPoolNx */
    PUCHAR SlotState;
    ULONG Capacity;
    ULONG NextScan;

    /* Counters — every drop/refusal is counted, never silent. Read
     * racily for logging; each writer uses interlocked ops. */
    volatile LONG Dropped;      /* queue-saturation + unload drops */
    volatile LONG Truncated;    /* paths over the protocol bound */
    volatile LONG FailedSends;  /* timeout/disconnect/cancel outcomes */
    volatile LONG Refused;      /* broker->driver messages refused */
    volatile LONG64 Sequence;   /* per-driver monotonic event id */
    volatile LONG ActiveWorkers; /* drain workers running (unload quiescence gate) */
    volatile LONG DrainQueued;  /* 1 while a drain work item is queued */
    WORK_QUEUE_ITEM DrainWorkItem; /* static, initialized at DriverEntry */
} SORYNFS_STATE, *PSORYNFS_STATE;

extern SORYNFS_STATE g_SorynFs;

/* sorynfs.c — entry, callbacks, event capture. */
NTSTATUS
SorynFsRecordEvent(
    _In_ USHORT Action,
    _In_ PFLT_FILE_NAME_INFORMATION NameInfo
    );

/* sorynfs_queue.c — bounded ring + worker drain + port sends. */
VOID
SorynFsQueueInit(
    VOID
    );

BOOLEAN
SorynFsKickDrain(
    VOID
    );

VOID
SorynFsQueueDrain(
    VOID
    );

#endif /* SORYNFS_INTERNAL_H */
