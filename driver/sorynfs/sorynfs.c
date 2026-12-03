/*
 * sorynfs.c — SORYN minifilter (stage-3 D5): entry points, the
 * communication-port callbacks, and the minifilter instance/callback
 * registration.
 *
 * Design per the pinned spec (art_6H3UPnDm §D5):
 *  - The port callbacks (Connect/Disconnect/MessageNotify) run at
 *    PASSIVE_LEVEL and are the ONLY place the client port is touched.
 *    Disconnect closes it under the same mutex that guards sends, so
 *    a stored client-port pointer is never dereferenced after
 *    disconnect (the documented lifetime rule).
 *  - Pre/post-operation callbacks NEVER block and never communicate:
 *    they validate and copy into a preallocated nonpaged slot (or
 *    drop, counted) and kick a system worker thread. Communication
 *    happens only on worker threads at PASSIVE_LEVEL
 *    (sorynfs_queue.c).
 *  - Every allocation an elevated-IRQL path may touch comes from
 *    NonPagedPoolNx. No CRT, no exceptions: NTSTATUS everywhere.
 *  - Unload is clean: the server port closes (no new connections),
 *    outstanding sends are drained bounded, then FltUnregisterFilter
 *    runs (Driver Verifier unload checks).
 */

#include "sorynfs.h"

/* Forward: the unload callback (referenced by the registration table
 * before its definition below). */
static NTSTATUS
SorynFsUnload(
    _In_ FLT_FILTER_UNLOAD_FLAGS Flags
    );

/* Global single-instance state. */
SORYNFS_STATE g_SorynFs;

/* ------------------------------------------------------------------ */
/* Communication-port callbacks (all PASSIVE_LEVEL — the documented    */
/* model, research art_YZV5czJY §2).                                   */
/* ------------------------------------------------------------------ */

/*
 * ConnectNotifyCallback: the broker connected. One client at a time —
 * a second concurrent connection is refused (the reason is logged).
 * The ClientPort handle the Filter Manager delivers is stored, never
 * trusted: it is only ever used under ClientMutex and only ever
 * closed by FltCloseClientPort.
 */
static NTSTATUS
SorynFsConnectNotify(
    _In_ PFLT_PORT ClientPort,
    _In_ PVOID ServerPortCookie,
    _In_reads_bytes_opt_(SizeOfContext) PVOID ConnectionContext,
    _In_ ULONG SizeOfContext,
    _Outptr_result_maybenull_ PVOID *ConnectionPortCookie
    )
{
    NTSTATUS status;

    UNREFERENCED_PARAMETER(ServerPortCookie);
    UNREFERENCED_PARAMETER(ConnectionContext);
    UNREFERENCED_PARAMETER(SizeOfContext);

    *ConnectionPortCookie = NULL;

    ExAcquireFastMutex(&g_SorynFs.ClientMutex);
    if (!g_SorynFs.ClientConnected && !g_SorynFs.Unloading) {
        g_SorynFs.ClientPort = ClientPort;
        g_SorynFs.ClientConnected = TRUE;
        status = STATUS_SUCCESS;
    } else {
        status = STATUS_INSUFFICIENT_RESOURCES;
    }
    ExReleaseFastMutex(&g_SorynFs.ClientMutex);

    if (!NT_SUCCESS(status)) {
        SOR_LOG("port connect refused (already connected or unloading)");
    } else {
        SOR_LOG("broker connected to the filter port");
    }
    return status;
}

/*
 * DisconnectNotifyCallback: close the client port here — the
 * documented model — so outstanding sends synchronize with closure
 * (FltCloseClientPort). Sends run under ClientMutex with a finite
 * timeout, so a send either observes the port still valid or loses
 * the race to the flipped connection flag: the pointer is never
 * dereferenced after disconnect.
 */
static VOID
SorynFsDisconnectNotify(
    _In_opt_ PVOID ConnectionCookie
    )
{
    UNREFERENCED_PARAMETER(ConnectionCookie);

    ExAcquireFastMutex(&g_SorynFs.ClientMutex);
    if (g_SorynFs.ClientConnected) {
        FltCloseClientPort(g_SorynFs.Filter, &g_SorynFs.ClientPort);
        g_SorynFs.ClientConnected = FALSE;
    }
    ExReleaseFastMutex(&g_SorynFs.ClientMutex);

    SOR_LOG("broker disconnected from the filter port");
}

