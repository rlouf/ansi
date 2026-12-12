//! Deterministic trace values returned for caller-owned persistence.

use ansi_substrate::{Derivation, Object};
use serde::{Deserialize, Serialize};

use crate::error::AgentError;

/// Pairs an immutable object with its content address.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AddressedObject {
    /// Carries the object's current content address.
    pub id: String,
    /// Carries the complete immutable value.
    #[serde(flatten)]
    pub object: Object,
}

/// Pairs a provenance edge with its content address.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AddressedDerivation {
    /// Carries the derivation's current content address.
    pub id: String,
    /// Carries the complete provenance edge.
    #[serde(flatten)]
    pub derivation: Derivation,
}

/// Returns deterministic trace values without selecting a substrate store.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct TraceBatch {
    /// Lists addressed objects in address order.
    pub objects: Vec<AddressedObject>,
    /// Lists addressed derivations in address order.
    pub derivations: Vec<AddressedDerivation>,
}

impl TraceBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.objects.is_empty() && self.derivations.is_empty()
    }

    pub(crate) fn insert_object(&mut self, object: Object) -> Result<String, AgentError> {
        self.try_insert_object(object).map(|(id, _)| id)
    }

    /// Returns the content address and whether this batch gained a new object.
    pub(crate) fn try_insert_object(
        &mut self,
        object: Object,
    ) -> Result<(String, bool), AgentError> {
        let id = object
            .content_address()
            .map_err(|error| AgentError::trace(error.to_string()))?
            .to_string();
        let inserted = self.insert_addressed(id.clone(), object);
        Ok((id, inserted))
    }

    pub(crate) fn insert_addressed(&mut self, id: String, object: Object) -> bool {
        if let Err(index) = self
            .objects
            .binary_search_by(|row| row.id.as_str().cmp(&id))
        {
            self.objects.insert(index, AddressedObject { id, object });
            return true;
        }
        false
    }

    pub(crate) fn insert_derivation(
        &mut self,
        derivation: Derivation,
    ) -> Result<String, AgentError> {
        let id = derivation
            .content_address()
            .map_err(|error| AgentError::trace(error.to_string()))?
            .to_string();
        if let Err(index) = self
            .derivations
            .binary_search_by(|row| row.id.as_str().cmp(&id))
        {
            self.derivations.insert(
                index,
                AddressedDerivation {
                    id: id.clone(),
                    derivation,
                },
            );
        }
        Ok(id)
    }

    /// Merges already content-addressed values from `other` into `self` and
    /// returns a [`TraceBatch`] containing only the entries newly added to `self`.
    pub(crate) fn merge_delta(&mut self, other: TraceBatch) -> TraceBatch {
        let mut delta = TraceBatch::default();
        for entry in other.objects {
            if let Err(index) = self
                .objects
                .binary_search_by(|row| row.id.as_str().cmp(&entry.id))
            {
                self.objects.insert(index, entry.clone());
                if let Err(delta_index) = delta
                    .objects
                    .binary_search_by(|row| row.id.as_str().cmp(&entry.id))
                {
                    delta.objects.insert(delta_index, entry);
                }
            }
        }
        for entry in other.derivations {
            if let Err(index) = self
                .derivations
                .binary_search_by(|row| row.id.as_str().cmp(&entry.id))
            {
                self.derivations.insert(index, entry.clone());
                if let Err(delta_index) = delta
                    .derivations
                    .binary_search_by(|row| row.id.as_str().cmp(&entry.id))
                {
                    delta.derivations.insert(delta_index, entry);
                }
            }
        }
        delta
    }
}

/// Links one prompt request to its optional assistant response object.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PromptTrace {
    /// Identifies the complete prompt request.
    pub prompt_object_id: String,
    /// Identifies the response projected from the model proposal.
    pub assistant_message_object_id: Option<String>,
}
