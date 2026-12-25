//! Find-references must keep working while files are re-indexed.
//!
//! `find_refs` once held the `files` read lock and then read it again further
//! down. An index update queued between the two reads left both sides waiting
//! for each other, and every later request with them.

use perl_workspace::workspace::workspace_index::{SymKind, SymbolKey, WorkspaceIndex};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const LOOKUPS: usize = 20_000;
/// The lookups take well under a second. A deadlock never finishes, so a
/// generous limit only delays a failure.
const LIMIT: Duration = Duration::from_secs(60);

fn sub_key(package: &str, name: &str) -> SymbolKey {
    SymbolKey { pkg: Arc::from(package), name: Arc::from(name), sigil: None, kind: SymKind::Sub }
}

fn lookups_finish_while_a_file_is_reindexed(key: SymbolKey, expected: usize) -> TestResult {
    let index = Arc::new(WorkspaceIndex::new());
    index.index_initial_file(
        Url::parse("file:///lib/Shop.pm")?,
        "package Shop;\nsub total { 1 }\n1;\n".to_owned(),
    )?;
    index.index_initial_file(
        Url::parse("file:///app.pl")?,
        "sub report { 1 }\nreport();\nShop::total();\n".to_owned(),
    )?;
    assert_eq!(index.find_refs(&key).len(), expected, "references before any update");

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (index, stop) = (Arc::clone(&index), Arc::clone(&stop));
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                index.remove_file("file:///lib/Other.pm");
            }
        })
    };
    let (done, finished) = channel();
    let reader = {
        let (index, key) = (Arc::clone(&index), key.clone());
        thread::spawn(move || {
            let wrong = (0..LOOKUPS).filter(|_| index.find_refs(&key).len() != expected).count();
            // The receiver is gone only when the test has already failed.
            let _ = done.send(wrong);
        })
    };

    // On a deadlock both threads stay blocked, so fail without joining them.
    let wrong = match finished.recv_timeout(LIMIT) {
        Ok(wrong) => wrong,
        Err(RecvTimeoutError::Timeout) => {
            return Err(format!("find_refs({key:?}) stopped answering during updates").into());
        }
        Err(RecvTimeoutError::Disconnected) => return Err("the lookup thread panicked".into()),
    };
    stop.store(true, Ordering::Relaxed);
    reader.join().map_err(|_| "the lookup thread panicked")?;
    writer.join().map_err(|_| "the update thread panicked")?;
    assert_eq!(wrong, 0, "an unrelated update changed the references");
    Ok(())
}

#[test]
fn references_to_a_package_sub_survive_concurrent_updates() -> TestResult {
    lookups_finish_while_a_file_is_reindexed(sub_key("Shop", "total"), 1)
}

#[test]
fn references_to_a_main_sub_survive_concurrent_updates() -> TestResult {
    lookups_finish_while_a_file_is_reindexed(sub_key("main", "report"), 1)
}
