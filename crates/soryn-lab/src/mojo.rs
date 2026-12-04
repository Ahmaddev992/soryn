//! Experimental Mojo backend (stage-2 D4, feature-gated: `--features mojo`).
//!
//! The Mojo numerical toolchain is Linux-oriented with no native Windows
//! support and no mature CI story (stage-2 web findings, 2026-08-18
//! Apache-2.0 licensing note), so this backend is **experimental by
//! contract, not by runtime**: the deliverable is the `soryn.lab.v1` gRPC
//! contract a Mojo-compiled sidecar would serve, and this module is the
//! host-side wiring for it — the same [`SidecarLab`] transport and
//! [`LabBackend`] semantics, with Mojo's documented spawn contract
//! ([`MOJO_SIDECAR_BINARY`], same `--port` / `--init-delay` /
//! `grpc.health.v1` interface as the Julia sidecar). The contract test
//! (`tests/mojo_contract.rs`, compiled only under this feature) runs the
//! backend against the in-process mock standing in for the
//! unbuildable-in-CI Mojo binary; no Mojo toolchain is required to compile
//! or run it, and the default build (`default = []`) contains none of this
//! module. Not in default CI (house rule: ubuntu job stays Julia-free and
//! Mojo-free).
//!
//! NO-GO note for the PR: a real Mojo sidecar was not run this stage — the
//! toolchain has no Windows target (SORYN's primary platform) and CI has no
//! Mojo runner. The contract is the deliverable; Mojo rides it.

use std::sync::Arc;

use crate::capability::SidecarLab;
use crate::sidecar::SidecarHost;

/// Name the Mojo-compiled sidecar binary is expected to ship under
/// (documented spawn contract, matching `lab/julia/server.jl`'s interface:
/// `--port`, `--init-delay`, `soryn.lab.v1` + `grpc.health.v1`).
pub const MOJO_SIDECAR_BINARY: &str = "soryn_lab_mojo";

/// Lab backend for a Mojo-compiled sidecar. Wire-identical to the Julia
/// sidecar: same proto, same health lifecycle, same deterministic pipeline
/// semantics — a Mojo sidecar is a drop-in, so the backend *is* a
/// [`SidecarLab`] over the same supervised host.
#[derive(Clone)]
pub struct MojoLab {
    inner: SidecarLab,
}

impl MojoLab {
    pub fn new(host: Arc<SidecarHost>) -> Self {
        Self {
            inner: SidecarLab::new(host),
        }
    }

    /// The spawn contract a Mojo build must satisfy to be a valid sidecar.
    pub fn spawn_contract(&self) -> SpawnContract {
        SpawnContract {
            binary: MOJO_SIDECAR_BINARY,
            args: &["--port", "<port>", "--init-delay", "<ms>"],
            services: &["soryn.lab.v1.Lab", "grpc.health.v1.Health"],
        }
    }
}

/// Documented sidecar interface: what a Mojo build must serve to be
/// wire-compatible. Checked by `tests/mojo_contract.rs` against the mock.
#[derive(Debug, PartialEq, Eq)]
pub struct SpawnContract {
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub services: &'static [&'static str],
}

impl crate::capability::LabBackend for MojoLab {
    fn usage_analytics(
        &self,
        request: soryn_ipc::labpb::lab::UsageAnalyticsRequest,
    ) -> crate::capability::BackendFuture<'_, soryn_ipc::labpb::lab::UsageAnalyticsResponse> {
        self.inner.usage_analytics(request)
    }

    fn detect_anomalies(
        &self,
        request: soryn_ipc::labpb::lab::AnomalyRequest,
    ) -> crate::capability::BackendFuture<'_, soryn_ipc::labpb::lab::AnomalyResponse> {
        self.inner.detect_anomalies(request)
    }

    fn rank(
        &self,
        request: soryn_ipc::labpb::lab::RankRequest,
    ) -> crate::capability::BackendFuture<'_, soryn_ipc::labpb::lab::RankResponse> {
        self.inner.rank(request)
    }

    /// Anomaly scoring over usage timings (0.3 stage-3 D3.1) — the
    /// numerical pipeline that proves the seam generalizes: a Mojo sidecar
    /// answers it over the same contract, with zero Mojo-specific machinery
    /// beyond this delegation.
    fn timing_anomalies(
        &self,
        request: soryn_ipc::labpb::lab::TimingAnomaliesRequest,
    ) -> crate::capability::BackendFuture<'_, soryn_ipc::labpb::lab::TimingAnomaliesResponse> {
        self.inner.timing_anomalies(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_contract_names_the_mojo_binary_and_services() {
        let host = Arc::new(SidecarHost::new(crate::SidecarConfig::new(
            "127.0.0.1:1".parse().unwrap(),
        )));
        let contract = MojoLab::new(host).spawn_contract();
        assert_eq!(contract.binary, "soryn_lab_mojo");
        assert_eq!(
            contract.services,
            &["soryn.lab.v1.Lab", "grpc.health.v1.Health"]
        );
    }
}
