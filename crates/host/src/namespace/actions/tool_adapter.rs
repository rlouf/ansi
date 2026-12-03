//! Adapts external [`Operation`] implementations (MCP plugins and native web
//! search) to [`ActionBroker`] with automatic schema validation and journaling.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ansi_action::{ACTION_SPEC_VERSION, ActionId, ActionSpec, DeliverySemantics, Effect};
use serde_json::Value;

use crate::broker::{ActionContext, ActionExecutionResult, ActionHandler};
use crate::namespace::services::{Operation, Outcome};

/// Wraps an external [`Operation`] as an asynchronous [`ActionHandler`].
pub(crate) struct OperationAction {
    id: ActionId,
    operation: Arc<dyn Operation>,
    effects: Vec<Effect>,
    delivery: DeliverySemantics,
}

impl OperationAction {
    /// Creates an action handler around `operation` with explicit host-assigned
    /// effect classification and delivery guarantees.
    pub(crate) fn new(
        id: ActionId,
        operation: Arc<dyn Operation>,
        effects: Vec<Effect>,
        delivery: DeliverySemantics,
    ) -> Self {
        Self {
            id,
            operation,
            effects,
            delivery,
        }
    }
}

impl ActionHandler for OperationAction {
    fn spec(&self) -> ActionSpec {
        let help = self.operation.help();
        let description = help
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(self.id.as_str())
            .trim()
            .to_owned();
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: self.id.clone(),
            description,
            input_schema: self.operation.schema(),
            output_schema: None,
            effects: self.effects.clone(),
            delivery: self.delivery,
        }
    }

    fn execute(
        &self,
        _ctx: &ActionContext,
        input: Value,
        cancellation: Arc<AtomicBool>,
    ) -> io::Result<ActionExecutionResult> {
        self.operation.validate(&input)?;
        match self.operation.execute(input, cancellation)? {
            Outcome::Succeeded(value) => Ok(ActionExecutionResult::Succeeded(value)),
            Outcome::Failed(value) => Ok(ActionExecutionResult::Failed(value)),
            Outcome::Cancelled(value) => Ok(ActionExecutionResult::Cancelled(value)),
        }
    }
}
