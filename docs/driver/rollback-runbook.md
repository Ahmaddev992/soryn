# Rollback runbook (stage-3 D6)

Remove the SORYN minifilter completely, in a safe order, while the product
stays whole: the automatic fallback (`SORYN_FS_SOURCE=watcher` selected
whenever the broker cannot reach the filter port) keeps file events flowing
during and after removal.

**Staged gate:** no distribution until this workflow is in the tree and
validated once on the test VM. Rollback is a designed-for path, not an
emergency improvisation.

## Names

| Name | Meaning | Confirmed against |
|---|---|---|
| `sorynfs` | Filter name / service name (INF `AddService`) | `soryn/driver/sorynfs/sorynfs.inf` (D5) |
| `sorynfs.inf` | Driver package INF (catalog `sorynfs.cat`) | same |

Discover the exact names at run time: `fltmc filters` lists loaded filter
names; `pnputil /enum-drivers` lists installed `oem#.inf` packages.

## Prerequisites

- Elevated prompt on the target machine (or the disposable test VM).
- The broker may keep running throughout — it must degrade gracefully, not
  crash, when the filter port disappears (D4 acceptance: typed
  driver-absent reason, fallback source selected).

## Steps, in order

### 1. Unload the filter at runtime

```cmd
fltmc unload sorynfs
```

- Requires admin. Fails if the filter does not support unload — the D5
  contract (`FltUnregisterFilter` clean, outstanding port requests drained)
  exists exactly so this succeeds.
- Verify: `fltmc filters` no longer lists `sorynfs`.
- The broker sees the port close, reports the typed driver-absent reason,
  and the app selects the fallback watcher. **Confirm file events still
  flow** (create/delete a file under a granted path; the event appears in
  `fs.events`) before continuing.

### 2. Delete the driver package from the driver store

```cmd
:: Find the package first
pnputil /enum-drivers

:: Delete it (use the oem#.inf that maps to sorynfs.inf)
pnputil /delete-driver oem<NN>.inf /uninstall /force
```

- `/uninstall` removes devices using the package; `/force` overrides any
  "in use" hesitation after step 1's unload. Without them the deletion may
  be deferred to next boot.

### 3. Delete the service entry

```cmd
sc delete sorynfs
```

- After steps 1–2 `fltmc filters` no longer lists the filter; this removes
  the service registration so it does not load at next boot.

### 4. Verify removal

```cmd
fltmc filters                       :: no sorynfs
sc query sorynfs                 :: service does not exist
pnputil /enum-drivers               :: no sorynfs.inf package
```

And functionally: start a file watch (`fs.watch_start` over a granted
path), touch files, confirm events arrive through the fallback source with
a typed `source` reason in the log — the product is whole on user-mode
watching.

### 5. If test mode is still on (test VMs only)

```cmd
bcdedit /set testsigning off
```

Restart and confirm the test-mode watermark is gone.

## Recovery positions

- **Filter loaded, will not unload:** stop the SORYN broker first (releases
  the filter-port client), retry `fltmc unload`; if still stuck, the
  verifier/HVCI matrix doc's safe-mode path applies: boot the VM to Safe
  Mode, then `sc delete sorynfs` before rebooting.
- **Rolled-back driver reappears at boot:** step 3 was skipped or step 2
  used a wrong `oem#.inf` — redo steps 2–3 and check
  `HKLM\SYSTEM\CurrentControlSet\Services\sorynfs` is gone.
- **Machine will not boot after removal:** restore the most recent
  snapshot (see `kernel-debug-vm.md`) — this is why snapshot-per-stage
  discipline exists. Never debug a half-uninstalled filter driver on a
  machine with state you care about.

## What keeps the product whole

- Driver removal never disables file events: the fallback watcher is a peer
  backend behind the same `FileEventSource` interface (D3), selected
  automatically whenever the broker cannot reach the filter port (D4).
- The broker revalidates watch rules on every (re)connect (D2/D4), so
  removal and later reinstatement never resurrects a revoked watch.
