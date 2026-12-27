//! Test support: requests must keep finishing while the index is updated.

use super::LspServer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A request that a test repeats; it says whether the answer was right.
pub(crate) type RepeatedRequest = Box<dyn Fn(&LspServer) -> bool + Send>;

/// Repeats each request on its own thread while another thread keeps adding and
/// removing an unrelated file, and fails if one stops or answers wrongly (#19925).
///
/// Threads that wait for each other's locks hang only when they meet at the
/// wrong moment, so this needs many repeats.
pub(crate) fn assert_answers_during_index_updates(
    server: &Arc<LspServer>,
    repeats: usize,
    requests: Vec<RepeatedRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    for request in &requests {
        assert!(request(server), "the fixture must be answered before any update");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let other = url::Url::parse("file:///workspace/lib/UnrelatedUpdate.pm")?;
    let writer = {
        let (server, stop) = (Arc::clone(server), Arc::clone(&stop));
        std::thread::spawn(move || -> Result<(), String> {
            let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
            while !stop.load(Ordering::Relaxed) {
                let source = "package UnrelatedUpdate;\n1;\n".to_string();
                coordinator.index().index_initial_file(other.clone(), source)?;
                coordinator.index().remove_file(other.as_str());
            }
            Ok(())
        })
    };
    let (done, finished) = std::sync::mpsc::channel();
    let readers: Vec<_> = requests
        .into_iter()
        .map(|request| {
            let (server, done) = (Arc::clone(server), done.clone());
            std::thread::spawn(move || {
                // The receiver is gone only when the test has already failed.
                let _ = done.send((0..repeats).filter(|_| !request(&server)).count());
            })
        })
        .collect();
    drop(done);

    // On a deadlock the threads stay blocked, so fail without joining them.
    let mut wrong = 0;
    for _ in &readers {
        wrong += finished
            .recv_timeout(std::time::Duration::from_secs(60))
            .map_err(|_| "the server stopped answering during index updates")?;
    }
    stop.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.join().map_err(|_| "the request thread panicked")?;
    }
    writer.join().map_err(|_| "the update thread panicked")??;
    assert_eq!(wrong, 0, "an unrelated update changed the answer");
    Ok(())
}
