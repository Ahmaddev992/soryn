//! The Windows fltlib filter-port client (compile-gated: the CI msvc leg
//! type-checks this module; runtime behavior — an actual driver
//! conversation — is verified on the owner's Windows VM, owner-gated and
//! never claimed as CI-covered).
//!
//! The fltlib entry points are declared by hand (`#[link(name =
//! "fltlib")]`) instead of through generated bindings: the declarations
//! are the documented ones, pinned here where review can check them
//! against the contract header. Framing: user-mode receives are
//! `FILTER_MESSAGE_HEADER` (16 bytes) + message body; sends that expect
//! replies carry the `FILTER_REPLY_HEADER`. All of that framing is
//! consumed inside this module — the session sees protocol bodies only.

#![cfg(windows)]

use std::time::Duration;

use windows::core::HRESULT;
use windows::Win32::Foundation::HANDLE;

use crate::error::BrokerError;
use crate::filter_port::FilterPort;
use crate::filter_port::InboundMessage;
use crate::session::PortFuture;

/// `FILTER_MESSAGE_HEADER` (documented layout: `ULONG ReplyStatus` +
/// three reserved `ULONG`s — 16 bytes on every supported arch).
#[repr(C)]
struct FilterMessageHeader {
    reply_status: u32,
    reserved: [u32; 3],
}

const MESSAGE_HEADER_SIZE: usize = std::mem::size_of::<FilterMessageHeader>();

// The documented fltlib client entry points (declared, not generated —
// see the module doc). FilterReplyMessage is pinned for the reply flow
// D5's pending-message design uses; the current session is send-only.
#[link(name = "fltlib")]
extern "system" {
    fn FilterConnectCommunicationPort(
        port_name: windows::core::PCWSTR,
        options: u32,
        context: *const std::ffi::c_void,
        size_of_context: u16,
        security_attributes: *const std::ffi::c_void,
        port: *mut HANDLE,
    ) -> HRESULT;

    fn FilterGetMessage(
        port: HANDLE,
        message_buffer: *mut std::ffi::c_void,
        message_buffer_size: u32,
        overlapped: *mut std::ffi::c_void, // LPOVERLAPPED; null = synchronous
    ) -> HRESULT;

    fn FilterSendMessage(
        port: HANDLE,
        send_buffer: *const std::ffi::c_void,
        send_buffer_size: u32,
        recv_buffer: *mut std::ffi::c_void,
        recv_buffer_size: u32,
        bytes_returned: *mut u32,
    ) -> HRESULT;

    #[allow(dead_code)] // pinned for D5's pending-message reply flow
    fn FilterReplyMessage(
        port: HANDLE,
        reply_header: *const std::ffi::c_void,
        reply_size: u32,
    ) -> HRESULT;
}

/// The open client port. One broker session owns one; `Arc` so the
/// blocking I/O closures and the runtime share it.
pub struct WindowsFilterPort {
    port: std::sync::Mutex<HANDLE>,
    /// Bounded receive: the largest message the driver may deliver —
    /// the pinned protocol's event size plus framing.
    max_message: u32,
}

// The handle is a kernel-side integer; the port guards it with its own
// mutex and every use is a synchronous fltlib call.
unsafe impl Send for WindowsFilterPort {}
unsafe impl Sync for WindowsFilterPort {}

/// A `HANDLE` that may cross into a blocking closure. fltlib handles are
/// process-global kernel integer handles, valid from any thread — the
/// windows-rs `HANDLE` is conservatively `!Send` because it is a bare
/// pointer type; this wrapper states the documented property once, here,
/// next to the calls that rely on it.
#[derive(Clone, Copy)]
struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

impl SendHandle {
    fn get(&self) -> HANDLE {
        self.0
    }
}

/// Map a failed fltlib call to the typed broker error. `ERROR_...`
/// values not found / access denied on connect are the driver-absent
/// class — the app's fallback-selection trigger.
fn connect_error(port: &str, hresult: HRESULT) -> BrokerError {
    BrokerError::DriverAbsent {
        port: port.to_string(),
        message: format!("FilterConnectCommunicationPort failed: {hresult:?}"),
    }
}

