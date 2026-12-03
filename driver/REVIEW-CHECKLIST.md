# SORYN minifilter — house review checklist (stage-3 D5)

Every item below is an acceptance gate from the spec (`art_6H3UPnDm` §D5).
Each item names the code that satisfies it; runtime behavior is
**owner-VM-gated** — CI compiles the driver but cannot load it, verify it
under Driver Verifier, or exercise HVCI.

## IRQL map per callback

| Callback | IRQL | What it may do | Verified by |
|---|---|---|---|
| `SorynFsPreCreate` / post-write / post-cleanup / post-set-information | whatever the file system runs them at (can be `DISPATCH_LEVEL`) | validate + copy into a preallocated nonpaged slot under the queue spin lock; kick a system worker. **Never** communicates, waits, allocates, or touches paged memory. | code audit below (1) |
| `SorynFsConnectNotify` | `PASSIVE_LEVEL` (documented) | accept/refuse a broker connection under `ClientMutex` | code audit below (2) |
| `SorynFsDisconnectNotify` | `PASSIVE_LEVEL` (documented) | `FltCloseClientPort` under `ClientMutex` — synchronizes outstanding sends | code audit below (2) |
| `SorynFsMessageNotify` | `PASSIVE_LEVEL` (documented) | validate untrusted broker input, count refusals | code audit below (4) |
| `SorynFsDrainWorker` | `PASSIVE_LEVEL` (system worker thread) | the **only** communication: `FltSendMessage` with the finite 1 s timeout | code audit below (3) |
| `SorynFsUnload` | `PASSIVE_LEVEL` | close ports, drain outstanding sends bounded, `FltUnregisterFilter` | code audit below (5) |

- [x] (1) Filter operation callbacks never call `FltSendMessage`, never
      allocate, never block: `SorynFsRecordEvent`
      (`driver/sorynfs/sorynfs_queue.c`) only spins a bounded, nonpaged
      ring slot full and kicks the (deduplicated) drain work item.
- [x] (2) Port callbacks run at `PASSIVE_LEVEL` per the documented model;
      the client-port pointer is guarded by `ClientMutex` and a send
      either observes the port valid or loses the race to the flipped
      `ClientConnected` flag — the pointer is never dereferenced after
      disconnect (`driver/sorynfs/sorynfs.c`).
- [x] (3) Every `FltSendMessage` carries the finite 1 s timeout
      (`SORYNFS_SEND_TIMEOUT_100NS`); timeout, disconnect, and cancel are
      normal, counted outcomes; a failed send is the cancellation path
      (`driver/sorynfs/sorynfs_queue.c`, drain worker).
- [x] (5) Unload closes the server port, stops new enqueues
      (`Unloading` flag), drains outstanding sends with a 2 s bound
      (each send ≤ 1 s), closes the client port, then unregisters the
      filter — the Driver Verifier unload checks
      (`driver/sorynfs/sorynfs.c`, `SorynFsUnload`).

## Pool-allocation audit

Every allocation in the driver, with its pool and lifetime:

| Allocation | Where | Pool | Freed |
|---|---|---|---|
| Pending-ring slots (`SORYNFS_QUEUE_CAPACITY × sizeof(SORYN_PORT_FILE_EVENT)`) | `DriverEntry` | `NonPagedPoolNx` (via `POOL_FLAG_NON_PAGED` + `POOL_NX_OPTED_IN`) | `SorynFsUnload` |
| Ring state bytes (1 per slot) | `DriverEntry` | `NonPagedPoolNx` | `SorynFsUnload` |

- [x] No allocation ever happens on a filter-callback path (enqueue is
      preallocated; the drain worker allocates nothing).
- [x] `NonPagedPoolNx` everywhere — nothing executable is ever allocated
      (HVCI rule); `POOL_NX_OPTED_IN` opts the whole driver in.
- [x] No paged pool is touched above `PASSIVE_LEVEL`; the ring and state
      bytes are nonpaged and are the only memory the elevated-IRQL
      callbacks touch.
- [x] No allocation's lifetime escapes its owner: ring memory outlives
      the filter (freed only after `FltUnregisterFilter`); no stack
      buffer is ever passed to an operation that outlives the call.

## Bounded-message audit

- [x] The wire struct is the pinned contract
      (`driver/include/soryn_port_protocol.h`): one fixed
      `SORYN_PORT_FILE_EVENT` (~2 KiB, `#pragma pack(1)`), bounded path
      (`SORYN_PORT_MAX_PATH`), version-gated (hello MAJOR check broker-
      side). Bulk data rides by reference in the design (FRN/parent
      fields), never inline — no message grows with file content.
- [x] The pending queue is bounded by construction (256 fixed slots,
      preallocated, never grown); saturation drops are counted
      (`Dropped`), never silent.
- [x] Paths longer than the wire bound are dropped AND counted
      (`Truncated`) — never truncated silently into a wrong path.
- [x] Every send is the full fixed-size struct — no partial sends, no
      variable-length framing on the driver→broker side.

## Input-validation audit (broker→driver is untrusted)

The Project Zero lesson (research `art_YZV5czJY` §2): minifilter-port
bugs concentrate in buffer/length validation.

- [x] `SorynFsMessageNotify` (`driver/sorynfs/sorynfs.c`) validates
      before acting: NULL buffer refused; length bounded below (the
      fixed 48-byte header) and above (the protocol's maximum message);
      kind must be a broker→driver kind (`SUBSCRIBE`, `PING`) — a
      driver→broker kind arriving from the broker is refused; a
      `SUBSCRIBE` path must declare a length within the bound and be
      NUL-terminated inside the bytes actually delivered.
- [x] Every refusal is counted (`Refused`) and returned as a typed
      `STATUS_INVALID_*` — nothing is ever guessed at, parsed past, or
      trusted.
- [x] No message content is ever executed, dereferenced as a pointer,
      or used as a length without validation. The connection context
      the Filter Manager delivers is stored but never trusted (only
      passed to `FltCloseClientPort`).
- [x] No CRT, no exceptions, no unwinding: NTSTATUS everywhere; string
      handling is `Rtl*` kernel primitives only.

## Compiler-enforced constraints (the CI gate)

- [x] `WindowsKernelModeDriver10.0` toolset (kernel-mode compile: the
      `/kernel` flag set, no CRT linkage) — enforced by the `.vcxproj`
      and checked by the `soryn-wdk` CI job.
- [x] `TreatWarningAsError=true`, `WarningLevel=Level4` — warnings are
      build breakage.
- [x] `SignMode=Off` in CI — no signing in CI, no signing claims;
      test-signing is an owner-VM action.
- [x] The driver is a separate artifact: it is never linked into, or
      against, any cargo-produced object — the stage-1 mixed-ABI assert
      (`soryn.yml` mixed-link step) stays meaningful.

## Owner-VM gates (NOT CI-covered — recorded, never claimed)

- [ ] Load (`fltmc load sorynfs`), broker connect (`\soryn-fs`), live
      event delivery, clean `fltmc unload`.
- [ ] Driver Verifier staged matrix (Special Pool, Pool Tracking, I/O
      Verification, Force Pending I/O Requests, IRP Logging, Deadlock
      Detection; Low-Resources Simulation as a separate pass on a
      disposable VM) — per `docs/driver/` (D6).
- [ ] HVCI checklist (NonPagedPoolNx audit — done above; no WX
      sections; Code Integrity checks; Event Viewer
      `CodeIntegrity/Operational` watch) — per `docs/driver/` (D6).
- [ ] Test-signing workflow on the VM (SignMode off in CI by design).