/*
 * MessageNotifyCallback: broker->driver messages (SUBSCRIBE, PING).
 * Everything here is UNTRUSTED INPUT (the Project Zero lesson): the
 * buffer is validated before anything acts on it — bounded length,
 * known kind, NUL-terminated path within the declared bound.
 * Failures are counted refusals, never guessed offsets. Runs at
 * PASSIVE_LEVEL.
 */
static NTSTATUS
SorynFsMessageNotify(
    _In_opt_ PVOID PortCookie,
    _In_reads_bytes_opt_(InputBufferLength) PVOID PortBuffer,
    _In_ ULONG InputBufferLength,
    _Out_writes_bytes_to_opt_(OutputBufferLength, *ReturnOutputBufferLength) PVOID OutputBuffer,
    _In_ ULONG OutputBufferLength,
    _Out_ PULONG ReturnOutputBufferLength
    )
{
    NTSTATUS status = STATUS_SUCCESS;
    PUCHAR bytes;
    USHORT kind;

    *ReturnOutputBufferLength = 0;
    UNREFERENCED_PARAMETER(PortCookie);
    UNREFERENCED_PARAMETER(OutputBuffer);
    UNREFERENCED_PARAMETER(OutputBufferLength);

    if (PortBuffer == NULL) {
        InterlockedIncrement(&g_SorynFs.Refused);
        return STATUS_INVALID_PARAMETER;
    }
    bytes = (PUCHAR)PortBuffer;

    /* Bounded length first: the fixed header ends at offset 48 (five
     * u64 + four u16 in the packed wire struct the contract pins).
     * Anything shorter cannot carry a well-formed message; anything
     * longer than the protocol's maximum event message cannot be
     * well-formed either. */
    if (InputBufferLength < SORYNFS_EVENT_HEADER_SIZE ||
        InputBufferLength > SORYN_PORT_MAX_PATH * 2 + SORYNFS_EVENT_HEADER_SIZE) {
        InterlockedIncrement(&g_SorynFs.Refused);
        return STATUS_INVALID_BUFFER_SIZE;
    }

    kind = (USHORT)(bytes[40] | ((USHORT)bytes[41] << 8));
    switch (kind) {
    case SORYN_PORT_MSG_SUBSCRIBE: {
        /* Path filters ride the Path field, validated as untrusted:
         * declared length within the bound, NUL-terminated inside the
         * bytes actually delivered. (Filtering itself is broker-side;
         * the driver refuses malformed filters and counts them.) */
        ULONG pathLength;

        pathLength = (ULONG)((USHORT)(bytes[44] | ((USHORT)bytes[45] << 8)));
        if (pathLength >= SORYN_PORT_MAX_PATH) {
            InterlockedIncrement(&g_SorynFs.Refused);
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        if (SORYNFS_EVENT_HEADER_SIZE + pathLength * 2 + 2 > InputBufferLength) {
            InterlockedIncrement(&g_SorynFs.Refused);
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        if (bytes[SORYNFS_EVENT_HEADER_SIZE + pathLength * 2] != 0 ||
            bytes[SORYNFS_EVENT_HEADER_SIZE + pathLength * 2 + 1] != 0) {
            InterlockedIncrement(&g_SorynFs.Refused);
            status = STATUS_INVALID_PARAMETER;
            break;
        }
        SOR_LOG("watch filter accepted (%lu chars)", pathLength);
        break;
    }
    case SORYN_PORT_MSG_PING:
        /* Liveness: nothing to validate beyond the known kind. */
        break;
    default:
        /* UNSPECIFIED/HELLO/FILE_EVENT are driver->broker kinds;
         * receiving one from the broker is a protocol violation —
         * refuse, counted. */
        InterlockedIncrement(&g_SorynFs.Refused);
        status = STATUS_INVALID_PARAMETER;
        break;
    }

    return status;
}

/* ------------------------------------------------------------------ */
/* Instance callbacks.                                                 */
/* ------------------------------------------------------------------ */

static NTSTATUS
SorynFsInstanceSetup(
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ FLT_INSTANCE_SETUP_FLAGS Flags,
    _In_opt_ DEVICE_TYPE VolumeDeviceType,
    _In_opt_ FLT_FILESYSTEM_TYPE VolumeFilesystemType
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(VolumeDeviceType);
    UNREFERENCED_PARAMETER(VolumeFilesystemType);

    /* Refuse automatic attachment to volumes mounted after load:
     * stage-3 instances are attached explicitly by the app/owner. */
    if (FlagOn(Flags, FLTFL_INSTANCE_SETUP_AUTOMATIC_ATTACHMENT)) {
        return STATUS_FLT_DO_NOT_ATTACH;
    }
    return STATUS_SUCCESS;
}

static NTSTATUS
SorynFsInstanceQueryTeardown(
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ FLT_INSTANCE_QUERY_TEARDOWN_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);
    return STATUS_SUCCESS;
}

static VOID
SorynFsInstanceTeardownStart(
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ FLT_INSTANCE_TEARDOWN_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);
}

