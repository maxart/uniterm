//! Verify the client-composed Tasks surface in the actual terminal parser.
use uniterm_client::taskview::{TaskAction, TaskView};
use uniterm_core::TaskStatus;
use uniterm_proto::TaskEntry;
use uniterm_server::Terminal;

#[test]
fn status_lanes_render_complete_headers_and_select_the_same_card_after_resize() {
    let tasks = [
        ("Check dashboard layout", TaskStatus::Doing),
        ("要件を確認", TaskStatus::Todo),
        ("Waiting for access", TaskStatus::Blocked),
        ("Update docs", TaskStatus::Done),
        ("Test narrow terminals", TaskStatus::Doing),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (title, status))| TaskEntry {
        id: i as u64 + 1,
        title: title.into(),
        status,
        notes: "Keep labels readable.".into(),
        context: Default::default(),
        updated: 0,
        project_name: Some("Uniterm".into()),
        active_project: true,
        run: None,
        agents: vec![],
        artifacts: vec![],
        waiting: vec![],
    })
    .collect();
    let mut view = TaskView::new(tasks);
    for (cols, rows) in [(120, 32), (72, 22), (42, 16), (28, 10)] {
        let mut screen = Terminal::new(cols, rows);
        screen.feed(&view.render(cols, rows));
        let text = screen.dump_text();
        let rect = TaskView::rect(cols, rows);
        if cols == 120 {
            let theme = uniterm_core::Theme::dark();
            let marker = screen.grid().get(rect.x + 27, rect.y + 1);
            assert_eq!(marker.ch, '▸');
            assert_eq!(marker.bg, theme.selection_bg);
            assert_eq!(marker.attrs, uniterm_core::Attrs::BOLD);
            assert!(text.contains("要件を確認"));
        }
        let header: String = (rect.x..rect.x + rect.w - 2)
            .map(|x| screen.grid().get(x, rect.y).ch)
            .collect();
        assert!(
            header.contains(" 2") && header.matches(" 1").count() == 3,
            "{header}"
        );
        assert!(text.contains("Check dashboard"));
        assert_eq!(screen.grid().get(rect.x + rect.w - 2, rect.y + 1).ch, '│');
        assert_eq!(
            view.click(cols, rows, rect.x + rect.w - 2, rect.y + 1),
            TaskAction::Redraw
        );
        assert_eq!(view.items[view.sel].id, 4);
        assert_eq!(view.handle(b"\x1b[C", cols, rows), TaskAction::Redraw);
        assert_eq!(view.items[view.sel].id, 2);
        view.handle(b"\x1b[C", cols, rows);
    }
}
