# SORYN lab sysimage — precompile execution file (stage-3 D6).
#
# Feeds PackageCompiler.create_sysimage the exact load path the lab
# sidecar pays for at cold start: the gRPC/HTTP stack, the committed
# soryn.lab.v1 generated code, server construction, handler registration,
# and the health flip. run() is deliberately NOT called — the sysimage
# bakes compiled package state, not a running process.
#
# Used by soryn/docs/sysimage-cold-start.md's measurement protocol:
#   julia --project=sysimage_env -e '
#     using PackageCompiler
#     create_sysimage(["ProtoBuf", "gRPCServer", "gRPCClient"];
#         sysimage_path="sysimage/soryn_lab.so",
#         precompile_execution_file="sysimage_precompile.jl")'
# The sysimage/ directory is a build artifact — never committed.

using gRPCServer
using gRPCServer: StatusCode, GRPCError, HealthStatus
using ProtoBuf

include(joinpath(@__DIR__, "gen", "soryn", "lab", "v1", "v1.jl"))
using .v1

# Construct + register exactly what server.jl's main() does before run().
server = GRPCServer("127.0.0.1", 0; enable_health_check = true)

sequence = Threads.Atomic{UInt64}(0)
register_Lab_Echo!(server) do ctx, request::EchoRequest
    if !isempty(request.fail_with)
        code = try
            getfield(StatusCode, Symbol(request.fail_with))
        catch
            StatusCode.UNKNOWN
        end
        throw(GRPCError(code, "precompile: forced failure ($(request.fail_with))"))
    end
    n = Threads.atomic_add!(sequence, UInt64(1)) + 1
    EchoResponse(payload = request.payload, sequence = n)
end

# One in-process Echo call so the generated message types and the dispatch
# path are compiled into the image. The D4 pipeline handlers (analytics,
# anomalies, ranking) are defined in server.jl — not includable here without
# running its main() — and are cheap to compile; the cold-start cost this
# image targets is the gRPC/HTTP stack, generated code, and registration.
EchoResponse(payload = "precompile", sequence = UInt64(1))

set_health!(server, HealthStatus.SERVING)
set_health!(server, "soryn.lab.v1.Lab", HealthStatus.SERVING)

nothing
