use super::*;
use ratatui::style::{Color, Style};

#[test]
fn top_and_bottom_align() {
    let p = Panel::new("test", 20);
    assert_eq!(p.width, 22);
    for line in &p.lines {
        assert_eq!(line.width(), p.width as usize);
    }
    assert!(p.lines[0].to_string().starts_with(TL));
    assert!(p.lines[0].to_string().ends_with(TR));
    assert!(p.lines[1].to_string().starts_with(BL));
    assert!(p.lines[1].to_string().ends_with(BR));
}

#[test]
fn rows_pad_right_border() {
    let mut p = Panel::new("test", 10);
    p.row("hi");
    p.row("a long string that overflows the panel width");
    for line in &p.lines {
        assert_eq!(line.width(), p.width as usize, "misaligned: {line:?}");
        let text = line.to_string();
        assert!(
            text.starts_with(V)
                || text.starts_with(TL)
                || text.starts_with(ML)
                || text.starts_with(BL)
        );
        assert!(
            text.ends_with(V) || text.ends_with(TR) || text.ends_with(MR) || text.ends_with(BR)
        );
    }
}

#[test]
fn rules_look_correct() {
    let mut p = Panel::new("test", 10);
    p.rule();
    let rule = p.lines[2].to_string();
    assert_eq!(rule.chars().next(), Some('├'));
    assert_eq!(rule.chars().last(), Some('┤'));
}

#[test]
fn empty_title_still_renders() {
    let p = Panel::new("", 4);
    assert_eq!(p.width, 6);
    for line in &p.lines {
        assert_eq!(line.width(), p.width as usize);
    }
}

/// A styled row keeps its colours, and still reaches the right border.
#[test]
fn styled_rows_keep_their_colours_and_their_width() {
    let mut p = Panel::new("test", 20);
    p.row_spans(vec![
        Span::raw("in ".to_owned()),
        Span::styled("144.26k".to_owned(), Style::default().fg(Color::Green)),
    ]);
    let line = &p.lines[2];
    assert_eq!(line.width(), p.width as usize, "misaligned: {line:?}");
    let coloured: Vec<_> = line
        .spans
        .iter()
        .filter(|span| span.style.fg.is_some())
        .collect();
    assert_eq!(coloured.len(), 1);
    assert_eq!(coloured[0].content, "144.26k");
}

/// A styled row that is too wide is cut at the panel's edge, and the
/// colour of the surviving part is kept.
#[test]
fn styled_rows_are_truncated_to_the_panel_width() {
    let mut p = Panel::new("test", 10);
    p.row_spans(vec![
        Span::raw("12345".to_owned()),
        Span::styled("67890".to_owned(), Style::default().fg(Color::Red)),
    ]);
    let line = &p.lines[2];
    assert_eq!(line.width(), p.width as usize, "misaligned: {line:?}");
    let coloured: Vec<_> = line
        .spans
        .iter()
        .filter(|span| span.style.fg.is_some())
        .collect();
    assert_eq!(coloured.len(), 1);
    assert!(coloured[0].content.starts_with("67"), "{coloured:?}");
}
