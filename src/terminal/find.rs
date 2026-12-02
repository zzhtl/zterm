use super::{
    Column, Dimensions, Flags, Line, Listener, Point, Selection, SelectionType, Side, Term,
};
use alacritty_terminal::index::Boundary;
use eframe::egui;
use std::collections::VecDeque;

#[derive(Default)]
pub struct Find {
    query: String,
    pub focus: bool,
    scan: Option<Scan>,
    request: Option<bool>,
    found: Option<bool>,
}

impl Find {
    pub fn pending(&self) -> bool {
        self.request.is_some() || self.scan.is_some()
    }
    pub fn resized(&mut self) {
        if !self.query.is_empty() {
            self.found = None;
            self.request = Some(false);
        }
    }

    pub fn bar(&mut self, ui: &mut egui::Ui) -> bool {
        ui.horizontal(|ui| {
            let id = ui.make_persistent_id("terminal-find");
            if std::mem::take(&mut self.focus) {
                ui.memory_mut(|m| m.request_focus(id));
            }
            let mut close = false;
            if ui.memory(|m| {
                m.has_focus(id) || (m.focused().is_none() && m.had_focus_last_frame(id))
            }) {
                ui.input_mut(|i| {
                    if i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter) {
                        self.request = Some(true);
                    } else if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
                        self.request = Some(false);
                    }
                    close = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                });
            }
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(id)
                    .hint_text("查找终端输出"),
            );
            if field.changed() {
                self.request = Some(false);
                self.found = None;
            }
            for (label, reverse) in [("上一处", true), ("下一处", false)] {
                if ui.small_button(label).clicked() {
                    self.request = Some(reverse);
                    field.request_focus();
                }
            }
            if self.found == Some(false) {
                ui.weak("未找到");
            }
            close || ui.small_button("关闭查找").clicked()
        })
        .inner
    }

    pub(super) fn step(&mut self, term: &mut Term<Listener>) -> bool {
        if let Some(reverse) = self.request.take() {
            let previous = if self.found == Some(true) {
                term.selection.as_ref().and_then(|s| s.to_range(term))
            } else {
                None
            };
            let visible_top = Line(-(term.grid().display_offset() as i32));
            let start = match (previous, reverse) {
                (Some(m), true) => m.start.sub(term, Boundary::None, 1),
                (Some(m), false) => m.end.add(term, Boundary::None, 1),
                (None, false) => Point::new(visible_top, Column(0)),
                (None, true) => {
                    Point::new(visible_top + term.screen_lines() - 1, term.last_column())
                }
            };
            term.selection = None;
            self.found = None;
            self.scan =
                (!self.query.is_empty()).then(|| Scan::new(&self.query, start, reverse, term));
        }
        let Some(scan) = &mut self.scan else {
            return false;
        };
        if let Some((start, end)) = scan.step(term) {
            let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
            selection.update(end, Side::Right);
            term.selection = Some(selection);
            term.scroll_to_point(start);
            self.found = Some(true);
        } else if scan.remaining == 0 {
            self.found = Some(false);
        } else {
            return true;
        }
        self.scan = None;
        false
    }
}

// Carry a literal match across batches and soft-wrapped lines. Only the current
// query and its cell positions are retained, regardless of scrollback length.
struct Scan {
    needle: Vec<char>,
    prefix: Vec<usize>,
    matched: usize,
    points: VecDeque<Point>,
    next: Point,
    reverse: bool,
    remaining: usize,
}

