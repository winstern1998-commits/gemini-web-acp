use crate::config::DeliveryMode;
use crate::markdown::html_to_markdown;
use std::collections::HashSet;

pub const DEFAULT_STABLE_POLLS: usize = 3;
pub const DEFAULT_UNCONFIRMED_SETTLE_POLLS: usize = 15;
pub const DEFAULT_EMPTY_GRACE_POLLS: usize = 25;

#[derive(Debug, Clone, Default)]
pub struct DomSnapshot {
    pub url: String,
    pub auth_blocked: Option<String>,
    pub is_generating: bool,
    /// Positive completion confirmation from the DOM (e.g. response action bar visible
    /// and `data-turn-status="settled"`). `None` means unknown/legacy snapshot;
    /// `Some(false)` requires an extended stability window to prevent mid-table cutoff.
    pub completion_confirmed: Option<bool>,
    pub thought_heading: Option<String>,
    /// Ordered timeline items (thought step lines and tool connector badges).
    pub thought_items: Vec<String>,
    pub thought_complete: bool,
    /// Raw HTML of the latest model response container (fallback when blocks are not provided).
    pub response_html: String,
    /// Ordered top-level block HTML snippets inside the latest response body container.
    /// Used for Safe Block-Boundary Streaming (Plan A).
    pub response_blocks_html: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    ThoughtChunk(String),
    MessageChunk(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Continue(Vec<CaptureEvent>),
    Done {
        events: Vec<CaptureEvent>,
        full_markdown: String,
        thoughts: Vec<String>,
    },
    AuthRequired(String),
}

#[derive(Debug, Clone)]
pub struct ResponseCaptureMachine {
    delivery_mode: DeliveryMode,
    stable_polls_required: usize,
    unconfirmed_settle_polls: usize,
    empty_grace_polls: usize,
    seen_thoughts: HashSet<String>,
    emitted_thoughts: Vec<String>,
    emitted_heading: Option<String>,
    emitted_complete: bool,
    /// Block-boundary streaming state (Plan A)
    emitted_block_count: usize,
    latest_blocks_md: Vec<String>,
    using_block_mode: bool,
    /// Legacy full-HTML prefix streaming fallback state
    emitted_markdown: String,
    latest_markdown: String,
    last_observed_signature: Option<(Vec<String>, String)>,
    stable_poll_count: usize,
    seen_activity: bool,
}

impl ResponseCaptureMachine {
    pub fn new(delivery_mode: DeliveryMode) -> Self {
        Self::with_stable_polls(delivery_mode, DEFAULT_STABLE_POLLS)
    }

    pub fn with_stable_polls(delivery_mode: DeliveryMode, stable_polls_required: usize) -> Self {
        Self {
            delivery_mode,
            stable_polls_required: stable_polls_required.max(1),
            unconfirmed_settle_polls: DEFAULT_UNCONFIRMED_SETTLE_POLLS,
            empty_grace_polls: DEFAULT_EMPTY_GRACE_POLLS,
            seen_thoughts: HashSet::new(),
            emitted_thoughts: Vec::new(),
            emitted_heading: None,
            emitted_complete: false,
            emitted_block_count: 0,
            latest_blocks_md: Vec::new(),
            using_block_mode: false,
            emitted_markdown: String::new(),
            latest_markdown: String::new(),
            last_observed_signature: None,
            stable_poll_count: 0,
            seen_activity: false,
        }
    }

    pub fn emitted_thoughts(&self) -> &[String] {
        &self.emitted_thoughts
    }

    pub fn latest_markdown(&self) -> &str {
        &self.latest_markdown
    }

