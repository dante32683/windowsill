use scout::{Engine, history::History, ranking::Ranker, worker::QueryWorker};
use std::time::{Duration, Instant};

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `scout`'s own, which is `cfg(test)`.
const UNHURRIED: Duration = Duration::from_secs(60);

#[test]
fn only_latest_generation_is_delivered() {
    let worker = QueryWorker::new(Engine {
        ranker: Ranker::for_home("unused"),
        history: History::new("unused".into()),
        pool_size: 1000,
        index: scout::index::default_index(),
    });
    let mut latest = 0;
    for _ in 0..100 {
        latest = worker.submit("", 8);
    }
    let deadline = Instant::now() + UNHURRIED;
    loop {
        if let Ok(reply) = worker.try_recv() {
            assert_eq!(reply.generation, latest);
            assert!(reply.result.unwrap().results.is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "worker did not reply");
        std::thread::sleep(Duration::from_millis(1));
    }
}