impl Scan {
    fn new(query: &str, next: Point, reverse: bool, term: &Term<Listener>) -> Self {
        let mut needle: Vec<_> = query.chars().collect();
        if reverse {
            needle.reverse();
        }
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut j = prefix[i - 1];
            while j > 0 && needle[i] != needle[j] {
                j = prefix[j - 1];
            }
            prefix[i] = j + usize::from(needle[i] == needle[j]);
        }
        let overlap = (needle.len() - 1).saturating_mul(3);
        Self {
            needle,
            prefix,
            matched: 0,
            points: VecDeque::new(),
            next,
            reverse,
            remaining: term.total_lines() * term.columns()
                + overlap.min(term.total_lines() * term.columns()),
        }
    }

    fn feed(&mut self, c: char, p: Point) -> Option<(Point, Point)> {
        while self.matched > 0 && self.needle[self.matched] != c {
            self.matched = self.prefix[self.matched - 1];
            self.points.drain(..self.points.len() - self.matched);
        }
        if self.needle[self.matched] != c {
            return None;
        }
        self.matched += 1;
        self.points.push_back(p);
        if self.matched == self.needle.len() {
            let first = self.points[0];
            Some((first.min(p), first.max(p)))
        } else {
            None
        }
    }

    fn step(&mut self, term: &Term<Listener>) -> Option<(Point, Point)> {
        self.next = self.next.grid_clamp(term, Boundary::Grid);
        for _ in 0..self.remaining.min(16 * 1024) {
            self.remaining -= 1;
            let p = self.next;
            let cell = &term.grid()[p];
            if !cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                let chars = std::iter::once(cell.c)
                    .chain(cell.zerowidth().unwrap_or_default().iter().copied());
                let hit = if self.reverse {
                    chars.rev().find_map(|c| self.feed(c, p))
                } else {
                    chars.into_iter().find_map(|c| self.feed(c, p))
                };
                if hit.is_some() {
                    return hit;
                }
            }
            self.next = if self.reverse {
                p.sub(term, Boundary::None, 1)
            } else {
                p.add(term, Boundary::None, 1)
            };
            if self.next.line != p.line {
                let left = if self.reverse { self.next } else { p };
                if left.line == term.bottommost_line()
                    || !term.grid()[left].flags.contains(Flags::WRAPLINE)
                {
                    self.matched = 0;
                    self.points.clear();
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Size;
    use alacritty_terminal::{
        term::Config,
        vte::ansi::{Processor, StdSyncHandler},
    };
    use tokio::sync::mpsc;

    #[test]
    fn literal_navigation_wraps_in_both_directions_and_handles_wide_cells() {
        let mut term = Term::new(
            Config::default(),
            &Size { cols: 8, rows: 4 },
            Listener(mpsc::unbounded_channel().0),
        );
        let mut parser = Processor::<StdSyncHandler>::new();
        parser.advance(
            &mut term,
            "........中[.]e\u{301}\r\nxyz中[.]e\u{301}end".as_bytes(),
        );
        let mut find = Find {
            query: "中[.]e\u{301}".into(),
            ..Default::default()
        };
        let mut next = |reverse| {
            find.request = Some(reverse);
            while find.step(&mut term) {}
            assert_eq!(term.selection_to_string().as_deref(), Some("中[.]e\u{301}"));
            term.selection
                .as_ref()
                .unwrap()
                .to_range(&term)
                .unwrap()
                .start
        };
        let first = next(false);
        let second = next(false);
        assert_ne!(first, second);
        assert_eq!(next(false), first);
        assert_eq!(next(true), second);
    }

    #[test]
    fn carries_a_literal_across_search_batches_and_soft_wraps_only() {
        let mut term = Term::new(
            Config::default(),
            &Size { cols: 128, rows: 4 },
            Listener(mpsc::unbounded_channel().0),
        );
        let mut parser = Processor::<StdSyncHandler>::new();
        let src = format!("{}中文abc\r\ndef", "x".repeat(16383));
        parser.advance(&mut term, src.as_bytes());
        term.scroll_display(super::super::Scroll::Top);
        let mut find = Find {
            query: "x中文abc".into(),
            request: Some(false),
            ..Default::default()
        };
        assert!(find.step(&mut term));
        while find.step(&mut term) {}
        assert_eq!(term.selection_to_string().as_deref(), Some("x中文abc"));
        find.query = "abcdef".into();
        find.request = Some(true);
        while find.step(&mut term) {}
        assert_eq!(find.found, Some(false));
    }
}
