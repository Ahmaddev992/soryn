/*
 * sorynfs_queue.c — the bounded pending ring and the worker drain
 * (stage-3 D5).
 *
 * The rule the spec pins: filter callbacks NEVER block and NEVER
 * communicate. A pre/post-op callback fills one preallocated nonpaged
 * slot (no allocation on the hot path) and kicks the drain work item;
 * a system worker thread at PASSIVE_LEVEL does the only communication
 * — FltSendMessage with the contract's finite timeout, where timeout,
 * disconnect, and cancel are normal outcomes and a failed send IS the
 * cancellation path (there is no kernel-side reply-cancel).
 *
 * Locking:
 *  - QueueLock (spin, DISPATCH_LEVEL): slot states and the ring scan.
 *    Never held across a wait — the send runs WITHOUT it.
 *  - ClientMutex (fast mutex, PASSIVE_LEVEL): the client-port pointer
 *    and the send loop. Holding it across a bounded send serializes
 *    against DisconnectNotifyCallback's FltCloseClientPort, so the
 *    client-port pointer is never dereferenced after disconnect.
 *
 * Bounded by construction: fixed slot count, drop-on-saturation,
 * counted. No dynamic allocation after DriverEntry. The drain work
 * item is statically initialized and self-deduplicated (DrainQueued),
 * so concurrent kicks collapse into one queued worker.
 */

#include "sorynfs.h"

/* Forward: the drain worker (queued via the static work item). */
static VOID
SorynFsDrainWorker(
    _In_ PVOID Parameter
    );

/*
 * One-time initialization of the queue's static state (the work item
 * and its bookkeeping). Called from DriverEntry before the filter
 * registers; no allocation, no I/O.
 */
VOID
SorynFsQueueInit(
    VOID
    )
{
    ExInitializeWorkItem(&g_SorynFs.DrainWorkItem, SorynFsDrainWorker, NULL);
    g_SorynFs.DrainQueued = 0;
}

/*
 * Queue-drain entry for unload: kick the drain worker so pending
 * slots are sent (or dropped, counted) while unload waits below.
 */
VOID
SorynFsQueueDrain(
    VOID
    )
{
    (VOID)SorynFsKickDrain();
}

/*
 * Record one observed file event: fill a free slot, mark it full,
 * count the drop when the queue is saturated. Runs in the filter
 * callback (possibly above PASSIVE_LEVEL) — allocation-free,
 * communication-free, wait-free. The copy runs under the queue's
 * spin lock: bounded (one ~2 KiB slot, nonpaged — no fault possible),
 * so the DISPATCH_LEVEL hold is short and safe.
 */
NTSTATUS
SorynFsRecordEvent(
    _In_ USHORT Action,
    _In_ PFLT_FILE_NAME_INFORMATION NameInfo
    )
{
    ULONG copyUnits;
    KIRQL oldIrql;
    ULONG i;
    ULONG found = SORYNFS_QUEUE_CAPACITY;

    if (g_SorynFs.Unloading != 0) {
        /* Unload in progress: the queue is being flushed; dropping is
         * the correct, counted outcome. */
        InterlockedIncrement(&g_SorynFs.Dropped);
        return STATUS_SUCCESS;
    }

    /* Path bound (characters including the NUL, the contract's rule):
     * a longer path cannot be represented on the wire. Counted as a
     * truncation AND a drop — the broker's reconciliation (D3), not
     * the driver, owns correctness of a missed event. */
    copyUnits = (ULONG)(NameInfo->Name.Length / sizeof(WCHAR));
    if (copyUnits + 1 > SORYN_PORT_MAX_PATH) {
        InterlockedIncrement(&g_SorynFs.Truncated);
        InterlockedIncrement(&g_SorynFs.Dropped);
        return STATUS_SUCCESS;
    }

    KeAcquireSpinLock(&g_SorynFs.QueueLock, &oldIrql);

    /* Find a free slot (ring scan from NextScan, bounded by Capacity). */
    for (i = 0; i < g_SorynFs.Capacity; i++) {
        ULONG index = g_SorynFs.NextScan;
        g_SorynFs.NextScan = (g_SorynFs.NextScan + 1) % g_SorynFs.Capacity;
        if (g_SorynFs.SlotState[index] == SORYNFS_SLOT_FREE) {
            found = index;
            break;
        }
    }

    if (found == SORYNFS_QUEUE_CAPACITY) {
        /* Saturation: drop, counted — never grow the queue, never
         * block the file-system path. */
        KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);
        InterlockedIncrement(&g_SorynFs.Dropped);
        return STATUS_SUCCESS;
    }

    {
        PSORYN_PORT_FILE_EVENT slot = &g_SorynFs.Slots[found];
        LARGE_INTEGER timestamp;

        /* Exclusively ours: the slot is FREE under the lock; fill it
         * (nonpaged memory, bounded copy) before marking FULL. */
        g_SorynFs.Sequence++;

        KeQuerySystemTimePrecise(&timestamp);

        RtlZeroMemory(slot, sizeof(*slot));
        slot->Sequence = (unsigned long long)g_SorynFs.Sequence;
        slot->Usn = 0;          /* stage-3: the driver does not walk the USN journal */
        slot->TimestampMs = (unsigned long long)(timestamp.QuadPart / 10000);
        slot->ParentFrn = 0;
        slot->Frn = 0;
        slot->Kind = SORYN_PORT_MSG_FILE_EVENT;
        slot->Action = Action;
        slot->PathLength = (unsigned short)copyUnits;
        slot->Reserved = 0;
        for (i = 0; i < copyUnits; i++) {
            slot->Path[i] = NameInfo->Name.Buffer[i];
        }
        slot->Path[copyUnits] = 0;  /* the contract's NUL terminator */

        g_SorynFs.SlotState[found] = SORYNFS_SLOT_FULL;
    }

    KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);

    /* Kick the drain worker (legal at <= DISPATCH_LEVEL; the worker
     * itself runs at PASSIVE_LEVEL). */
    (VOID)SorynFsKickDrain();
    return STATUS_SUCCESS;
}

