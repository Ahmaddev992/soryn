# SORYN lab service (stage-2 D4) — Julia gRPC pipelines.
#
# Serves soryn.lab.v1.Lab over gRPC with gRPCServer.jl (HTTP.jl backend) and
# ProtoBuf.jl-generated message types, plus grpc.health.v1: the D1 Echo
# contract (fail_with probe, monotonic sequence) and the D4 pipelines —
# usage analytics, anomaly detection, recency ranking — as a Julia mirror
# of the reference implementations in crates/soryn-lab/src/pipelines.rs.
# Every timestamp the pipelines reason about arrives inside the request;
# the service never consults a wall clock (fake-clock acceptance). Init can
# be simulated with a real delay: health stays NOT_SERVING until the window
# elapses, then flips to SERVING.
#
# Usage:
#   julia --project=. server.jl --port 9001 [--init-delay 500]
#
# Codegen: the generated code in gen/ is committed. Regenerate with
#   julia --project=. gen.jl
# after changing soryn.lab.v1.proto.

using gRPCServer
using gRPCServer: StatusCode, GRPCError, HealthStatus

include(joinpath(@__DIR__, "gen", "soryn", "lab", "v1", "v1.jl"))
using .v1

function parse_args(args)
    port = 9001
    init_delay_ms = 0
    debug = false
    i = 1
    while i <= length(args)
        if args[i] == "--port" && i < length(args)
            port = parse(Int, args[i+1]); i += 2
        elseif args[i] == "--init-delay" && i < length(args)
            init_delay_ms = parse(Int, args[i+1]); i += 2
        elseif args[i] == "--debug"
            debug = true; i += 1
        else
            i += 1
        end
    end
    (port = port, init_delay_ms = init_delay_ms, debug = debug)
end

# ---------------------------------------------------------------------------
# D4 pipelines — Julia mirrors of crates/soryn-lab/src/pipelines.rs. The two
# implementations are compared with a tolerance (libm differs across
# toolchains); ordering and counts are compared exactly.
# ---------------------------------------------------------------------------

# Counts per kind (sorted byte-order) and, when bucket_ms > 0, non-empty
# histogram buckets sorted by start_ms.
function lab_usage_analytics(request::UsageAnalyticsRequest)
    counts = Dict{String, UInt64}()
    for event in request.events
        counts[event.kind] = get(counts, event.kind, zero(UInt64)) + one(UInt64)
    end
    kind_counts = [KindCount(kind = k, count = c) for (k, c) in sort(collect(counts); by = first)]
    buckets = Vector{UsageBucket}()
    if request.bucket_ms > zero(UInt64)
        per_bucket = Dict{UInt64, UInt64}()
        for event in request.events
            start_ms = fld(event.timestamp_ms, request.bucket_ms) * request.bucket_ms
            per_bucket[start_ms] = get(per_bucket, start_ms, zero(UInt64)) + one(UInt64)
        end
        buckets = [UsageBucket(start_ms = s, count = c) for (s, c) in sort(collect(per_bucket); by = first)]
    end
    UsageAnalyticsResponse(
        total = UInt64(length(request.events)),
        counts = kind_counts,
        buckets = buckets,
    )
end

# Rolling z-score over the baseline window. Baseline: samples with
# `now_ms - window_ms < timestamp_ms <= now_ms` (window_ms == 0: everything
# at or before now_ms); future samples never enter the baseline. Population
# statistics; an empty or zero-spread baseline flags nothing.
function lab_detect_anomalies(request::AnomalyRequest)
    baseline = [
        (i, s)
        for (i, s) in enumerate(request.samples)
        if s.timestamp_ms <= request.now_ms &&
           (request.window_ms == zero(UInt64) || s.timestamp_ms + request.window_ms > request.now_ms)
    ]
    if isempty(baseline)
        return AnomalyResponse(mean = zero(Float64), stddev = zero(Float64), anomalies = Vector{AnomalyHit}())
    end
    n = Float64(length(baseline))
    mean = sum(s.value for (_, s) in baseline) / n
    variance = sum((s.value - mean)^2 for (_, s) in baseline) / n
    stddev = sqrt(variance)
    anomalies = Vector{AnomalyHit}()
    if stddev != zero(Float64)
        for (i, s) in baseline
            z = (s.value - mean) / stddev
            if abs(z) >= request.min_z
                push!(anomalies, AnomalyHit(index = UInt32(i), value = s.value, z = z))
            end
        end
    end
    AnomalyResponse(mean = mean, stddev = stddev, anomalies = anomalies)
end

# Recency-weighted ranking: score = relevance * 2^(-age / half_life_ms),
# age floored at 0 (an item updated after the injected clock is not
# penalized), no decay when half_life_ms == 0. Sorted by score descending,
# ties by id byte-order; limit 0 keeps everything.
function lab_rank(request::RankRequest)
    scored = Vector{Tuple{String, Float64}}()
    for item in request.items
        # Saturating age, mirroring Rust's saturating_sub: UInt64 arithmetic
        # wraps in Julia, so updated_ms > now_ms must be clamped, not wrapped.
        age = item.updated_ms > request.now_ms ? 0.0 : Float64(request.now_ms - item.updated_ms)
        score = if request.half_life_ms == zero(UInt64)
            Float64(item.relevance)
        else
            item.relevance * 2.0^(-age / Float64(request.half_life_ms))
        end
        push!(scored, (item.id, score))
    end
    sort!(scored; by = ((id, score),) -> (-score, id))
    limit = request.limit == zero(UInt32) ? length(scored) : Int(request.limit)
    hits = [
        RankedHit(rank = UInt32(i), id = id, score = score)
        for (i, (id, score)) in enumerate(Iterators.take(scored, limit))
    ]
    RankResponse(hits = hits)
