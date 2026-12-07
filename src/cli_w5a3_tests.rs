use super::*;

#[test]
fn finishing_a_streamed_answer_releases_a_held_carriage_return_once() {
    // A terminal chunk that ended in a carriage return left it held for the next chunk.
    let stream = CliStream {
        printed: AtomicBool::new(true),
        held_cr: AtomicBool::new(true),
    };
    stream.finish(None, false).unwrap();
    assert!(!stream.held_cr.load(Ordering::Relaxed));
    assert!(stream.printed.load(Ordering::Relaxed));
    // Finishing again has no held carriage return left to release.
    stream.finish(None, false).unwrap();
    assert!(!stream.held_cr.load(Ordering::Relaxed));
}
