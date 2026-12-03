//! The filter-port client seam — the broker's side of the D5 contract.
//!
//! The broker is the filter-port **client** (`FilterConnectCommunicationPort`
//! against the driver's server port; the server side is D5's minifilter).
//! The seam here is the trait [`FilterPort`]: the runtime implements it on
//! Windows over fltlib (compile-gated on the CI msvc leg — runtime behavior
//! is verified on the owner's Windows VM, owner-gated and never claimed as
//! CI-covered), and tests implement it with an in-memory double, so the
//! session logic is exercised with **real session logic over a fake port** —
//! the `FakeSandbox` principle.
//!
//! Message bytes crossing this seam are exactly the pinned protocol of
//! [`crate::port_protocol`]: every inbound message is decoded/validated
//! there (untrusted input, bounded, versioned) before anything acts on it.
//! Outbound sends get finite timeouts per the contract.

use std::time::Duration;

use crate::error::BrokerError;

/// One message from the driver, already read off the port. The session
/// validates it through [`crate::port_protocol`] before use. The
/// `FILTER_MESSAGE_HEADER`/reply framing (message id, `FilterReplyMessage`)
/// is consumed inside the platform implementation — the session sees only
/// protocol bodies.
pub struct InboundMessage {
    pub body: Vec<u8>,
}

/// The filter-port seam. `send` carries a finite timeout and the three
/// normal failure outcomes (timeout, disconnect, cancel) surface as
/// typed errors — there is no kernel-side reply-cancel; a failed send
/// IS the cancellation path (the pinned contract).
pub trait FilterPort: Send + Sync + 'static {
    /// Send `body` to the driver and wait for its reply up to `timeout`.
    /// Returns the reply body. Timeout/disconnect/cancel are normal
    /// outcomes: typed errors, never panics.
    fn send<'a>(
        &'a self,
        body: &'a [u8],
        timeout: Duration,
    ) -> crate::session::PortFuture<'a, Result<Vec<u8>, BrokerError>>;

    /// Receive the next driver message. Returns `None` when the port is
    /// closed (driver unloaded / broker shutting down) — the session's
    /// normal exit.
    fn receive<'a>(&'a self) -> crate::session::PortFuture<'a, Option<InboundMessage>>;
}

/// Open the driver's communication port. The production constructor —
/// `FilterConnectCommunicationPort` over fltlib on Windows; a typed
/// [`BrokerError::DriverAbsent`] everywhere else (the degradation twin,
/// exercised by the driver-absent path test on ubuntu).
pub fn connect_driver_port(port_name: &str) -> Result<Box<dyn FilterPort>, BrokerError> {
    #[cfg(windows)]
    {
        crate::filter_port_windows::connect(port_name)
    }
    #[cfg(not(windows))]
    {
        let _ = port_name;
        Err(BrokerError::DriverAbsent {
            port: port_name.to_string(),
            message: "filter communication ports are a Windows capability; \
                      this platform has no minifilter driver"
                .to_string(),
        })
    }
}
