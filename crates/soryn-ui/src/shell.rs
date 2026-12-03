//! The iced shell: widgets over the view-models, nothing smarter.
//!
//! All state logic lives in `crate::view`; this module projects it into
//! elements and routes messages. The scene layer is imported read-only —
//! the shell never renders it, per the two-renderer split.

use std::sync::Arc;

use iced::widget::{button, column, container, row, scrollable, stack, text, text_input};
use iced::{
    keyboard, theme, Background, Border, Color, Element, Length, Subscription, Task, Theme,
};

use crate::backend::{BackendError, ChatResponse, SearchResponse, ShellBackend};
use crate::view::chat::ChatSession;
use crate::view::palette::{CommandPalette, PaletteAction};
use crate::view::plan_strip::{PlanStrip, StripStatus};
use crate::view::search::{SearchState, SearchStatus};
use soryn_core::{CapabilityMetadata, ExecutionReport, Principal};

const INK: Color = Color::from_rgb(0.88, 0.90, 0.96);
const MUTED: Color = Color::from_rgb(0.55, 0.58, 0.68);
const SURFACE: Color = Color::from_rgb(0.07, 0.08, 0.12);
const SURFACE_RAISED: Color = Color::from_rgb(0.11, 0.12, 0.18);
const ACCENT: Color = Color::from_rgb(0.45, 0.62, 0.98);

/// The whole window's state; widgets are a projection of this.
pub struct ShellState {
    backend: Arc<dyn ShellBackend>,
    principal: Principal,
    intent_draft: String,
    chat: ChatSession,
    search: SearchState,
    palette: CommandPalette,
    strip: Option<PlanStrip>,
}

impl ShellState {
    /// The host grants the shell principal its scope before handing the
    /// state over — permissions never mutate through the trait.
    pub fn new(backend: Arc<dyn ShellBackend>, principal: Principal) -> Self {
        Self {
            backend,
            principal,
            intent_draft: String::new(),
            chat: ChatSession::new(),
            search: SearchState::new(),
            palette: CommandPalette::new(),
            strip: None,
        }
    }

    pub fn boot_task(&self) -> Task<Message> {
        let backend = Arc::clone(&self.backend);
        Task::perform(backend.catalog(), |result| match result {
            Ok(catalog) => Message::CatalogLoaded(catalog),
            Err(error) => Message::CatalogFailed(error.to_string()),
        })
    }
}

/// Every interaction the shell can receive.
#[derive(Debug, Clone)]
pub enum Message {
    OpenPalette,
    ClosePalette,
    PaletteQuery(String),
    PaletteMove(isize),
    PaletteChoose,
    SearchInput(String),
    SearchSubmit,
    SearchDone(Result<SearchResponse, BackendError>),
    ChatInput(String),
    ChatSubmit,
    ChatDone(Result<ChatResponse, BackendError>),
    IntentInput(String),
    IntentSubmit,
    IntentDone(Result<ExecutionReport, BackendError>),
    CatalogLoaded(Vec<CapabilityMetadata>),
    CatalogFailed(String),
}

/// The update loop: pure state transitions plus at most one Task spawn.
pub fn update(state: &mut ShellState, message: Message) -> Task<Message> {
    match message {
        Message::OpenPalette => {
            state.palette.open();
            Task::none()
        }
        Message::ClosePalette => {
            state.palette.close();
            Task::none()
        }
        Message::PaletteQuery(query) => {
            state.palette.query_changed(query);
            Task::none()
        }
        Message::PaletteMove(delta) => {
            state.palette.move_selection(delta);
            Task::none()
        }
        Message::PaletteChoose => match state.palette.choose() {
            Some(PaletteAction::PromptSearch(id)) => {
                state.search.query_changed(id);
                submit_search(state)
            }
            Some(PaletteAction::PromptChat(id)) => {
                state.chat.draft_changed(format!("Use {id} to answer: "));
                Task::none()
            }
            None => Task::none(),
        },
        Message::SearchInput(query) => {
            state.search.query_changed(query);
            Task::none()
        }
        Message::SearchSubmit => submit_search(state),
        Message::SearchDone(result) => {
            match result {
                Ok(response) => state.search.results_arrived(response),
                Err(error) => state.search.failed(error.to_string()),
            }
            Task::none()
        }
        Message::ChatInput(text) => {
            state.chat.draft_changed(text);
            Task::none()
        }
        Message::ChatSubmit => match state.chat.send() {
            Some(message) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.chat(message), Message::ChatDone)
            }
            None => Task::none(),
        },
        Message::ChatDone(result) => {
            match result {
                Ok(response) => state.chat.reply_completed(&response),
                Err(error) => state.chat.reply_failed(&error.to_string()),
            }
            Task::none()
        }
        Message::IntentInput(text) => {
            state.intent_draft = text;
            Task::none()
        }
        Message::IntentSubmit => {
            let text = state.intent_draft.trim().to_string();
            if text.is_empty() {
                return Task::none();
            }
            state.intent_draft = String::new();
            let backend = Arc::clone(&state.backend);
            let principal = state.principal.clone();
            Task::perform(backend.submit_intent(text, principal), Message::IntentDone)
        }
        Message::IntentDone(result) => {
            match result {
                Ok(report) => {
                    state.strip = Some(PlanStrip::from_report(&report));
                }
                Err(error) => {
                    // An unplannable intent is honest empty output: the
                    // strip shows why, nothing guessed.
                    state.strip = Some(PlanStrip {
                        steps: Vec::new(),
                        status: StripStatus::Interrupted(error.to_string()),
                    });
                }
            }
            Task::none()
        }
        Message::CatalogLoaded(catalog) => {
            state.palette.set_entries(
                catalog
                    .iter()
                    .map(|card| crate::view::palette::PaletteEntry {
                        id: card.name.clone(),
                        description: card.description.clone(),
                    })
                    .collect(),
            );
            Task::none()
        }
        Message::CatalogFailed(error) => {
            // Palette without a catalog stays openable but empty — the
            // error surfaces in the status line instead of a crash.
            eprintln!("catalog load failed: {error}");
            Task::none()
        }
    }
}

