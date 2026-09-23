//! Checks that trace values survive a round trip through the store unchanged.

use ansi_substrate::{Derivation, Object};
use serde_json::json;

use super::Dispatch;

#[test]
fn persists_and_rehydrates_immutable_trace_values() {
    let object = Object {
        kind: "test.message".to_owned(),
        schema: "test.message.v1".to_owned(),
        data: serde_json::from_value(json!({"text": "hello"})).expect("object data"),
        links: Vec::new(),
    };
    let object_id = object
        .content_address()
        .expect("object address")
        .to_string();
    let derivation = Derivation {
        producer: "test".to_owned(),
        output_id: object_id.clone(),
        input_ids: Vec::new(),
        params: serde_json::from_value(json!({})).expect("derivation params"),
    };
    let derivation_id = derivation
        .content_address()
        .expect("derivation address")
        .to_string();
    let mut dispatch = Dispatch::open_in_memory().expect("dispatch");

    dispatch
        .persist_trace(
            &[(object_id.as_str(), &object)],
            &[(derivation_id.as_str(), &derivation)],
        )
        .expect("trace persistence");

    assert_eq!(
        dispatch.trace_object(&object_id).expect("trace object"),
        Some(object)
    );
    assert_eq!(
        dispatch
            .trace_derivation(&derivation_id)
            .expect("trace derivation"),
        Some(derivation)
    );
}
