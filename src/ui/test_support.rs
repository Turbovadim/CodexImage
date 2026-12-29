use super::app::AppView;
use crate::generation::GenerationEngine;
use crate::storage::{DataPaths, Repository};
use gpui::{TestAppContext, WindowHandle};

pub(super) fn test_engine() -> (
    tempfile::TempDir,
    GenerationEngine,
    async_channel::Receiver<crate::storage::RepositoryEvent>,
) {
    let directory = tempfile::tempdir().unwrap();
    let paths = DataPaths::at(
        directory.path().to_owned(),
        directory.path().join("generated"),
    );
    let boards = serde_json::json!([{
        "id": "board", "title": "Test board", "createdAt": 0,
        "nodes": [{"id": "node", "prompt": "A long prompt ".repeat(60), "createdAt": 0, "status": "done"}]
    }]);
    std::fs::write(&paths.boards_file, serde_json::to_vec(&boards).unwrap()).unwrap();
    // Tests drive updates explicitly to keep the GPUI executor deterministic.
    let (sender, _) = async_channel::unbounded();
    let engine = GenerationEngine::new(Repository::open_at(paths, sender).unwrap());
    let (_, receiver) = async_channel::unbounded();
    (directory, engine, receiver)
}

pub(super) fn test_window(cx: &mut TestAppContext) -> (tempfile::TempDir, WindowHandle<AppView>) {
    let (directory, engine, receiver) = test_engine();
    let handle = cx.add_window(move |window, cx| {
        let mut view = AppView::new(engine, receiver, window, cx);
        view.codex_models_task.take();
        view
    });
    (directory, handle)
}
