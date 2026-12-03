# Regenerate the Julia code for soryn.lab.v1 (run from this directory):
#   julia --project=. gen.jl
# Requires the proto files under proto/ (copied from soryn/proto/).
# Both gRPCServer and gRPCClient must be loaded so the generation emits
# message types plus the client stubs and server registration functions.

using ProtoBuf
using gRPCServer
using gRPCClient

mkpath("gen")
protojl("soryn.lab.v1.proto", "proto", "gen"; always_use_modules = true, add_kwarg_constructors = true)
println("codegen written to gen/")