/*
 * Kick the drain work item if it is not already queued. Enqueue-time
 * dedupe: the interlocked compare-exchange makes the second kicker a
 * no-op, so the hot path stays a few instructions. Returns TRUE when
 * this call queued the worker.
 */
BOOLEAN
SorynFsKickDrain(
    VOID
    )
{
    if (InterlockedCompareExchange(&g_SorynFs.DrainQueued, 1, 0) != 0) {
        return FALSE;
    }
    ExQueueWorkItem(&g_SorynFs.DrainWorkItem, DelayedWorkQueue);
    return TRUE;
}

/*
 * The drain worker (PASSIVE_LEVEL, system worker thread): send every
 * FULL slot to the broker and return the slots to the ring. Every
 * send carries the finite timeout; timeout, disconnect, and cancel
 * are normal, counted outcomes — a failed send is the cancellation
 * path. The spin lock is NEVER held across the send: the slot moves
 * FULL -> IN_FLIGHT under QueueLock, the send runs holding only the
 * client mutex (a legal wait at PASSIVE_LEVEL), then the slot returns
 * FREE under QueueLock. Holding ClientMutex across the bounded send
 * serializes against DisconnectNotifyCallback's FltCloseClientPort,
 * so the client-port pointer is never dereferenced after disconnect.
 */
static VOID
SorynFsDrainWorker(
    _In_ PVOID Parameter
    )
{
    LARGE_INTEGER timeout;
    ULONG i;

    UNREFERENCED_PARAMETER(Parameter);

    timeout.QuadPart = SORYNFS_SEND_TIMEOUT_100NS;

    ExAcquireFastMutex(&g_SorynFs.ClientMutex);
    InterlockedIncrement(&g_SorynFs.ActiveWorkers);
    ExReleaseFastMutex(&g_SorynFs.ClientMutex);

    while (!g_SorynFs.Unloading &&
           g_SorynFs.ClientConnected && g_SorynFs.ClientPort != NULL) {

        KIRQL oldIrql;
        ULONG index = SORYNFS_QUEUE_CAPACITY;
        PSORYN_PORT_FILE_EVENT slot;
        NTSTATUS status;

        /* Claim one FULL slot ( QueueLock, no waiting). */
        KeAcquireSpinLock(&g_SorynFs.QueueLock, &oldIrql);
        for (i = 0; i < g_SorynFs.Capacity; i++) {
            if (g_SorynFs.SlotState[i] == SORYNFS_SLOT_FULL) {
                index = i;
                g_SorynFs.SlotState[i] = SORYNFS_SLOT_IN_FLIGHT;
                break;
            }
        }
        if (index == SORYNFS_QUEUE_CAPACITY) {
            KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);
            break;
        }

        /* Send WITHOUT the spin lock (the send waits — a wait at
         * DISPATCH_LEVEL is illegal). ClientMutex is held for the
         * whole loop: the port cannot close under us. */
        slot = &g_SorynFs.Slots[index];
        KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);

        status = FltSendMessage(
            g_SorynFs.Filter,
            &g_SorynFs.ClientPort,
            (PVOID)slot,
            (ULONG)sizeof(*slot),
            NULL,                   /* no reply buffer — driver->broker carries no reply */
            NULL,
            &timeout);

        /* Retake the lock to publish the outcome. */
        KeAcquireSpinLock(&g_SorynFs.QueueLock, &oldIrql);
        if (NT_SUCCESS(status)) {
            g_SorynFs.SlotState[index] = SORYNFS_SLOT_FREE;
        } else {
            /* Timeout / disconnect / cancel: normal, counted
             * outcomes. The slot's event is dropped — a failed send
             * IS the cancellation path. Stop the pass: the port is
             * gone or wedged; further sends would just burn the
             * timeout. */
            g_SorynFs.FailedSends++;
            g_SorynFs.SlotState[index] = SORYNFS_SLOT_FREE;
            KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);
            break;
        }
        KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);
    }

    /* The worker is quiescent: unload waits for ActiveWorkers == 0
     * before freeing the ring. The mutex ordering here also guarantees
     * a worker that already passed the connect check cannot race the
     * final unload free: unload takes the same mutex and observes the
     * quiescence before releasing. */
    ExAcquireFastMutex(&g_SorynFs.ClientMutex);
    InterlockedDecrement(&g_SorynFs.ActiveWorkers);
    ExReleaseFastMutex(&g_SorynFs.ClientMutex);

    /* DrainQueued resets BEFORE the backlog check: a record that lands
     * between the reset and the check re-kicks (no lost wakeups). */
    InterlockedExchange(&g_SorynFs.DrainQueued, 0);

    if (!g_SorynFs.Unloading && g_SorynFs.ClientConnected) {
        BOOLEAN backlog = FALSE;
        for (i = 0; i < g_SorynFs.Capacity; i++) {
            if (g_SorynFs.SlotState[i] != SORYNFS_SLOT_FREE) {
                backlog = TRUE;
                break;
            }
        }
        if (backlog) {
            /* Backlog with a live port: self-requeue (progress was
             * made or space freed). If sends were wedged, the next
             * worker sees it and stops — no busy spin: the next kick
             * only happens on the next record. */
            (VOID)SorynFsKickDrain();
        }
    }
}