static VOID
SorynFsInstanceTeardownComplete(
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ FLT_INSTANCE_TEARDOWN_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);
}

/* ------------------------------------------------------------------ */
/* Minifilter operation callbacks — short, non-blocking, non-CRT.      */
/* ------------------------------------------------------------------ */

/*
 * Pre-create: record CREATED for new files (disposition lives in the
 * high byte of Create.Options). FltGetFileNameInformation is legal in
 * pre-create. Naming failures are normal (paging files, metadata) —
 * the observed I/O is never failed by this filter.
 */
static FLT_PREOP_CALLBACK_STATUS
SorynFsPreCreate(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _Flt_CompletionContext_Outptr_ PVOID *CompletionContext
    )
{
    PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
    NTSTATUS status;
    ULONG disposition;

    UNREFERENCED_PARAMETER(FltObjects);
    *CompletionContext = NULL;

    disposition = Data->Iopb->Parameters.Create.Options >> 24;
    if (disposition != FILE_CREATE && disposition != FILE_OPEN_IF &&
        disposition != FILE_OVERWRITE_IF) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    status = FltGetFileNameInformation(
        Data, FLT_FILE_NAME_NORMALIZED | FLT_FILE_NAME_QUERY_DEFAULT, &nameInfo);
    if (!NT_SUCCESS(status)) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    SorynFsRecordEvent(SORYN_PORT_FILE_ACTION_CREATED, nameInfo);
    FltReleaseFileNameInformation(nameInfo);
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
}

/*
 * Post-cleanup: the file's last handle closed. Deleted when the file's
 * link count reached zero (queried — Parameters.Cleanup carries no
 * attributes), MODIFIED otherwise: content became final.
 */