end

# Usage-timing aggregation (0.3 stage-2 D2.2): per-kind gap statistics and
# the last-seen instant over the same event stream lab_usage_analytics
# consumes. Events are sorted by (timestamp_ms, kind); consecutive events
# of one kind form gaps; response reports min / median / p90 / max over the
# gaps plus last_ms and the event count. Kinds sort by median gap
# DESCENDING (slowest cadence first), ties by kind byte-order; a
# single-event kind has no gaps and sorts last with zero gap fields.
# Events after the injected clock (now_ms) never enter the aggregation.
function lab_usage_timings(request::UsageTimingsRequest)
    # Observable events only, paired in timestamp order with kind as the
    # deterministic tiebreak — the same rule the Rust mirror applies.
    observable = sort(
        [e for e in request.events if e.timestamp_ms <= request.now_ms];
        by = e -> (e.timestamp_ms, e.kind),
    )
    gaps = Dict{String, Vector{UInt64}}()
    last_ms = Dict{String, UInt64}()
    counts = Dict{String, UInt64}()
    for e in observable
        k = e.kind
        if haskey(last_ms, k)
            # UInt64 arithmetic wraps in Julia; event order is ascending by
            # construction, so the difference is non-negative anyway.
            push!(get!(gaps, k, Vector{UInt64}()), e.timestamp_ms - last_ms[k])
        end
        counts[k] = get(counts, k, zero(UInt64)) + one(UInt64)
        last_ms[k] = e.timestamp_ms
    end

    function median_of(vs::Vector{UInt64})::Float64
        n = length(vs)
        n == zero(Int) && return zero(Float64)
        sorted = sort(vs)
        if isodd(n)
            Float64(sorted[cld(n, 2)])
        else
            (Float64(sorted[cld(n, 2) - 1]) + Float64(sorted[cld(n, 2)])) / 2.0
        end
    end
    function p90_of(vs::Vector{UInt64})::Float64
        n = length(vs)
        n == zero(Int) && return zero(Float64)
        sorted = sort(vs)
        rank = max(1, Int(ceil(0.9 * Float64(n))))
        Float64(sorted[rank])
    end

    timings = [
        begin
            has_cadence = counts[k] > one(UInt64)
            vs = get(gaps, k, UInt64[])
            KindTiming(
                kind = k,
                count = counts[k],
                last_ms = last_ms[k],
                gap_min_ms = has_cadence ? minimum(vs) : zero(UInt64),
                gap_median_ms = median_of(vs),
                gap_p90_ms = p90_of(vs),
                gap_max_ms = has_cadence ? maximum(vs) : zero(UInt64),
            )
        end
        for k in sort(collect(keys(counts)); by = first)
    ]
    # Slowest cadence first; kinds with no gaps (single event) sort last;
    # ties by kind byte-order — a total order, like lab_rank's.
    sort!(timings; by = t -> (
        t.count <= one(UInt64),              # no-cadence kinds last
        t.count > one(UInt64) ? -t.gap_median_ms : 0.0,
        t.kind,
    ))
    limit = request.limit == zero(UInt32) ? length(timings) : Int(request.limit)
    UsageTimingsResponse(kinds = timings[1:min(end, limit)])
end

function main()
    (port, init_delay_ms, debug) = parse_args(ARGS)
    server = GRPCServer("127.0.0.1", port; enable_health_check = true, debug_mode = debug)

    # Monotonic per-process call count, assigned by the serving side —
    # lets clients observe that distinct calls reached the sidecar.
    sequence = Threads.Atomic{UInt64}(0)

    register_Lab_Echo!(server) do ctx, request::EchoRequest
        if !isempty(request.fail_with)
            # StatusCode is a module whose @enum instances are bound as module
            # fields (StatusCode.INVALID_ARGUMENT); resolve the wire-name to the
            # enum value, UNKNOWN fallback.
            code = try
                getfield(StatusCode, Symbol(request.fail_with))
            catch
                StatusCode.UNKNOWN
            end
            throw(GRPCError(code, "spike: forced failure ($(request.fail_with))"))
        end
        n = Threads.atomic_add!(sequence, UInt64(1)) + 1
        EchoResponse(payload = request.payload, sequence = n)
    end

    register_Lab_UsageAnalytics!(server) do ctx, request::UsageAnalyticsRequest
        lab_usage_analytics(request)
    end

    register_Lab_DetectAnomalies!(server) do ctx, request::AnomalyRequest
        lab_detect_anomalies(request)
    end

    register_Lab_Rank!(server) do ctx, request::RankRequest
        lab_rank(request)
    end

    register_Lab_UsageTimings!(server) do ctx, request::UsageTimingsRequest
        lab_usage_timings(request)
    end

    # Simulated init: health stays NOT_SERVING until the window elapses,
    # then SERVING. run() blocks; the init runs on a background task.
    # Both entries are set: the empty name is the overall server health and
    # the service name is what a client probing soryn.lab.v1.Lab receives
    # (gRPCServer.jl defaults unknown services to SERVICE_UNKNOWN).
    @async begin
        if init_delay_ms > 0
            sleep(init_delay_ms / 1000)
        end
        set_health!(server, HealthStatus.SERVING)
        set_health!(server, "soryn.lab.v1.Lab", HealthStatus.SERVING)
        @info "spike: init complete, health SERVING"
        flush(stdout)
        flush(stderr)
    end

    @info "spike: soryn.lab.v1 Lab server listening" port init_delay_ms
    run(server)
end

main()
