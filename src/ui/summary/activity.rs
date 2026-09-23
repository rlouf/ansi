//! The live activity rows beneath a running turn: what is thinking, running
//! or done right now, capped to a few transient rows so a long turn cannot
//! scroll the transcript away while it works.

use crate::interpreter::{ActionSummary, ActivityKind, CommandOutcome, InterpreterActivity};
use std::collections::VecDeque;

const MAX_TRANSIENT_ACTIVITY_ROWS: usize = 5;

pub(super) struct ActivityStack {
    pub(super) completed: VecDeque<CompletedActivity>,
    pub(super) hidden: usize,
    pub(super) active: Option<ActiveActivity>,
    pub(super) subagents: Option<String>,
}

impl ActivityStack {
    pub(super) const fn new() -> Self {
        Self {
            completed: VecDeque::new(),
            hidden: 0,
            active: None,
            subagents: None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.completed.clear();
        self.hidden = 0;
        self.active = None;
    }

    fn push_completed(&mut self, activity: CompletedActivity) {
        if self.completed.len() >= MAX_TRANSIENT_ACTIVITY_ROWS {
            let _oldest = self.completed.pop_front();
            self.hidden = self.hidden.saturating_add(1);
        }
        self.completed.push_back(activity);
    }

    pub(super) fn start_action(&mut self, summary: &ActionSummary) {
        self.active = Some(ActiveActivity::Status {
            active: summary.started(),
            completed: Some(summary.completed()),
            elapsed_millis: 0,
        });
    }

    pub(super) fn start_status(&mut self, status: String) {
        self.active = Some(ActiveActivity::Status {
            active: status,
            completed: None,
            elapsed_millis: 0,
        });
    }

    pub(super) fn start_command(&mut self, command: String) {
        self.active = Some(ActiveActivity::Command {
            command,
            elapsed_millis: 0,
        });
    }

    pub(super) fn observe(&mut self, activity: InterpreterActivity) {
        match activity.kind {
            ActivityKind::Thinking { attempt } => {
                self.active = Some(ActiveActivity::Thinking {
                    attempt,
                    elapsed_millis: activity.elapsed_millis,
                });
            }
            ActivityKind::Running => {
                let Some(active) = &mut self.active else {
                    self.active = Some(ActiveActivity::Status {
                        active: String::from("running"),
                        completed: Some(String::from("ran")),
                        elapsed_millis: activity.elapsed_millis,
                    });
                    return;
                };
                match active {
                    ActiveActivity::Status {
                        active: _active,
                        completed: _completed,
                        elapsed_millis,
                    } => {
                        *elapsed_millis = activity.elapsed_millis;
                        return;
                    }
                    ActiveActivity::Command {
                        command: _command,
                        elapsed_millis,
                    } => {
                        *elapsed_millis = activity.elapsed_millis;
                        return;
                    }
                    ActiveActivity::Thinking {
                        attempt: _attempt,
                        elapsed_millis: _elapsed_millis,
                    } => {}
                }
                self.active = Some(ActiveActivity::Status {
                    active: String::from("running"),
                    completed: Some(String::from("ran")),
                    elapsed_millis: activity.elapsed_millis,
                });
            }
        }
    }

    pub(super) fn finish(&mut self, activity: InterpreterActivity) {
        match activity.kind {
            ActivityKind::Thinking { attempt } => {
                self.active = Some(ActiveActivity::Thinking {
                    attempt,
                    elapsed_millis: activity.elapsed_millis,
                });
            }
            ActivityKind::Running => self.finish_running(activity.elapsed_millis),
        }
    }

    fn finish_running(&mut self, elapsed_millis: u64) {
        let Some(active) = &mut self.active else {
            return;
        };
        let completed = match active {
            ActiveActivity::Status {
                active: _active,
                completed,
                elapsed_millis: active_elapsed_millis,
            } => {
                *active_elapsed_millis = elapsed_millis;
                completed.take()
            }
            ActiveActivity::Command {
                command: _command,
                elapsed_millis: active_elapsed_millis,
            } => {
                *active_elapsed_millis = elapsed_millis;
                return;
            }
            ActiveActivity::Thinking {
                attempt: _attempt,
                elapsed_millis: _elapsed_millis,
            } => return,
        };
        self.active = None;
        if let Some(label) = completed {
            self.push_completed(CompletedActivity {
                label: format!("✓ {label}"),
                elapsed_millis,
            });
        }
    }

    pub(super) fn finish_command(&mut self, elapsed_millis: u64, outcome: CommandOutcome) {
        let Some(ActiveActivity::Command {
            command,
            elapsed_millis: _active_elapsed_millis,
        }) = &self.active
        else {
            return;
        };
        let label = match outcome {
            CommandOutcome::Succeeded => format!("✓ ran · $ {command}"),
            CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => {
                format!("✗ failed · $ {command}")
            }
        };
        self.active = None;
        self.push_completed(CompletedActivity {
            label,
            elapsed_millis,
        });
    }

    pub(super) fn take_command(&mut self) -> Option<String> {
        let Some(ActiveActivity::Command {
            command,
            elapsed_millis: _elapsed_millis,
        }) = &self.active
        else {
            return None;
        };
        let command = command.clone();
        self.active = None;
        Some(command)
    }

    pub(super) fn take_durable_active(&mut self) -> Option<DurableActivity> {
        let active = self.active.take();
        match active {
            Some(ActiveActivity::Command {
                command,
                elapsed_millis: _elapsed_millis,
            }) => Some(DurableActivity::Command(command)),
            Some(ActiveActivity::Status {
                active,
                completed: _completed,
                elapsed_millis: _elapsed_millis,
            }) => Some(DurableActivity::Status(active)),
            Some(ActiveActivity::Thinking {
                attempt: _attempt,
                elapsed_millis: _elapsed_millis,
            }) => None,
            None => None,
        }
    }

    pub(super) fn rendered(&self) -> Vec<String> {
        let active_rows =
            usize::from(self.active.is_some()) + usize::from(self.subagents.is_some());
        let visible_completed = if self.hidden == 0
            && self.completed.len().saturating_add(active_rows) <= MAX_TRANSIENT_ACTIVITY_ROWS
        {
            self.completed.len()
        } else {
            MAX_TRANSIENT_ACTIVITY_ROWS
                .saturating_sub(1)
                .saturating_sub(active_rows)
        };
        let skipped = self.completed.len().saturating_sub(visible_completed);
        let hidden = self.hidden.saturating_add(skipped);
        let mut lines = Vec::new();
        if hidden != 0 {
            let noun = if hidden == 1 { "action" } else { "actions" };
            lines.push(format!("… {hidden} earlier {noun}"));
        }
        let mut remaining_to_skip = skipped;
        for activity in &self.completed {
            if remaining_to_skip != 0 {
                remaining_to_skip = remaining_to_skip.saturating_sub(1);
                continue;
            }
            lines.push(activity.rendered());
        }
        if let Some(subagents) = &self.subagents {
            lines.push(subagents.clone());
        }
        if let Some(active) = &self.active {
            lines.push(active.rendered());
        }
        lines
    }

    pub(super) fn take_completed_rows(&mut self, visible_rows: usize) -> Vec<String> {
        let mut lines = self.rendered();
        let hidden_rows = lines.len().saturating_sub(visible_rows);
        lines.drain(..hidden_rows);
        if self.active.is_some() {
            lines.pop();
        }
        self.clear();
        lines
    }
}

pub(super) fn subagent_line(activity: crate::interpreter::SubagentActivity) -> Option<String> {
    let crate::interpreter::SubagentActivity {
        running,
        queued,
        completed,
        failed,
        cancelled,
    } = activity;
    let total = running + queued + completed + failed + cancelled;
    if total == 0 {
        return None;
    }
    let mut line = format!("◌ {}", counted(total, "subagent", "subagents"));
    for (count, label) in [
        (running, "running"),
        (queued, "queued"),
        (completed, "completed"),
        (failed, "failed"),
        (cancelled, "cancelled"),
    ] {
        if count != 0 {
            line.push_str(&format!(" · {count} {label}"));
        }
    }
    Some(line)
}

pub(super) struct CompletedActivity {
    label: String,
    elapsed_millis: u64,
}

impl CompletedActivity {
    fn rendered(&self) -> String {
        let elapsed = activity_elapsed(self.elapsed_millis);
        format!("{}{elapsed}", self.label)
    }
}

pub(super) enum ActiveActivity {
    Thinking {
        attempt: usize,
        elapsed_millis: u64,
    },
    Status {
        active: String,
        completed: Option<String>,
        elapsed_millis: u64,
    },
    Command {
        command: String,
        elapsed_millis: u64,
    },
}

pub(super) enum DurableActivity {
    Command(String),
    Status(String),
}

impl ActiveActivity {
    fn rendered(&self) -> String {
        match self {
            Self::Thinking {
                attempt: 1,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ thinking{elapsed}")
            }
            Self::Thinking {
                attempt,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ thinking · attempt {attempt}{elapsed}")
            }
            Self::Status {
                active,
                completed: _completed,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ {active}{elapsed}")
            }
            Self::Command {
                command,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ running · $ {command}{elapsed}")
            }
        }
    }
}

fn activity_elapsed(elapsed_millis: u64) -> String {
    if elapsed_millis < 1_000 {
        return String::new();
    }
    format!(" · {}s", elapsed_millis / 1_000)
}

pub(super) fn counted(count: usize, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };
    format!("{count} {noun}")
}
