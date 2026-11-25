//! Integration tests for `runtime.delivery.*` lifecycle facts, projection
//! queries, terminal state enforcement, and journal replay recovery in Dispatch.

use ansi_dispatch::{
    DeliveryAborted, DeliveryConflicted, DeliveryMerged, DeliveryPrepared, DeliveryStatus,
    Dispatch, QueueItemId, RunId, RuntimeEventIdentity, SessionId,
};

fn identity(id: &str, ts: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(id, ts).expect("valid identity")
}

fn sample_prepared(delivery_id: &str, policy: &str) -> DeliveryPrepared {
    DeliveryPrepared {
        delivery_id: delivery_id.to_owned(),
        queue_item_id: "qi_evt_1_writer".parse::<QueueItemId>().unwrap(),
        event_id: "evt_1".to_owned(),
        target_agent: "writer".to_owned(),
        session_id: Some("session_1".parse::<SessionId>().unwrap()),
        run_id: Some("run_1".parse::<RunId>().unwrap()),
        stage_id: "0123456789ab".to_owned(),
        stage_path: "/tmp/repo/.stagefs/stages/0123456789ab/work".to_owned(),
        base_path: "/tmp/repo".to_owned(),
        landing_policy: policy.to_owned(),
        branch: (policy == "commit" || policy == "branch").then(|| "main".to_owned()),
    }
}

#[test]
fn delivery_prepared_merged_conflicted_aborted_and_replay_round_trip() {
    let mut dispatch = Dispatch::open_in_memory().expect("in-memory dispatch");

    // 1. Prepared -> Merged
    dispatch
        .record_delivery_prepared(
            identity("evt_del_1_prep", 100),
            &sample_prepared("del_1", "commit"),
        )
        .expect("record prepared");
    assert_eq!(
        dispatch
            .list_deliveries_by_status(DeliveryStatus::Prepared)
            .unwrap()
            .len(),
        1
    );
    dispatch
        .record_delivery_merged(
            identity("evt_del_1_merge", 110),
            &DeliveryMerged {
                delivery_id: "del_1".to_owned(),
                commit_sha: Some("deadbeef".to_owned()),
                branch: Some("main".to_owned()),
                files: vec!["docs/a.md".to_owned()],
            },
        )
        .expect("record merged");

    // 2. Prepared -> Conflicted
    dispatch
        .record_delivery_prepared(
            identity("evt_del_2_prep", 200),
            &sample_prepared("del_2", "apply"),
        )
        .expect("record prepared 2");
    dispatch
        .record_delivery_conflicted(
            identity("evt_del_2_conf", 210),
            &DeliveryConflicted {
                delivery_id: "del_2".to_owned(),
                conflict_paths: vec!["src/lib.rs".to_owned()],
                error: "out of scope: src/lib.rs".to_owned(),
            },
        )
        .expect("record conflicted");

    // 3. Prepared -> Aborted
    dispatch
        .record_delivery_prepared(
            identity("evt_del_3_prep", 300),
            &sample_prepared("del_3", "staged"),
        )
        .expect("record prepared 3");
    dispatch
        .record_delivery_aborted(
            identity("evt_del_3_abort", 310),
            &DeliveryAborted {
                delivery_id: "del_3".to_owned(),
                reason: "cancelled".to_owned(),
            },
        )
        .expect("record aborted");

    // Terminal delivery refuses further transitions.
    assert!(
        dispatch
            .record_delivery_aborted(
                identity("evt_del_1_abort_late", 400),
                &DeliveryAborted {
                    delivery_id: "del_1".to_owned(),
                    reason: "too late".to_owned(),
                },
            )
            .is_err()
    );

    let before_rebuild = dispatch.list_deliveries().unwrap();
    assert_eq!(before_rebuild.len(), 3);
    assert_eq!(before_rebuild[0].status(), DeliveryStatus::Merged);
    assert_eq!(before_rebuild[0].commit_sha(), Some("deadbeef"));
    assert_eq!(before_rebuild[0].files(), &["docs/a.md"]);
    assert_eq!(before_rebuild[1].status(), DeliveryStatus::Conflicted);
    assert_eq!(before_rebuild[1].conflict_paths(), &["src/lib.rs"]);
    assert_eq!(before_rebuild[2].status(), DeliveryStatus::Aborted);
    assert_eq!(before_rebuild[2].error(), Some("cancelled"));

    // Rebuilding projections from the journal reproduces the exact table.
    dispatch.rebuild_projections().expect("rebuild projections");
    let after_rebuild = dispatch.list_deliveries().unwrap();
    assert_eq!(after_rebuild, before_rebuild);
    assert_eq!(
        dispatch
            .list_deliveries_by_status(DeliveryStatus::Conflicted)
            .unwrap()
            .len(),
        1
    );
}