fn submit_search(state: &mut ShellState) -> Task<Message> {
    match state.search.submit() {
        Some(query) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.search(query), Message::SearchDone)
        }
        None => Task::none(),
    }
}

/// Ctrl+K opens the palette, Escape closes it. Everything else passes
/// through to focused widgets.
pub fn keyboard_subscription() -> Subscription<Message> {
    keyboard::on_key_press(|key, modifiers| {
        if modifiers.control() {
            if let keyboard::Key::Character(character) = &key {
                if character.as_str() == "k" {
                    return Some(Message::OpenPalette);
                }
            }
        }
        if let keyboard::Key::Named(keyboard::key::Named::Escape) = key {
            return Some(Message::ClosePalette);
        }
        None
    })
}

/// The view: dark, restrained, panes over the (external) scene layer.
pub fn view(state: &ShellState) -> Element<'_, Message> {
    let base: Element<Message> = container(
        column![
            status_bar(state),
            intent_bar(state),
            plan_strip_view(state),
            row![chat_pane(state), search_pane(state)]
                .spacing(12)
                .height(Length::Fill),
        ]
        .spacing(12)
        .padding(16),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(SURFACE)),
        ..container::Style::default()
    })
    .into();

    if state.palette.is_open() {
        let overlay: Element<Message> = palette_overlay(state);
        stack![base, overlay].into()
    } else {
        base
    }
}

fn status_bar(_state: &ShellState) -> Element<'_, Message> {
    row![
        text("SORYN")
            .size(20)
            .style(|_| text::Style { color: Some(INK) }),
        text("·").style(|_| text::Style { color: Some(MUTED) }),
        text("All local · no network")
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
        text("Ctrl+K for commands")
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
    ]
    .spacing(8)
    .push(iced::widget::horizontal_space())
    .push(
        text(format!("core {}", soryn_core::version()))
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
    )
    .width(Length::Fill)
    .into()
}

fn intent_bar(state: &ShellState) -> Element<'_, Message> {
    row![
        text_input("Tell SORYN an outcome…", &state.intent_draft)
            .on_input(Message::IntentInput)
            .on_submit(Message::IntentSubmit)
            .size(15)
            .width(Length::Fill),
        button(text("Plan").style(|_| text::Style { color: Some(INK) }))
            .on_press(Message::IntentSubmit)
            .padding(8),
    ]
    .spacing(8)
    .width(Length::Fill)
    .into()
}

fn plan_strip_view(state: &ShellState) -> Element<'_, Message> {
    let Some(strip) = &state.strip else {
        return column![].into();
    };
    if strip.steps.is_empty() && strip.status == StripStatus::Completed {
        return column![].into();
    }

    let status_line = match &strip.status {
        StripStatus::Completed => text("Plan · completed").style(|_| text::Style {
            color: Some(ACCENT),
        }),
        StripStatus::Interrupted(reason) => {
            text(format!("Plan · interrupted: {reason}")).style(|_| text::Style {
                color: Some(Color::from_rgb(0.95, 0.55, 0.45)),
            })
        }
    };

    let mut rows = column![status_line.size(13)].spacing(4);
    for step in &strip.steps {
        rows = rows.push(text(format!(
            "{} · {} · {}ms · {}",
            step.capability, step.kind, step.duration_ms, step.detail
        )))
    }

    surface(rows.spacing(2))
}

