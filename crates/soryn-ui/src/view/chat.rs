//! Chat session state: streaming assistant replies with cited sources.

use crate::backend::ChatResponse;

/// One message in the conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    pub body: String,
    /// File paths cited by an assistant message.
    pub citations: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// Chat pane state machine: draft → pending → streamed reply.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatSession {
    messages: Vec<ChatMessage>,
    draft: String,
    /// Reply currently being streamed; empty when idle.
    streaming_body: String,
    in_flight: bool,
}

impl ChatSession {
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
            draft: String::new(),
            streaming_body: String::new(),
            in_flight: false,
        }
    }

    /// Empty state: a call to action, never a blank pane.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && !self.in_flight
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// The partially streamed assistant body, for the loading state.
    pub fn streaming_body(&self) -> &str {
        &self.streaming_body
    }

    pub fn draft_changed(&mut self, text: String) {
        self.draft = text;
    }

    /// Begin sending: the draft becomes a user message and the pane
    /// enters its pending state. No-op on an empty draft.
    pub fn send(&mut self) -> Option<String> {
        let text = self.draft.trim().to_string();
        if text.is_empty() || self.in_flight {
            return None;
        }
        self.draft = String::new();
        self.in_flight = true;
        self.streaming_body = String::new();
        self.messages.push(ChatMessage {
            role: Role::User,
            body: text.clone(),
            citations: Vec::new(),
        });
        Some(text)
    }

    /// A reply chunk arrived (stage 0 delivers one chunk; the local model
    /// streams later without touching callers).
    pub fn reply_chunk(&mut self, chunk: &str) {
        self.streaming_body.push_str(chunk);
    }

    /// The backend finished: the streamed body settles into a message.
    pub fn reply_completed(&mut self, response: &ChatResponse) {
        self.in_flight = false;
        let mut body = std::mem::take(&mut self.streaming_body);
        if body.is_empty() {
            body = response.reply.clone();
        }
        self.messages.push(ChatMessage {
            role: Role::Assistant,
            body,
            citations: response.citations.clone(),
        });
    }

    /// The backend failed: leave the user's message, drop the pending
    /// state, and surface the error inline.
    pub fn reply_failed(&mut self, error: &str) {
        self.in_flight = false;
        self.streaming_body = String::new();
        self.messages.push(ChatMessage {
            role: Role::Assistant,
            body: format!("Backend error: {error}"),
            citations: Vec::new(),
        });
    }

    /// The user stopped a streaming reply (D1.4): the partial body
    /// settles into the transcript as-is — marked, so the transcript
    /// never presents a truncated answer as complete.
    pub fn reply_stopped(&mut self) {
        if !self.in_flight {
            return;
        }
        self.in_flight = false;
        let body = std::mem::take(&mut self.streaming_body);
        self.messages.push(ChatMessage {
            role: Role::Assistant,
            body: if body.is_empty() {
                "(stopped before any output)".to_string()
            } else {
                format!("{body}\n\n(stopped)")
            },
            citations: Vec::new(),
        });
    }
}

