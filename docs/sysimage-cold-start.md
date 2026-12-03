# Julia sysimage cold-start measurement (stage-3 D6)

The stage-2 deferral, measured. Question: does a PackageCompiler custom
sysimage meaningfully shorten the lab sidecar's cold start — process spawn →
first healthy gRPC RPC — which the `SidecarHost` health gate waits through
on every sidecar connect and every restart-after-kill?

## Verdict

A sysimage saves **~1.4 s of a ~9 s cold start (−16%)** on the measurement
host and cuts run-to-run variance by ~3×. Real but modest: the dominant
cost on this host is Julia's base runtime + process boot, not package
compilation, because the warm precompile cache (`~/.julia/compiled`) already
absorbs most package-compile cost. The first-ever start on a fresh machine
(no precompile cache) pays minutes — the sysimage is the mitigation for
exactly that case (see the stage-2 lab README's first-run observation).

Adoption stays optional, profiler-gated as stage 2 deferred it: no stage-3
change ships a sysimage. If sidecar cold start ever shows up in profiling
(first-run setup, restart-after-kill churn), the image and its build recipe
are ready.

## Protocol

- **Vehicle:** the stage-2 restart harness's connect path —
  `SidecarHost::connect` (SERVING-gated `grpc.health.v1` wait) + one `Echo`
  RPC — driven by a bench binary outside the repo
  (`soryn-lab` path dependency). One run = one **fresh OS process**
  (`julia --project=… server.jl --port <p> --init-delay 0`, port bumped per
  run), timed from just before spawn to health `SERVING`, then one Echo
  round-trip to confirm a real RPC served.
- **Runs:** 7 per variant, interleaved order (all baseline, then all
  sysimage), same machine, same session.
- **Toolchain:** Julia **1.11.7** — the version pinned by
  `soryn/lab/julia/Manifest.toml` (`julia_version = "1.11.7"`), matching the
  stage-2 GO gate. Linux x86_64 repo sandbox; shared host.
- **Sysimage:** minimal — `PackageCompiler.create_sysimage(["ProtoBuf",
  "gRPCServer", "gRPCClient"], …)` with the committed precompile execution
  file `soryn/lab/julia/sysimage_precompile.jl` (exercises the real load
  path: gRPC/HTTP stack, generated `soryn.lab.v1` code, server construction,
  handler registration, health flip — not `run()`). Invoked as
  `julia -J soryn_lab.so …`.
- PackageCompiler **v2.4.5** (resolved 2026-12-02; tree sha
  `2ae7775a207e…`). Julia version pinned, deps pinned by the lab Manifest.

## Numbers (measured 2026-12-02, Linux x86_64 repo sandbox)

| Variant | Runs | Median healthy | Range | Median total (incl. Echo) |
|---|---|---|---|---|
| Baseline (`julia --project=… server.jl`) | 7 | **9007 ms** | 8389–9127 ms | 9178 ms |
| Sysimage (`julia -J soryn_lab.so …`) | 7 | **7584 ms** | 7491–7730 ms | 7821 ms |
| **Delta** | | **−1423 ms (−15.8%)** | spread 738 → 239 ms | −1357 ms |

Per-run healthy times (ms), spawn → first healthy RPC:

- Baseline: 8907, 8799, 9066, 9034, 9007, 9127, 8389
- Sysimage: 7730, 7609, 7723, 7579, 7581, 7584, 7491

## Build cost (recorded)

| Phase | Time |
|---|---|
| Final `create_sysimage` run (precompiles cached) | **115 s (~1.9 min)** |
| One-time scratch-env package precompile (first `create_sysimage` pass) | ~61 s |
| First-ever full precompile of the gRPC stack on a fresh machine (no cache) | ~4–5 min (stage-2 lab README observation) |
| Artifact size | 244.7 MB (`soryn_lab.so`) |

Build host: the same repo sandbox; Julia 1.11.7 pinned. Bounded — a couple
of minutes with warm caches, ~5 minutes cold.

## Caveats

- **Linux sandbox numbers, not the Windows target.** Absolute times do not
  transfer; the ratio, variance shape, and build cost are the portable
  facts. A Windows-side remeasure (if the sidecar ships there) reuses the
  same protocol with the same precompile file.
- **Warm-cache caveat cuts both ways:** on a machine with a warm
  `~/.julia/compiled` cache the sysimage's win shrinks toward the
  load/verification cost; on a fresh install it grows toward the full
  first-run precompile (~4–5 min → ~8 s).
- The sysimage covers the **load path** (stack, generated code,
  registration). The D4 pipeline handlers are defined in `server.jl` at
  include time and compile per-process; they are cheap relative to the
  stack.
- The sysimage is a **build artifact, never committed** (lab `.gitignore`
  covers `sysimage/`, `sysimage_env/`); the committed deliverable is the
  precompile execution file + this protocol.

## Reproduce

```bash
# Build (from soryn/lab/julia; see lab README's Sysimage section)
julia --project=sysimage_env -e '
  using PackageCompiler
  create_sysimage(["ProtoBuf", "gRPCServer", "gRPCClient"];
                  sysimage_path="sysimage/soryn_lab.so",
                  precompile_execution_file="sysimage_precompile.jl")'

# Measure (stage-2 restart harness vehicle; bench binary: SidecarHost
# connect + Echo against a freshly spawned server per run)
sysimage-bench <port> <julia> --project=<lab-dir> <lab-dir>/server.jl          # baseline
sysimage-bench <port> <julia> -J sysimage/soryn_lab.so \
    --project=<lab-dir> <lab-dir>/server.jl                                     # sysimage
```

7 runs per variant, report median + range, fresh OS process per run.
