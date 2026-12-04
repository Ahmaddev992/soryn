//! The streaming invocation transport (0.4 D1.3): how a capability
//! emits chunks — tokens, events, partials — while the caller reads
//! them, instead of one-shot aggregation.
//!
//! The shape is caller-driven: [`CapabilityRegistry::invoke_streaming`]
//! hands the bounded sender to the capability's stream handler and
//! returns a [`CapabilityStream`] the consumer polls. The registry never
//! spawns — the consumer's own polling drives the producer — so the
//! transport works under tokio *and* under iced's non-tokio executor,
//! and cancellation is structural: dropping the stream drops the
//! producer future mid-await and frees its resources.

use std::fmt;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::capability::HandlerFuture;

/// Bounded channel capacity for one streaming invocation. Backpressure,
/// not buffering, is the congestion policy: a slow consumer parks the
/// producer at `send` once the buffer is full, so a stream's memory is
/// bounded by this constant, never by the output length.
pub const STREAM_CHANNEL_CAPACITY: usize = 64;

/// One event on a streaming invocation. The contract: zero or more
/// [`StreamEvent::Chunk`]s, then exactly one terminal event —
/// [`StreamEvent::Final`] or [`StreamEvent::Failed`] — and then the
/// stream closes. Denials (policy, scope, tier) never become events;
/// they are typed `CoreError`s returned before the stream exists.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// One incremental piece of output: a token, an event, a partial.
    Chunk { data: Value },
    /// Terminal success. `output` is the composed result — the same
    /// `Value` the one-shot `invoke` would have returned.
    Final { output: Value },
    /// Terminal failure. `message` is the handler's own words, the same
    /// message one-shot `invoke` surfaces as `CapabilityFailed`.
    Failed { message: String },
}

impl StreamEvent {
    /// Convenience constructor for the common text-chunk case.
    pub fn chunk(data: impl Into<Value>) -> Self {
        Self::Chunk { data: data.into() }
    }

    /// True for the two terminal variants. A consumer can rely on:
    /// after the first terminal event, `recv` yields `None`.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Chunk { .. })
    }
}

/// The streaming half of a capability's handler contract: receives the
/// step input and the bounded sender, emits [`StreamEvent::Chunk`]s as
/// it produces, and returns the composed output (or a failure message)
/// that the registry turns into the terminal event. Declared only
/// through [`RegisteredCapability::new_streaming`](crate::capability::RegisteredCapability::new_streaming)
/// — the pairing with the catalog's stream flag is enforced by the
/// constructor, not by convention.
pub type StreamHandlerFn =
    Arc<dyn Fn(Value, mpsc::Sender<StreamEvent>) -> HandlerFuture + Send + Sync>;

/// A streaming invocation in progress: the caller-driven producer and
/// the bounded channel between it and the consumer.
///
/// Polled through [`CapabilityStream::recv`]. Every poll drives the
/// producer one step, then yields the next queued event — no runtime,
/// no spawn. Dropping the stream cancels the invocation: the producer
/// future (and every sender clone it holds) drops mid-await, and its
/// resources free at that point.
pub struct CapabilityStream {
    /// The producer: the capability's handler future, polled by
    /// `poll_next` until it completes. `None` once completed — its
    /// terminal event then waits in `terminal` for channel space.
    producer: Option<HandlerFuture>,
    /// The registry-side sender. Held until the terminal event is queued,
    /// then dropped so the channel closes and the stream terminates.
    sender: Option<mpsc::Sender<StreamEvent>>,
    /// Events produced but not yet taken by the consumer.
    receiver: mpsc::Receiver<StreamEvent>,
    /// The completed producer's terminal event, retrying `try_send`
    /// while the buffer is full.
    terminal: Option<StreamEvent>,
}

impl fmt::Debug for CapabilityStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapabilityStream")
            .field("producer_running", &self.producer.is_some())
            .field("terminal_pending", &self.terminal.is_some())
            .finish_non_exhaustive()
    }
}

impl CapabilityStream {
    /// Assemble one invocation's stream. `producer` is either the
    /// capability's stream handler future (it received the sender) or,
    /// for a non-streaming capability, its one-shot invoke future — both
    /// produce the same terminal shape, so the state machine is shared.
    pub(crate) fn new(
        producer: HandlerFuture,
        sender: mpsc::Sender<StreamEvent>,
        receiver: mpsc::Receiver<StreamEvent>,
    ) -> Self {
        Self {
            producer: Some(producer),
            sender: Some(sender),
            receiver,
            terminal: None,
        }
    }

    /// The stream's single poll point: drive the producer one step,
    /// enqueue its terminal event when there is space, then yield the
    /// next buffered event — or `None` once the stream is closed and
    /// drained. A terminal event that did not fit this poll is retried
    /// on the next one: the consumer's own polling guarantees the
    /// revisiting wake.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        // Step 1: advance the producer. Its own `send` awaits are
        // what impose backpressure — a full buffer parks it here.
        if let Some(mut producer) = self.producer.take() {
            match producer.as_mut().poll(cx) {
                Poll::Ready(Ok(output)) => {
                    self.terminal = Some(StreamEvent::Final { output });
                }
                Poll::Ready(Err(message)) => {
                    self.terminal = Some(StreamEvent::Failed { message });
                }
                Poll::Pending => self.producer = Some(producer),
            }
        }

        // Step 2: a completed producer's terminal event. Retry while
        // the buffer is full. Dropping the sender after the terminal
        // event is what closes the stream.
        if self.producer.is_none() {
            if let Some(terminal) = self.terminal.take() {
                match self.sender.as_ref().map(|s| s.try_send(terminal)) {
                    Some(Ok(())) | None => self.sender = None,
                    Some(Err(mpsc::error::TrySendError::Full(terminal))) => {
                        self.terminal = Some(terminal);
                    }
                    Some(Err(mpsc::error::TrySendError::Closed(_))) => self.sender = None,
                }
            }
        }

        // Step 3: yield the next event.
        match self.receiver.poll_recv(cx) {
            Poll::Ready(event) => Poll::Ready(event),
            Poll::Pending => {
                let closed =
                    self.producer.is_none() && self.terminal.is_none() && self.sender.is_none();
                if closed {
                    // Producer completed, terminal queued and drained,
                    // sender dropped: nothing can arrive anymore.
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            }
        }
    }

    /// The next event, or `None` when the stream has closed. The
    /// consumer-side loop of a streaming invocation:
    ///
    /// ```ignore
    /// let mut stream = registry.invoke_streaming(name, &principal, input).await?;
    /// while let Some(event) = stream.recv().await { /* render the chunk */ }
    /// ```
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        poll_fn(|cx| self.poll_next(cx)).await
    }
}

#[cfg(test)]
mod tests;