impl Default for ChatSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(body: &str) -> ChatResponse {
        ChatResponse {
            reply: body.to_string(),
            citations: vec!["~/scans/invoice.pdf".to_string()],
        }
    }

    #[test]
    fn send_turns_draft_into_user_message() {
        let mut session = ChatSession::new();
        session.draft_changed("summarize my scans".to_string());
        assert_eq!(session.send().as_deref(), Some("summarize my scans"));
        assert!(session.draft().is_empty());
        assert!(session.in_flight());
        assert_eq!(session.messages().len(), 1);
        assert_eq!(session.messages()[0].role, Role::User);
    }

    #[test]
    fn empty_draft_never_sends() {
        let mut session = ChatSession::new();
        session.draft_changed("   ".to_string());
        assert!(session.send().is_none());
        assert!(session.is_empty());
    }

    #[test]
    fn reply_streams_then_settles_with_citations() {
        let mut session = ChatSession::new();
        session.draft_changed("hi".to_string());
        session.send();
        session.reply_chunk("Twelve invoices");
        session.reply_chunk(", totaling $14k.");
        assert_eq!(session.streaming_body(), "Twelve invoices, totaling $14k.");
        session.reply_completed(&reply("fallback"));
        assert!(!session.in_flight());
        assert_eq!(session.messages().len(), 2);
        let assistant = session.messages.last().unwrap();
        assert_eq!(assistant.body, "Twelve invoices, totaling $14k.");
        assert_eq!(assistant.citations, vec!["~/scans/invoice.pdf".to_string()]);
    }

    #[test]
    fn completed_reply_falls_back_to_response_body() {
        let mut session = ChatSession::new();
        session.draft_changed("hi".to_string());
        session.send();
        session.reply_completed(&reply("full body"));
        assert_eq!(session.messages().last().unwrap().body, "full body");
    }

    #[test]
    fn failure_is_inline_and_resets_pending() {
        let mut session = ChatSession::new();
        session.draft_changed("hi".to_string());
        session.send();
        session.reply_failed("capability failed");
        assert!(!session.in_flight());
        assert!(session
            .messages()
            .last()
            .unwrap()
            .body
            .contains("Backend error"));
    }

    #[test]
    fn no_send_while_in_flight() {
        let mut session = ChatSession::new();
        session.draft_changed("first".to_string());
        session.send();
        session.draft_changed("second".to_string());
        assert!(session.send().is_none());
        assert_eq!(session.messages().len(), 1);
    }

    // ---- D1.4: stopping a stream settles the transcript honestly ----

    #[test]
    fn stop_settles_the_partial_body_marked() {
        let mut session = ChatSession::new();
        session.draft_changed("hi".to_string());
        session.send();
        session.reply_chunk("partial answer so");
        session.reply_chunk(" far");
        session.reply_stopped();
        assert!(!session.in_flight());
        assert_eq!(session.messages().len(), 2);
        let assistant = session.messages.last().unwrap();
        // The prefix generated before the stop, marked as stopped —
        // never presented as a complete answer.
        assert_eq!(assistant.body, "partial answer so far\n\n(stopped)");
        // A stopped reply carries no citations: none were composed.
        assert!(assistant.citations.is_empty());
    }

    #[test]
    fn stop_before_any_output_is_recorded() {
        let mut session = ChatSession::new();
        session.draft_changed("hi".to_string());
        session.send();
        session.reply_stopped();
        assert!(!session.in_flight());
        assert_eq!(
            session.messages().last().unwrap().body,
            "(stopped before any output)"
        );
    }

    #[test]
    fn stop_when_idle_is_a_no_op() {
        let mut session = ChatSession::new();
        session.reply_stopped();
        assert!(session.is_empty());
        assert_eq!(session.messages().len(), 0);
    }

    /// The golden identity (D1.4 AC 3) at the view-model level: the
    /// chunks streamed in, settled by `reply_completed`, produce the
    /// same message the pre-streaming one-shot path produced — same
    /// body, same citations, one message shape either way.
    #[test]
    fn streamed_completion_matches_the_one_shot_message() {
        let streamed = {
            let mut session = ChatSession::new();
            session.draft_changed("hi".to_string());
            session.send();
            for token in ["Twelve ", "invoices, ", "totaling $14k."] {
                session.reply_chunk(token);
            }
            session.reply_completed(&reply("Twelve invoices, totaling $14k."));
            session.messages().last().unwrap().clone()
        };
        let one_shot = {
            let mut session = ChatSession::new();
            session.draft_changed("hi".to_string());
            session.send();
            session.reply_completed(&reply("Twelve invoices, totaling $14k."));
            session.messages().last().unwrap().clone()
        };
        assert_eq!(streamed, one_shot);
    }
}