static FLT_POSTOP_CALLBACK_STATUS
SorynFsPostCleanup(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_opt_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
    FILE_STANDARD_LINK_INFORMATION linkInfo;
    NTSTATUS status;
    ULONG returned;
    USHORT action;

    UNREFERENCED_PARAMETER(CompletionContext);

    if (FlagOn(Flags, FLTFL_POST_OPERATION_DRAINING)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    status = FltGetFileNameInformation(
        Data, FLT_FILE_NAME_NORMALIZED | FLT_FILE_NAME_QUERY_DEFAULT, &nameInfo);
    if (!NT_SUCCESS(status)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    RtlZeroMemory(&linkInfo, sizeof(linkInfo));
    status = FltQueryInformationFile(
        FltObjects->Instance,
        FltObjects->FileObject,
        &linkInfo,
        sizeof(linkInfo),
        FileStandardLinkInformation,
        &returned);
    if (NT_SUCCESS(status) && linkInfo.TotalNumberOfLinks == 0) {
        action = SORYN_PORT_FILE_ACTION_DELETED;
    } else {
        action = SORYN_PORT_FILE_ACTION_MODIFIED;
    }

    SorynFsRecordEvent(action, nameInfo);
    FltReleaseFileNameInformation(nameInfo);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*
 * Post-write: MODIFIED — the file's new content is what the indexer
 * sees. Registered post-op so a failed write is not reported.
 */
static FLT_POSTOP_CALLBACK_STATUS
SorynFsPostWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_opt_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
    NTSTATUS status;

    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(CompletionContext);

    if (FlagOn(Flags, FLTFL_POST_OPERATION_DRAINING)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    status = FltGetFileNameInformation(
        Data, FLT_FILE_NAME_NORMALIZED | FLT_FILE_NAME_QUERY_DEFAULT, &nameInfo);
    if (!NT_SUCCESS(status)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    SorynFsRecordEvent(SORYN_PORT_FILE_ACTION_MODIFIED, nameInfo);
    FltReleaseFileNameInformation(nameInfo);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*
 * Post-set-information: renames map to RENAMED, dispositions to
 * DELETED (the wire actions), everything else passes through.
 */
static FLT_POSTOP_CALLBACK_STATUS
SorynFsPostSetInformation(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_opt_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
    NTSTATUS status;
    USHORT action;

    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(CompletionContext);

    if (FlagOn(Flags, FLTFL_POST_OPERATION_DRAINING)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    switch (Data->Iopb->Parameters.SetFileInformation.FileInformationClass) {
    case FileRenameInformation:
    case FileRenameInformationEx:
        action = SORYN_PORT_FILE_ACTION_RENAMED;
        break;
    case FileDispositionInformation:
    case FileDispositionInformationEx:
        action = SORYN_PORT_FILE_ACTION_DELETED;
        break;
    default:
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    status = FltGetFileNameInformation(
        Data, FLT_FILE_NAME_NORMALIZED | FLT_FILE_NAME_QUERY_DEFAULT, &nameInfo);
    if (!NT_SUCCESS(status)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    SorynFsRecordEvent(action, nameInfo);
    FltReleaseFileNameInformation(nameInfo);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/* The callback table — registered operations only; everything else
 * passes through untouched. */
static const FLT_OPERATION_REGISTRATION SorynFsCallbacks[] = {
    { IRP_MJ_CREATE,
      0,
      SorynFsPreCreate,
      NULL },
    { IRP_MJ_CLEANUP,
      0,
      NULL,
      SorynFsPostCleanup },
    { IRP_MJ_WRITE,
      0,
      NULL,
      SorynFsPostWrite },
    { IRP_MJ_SET_INFORMATION,
      0,
      NULL,
      SorynFsPostSetInformation },
    { IRP_MJ_OPERATION_END }
};

/* No contexts: all mutable state lives in g_SorynFs. */
static const FLT_CONTEXT_REGISTRATION SorynFsContexts[] = {
    { FLT_CONTEXT_END }
};

/* Positional initializer — the exact FLT_REGISTRATION field order
 * (fltKernel.h): Size, Version, Flags, Context, Operation, Unload,
 * InstanceSetup, InstanceQueryTeardown, TeardownStart,
 * TeardownComplete, then the name-generation/normalize/transaction
 * callbacks (all NULL here). */
static const FLT_REGISTRATION SorynFsRegistration = {
    sizeof(FLT_REGISTRATION),         /* Size */
    FLT_REGISTRATION_VERSION,         /* Version */
    0,                                /* Flags */
    SorynFsContexts,                  /* ContextRegistration */
    SorynFsCallbacks,                 /* OperationRegistration */
    SorynFsUnload,                    /* FilterUnloadCallback */
    SorynFsInstanceSetup,             /* InstanceSetupCallback */
    SorynFsInstanceQueryTeardown,     /* InstanceQueryTeardownCallback */
    SorynFsInstanceTeardownStart,     /* InstanceTeardownStartCallback */
    SorynFsInstanceTeardownComplete,  /* InstanceTeardownCompleteCallback */
    NULL,                             /* GenerateFileNameCallback */
    NULL,                             /* NormalizeNameComponentCallback */
    NULL,                             /* NormalizeContextCleanupCallback */
    NULL,                             /* TransactionNotificationCallback */
    NULL,                             /* NormalizeNameComponentExCallback */
    NULL                              /* SectionNotificationCallback */
};

/* The pinned WDK NuGet headers (10.0.26100.0) omit this declaration —
 * fltKernel.lib still exports it and the Filter Manager imports it.
 * Declared to match the export exactly. */
VOID
FLTAPI
FltCloseServerPort(
    _In_ PFLT_FILTER Filter,
    _Inout_ PFLT_PORT *ServerPort
    );

/* ------------------------------------------------------------------ */
/* Unload + entry.                                                     */
/* ------------------------------------------------------------------ */

/*
 * Unload: stop new work, close the server port (no new connections),
 * drain outstanding sends bounded, then FltUnregisterFilter — the
 * Driver Verifier unload checks. Unload runs at PASSIVE_LEVEL.
 */
static NTSTATUS
SorynFsUnload(
    _In_ FLT_FILTER_UNLOAD_FLAGS Flags
    )
{
    ULONG waited = 0;
    KIRQL oldIrql;
    LARGE_INTEGER delay;
    ULONG i;

    UNREFERENCED_PARAMETER(Flags);

    InterlockedExchange(&g_SorynFs.Unloading, TRUE);

    if (g_SorynFs.ServerPort != NULL) {
        FltCloseServerPort(g_SorynFs.Filter, &g_SorynFs.ServerPort);
    }

    /* Flush pending slots; enqueues refuse while Unloading. */
    SorynFsQueueDrain();

    /* Bounded quiescence wait: any running drain worker sees
     * Unloading, exits its loop, and decrements ActiveWorkers under
     * the client mutex. 2 s covers every queued worker's worst case
     * (each send ≤ 1 s). After this wait no worker can still touch
     * the ring — the frees below are safe (the Verifier unload
     * check for stray worker references). */
    delay.QuadPart = SORYNFS_100MS_100NS;
    while (waited < 2000) {
        if (InterlockedCompareExchange(&g_SorynFs.ActiveWorkers, 0, 0) == 0) {
            break;
        }
        KeDelayExecutionThread(KernelMode, FALSE, &delay);
        waited += 100;
    }

    /* Any slots still marked (a worker that exited mid-pass) return
     * to the ring as counted drops — the queue is going away. */
    KeAcquireSpinLock(&g_SorynFs.QueueLock, &oldIrql);
    for (i = 0; i < g_SorynFs.Capacity; i++) {
        if (g_SorynFs.SlotState[i] != SORYNFS_SLOT_FREE) {
            g_SorynFs.SlotState[i] = SORYNFS_SLOT_FREE;
            g_SorynFs.Dropped++;
        }
    }
    KeReleaseSpinLock(&g_SorynFs.QueueLock, oldIrql);

    if (g_SorynFs.ClientConnected) {
        ExAcquireFastMutex(&g_SorynFs.ClientMutex);
        if (g_SorynFs.ClientConnected) {
            FltCloseClientPort(g_SorynFs.Filter, &g_SorynFs.ClientPort);
            g_SorynFs.ClientConnected = FALSE;
        }
        ExReleaseFastMutex(&g_SorynFs.ClientMutex);
    }

    FltUnregisterFilter(g_SorynFs.Filter);

    if (g_SorynFs.Slots != NULL) {
        ExFreePoolWithTag(g_SorynFs.Slots, SORYNFS_TAG);
        g_SorynFs.Slots = NULL;
    }
    if (g_SorynFs.SlotState != NULL) {
        ExFreePoolWithTag(g_SorynFs.SlotState, SORYNFS_TAG);
        g_SorynFs.SlotState = NULL;
    }

    SOR_LOG("unloaded (dropped=%u truncated=%u failedSends=%u refused=%u)",
            (ULONG)g_SorynFs.Dropped,
            (ULONG)g_SorynFs.Truncated,
            (ULONG)g_SorynFs.FailedSends,
            (ULONG)g_SorynFs.Refused);
    return STATUS_SUCCESS;
}

/*
 * DriverEntry: allocate the bounded nonpaged ring, register the
 * filter, then create the server communication port (register-first:
 * FltCreateCommunicationPort needs the registered filter handle).
 * Every failure unwinds the previous step — no partial registrations
 * outlive a failed load.
 */
NTSTATUS
DriverEntry(
    _In_ PDRIVER_OBJECT DriverObject,
    _In_ PUNICODE_STRING RegistryPath
    )
{
    NTSTATUS status;
    OBJECT_ATTRIBUTES oa;
    UNICODE_STRING portName;
    ULONG slotsBytes;
    ULONG stateBytes;
    ULONG i;

    UNREFERENCED_PARAMETER(RegistryPath);

    RtlZeroMemory(&g_SorynFs, sizeof(g_SorynFs));

    /* The pending ring: SORYN_PORT_FILE_EVENT slots + one state byte
     * each, both NonPagedPoolNx (filter callbacks may run above
     * PASSIVE_LEVEL and touch them). Fixed capacity = bounded by
     * construction; enqueue never allocates. */
    slotsBytes = (ULONG)sizeof(SORYN_PORT_FILE_EVENT) * SORYNFS_QUEUE_CAPACITY;
    stateBytes = (ULONG)SORYNFS_QUEUE_CAPACITY;

    g_SorynFs.Slots = ExAllocatePool2(POOL_FLAG_NON_PAGED, slotsBytes, SORYNFS_TAG);
    if (g_SorynFs.Slots == NULL) {
        SOR_LOG("slot allocation failed");
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    g_SorynFs.SlotState = ExAllocatePool2(POOL_FLAG_NON_PAGED, stateBytes, SORYNFS_TAG);
    if (g_SorynFs.SlotState == NULL) {
        ExFreePoolWithTag(g_SorynFs.Slots, SORYNFS_TAG);
        g_SorynFs.Slots = NULL;
        SOR_LOG("slot-state allocation failed");
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    RtlZeroMemory(g_SorynFs.Slots, slotsBytes);
    RtlZeroMemory(g_SorynFs.SlotState, stateBytes);
    g_SorynFs.Capacity = SORYNFS_QUEUE_CAPACITY;
    g_SorynFs.NextScan = 0;
    for (i = 0; i < SORYNFS_QUEUE_CAPACITY; i++) {
        g_SorynFs.SlotState[i] = SORYNFS_SLOT_FREE;
    }

    KeInitializeSpinLock(&g_SorynFs.QueueLock);
    ExInitializeFastMutex(&g_SorynFs.ClientMutex);
    SorynFsQueueInit();

    status = FltRegisterFilter(DriverObject, &SorynFsRegistration, &g_SorynFs.Filter);
    if (!NT_SUCCESS(status)) {
        ExFreePoolWithTag(g_SorynFs.Slots, SORYNFS_TAG);
        g_SorynFs.Slots = NULL;
        ExFreePoolWithTag(g_SorynFs.SlotState, SORYNFS_TAG);
        g_SorynFs.SlotState = NULL;
        SOR_LOG("FltRegisterFilter failed 0x%08X", status);
        return status;
    }

    RtlInitUnicodeString(&portName, SORYNFS_PORT_NAME);
    InitializeObjectAttributes(
        &oa, &portName, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);

    status = FltCreateCommunicationPort(
        g_SorynFs.Filter,
        &g_SorynFs.ServerPort,
        &oa,
        NULL,                       /* ServerPortCookie */
        SorynFsConnectNotify,
        SorynFsDisconnectNotify,
        SorynFsMessageNotify,
        1                           /* one connection at a time */
        );
    if (!NT_SUCCESS(status)) {
        FltUnregisterFilter(g_SorynFs.Filter);
        ExFreePoolWithTag(g_SorynFs.Slots, SORYNFS_TAG);
        g_SorynFs.Slots = NULL;
        ExFreePoolWithTag(g_SorynFs.SlotState, SORYNFS_TAG);
        g_SorynFs.SlotState = NULL;
        SOR_LOG("FltCreateCommunicationPort failed 0x%08X", status);
        return status;
    }

    SOR_LOG("loaded (queue %lu slots)", (ULONG)SORYNFS_QUEUE_CAPACITY);
    return STATUS_SUCCESS;
}