impl WindowsFilterPort {
    /// Open the filter communication port (`FilterConnectCommunicationPort`,
    /// no connect context — the D5 server port does not require one).
    pub fn connect(port_name: &str) -> Result<Self, BrokerError> {
        let wide: Vec<u16> = port_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut handle = HANDLE::default();
        let hresult = unsafe {
            FilterConnectCommunicationPort(
                windows::core::PCWSTR(wide.as_ptr()),
                0, // options
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut handle,
            )
        };
        if hresult.is_err() {
            return Err(connect_error(port_name, hresult));
        }
        Ok(Self {
            port: std::sync::Mutex::new(handle),
            max_message: (MESSAGE_HEADER_SIZE + crate::port_protocol::FILE_EVENT_SIZE) as u32,
        })
    }

    /// Blocking receive on the port handle, run on a blocking thread so
    /// the async session never ties up a runtime worker. `None` = the
    /// port closed (the session's normal exit).
    async fn get_message(&self) -> Option<Vec<u8>> {
        let handle = SendHandle(*self.port.lock().expect("filter port handle mutex poisoned"));
        let max = self.max_message as usize;
        let result = tokio::task::spawn_blocking(move || {
            let mut buffer = vec![0u8; max];
            let hresult = unsafe {
                FilterGetMessage(
                    handle.get(),
                    buffer.as_mut_ptr().cast(),
                    max as u32,
                    std::ptr::null_mut(),
                )
            };
            if hresult.is_err() {
                // Port closed / cancelled / filter unloading — the normal
                // end of the conversation, never a panic.
                None
            } else {
                Some(buffer)
            }
        })
        .await
        .ok()?; // join failure only on runtime shutdown
                // The header precedes the body; hand the session the body only.
        result.map(|mut buffer| {
            buffer.drain(..MESSAGE_HEADER_SIZE);
            buffer
        })
    }

    /// Bounded send: `FilterSendMessage` (no reply wait — the driver's
    /// asynchronous channel answers by message) wrapped in a hard tokio
    /// timeout, honoring the contract's finite-timeout rule.
    async fn send_message(&self, body: &[u8], timeout: Duration) -> Result<Vec<u8>, BrokerError> {
        let handle = SendHandle(*self.port.lock().expect("filter port handle mutex poisoned"));
        let body = body.to_vec();
        let call = tokio::task::spawn_blocking(move || {
            let mut returned: u32 = 0;
            let hresult = unsafe {
                FilterSendMessage(
                    handle.get(),
                    body.as_ptr().cast(),
                    body.len() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                )
            };
            hresult
        });
        match tokio::time::timeout(timeout, call).await {
            Ok(Ok(hresult)) if hresult.is_ok() => Ok(Vec::new()),
            Ok(Ok(hresult)) => Err(BrokerError::PortLost {
                message: format!("FilterSendMessage failed: {hresult:?}"),
            }),
            Ok(Err(join)) => Err(BrokerError::PortLost {
                message: format!("send task failed: {join}"),
            }),
            Err(_) => {
                // The finite timeout elapsed: a normal outcome (the
                // driver is busy or the port is wedged), surfaced typed —
                // never an unbounded kernel wait.
                Err(BrokerError::PortLost {
                    message: format!("FilterSendMessage exceeded the {timeout:?} timeout"),
                })
            }
        }
    }
}

impl FilterPort for WindowsFilterPort {
    fn send<'a>(
        &'a self,
        body: &'a [u8],
        timeout: Duration,
    ) -> PortFuture<'a, Result<Vec<u8>, BrokerError>> {
        Box::pin(self.send_message(body, timeout))
    }

    fn receive<'a>(&'a self) -> PortFuture<'a, Option<InboundMessage>> {
        Box::pin(async move { self.get_message().await.map(|body| InboundMessage { body }) })
    }
}

/// The production constructor: open the driver's port by name.
pub fn connect(port_name: &str) -> Result<Box<dyn FilterPort>, BrokerError> {
    WindowsFilterPort::connect(port_name).map(|port| Box::new(port) as Box<dyn FilterPort>)
}
