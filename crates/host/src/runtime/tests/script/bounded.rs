//! Small schedules with fixed actors, no wall-clock ordering and a fresh
//! database per case. Each trace printed by the harness is a replay recipe.
use super::*;

#[test]
fn cancel_and_child_finish() {
    for cancel_first in [false, true] {
        for named_run in [false, true] {
            eprintln!("cancel_and_child_finish cancel_first={cancel_first} named_run={named_run}");
            let tmp = TempDir::new().unwrap();
            let mut s = Script::open(tmp.path());
            let parent = s.submit("root");
            let child = s.delegate("root");
            let id = child.session.clone();
            let mut cancel = json!({"action":"cancel","id":"root","cascade":true});
            if named_run {
                cancel["run"] = s.control(json!({"action":"show","id":"root"}))["run_id"].clone();
            }
            if cancel_first {
                s.control(cancel.clone());
            }
            s.finish(child, vec![]);
            if !cancel_first {
                s.control(cancel.clone());
            }
            s.finish(parent, vec![]);
            s.drain();
            let status = s.control(json!({"action":"show","id":id}));
            let expected = if cancel_first {
                "cancelled"
            } else {
                "completed"
            };
            assert_eq!(status["status"], expected, "{:?}", s.trace);
            assert_eq!(status["result"]["status"], expected);
            assert_eq!(result_counts(&s.runtime), (1, 1));
            if named_run {
                // A redelivery of an old run cancellation must not acquire
                // authority over a later turn in the child session.
                let later = s.submit(&id);
                s.control(cancel.clone());
                assert!(ansi_agent::AbortSignal::reason(&later.cancel).is_none());
                s.park(later, None);
                s.control(cancel);
                assert_eq!(s.runtime.status().unwrap().active_waits, 1, "{:?}", s.trace);
            }
            s.runtime.shutdown().unwrap();
            for _ in 0..2 {
                let mut reopened = Script::start(tmp.path(), s.clock.clone());
                reopened.drain();
                assert_eq!(
                    reopened.runtime.status().unwrap().active_waits,
                    usize::from(named_run)
                );
                assert_eq!(result_counts(&reopened.runtime), (1, 1));
                reopened.runtime.shutdown().unwrap();
            }
        }
    }
}
