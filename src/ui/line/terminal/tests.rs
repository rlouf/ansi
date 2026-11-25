use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

#[test]
fn full_display_queue_does_not_acknowledge_or_advance_prompt() {
    struct Observer {
        accepted: usize,
    }
    impl BackgroundObserver for Observer {
        fn poll(&mut self) -> (Vec<String>, u64) {
            (vec!["hello".into()], 7)
        }
        fn acknowledge(&mut self) {
            self.accepted += 1;
        }
    }
    let printer = reedline::ExternalPrinter::default();
    let sender = printer.sender();
    while sender.try_send("occupied".into()).is_ok() {}
    let mut observer = Observer { accepted: 0 };
    assert_eq!(
        publish_observation(&mut observer, |message| sender.try_send(message).is_ok()),
        None
    );
    assert_eq!(observer.accepted, 0);
    let receiver = printer.receiver();
    while receiver.try_recv().is_ok() {}
    assert_eq!(
        publish_observation(&mut observer, |message| sender.try_send(message).is_ok()),
        Some(7)
    );
    assert_eq!(observer.accepted, 1);
    assert_eq!(receiver.try_recv().unwrap(), "hello");
}

#[test]
fn an_observation_reaches_the_editor_one_line_at_a_time() {
    struct Observer;
    impl BackgroundObserver for Observer {
        fn poll(&mut self) -> (Vec<String>, u64) {
            (
                vec!["  $ true".into(), "    succeeded\n    exit 0".into()],
                3,
            )
        }
        fn acknowledge(&mut self) {}
    }
    let mut sent = Vec::new();
    assert_eq!(
        publish_observation(&mut Observer, |line| {
            sent.push(line);
            true
        }),
        Some(3)
    );
    assert_eq!(sent, ["  $ true", "    succeeded", "    exit 0"]);
}

#[test]
fn a_line_waits_for_the_editor_to_take_the_last_one() {
    let stop = AtomicBool::new(false);
    let checks = AtomicUsize::new(0);
    let pending = || checks.fetch_add(1, Ordering::Relaxed) < 2;
    assert!(send_alone(pending, &stop, || true));
    assert_eq!(checks.load(Ordering::Relaxed), 3);

    stop.store(true, Ordering::Relaxed);
    let mut sent = false;
    assert!(!send_alone(
        || true,
        &stop,
        || {
            sent = true;
            true
        }
    ));
    assert!(!sent);
}
