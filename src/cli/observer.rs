//! Renders accepted session observation batches through the terminal presenter.

use crate::host::observation::{Batch, Item, Subscription};
use crate::interpreter::InterpreterEvent;
use crate::ui::line::BackgroundObserver;
use crate::ui::{HumanTurnPresenter, OutputStyle};
use ansi_dispatch::Dispatch;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(super) struct Observer {
    dispatch: Dispatch,
    frontend: String,
    selected: Arc<Mutex<String>>,
    subscription: Subscription,
    pending: Option<Batch>,
    next_turn: u64,
}

impl Observer {
    pub(super) fn new(
        database: &Path,
        frontend: &str,
        selected: Arc<Mutex<String>>,
    ) -> Result<Self, super::CliError> {
        Ok(Self {
            dispatch: Dispatch::open(database).map_err(super::session_backend_error)?,
            frontend: frontend.into(),
            selected,
            subscription: Subscription::default(),
            pending: None,
            next_turn: 1,
        })
    }

    fn read(&mut self) -> Result<Vec<String>, super::CliError> {
        let session = self
            .selected
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .clone();
        if self
            .pending
            .as_ref()
            .is_some_and(|batch| batch.session != session)
        {
            self.pending = None;
        }
        if self.pending.is_none() {
            self.pending = self
                .subscription
                .read(&self.dispatch, &session, &self.frontend)?;
        }
        let Some(batch) = &self.pending else {
            self.next_turn = self.subscription.next_turn(&session);
            return Ok(Vec::new());
        };
        self.next_turn = batch.next_turn;
        let mut lines = Vec::new();
        for item in &batch.items {
            match item {
                Item::Message { turn, text } => lines.push(format!("\n{turn} │ {text}\n")),
                Item::Output(output) => {
                    let mut presenter = HumanTurnPresenter::new(
                        Vec::new(),
                        1,
                        OutputStyle::detect(&std::io::stdout()),
                    );
                    for output in output {
                        presenter.render(&InterpreterEvent::from(output.clone()))?;
                    }
                    let bytes = presenter.into_inner()?;
                    if !bytes.is_empty() {
                        lines.push(
                            String::from_utf8_lossy(&bytes)
                                .trim_end_matches('\n')
                                .to_owned(),
                        );
                    }
                }
            }
        }
        Ok(lines)
    }
}

impl BackgroundObserver for Observer {
    fn poll(&mut self) -> (Vec<String>, u64) {
        match self.read() {
            Ok(lines) => (lines, self.next_turn),
            Err(error) => {
                self.pending = None;
                (
                    vec![format!("  observation error: {error}")],
                    self.next_turn,
                )
            }
        }
    }

    fn acknowledge(&mut self) {
        if let Some(batch) = self.pending.take() {
            self.subscription
                .acknowledge(&batch)
                .expect("pending observation cursor");
        }
    }
}
