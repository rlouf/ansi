//! Durable storage for immutable substrate trace values.

use ansi_substrate::{Derivation, Domain, Object, derive};
use rusqlite::{OptionalExtension, params};

use super::{Dispatch, DispatchError, database_error};

impl Dispatch {
    /// Stores immutable trace values after validating their content addresses.
    ///
    /// Existing values with the same address remain unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when an address is invalid or SQLite cannot
    /// store a trace value.
    pub fn persist_trace(
        &mut self,
        objects: &[(&str, &Object)],
        derivations: &[(&str, &Derivation)],
    ) -> Result<(), DispatchError> {
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| database_error("begin trace persistence", error))?;
        let mut insert = transaction
            .prepare(
                "INSERT INTO substrate_objects (object_id, object_json)
             VALUES (?1, ?2)
             ON CONFLICT(object_id) DO NOTHING",
            )
            .map_err(|error| database_error("prepare trace object insert", error))?;
        for (identifier, object) in objects {
            let bytes = object
                .canonical_bytes()
                .map_err(|_error| DispatchError::InvalidTrace {
                    identifier: (*identifier).to_owned(),
                    field: "object",
                })?;
            let address = derive(Domain::Object, &bytes);
            if address.to_string() != *identifier {
                return Err(DispatchError::InvalidTrace {
                    identifier: (*identifier).to_owned(),
                    field: "object_id",
                });
            }
            insert
                .execute(params![identifier, bytes])
                .map_err(|error| database_error("store trace object", error))?;
        }
        drop(insert);
        for (identifier, derivation) in derivations {
            let bytes =
                derivation
                    .canonical_bytes()
                    .map_err(|_error| DispatchError::InvalidTrace {
                        identifier: (*identifier).to_owned(),
                        field: "derivation",
                    })?;
            let address = derive(Domain::Derivation, &bytes);
            if address.to_string() != *identifier {
                return Err(DispatchError::InvalidTrace {
                    identifier: (*identifier).to_owned(),
                    field: "derivation_id",
                });
            }
            transaction
                .execute(
                    "INSERT INTO substrate_derivations
                     (derivation_id, output_id, derivation_json)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(derivation_id) DO NOTHING",
                    params![identifier, derivation.output_id, bytes],
                )
                .map_err(|error| database_error("store trace derivation", error))?;
        }
        transaction
            .commit()
            .map_err(|error| database_error("commit trace persistence", error))?;
        Ok(())
    }

    /// Returns one immutable trace object by its content address.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when SQLite cannot read or validate the value.
    pub fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        let bytes = self
            .connection
            .query_row(
                "SELECT object_json FROM substrate_objects WHERE object_id = ?1",
                params![identifier],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(|error| database_error("read trace object", error))?;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let object = serde_json::from_slice::<Object>(&bytes).map_err(|_error| {
            DispatchError::CorruptTrace {
                identifier: identifier.to_owned(),
                field: "object_json",
            }
        })?;
        let address = object
            .content_address()
            .map_err(|_error| DispatchError::CorruptTrace {
                identifier: identifier.to_owned(),
                field: "object_json",
            })?;
        if address.to_string() != identifier {
            return Err(DispatchError::CorruptTrace {
                identifier: identifier.to_owned(),
                field: "object_id",
            });
        }
        Ok(Some(object))
    }

    /// Returns one immutable derivation by its content address.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when SQLite cannot read or validate the value.
    pub fn trace_derivation(&self, identifier: &str) -> Result<Option<Derivation>, DispatchError> {
        let bytes = self
            .connection
            .query_row(
                "SELECT derivation_json FROM substrate_derivations
                 WHERE derivation_id = ?1",
                params![identifier],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(|error| database_error("read trace derivation", error))?;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let derivation = serde_json::from_slice::<Derivation>(&bytes).map_err(|_error| {
            DispatchError::CorruptTrace {
                identifier: identifier.to_owned(),
                field: "derivation_json",
            }
        })?;
        let address =
            derivation
                .content_address()
                .map_err(|_error| DispatchError::CorruptTrace {
                    identifier: identifier.to_owned(),
                    field: "derivation_json",
                })?;
        if address.to_string() != identifier {
            return Err(DispatchError::CorruptTrace {
                identifier: identifier.to_owned(),
                field: "derivation_id",
            });
        }
        Ok(Some(derivation))
    }

    /// Returns all immutable derivations whose `output_id` matches `output_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when SQLite cannot read or validate any value.
    pub fn trace_derivations_for_output(
        &self,
        output_id: &str,
    ) -> Result<Vec<Derivation>, DispatchError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT derivation_id, derivation_json FROM substrate_derivations
                 WHERE output_id = ?1
                 ORDER BY derivation_id",
            )
            .map_err(|error| database_error("prepare trace derivations query", error))?;
        let rows = statement
            .query_map(params![output_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|error| database_error("query trace derivations", error))?;
        let mut derivations = Vec::new();
        for row in rows {
            let (identifier, bytes) =
                row.map_err(|error| database_error("read trace derivation row", error))?;
            let derivation = serde_json::from_slice::<Derivation>(&bytes).map_err(|_error| {
                DispatchError::CorruptTrace {
                    identifier: identifier.clone(),
                    field: "derivation_json",
                }
            })?;
            let address =
                derivation
                    .content_address()
                    .map_err(|_error| DispatchError::CorruptTrace {
                        identifier: identifier.clone(),
                        field: "derivation_json",
                    })?;
            if address.to_string() != identifier {
                return Err(DispatchError::CorruptTrace {
                    identifier,
                    field: "derivation_id",
                });
            }
            derivations.push(derivation);
        }
        Ok(derivations)
    }
}

#[cfg(test)]
mod tests;
