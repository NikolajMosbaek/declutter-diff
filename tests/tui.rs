use declutter::review::{ChangeStatus, FileChange, FileReview, Layers};
use declutter::store::{Note, NoteSide};
use declutter::tui::{App, Focus, draw};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};

fn app() -> App {
    let file = FileReview::new(FileChange {
        path: "rate.ts".to_string(),
        old_path: None,
        status: ChangeStatus::Modified,
        old: Some("// Percent.\nconst rate = 5;\n".to_string()),
        new: Some("// Fraction.\nconst rate = 0.05;\n".to_string()),
        binary: false,
    });
    App::new(vec![file], Layers::default())
}

fn screen(app: &mut App) -> String {
    screen_sized(app, 110, 16)
}

fn screen_sized(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|frame| draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer();
    let width = buffer.area.width as usize;
    buffer
        .content()
        .chunks(width)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn c_hides_and_shows_comments_and_shift_c_shows_them_alone() {
    let mut app = app();
    let press = |app: &mut App, c| app.handle_key(KeyEvent::from(KeyCode::Char(c)));

    let hidden = screen(&mut app);
    assert!(hidden.contains("comments: hidden"), "{hidden}");
    assert!(hidden.contains("+ const rate = 0.05;"), "{hidden}");
    assert!(!hidden.contains("Fraction"), "{hidden}");

    press(&mut app, 'c');
    let shown = screen(&mut app);
    assert!(shown.contains("all layers shown"), "{shown}");
    assert!(
        shown.contains("+ // Fraction.") && shown.contains("+ const rate = 0.05;"),
        "{shown}"
    );

    press(&mut app, 'c');
    assert!(screen(&mut app).contains("comments: hidden"));

    press(&mut app, 'C');
    let only = screen(&mut app);
    assert!(only.contains("comments: only"), "{only}");
    assert!(only.contains("+ // Fraction."), "{only}");
    assert!(!only.contains("0.05"), "{only}");

    press(&mut app, 'C');
    assert!(
        screen(&mut app).contains("comments: hidden"),
        "pressing C again goes back to how comments were"
    );
}

fn change(path: &str, old: &str, new: &str) -> FileReview {
    FileReview::new(FileChange {
        path: path.to_string(),
        old_path: None,
        status: ChangeStatus::Modified,
        old: Some(old.to_string()),
        new: Some(new.to_string()),
        binary: false,
    })
}

#[test]
fn arrow_keys_move_through_the_file_list_until_the_diff_has_focus() {
    let long_old: String = (0..60).map(|i| format!("let v{i} = {i}\n")).collect();
    let long_new = long_old
        .replace("= 0\n", "= 100\n")
        .replace("= 59\n", "= 159\n");
    let mut app = App::new(
        vec![
            change("A.swift", "let a = 1\n", "let a = 2\n"),
            change("B.swift", &long_old, &long_new),
        ],
        Layers::default(),
    );
    screen(&mut app);

    app.handle_key(KeyEvent::from(KeyCode::Down));
    assert_eq!(app.selected, 1);
    assert!(screen(&mut app).contains(" B.swift [Swift] "));

    app.handle_key(KeyEvent::from(KeyCode::Right));
    let first_change = app.cursor;
    app.handle_key(KeyEvent::from(KeyCode::Down));
    assert_eq!(app.selected, 1);
    assert_eq!(app.cursor, first_change + 1);

    app.handle_key(KeyEvent::from(KeyCode::Left));
    app.handle_key(KeyEvent::from(KeyCode::Up));
    assert_eq!(app.selected, 0);
}

/// The column, in characters, where `needle` starts on the first row holding it.
fn column_of(screen: &str, needle: &str) -> Option<usize> {
    screen.lines().find_map(|row| {
        let at = row.find(needle)?;
        Some(row[..at].chars().count())
    })
}

#[test]
fn line_numbers_are_as_wide_as_the_largest_one_shown() {
    let small = screen(&mut app());
    assert!(small.contains(" 2   - const rate = 5;"), "{small}");
    assert!(small.contains("  2 + const rate = 0.05;"), "{small}");

    let old: String = (0..120).map(|i| format!("let v{i} = {i}\n")).collect();
    let new = old.replace("= 110\n", "= 210\n");
    let big = screen(&mut App::new(
        vec![change("big.swift", &old, &new)],
        Layers::default(),
    ));
    assert!(big.contains("108 108   let v107 = 107"), "{big}");
    assert!(big.contains("111     - let v110 = 110"), "{big}");
    assert!(big.contains("    111 + let v110 = 210"), "{big}");
}

#[test]
fn a_note_lines_up_with_the_code_above_it() {
    let mut app = app();
    app.notes
        .set(Note {
            path: "rate.ts".to_string(),
            side: NoteSide::New,
            line: 2,
            end_side: None,
            end_line: None,
            old_lines: None,
            new_lines: None,
            code: "const rate = 0.05;".to_string(),
            text: "Why a fraction?".to_string(),
            review: None,
            draft: false,
        })
        .expect("in-memory note");
    let screen = screen(&mut app);
    assert_eq!(
        column_of(&screen, "✎ Why a fraction?"),
        column_of(&screen, "const rate = 0.05;"),
        "{screen}"
    );
}

#[test]
fn the_file_list_is_as_wide_as_its_longest_entry_up_to_thirty_percent() {
    // "  M rate.ts (1)" and the list's two borders, then the diff's cursor column.
    let short = screen(&mut app());
    assert_eq!(
        column_of(&short, "2   - const rate = 5;"),
        Some(18),
        "{short}"
    );

    let mut long = App::new(
        vec![change(
            "src/a/rather/long/directory/path/to/rate.ts",
            "// Percent.\nconst rate = 5;\n",
            "// Fraction.\nconst rate = 0.05;\n",
        )],
        Layers::default(),
    );
    // 30% of the 110-column screen.
    let long = screen(&mut long);
    assert_eq!(
        column_of(&long, "2   - const rate = 5;"),
        Some(34),
        "{long}"
    );
}

#[test]
fn the_diff_pane_keeps_only_its_top_line() {
    let screen = screen(&mut app());
    let rows: Vec<&str> = screen.lines().collect();
    assert!(rows[0].contains(" rate.ts [TypeScript] "), "{screen}");
    // The file list's corners only: the diff has no sides and no bottom.
    assert_eq!(rows[0].matches('┐').count(), 1, "{screen}");
    assert_eq!(rows[13].matches('┘').count(), 1, "{screen}");
    assert!(rows[2].ends_with("const rate = 5;"), "{screen}");
}

#[test]
fn z_hides_the_file_list_and_going_back_to_it_shows_it_again() {
    let mut app = app();
    let press = |app: &mut App, code| app.handle_key(KeyEvent::from(code));

    press(&mut app, KeyCode::Char('z'));
    assert_eq!(app.focus, Focus::Diff);
    let hidden = screen(&mut app);
    assert!(!hidden.contains("M rate.ts (1)"), "{hidden}");
    assert!(hidden.contains(" rate.ts [TypeScript] "), "{hidden}");
    // From the left edge, after the cursor's column.
    assert_eq!(
        column_of(&hidden, "2   - const rate = 5;"),
        Some(1),
        "{hidden}"
    );

    press(&mut app, KeyCode::Char('z'));
    assert_eq!(app.focus, Focus::Diff);
    assert!(screen(&mut app).contains("M rate.ts (1)"));

    for back in [KeyCode::Left, KeyCode::Esc, KeyCode::Tab] {
        press(&mut app, KeyCode::Char('z'));
        assert!(!screen(&mut app).contains("M rate.ts (1)"));
        press(&mut app, back);
        assert_eq!(app.focus, Focus::Files, "{back:?}");
        assert!(screen(&mut app).contains("M rate.ts (1)"), "{back:?}");
    }
}

#[test]
fn what_is_compared_sits_on_the_right_of_the_diffs_top_line() {
    let mut app = app();
    app.title = "origin/main...feature".to_string();
    let top = |screen: &str| screen.lines().next().unwrap_or_default().to_string();

    let shown = screen(&mut app);
    assert!(top(&shown).starts_with("┌ Files "), "{shown}");
    assert!(top(&shown).ends_with(" origin/main...feature"), "{shown}");

    app.handle_key(KeyEvent::from(KeyCode::Char('z')));
    let hidden = screen(&mut app);
    assert!(top(&hidden).ends_with(" origin/main...feature"), "{hidden}");

    // Too narrow for both: the file's path wins.
    let narrow = screen_sized(&mut app, 40, 10);
    assert!(top(&narrow).contains(" rate.ts [TypeScript] "), "{narrow}");
    assert!(!narrow.contains("origin/main"), "{narrow}");
}
