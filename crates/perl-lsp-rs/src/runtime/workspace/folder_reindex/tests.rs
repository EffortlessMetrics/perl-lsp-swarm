use super::*;
use crate::runtime::file_watcher_debounce::FileWatcherDebouncer;
use perl_workspace::workspace_index::{
    IndexCoordinator, IndexPerformanceCaps, IndexResourceLimits, IndexState,
};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CREATED: u8 = 1;
const CHANGED: u8 = 2;
const DELETED: u8 = 3;
const QUIET: Duration = Duration::from_millis(50);

struct Project {
    dir: tempfile::TempDir,
    server: Arc<LspServer>,
}

impl Project {
    /// An indexed project, watched the way the running server watches it.
    fn new(files: &[(&str, &str)]) -> Result<Self, Box<dyn std::error::Error>> {
        Self::with(files, QUIET, IndexResourceLimits::default(), |_| Ok(()))
    }

    fn with(
        files: &[(&str, &str)],
        quiet: Duration,
        limits: IndexResourceLimits,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        prepare(dir.path())?;
        let mut server = LspServer::new();
        server.index_coordinator = Some(Arc::new(IndexCoordinator::with_limits_and_caps(
            limits,
            IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
        )));
        server
            .workspace_folders
            .lock()
            .push(WorkspaceFolderState::new(uri(dir.path())?).with_path(dir.path().to_path_buf()));
        let server = Arc::new(server);
        let project = Self { dir, server };
        for (path, symbol) in files {
            project.write(path, symbol)?;
        }
        project.server.start_workspace_indexing();
        project.wait_for("the first scan", |project| {
            files.iter().all(|(path, symbol)| project.finds(symbol) == [*path])
        })?;
        let weak = Arc::downgrade(&project.server);
        project.server.install_file_watcher_debouncer(FileWatcherDebouncer::with_interval(
            quiet,
            move |uris| {
                if let Some(server) = weak.upgrade() {
                    server.handle_watched_file_batch(uris);
                }
            },
        ));
        Ok(project)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn uri(&self, relative: &str) -> Result<String, Box<dyn std::error::Error>> {
        uri(&self.path(relative))
    }

    fn write(&self, relative: &str, symbol: &str) -> TestResult {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        std::fs::write(path, source(symbol))?;
        Ok(())
    }

    fn rename(&self, old: &str, new: &str) -> TestResult {
        Ok(std::fs::rename(self.path(old), self.path(new))?)
    }

    fn watched(&self, changes: &[(&str, u8)]) -> TestResult {
        let changes = changes
            .iter()
            .map(|(path, kind)| Ok(json!({ "uri": self.uri(path)?, "type": kind })))
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        self.server.handle_did_change_watched_files(Some(json!({ "changes": changes })))?;
        Ok(())
    }

    /// Project paths the server names for `symbol`, from workspace symbols.
    fn finds(&self, symbol: &str) -> Vec<String> {
        let Some(coordinator) = self.server.coordinator() else {
            return Vec::new();
        };
        let mut found: Vec<String> = coordinator
            .index()
            .search_symbols(symbol)
            .into_iter()
            .filter(|found| found.name == symbol)
            .filter_map(|found| uri_to_fs_path(&found.uri))
            .filter_map(|path| Some(path.strip_prefix(self.dir.path()).ok()?.to_path_buf()))
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect();
        found.sort();
        found.dedup();
        found
    }

    fn wait_for(&self, what: &str, done: impl Fn(&Self) -> bool) -> TestResult {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            if Instant::now() > deadline {
                return Err(format!("timed out waiting for {what}").into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Wait until the watcher has no work left, including a second look.
    fn settle(&self) -> TestResult {
        self.wait_for("the watcher", |project| {
            project
                .server
                .runtime_services
                .file_watcher_pressure()
                .is_some_and(|pressure| pressure.pending_subjects + pressure.active_subjects == 0)
        })
    }
}

fn uri(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    Ok(url::Url::from_file_path(path).map_err(|()| "invalid path")?.to_string())
}

fn source(symbol: &str) -> String {
    format!("package In::{symbol};\nsub {symbol} {{ 1 }}\n1;\n")
}

const NONE: [&str; 0] = [];

#[test]
fn a_folder_renamed_in_the_editor_keeps_its_files() -> TestResult {
    let project = Project::new(&[("lib/Shop/Cart.pm", "cart"), ("lib/Shop/Cart/Item.pm", "item")])?;
    project.rename("lib/Shop", "lib/Store")?;
    project.server.handle_did_rename_files(Some(json!({
        "files": [{ "oldUri": project.uri("lib/Shop")?, "newUri": project.uri("lib/Store")? }]
    })))?;
    // VS Code's watcher reports the same rename again.
    project.watched(&[("lib/Shop", DELETED), ("lib/Store", CREATED)])?;
    project.settle()?;
    assert_eq!(project.finds("cart"), ["lib/Store/Cart.pm"]);
    assert_eq!(project.finds("item"), ["lib/Store/Cart/Item.pm"]);
    let coordinator = project.server.coordinator().ok_or("no index")?;
    let definition =
        coordinator.index().find_definition("In::item::item").ok_or("no definition")?;
    assert!(definition.uri.ends_with("lib/Store/Cart/Item.pm"), "{}", definition.uri);
    Ok(())
}

#[test]
fn a_folder_moved_twice_outside_the_editor_is_found_only_where_it_is() -> TestResult {
    let project = Project::new(&[("lib/A/Deep/One.pm", "one")])?;
    project.rename("lib/A", "lib/B")?;
    project.watched(&[("lib/A", DELETED), ("lib/B", CREATED)])?;
    project.rename("lib/B", "lib/C")?;
    project.watched(&[("lib/B", DELETED), ("lib/C", CREATED)])?;
    project.settle()?;
    assert_eq!(project.finds("one"), ["lib/C/Deep/One.pm"]);
    Ok(())
}

#[test]
fn a_created_folder_follows_the_startup_rules() -> TestResult {
    let project =
        Project::with(&[("app.pl", "app")], QUIET, IndexResourceLimits::default(), |root| {
            let status = std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(root)
                .status()?;
            assert!(status.success(), "git init");
            Ok(std::fs::write(root.join(".gitignore"), "generated/\n")?)
        })?;
    project.write("new/Seen.pm", "seen")?;
    project.write("new/generated/Ignored.pm", "ignored")?;
    project.write("new/node_modules/Skipped.pm", "skipped")?;
    project.write("new/notes.txt", "text")?;
    project.write("node_modules/pkg/Top.pm", "top")?;
    #[cfg(unix)]
    let outside = tempfile::tempdir()?;
    #[cfg(unix)]
    {
        std::fs::write(outside.path().join("Outside.pm"), source("outside"))?;
        std::os::unix::fs::symlink(outside.path(), project.path("new/link"))?;
    }
    project.server.handle_did_create_files(Some(json!({
        "files": [{ "uri": project.uri("new")? }, { "uri": project.uri("node_modules/pkg")? }]
    })))?;
    project.settle()?;
    assert_eq!(project.finds("seen"), ["new/Seen.pm"]);
    for symbol in ["ignored", "skipped", "text", "top", "outside"] {
        assert_eq!(project.finds(symbol), NONE, "{symbol} must stay out of the index");
    }
    Ok(())
}

#[test]
fn files_that_arrive_after_the_first_look_are_found_without_an_event() -> TestResult {
    let project = Project::with(
        &[("app.pl", "app")],
        Duration::from_secs(1),
        IndexResourceLimits::default(),
        |_| Ok(()),
    )?;
    project.write("copy/First.pm", "first")?;
    project.watched(&[("copy", CREATED)])?;
    project.wait_for("the first look", |project| project.finds("first") == ["copy/First.pm"])?;
    project.write("copy/late/Second.pm", "second")?;
    project
        .wait_for("the second look", |project| project.finds("second") == ["copy/late/Second.pm"])
}

#[test]
fn a_folder_replaced_in_one_change_matches_the_disk() -> TestResult {
    let project = Project::new(&[
        ("lib/X/Gone.pm", "gone"),
        ("lib/X/Edited.pm", "before"),
        ("lib/X/Same.pm", "same"),
    ])?;
    std::fs::remove_file(project.path("lib/X/Gone.pm"))?;
    project.write("lib/X/Edited.pm", "after")?;
    project.write("lib/X/New.pm", "new_one")?;
    project.watched(&[("lib/X", CHANGED)])?;
    project.settle()?;
    assert_eq!(project.finds("gone"), NONE);
    assert_eq!(project.finds("before"), NONE);
    assert_eq!(project.finds("after"), ["lib/X/Edited.pm"]);
    assert_eq!(project.finds("new_one"), ["lib/X/New.pm"]);
    assert_eq!(project.finds("same"), ["lib/X/Same.pm"]);
    Ok(())
}

#[test]
fn an_open_file_in_a_moved_folder_keeps_its_buffer() -> TestResult {
    let project = Project::new(&[("lib/Old/Edit.pm", "on_disk")])?;
    project.rename("lib/Old", "lib/New")?;
    project.server.did_open(json!({ "textDocument": {
        "uri": project.uri("lib/New/Edit.pm")?, "languageId": "perl", "version": 1,
        "text": source("unsaved")
    } }))?;
    project.watched(&[("lib/Old", DELETED), ("lib/New", CREATED)])?;
    project.settle()?;
    assert_eq!(project.finds("on_disk"), NONE);
    assert_eq!(project.finds("unsaved"), ["lib/New/Edit.pm"]);
    Ok(())
}

#[test]
fn a_created_folder_stops_at_the_file_limit() -> TestResult {
    let limits = IndexResourceLimits { max_files: 3, ..Default::default() };
    let project = Project::with(&[("app.pl", "app")], QUIET, limits, |_| Ok(()))?;
    for number in 0..6 {
        project.write(&format!("many/File{number}.pm"), &format!("file{number}"))?;
    }
    project.watched(&[("many", CREATED)])?;
    project.settle()?;
    let coordinator = project.server.coordinator().ok_or("no index")?;
    assert_eq!(coordinator.index().file_count(), 3);
    assert!(
        matches!(coordinator.state(), IndexState::Degraded { .. }),
        "the limit must be reported"
    );
    Ok(())
}

#[test]
fn a_folder_the_queue_refuses_is_found_by_a_background_scan() -> TestResult {
    let project = Project::new(&[("app.pl", "app")])?;
    project.server.install_file_watcher_debouncer(FileWatcherDebouncer::unavailable_for_test());
    project.write("one/One.pm", "one")?;
    project.write("two/Two.pm", "two")?;
    let before = project.server.workspace_indexing_invocation_count();
    project.watched(&[("one", CREATED), ("two", CREATED)])?;
    assert_eq!(
        project.server.workspace_indexing_invocation_count(),
        before + 1,
        "one scan covers every refused folder"
    );
    project.wait_for("the scan", |project| {
        project.finds("one") == ["one/One.pm"] && project.finds("two") == ["two/Two.pm"]
    })
}

#[test]
fn a_folder_that_replaces_a_script_of_the_same_name_drops_the_script() -> TestResult {
    let project = Project::new(&[("app.pl", "app")])?;
    std::fs::write(project.path("tool"), "#!/usr/bin/perl\nsub oldtool { 1 }\n1;\n")?;
    project.watched(&[("tool", CREATED)])?;
    project.wait_for("the script", |project| project.finds("oldtool") == ["tool"])?;

    std::fs::remove_file(project.path("tool"))?;
    project.write("tool/New.pm", "newtool")?;
    project.watched(&[("tool", CHANGED)])?;
    project.settle()?;
    assert_eq!(project.finds("newtool"), ["tool/New.pm"]);
    assert_eq!(project.finds("oldtool"), NONE);
    Ok(())
}