    pub fn step(&mut self, snapshot: &DomSnapshot) -> StepOutcome {
        if let Some(reason) = &snapshot.auth_blocked {
            return StepOutcome::AuthRequired(reason.clone());
        }

        let mut events = Vec::new();

        // Phase 1: Thinking / hidden tool timeline
        if let Some(heading) = &snapshot.thought_heading {
            let trimmed = heading.trim();
            if !trimmed.is_empty() && self.emitted_heading.as_deref() != Some(trimmed) {
                self.emitted_heading = Some(trimmed.to_string());
                let key = normalize_thought_key(trimmed);
                if self.seen_thoughts.insert(key) {
                    let line = format!("{}\n", trimmed);
                    self.emitted_thoughts.push(trimmed.to_string());
                    events.push(CaptureEvent::ThoughtChunk(line));
                    self.seen_activity = true;
                }
            }
        }

        for item in &snapshot.thought_items {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = normalize_thought_key(trimmed);
            if self.seen_thoughts.insert(key) {
                let line = format!("{}\n", trimmed);
                self.emitted_thoughts.push(trimmed.to_string());
                events.push(CaptureEvent::ThoughtChunk(line));
                self.seen_activity = true;
            }
        }

        if snapshot.thought_complete && !self.emitted_complete {
            self.emitted_complete = true;
            let key = normalize_thought_key("Complete");
            if self.seen_thoughts.insert(key) {
                self.emitted_thoughts.push("Complete".to_string());
                events.push(CaptureEvent::ThoughtChunk("Complete\n".to_string()));
                self.seen_activity = true;
            }
        }

        // Phase 2: Answer generation
        if !snapshot.response_blocks_html.is_empty() {
            self.using_block_mode = true;
            let blocks_md: Vec<String> = snapshot
                .response_blocks_html
                .iter()
                .map(|h| html_to_markdown(h))
                .filter(|m| !m.is_empty())
                .collect();

            if !blocks_md.is_empty() {
                self.seen_activity = true;
                self.latest_blocks_md = blocks_md;
                self.latest_markdown = self.latest_blocks_md.join("\n\n");

                // Safe Block-Boundary Streaming (Plan A):
                // While generating, ONLY emit finalized/sealed blocks [0 .. N-1]
                // (those followed by a subsequent block). Keep the actively-growing
                // last block buffered so mid-tag <b>/<code> and partial <table> headers
                // are NEVER split or corrupted.
                if self.delivery_mode == DeliveryMode::Stream && snapshot.is_generating {
                    let sealed_count = self.latest_blocks_md.len().saturating_sub(1);
                    self.emit_blocks_up_to(sealed_count, &mut events);
                }
            }
        } else if !self.using_block_mode {
            let new_markdown = if snapshot.response_html.trim().is_empty() {
                String::new()
            } else {
                html_to_markdown(&snapshot.response_html)
            };

            if !new_markdown.is_empty() {
                self.seen_activity = true;
                self.latest_markdown = new_markdown.clone();

                if self.delivery_mode == DeliveryMode::Stream {
                    if self.emitted_markdown.is_empty() {
                        events.push(CaptureEvent::MessageChunk(new_markdown.clone()));
                        self.emitted_markdown = new_markdown.clone();
                    } else if new_markdown.starts_with(&self.emitted_markdown)
                        && new_markdown.len() > self.emitted_markdown.len()
                    {
                        let delta = &new_markdown[self.emitted_markdown.len()..];
                        events.push(CaptureEvent::MessageChunk(delta.to_string()));
                        self.emitted_markdown = new_markdown.clone();
                    }
                }
            }
        }

        if snapshot.is_generating {
            self.seen_activity = true;
            self.stable_poll_count = 0;
            self.last_observed_signature =
                Some((snapshot.thought_items.clone(), self.latest_markdown.clone()));
            return StepOutcome::Continue(events);
        }

        // Not actively generating: track stabilization across consecutive polls.
        // Guard against premature empty completion during brief Phase 1 -> Phase 2 DOM transitions:
        // require `empty_grace_polls` when no markdown text has arrived yet.
        let current_sig = (snapshot.thought_items.clone(), self.latest_markdown.clone());
        let has_markdown = !self.latest_markdown.is_empty();
        let has_meaningful_output = has_markdown || self.seen_activity;

        if has_meaningful_output {
            if self.last_observed_signature.as_ref() == Some(&current_sig) {
                self.stable_poll_count += 1;
            } else {
                self.last_observed_signature = Some(current_sig);
                self.stable_poll_count = 1;
            }
        }

        let required_polls = if !has_markdown {
            if snapshot.completion_confirmed == Some(false) {
                // Multi-step thinking / MCP tool pause before completion bar appears:
                // NEVER prematurely settle empty; wait for answer or turn timeout.
                usize::MAX
            } else {
                self.empty_grace_polls
            }
        } else if snapshot.completion_confirmed == Some(false) {
            self.unconfirmed_settle_polls
        } else {
            self.stable_polls_required
        };

        if has_meaningful_output && self.stable_poll_count >= required_polls {
            if self.using_block_mode {
                match self.delivery_mode {
                    DeliveryMode::Final => {
                        if !self.latest_markdown.is_empty() {
                            events.push(CaptureEvent::MessageChunk(self.latest_markdown.clone()));
                            self.emitted_block_count = self.latest_blocks_md.len();
                        }
                    }
                    DeliveryMode::Stream => {
                        let total = self.latest_blocks_md.len();
                        self.emit_blocks_up_to(total, &mut events);
                    }
                }
            } else {
                match self.delivery_mode {
                    DeliveryMode::Final => {
                        if !self.latest_markdown.is_empty() {
                            events.push(CaptureEvent::MessageChunk(self.latest_markdown.clone()));
                            self.emitted_markdown = self.latest_markdown.clone();
                        }
                    }
                    DeliveryMode::Stream => {
                        if !self.latest_markdown.is_empty() {
                            if self.emitted_markdown.is_empty() {
                                events.push(CaptureEvent::MessageChunk(
                                    self.latest_markdown.clone(),
                                ));
                                self.emitted_markdown = self.latest_markdown.clone();
                            } else if self.latest_markdown.starts_with(&self.emitted_markdown)
                                && self.latest_markdown.len() > self.emitted_markdown.len()
                            {
                                let tail = &self.latest_markdown[self.emitted_markdown.len()..];
                                events.push(CaptureEvent::MessageChunk(tail.to_string()));
                                self.emitted_markdown = self.latest_markdown.clone();
                            }
                        }
                    }
                }
            }

            return StepOutcome::Done {
                events,
                full_markdown: self.latest_markdown.clone(),
                thoughts: self.emitted_thoughts.clone(),
            };
        }

        StepOutcome::Continue(events)
    }

    fn emit_blocks_up_to(&mut self, target_count: usize, events: &mut Vec<CaptureEvent>) {
        let limit = target_count.min(self.latest_blocks_md.len());
        while self.emitted_block_count < limit {
            let block = &self.latest_blocks_md[self.emitted_block_count];
            let chunk = if self.emitted_block_count == 0 {
                block.clone()
            } else {
                format!("\n\n{}", block)
            };
            events.push(CaptureEvent::MessageChunk(chunk));
            self.emitted_block_count += 1;
        }
    }
}

fn normalize_thought_key(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}