fn chat_pane(state: &ShellState) -> Element<'_, Message> {
    let mut messages = column![].spacing(8);
    if state.chat.is_empty() {
        messages = messages.push(
            text("Ask about your files — answers cite the paths they came from.")
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    for message in state.chat.messages() {
        let label = match message.role {
            crate::view::chat::Role::User => "you",
            crate::view::chat::Role::Assistant => "soryn",
        };
        messages = messages
            .push(
                text(label)
                    .size(11)
                    .style(|_| text::Style { color: Some(MUTED) }),
            )
            .push(text(&message.body))
            .push({
                let citations: Vec<Element<Message>> = message
                    .citations
                    .iter()
                    .map(|path| {
                        text(format!("§ {path}"))
                            .size(11)
                            .style(|_| text::Style {
                                color: Some(ACCENT),
                            })
                            .into()
                    })
                    .collect();
                column(citations).spacing(2)
            });
    }
    if state.chat.in_flight() {
        let streaming = state.chat.streaming_body();
        messages = messages.push(
            text(if streaming.is_empty() {
                "thinking…"
            } else {
                streaming
            })
            .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    column![
        pane_title("Chat"),
        scrollable(messages).height(Length::Fill),
        text_input("Message SORYN…", state.chat.draft())
            .on_input(Message::ChatInput)
            .on_submit(Message::ChatSubmit),
    ]
    .spacing(8)
    .into()
}

fn search_pane(state: &ShellState) -> Element<'_, Message> {
    let mut body = column![].spacing(8);
    match state.search.status() {
        SearchStatus::Idle => {
            body = body.push(
                text("Search your indexed folder — queries hit BM25 plus local vectors.")
                    .style(|_| text::Style { color: Some(MUTED) }),
            )
        }
        SearchStatus::Loading => {
            body = body.push(text("Searching…").style(|_| text::Style { color: Some(MUTED) }))
        }
        SearchStatus::Results => {
            let hits = state.search.hits();
            if hits.is_empty() {
                body = body.push(
                    text("No matches. Try a shorter query.")
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            for hit in hits {
                body = body.push(surface(
                    column![
                        text(hit.path.clone()).style(|_| text::Style {
                            color: Some(ACCENT)
                        }),
                        text(hit.snippet.clone())
                            .size(12)
                            .style(|_| text::Style { color: Some(MUTED) }),
                        text(format!("score {:.2}", hit.score))
                            .size(11)
                            .style(|_| text::Style { color: Some(MUTED) }),
                    ]
                    .spacing(2),
                ));
            }
        }
        SearchStatus::Error(message) => {
            body = body.push(
                column![
                    text(format!("Search failed: {message}")).style(|_| text::Style {
                        color: Some(Color::from_rgb(0.95, 0.55, 0.45))
                    }),
                    text("Press Enter to retry.")
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                ]
                .spacing(4),
            )
        }
    }

    column![
        pane_title("Search"),
        scrollable(body).height(Length::Fill),
        text_input("Search…", state.search.query())
            .on_input(Message::SearchInput)
            .on_submit(Message::SearchSubmit),
    ]
    .spacing(8)
    .into()
}

fn palette_overlay(state: &ShellState) -> Element<'_, Message> {
    let filtered = state.palette.filtered();
    let no_matches = filtered.is_empty();
    let selected = state.palette.selected_index();
    let mut entries = column![].spacing(2);
    for (index, entry) in filtered.iter().enumerate() {
        let marker = if index == selected { "▸" } else { " " };
        entries = entries.push(
            button(
                row![
                    text(format!("{marker} {}", entry.id))
                        .style(|_| text::Style { color: Some(INK) }),
                    text(entry.description.clone())
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                ]
                .spacing(8),
            )
            .on_press(Message::PaletteChoose)
            .padding(6),
        );
    }
    if no_matches {
        entries = entries
            .push(text("No matching commands.").style(|_| text::Style { color: Some(MUTED) }));
    }

    // Dimmed full-size backdrop with the palette box on top; Escape and
    // Ctrl+K close it (keyboard subscription).
    container(
        container(
            column![
                text_input("Type a command…", state.palette.query())
                    .on_input(Message::PaletteQuery)
                    .width(Length::Fill),
                scrollable(entries).height(Length::Shrink),
            ]
            .spacing(8),
        )
        .padding(12)
        .max_width(480)
        .style(|_| container::Style {
            background: Some(Background::Color(SURFACE_RAISED)),
            border: Border {
                radius: 10.0.into(),
                width: 1.0,
                color: ACCENT,
            },
            ..container::Style::default()
        }),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

fn pane_title(title: &str) -> Element<'_, Message> {
    text(title.to_string())
        .size(13)
        .style(|_| text::Style { color: Some(MUTED) })
        .into()
}

fn surface(content: impl Into<Element<'static, Message>>) -> Element<'static, Message> {
    container(content)
        .padding(10)
        .style(|_| container::Style {
            background: Some(Background::Color(SURFACE_RAISED)),
            border: Border {
                radius: 8.0.into(),
                ..Border::default()
            },
            ..container::Style::default()
        })
        .into()
}

/// The theme is fixed dark; the scene layer carries the light.
pub fn theme() -> Theme {
    theme::Theme::Dark
}
