mod find;
use crate::{
    session::{Event, Session},
    ssh,
};
use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{Config, TermMode, cell::Flags},
    vte::ansi::{Color, CursorShape, NamedColor, Processor},
};
use anyhow::{Result, bail};
use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
pub use find::Find;
use parking_lot::Mutex;
use russh::ChannelMsg;
use std::sync::Arc;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};
use winit::{
    event::KeyEvent,
    keyboard::{Key, ModifiersState, NamedKey},
};

#[derive(Clone, Copy, PartialEq)]
struct Size {
    cols: usize,
    rows: usize,
}
impl Dimensions for Size {
    fn columns(&self) -> usize {
        self.cols
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn total_lines(&self) -> usize {
        self.rows
    }
}
enum Input {
    Data(Vec<u8>),
    Resize(Size),
}
#[derive(Clone)]
struct Listener(mpsc::UnboundedSender<Input>);
impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        if let TermEvent::PtyWrite(s) = event {
            let _ = self.0.send(Input::Data(s.into_bytes()));
        }
    }
}
pub enum Edit {
    Find,
    Preview(String),
}

#[derive(Debug, PartialEq)]
enum ClipboardText {
    Single(String),
    Multi(String),
}

impl ClipboardText {
    fn classify(mut text: String) -> Self {
        if text.contains('\r') {
            text = text.replace("\r\n", "\n").replace('\r', "\n");
        }
        if let Some(first) = text.find('\n') {
            if first + 1 != text.len() {
                return Self::Multi(text);
            }
            text.truncate(first);
        }
        Self::Single(text)
    }
}

fn wheel_lines(remainder: &mut f32, delta: f32, line_height: f32) -> i32 {
    let points = *remainder + delta;
    let lines = (points / line_height).round();
    *remainder = points - lines * line_height;
    lines as i32
}

pub struct Terminal {
    grid: Mutex<Term<Listener>>,
    input: mpsc::UnboundedSender<Input>,
    pub connection: Mutex<Option<ssh::Connection>>,
}
pub type Connected = oneshot::Receiver<std::result::Result<ssh::Connection, String>>;
impl Terminal {
    pub fn start(
        login: ssh::Login,
        jump: Option<ssh::Login>,
        session: Session,
        rt: &Handle,
    ) -> (Arc<Self>, Connected) {
        let (input, rx) = mpsc::unbounded_channel();
        let (tx, conn) = oneshot::channel();
        let grid = Term::new(
            Config::default(),
            &Size { cols: 80, rows: 24 },
            Listener(input.clone()),
        );
        let term = Arc::new(Self {
            grid: Mutex::new(grid),
            input,
            connection: Default::default(),
        });
        let worker = term.clone();
        rt.spawn(async move {
            let target = format!("{}:{}", login.host, login.port);
            let connect = async {
                let via = if let Some(jump) = jump {
                    Some(ssh::connect(&jump, None, &session).await.map_err(|e| {
                        anyhow::anyhow!("SSH 跳板 {}:{} · {e:#}", jump.host, jump.port)
                    })?)
                } else {
                    None
                };
                let connection = ssh::connect(&login, via.as_ref(), &session).await?;
                *worker.connection.lock() = Some(connection.clone());
                let _ = tx.send(Ok(connection.clone()));
                worker.run(&connection, rx, &session).await
            };
            let result = tokio::select! {
                _=session.stop.cancelled()=>Ok(()),
                result=connect=>result,
            };
            worker.connection.lock().take();
            match result {
                Ok(()) => session.send(Event::End("终端连接已关闭".into())),
                Err(e) => session.send(Event::Failed {
                    message: format!("SSH 终端连接失败 · {e}"),
                    details: format!("目标 SSH {target}\n{e:#}"),
                }),
            }
            session.stop.cancel();
        });
        (term, conn)
    }
    async fn run(
        &self,
        conn: &ssh::Connection,
        mut rx: mpsc::UnboundedReceiver<Input>,
        s: &Session,
    ) -> Result<()> {
        let mut channel = conn.channel_open_session().await?;
        let (cols, rows) = {
            let grid = self.grid.lock();
            (grid.columns(), grid.screen_lines())
        };
        channel
            .request_pty(true, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
            .await?;
        channel.request_shell(true).await?;
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        let mut accepted = 0;
        loop {
            tokio::select! {
                input=rx.recv()=>match input {
                    Some(Input::Data(bytes))=>channel.data_bytes(bytes).await?,
                    Some(Input::Resize(sz))=>channel.window_change(sz.cols as u32,sz.rows as u32,0,0).await?,
                    None=>break,
                },
                msg=channel.wait()=>match msg {
                    Some(ChannelMsg::Success) => {
                        accepted += 1;
                        if accepted==2 {s.send(Event::Connected("终端已连接".into()));}
                    }
                    Some(ChannelMsg::Data{data})|Some(ChannelMsg::ExtendedData{data,..})=>{
                        parser.advance(&mut *self.grid.lock(), &data);
                        if *s.foreground.read(){s.ui.request_repaint();}
                    }
                    Some(ChannelMsg::Failure)=>bail!("服务器拒绝 PTY 或 Shell 请求"),
                    Some(ChannelMsg::Close)|None=>break,
                    _=>(),
                }
            }
        }
        Ok(())
    }
    pub fn text(&self, text: &str) {
        let _ = self.input.send(Input::Data(text.as_bytes().into()));
    }
    pub fn paste(&self, text: &str) {
        if self.grid.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            self.text(&format!(
                "\x1b[200~{}\x1b[201~",
                text.replace(['\x1b', '\x03'], "")
            ));
        } else {
            self.text(&text.replace("\r\n", "\n").replace('\n', "\r"));
        }
    }

    fn scroll_key(&self, key: &Key, mods: ModifiersState) -> bool {
        if mods != ModifiersState::SHIFT {
            return false;
        }
        let scroll = match key {
            Key::Named(NamedKey::PageUp) => Scroll::PageUp,
            Key::Named(NamedKey::PageDown) => Scroll::PageDown,
            Key::Named(NamedKey::Home) => Scroll::Top,
            Key::Named(NamedKey::End) => Scroll::Bottom,
            _ => return false,
        };
        let mut grid = self.grid.lock();
        if grid.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        grid.scroll_display(scroll);
        true
    }

    pub fn key(
        &self,
        event: &KeyEvent,
        mods: ModifiersState,
        ui: &egui::Context,
    ) -> Result<Option<Edit>> {
        if !event.state.is_pressed() {
            return Ok(None);
        }
        if self.scroll_key(&event.logical_key, mods) {
            ui.request_repaint();
            return Ok(None);
        }
        let shortcut = mods.control_key() && mods.shift_key() || mods.super_key();
        if let Key::Character(s) = &event.logical_key {
            if shortcut && s.eq_ignore_ascii_case("f") && !event.repeat {
                return Ok(Some(Edit::Find));
            }
            if shortcut && s.eq_ignore_ascii_case("c") {
                let selection = self.grid.lock().selection_to_string();
                if let Some(text) = selection {
                    crate::rdp::clipboard::set_text(text)?;
                }
                return Ok(None);
            }
            if shortcut && s.eq_ignore_ascii_case("v") {
                if !event.repeat {
                    match ClipboardText::classify(arboard::Clipboard::new()?.get_text()?) {
                        ClipboardText::Single(text) => self.paste(&text),
                        ClipboardText::Multi(text) => return Ok(Some(Edit::Preview(text))),
                    }
                }
                return Ok(None);
            }
            if mods.control_key() && s.len() == 1 {
                let c = s.as_bytes()[0].to_ascii_uppercase();
                if (b'@'..=b'_').contains(&c) || c == b' ' {
                    let _ = self.input.send(Input::Data(vec![c & 31]));
                    return Ok(None);
                }
            }
        }
        use NamedKey::*;
        let app_cursor = matches!(
            event.logical_key,
            Key::Named(ArrowUp | ArrowDown | ArrowLeft | ArrowRight)
        ) && self.grid.lock().mode().contains(TermMode::APP_CURSOR);
        let text = match event.logical_key.as_ref() {
            Key::Named(Enter) => "\r",
            Key::Named(Backspace) => "\x7f",
            Key::Named(Escape) => "\x1b",
            Key::Named(Tab) if mods.shift_key() => "\x1b[Z",
            Key::Named(Tab) => "\t",
            Key::Named(ArrowUp) if app_cursor => "\x1bOA",
            Key::Named(ArrowDown) if app_cursor => "\x1bOB",
            Key::Named(ArrowRight) if app_cursor => "\x1bOC",
            Key::Named(ArrowLeft) if app_cursor => "\x1bOD",
            Key::Named(ArrowUp) => "\x1b[A",
            Key::Named(ArrowDown) => "\x1b[B",
            Key::Named(ArrowRight) => "\x1b[C",
            Key::Named(ArrowLeft) => "\x1b[D",
            Key::Named(Home) => "\x1b[H",
            Key::Named(End) => "\x1b[F",
            Key::Named(Insert) => "\x1b[2~",
            Key::Named(Delete) => "\x1b[3~",
            Key::Named(PageUp) => "\x1b[5~",
            Key::Named(PageDown) => "\x1b[6~",
            Key::Named(F1) => "\x1bOP",
            Key::Named(F2) => "\x1bOQ",
            Key::Named(F3) => "\x1bOR",
            Key::Named(F4) => "\x1bOS",
            Key::Named(F5) => "\x1b[15~",
            Key::Named(F6) => "\x1b[17~",
            Key::Named(F7) => "\x1b[18~",
            Key::Named(F8) => "\x1b[19~",
            Key::Named(F9) => "\x1b[20~",
            Key::Named(F10) => "\x1b[21~",
            Key::Named(F11) => "\x1b[23~",
            Key::Named(F12) => "\x1b[24~",
            _ => event.text.as_deref().unwrap_or_default(),
        };
        if !text.is_empty() {
            let mut grid = self.grid.lock();
            if grid.grid().display_offset() != 0 {
                grid.scroll_display(Scroll::Bottom);
                ui.request_repaint();
            }
            drop(grid);
            if mods.alt_key() && !mods.control_key() {
                self.text("\x1b");
            }
            self.text(text);
        }
        Ok(None)
    }
    pub fn show(
        &self,
        ui: &mut egui::Ui,
        mut find: Option<&mut Find>,
        wheel_remainder: &mut f32,
        session: &Session,
    ) -> Rect {
        let (rect, response) = ui.allocate_exact_size(
            ui.available_size().max(Vec2::splat(1.)),
            egui::Sense::click_and_drag(),
        );
        let painter = ui.painter_at(rect);
        let font = egui::FontId::monospace(15.);
        let cell =
            ui.fonts_mut(|f| Vec2::new(f.glyph_width(&font, 'M'), f.row_height(&font).ceil() + 1.));
        let size = Size {
            cols: ((rect.width() / cell.x) as usize).clamp(2, 1000),
            rows: ((rect.height() / cell.y) as usize).clamp(1, 500),
        };
        let mut grid = self.grid.lock();
        if grid.columns() != size.cols || grid.screen_lines() != size.rows {
            grid.resize(size);
            if let Some(find) = find.as_deref_mut() {
                find.resized();
            }
            let _ = self.input.send(Input::Resize(size));
        }
        if let Some(find) = find
            && find.pending()
        {
            find.step(&mut grid);
            // The find bar is painted before the grid and needs the final result too.
            ui.ctx().request_repaint();
            parking_lot::MutexGuard::bump(&mut grid);
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll != 0. {
                let lines = wheel_lines(wheel_remainder, scroll, cell.y);
                if lines != 0 {
                    grid.scroll_display(Scroll::Delta(lines));
                }
            }
        }
        let anchor = |p: Pos2| {
            let x = (p.x - rect.left()) / cell.x;
            let col = Column(x.clamp(0., size.cols as f32 - 1.) as usize);
            let row = ((p.y - rect.top()) / cell.y).clamp(0., size.rows as f32 - 1.) as i32;
            let point = Point::new(Line(row - grid.grid().display_offset() as i32), col);
            let side = if x - (col.0 as f32) < 0.5 {
                Side::Left
            } else {
                Side::Right
            };
            (point, side)
        };
        let origin = ui.input(|i| i.pointer.press_origin()).map(anchor);
        let pointer = response.interact_pointer_pos().map(anchor);
        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some((point, side)) = origin
        {
            grid.selection = Some(Selection::new(SelectionType::Simple, point, side));
        }
        let released = response.drag_stopped_by(egui::PointerButton::Primary);
        if (response.dragged_by(egui::PointerButton::Primary) || released)
            && let Some((point, side)) = pointer
            && let Some(sel) = &mut grid.selection
        {
            sel.update(point, side);
        }
        if response.clicked() {
            grid.selection = None;
        }
        let copied = released.then(|| grid.selection_to_string()).flatten();
        let content = grid.renderable_content();
        let bg = color(Color::Named(NamedColor::Background));
        painter.rect_filled(rect, 0., bg);
        // Batch background spans and glyphs under a single font-atlas lock. Most
        // cells in an interactive shell only contribute the default background.
        let mut backgrounds = egui::Mesh::default();
        let glyphs = ui.fonts_mut(|fonts| {
            let mut glyphs = Vec::new();
            let mut ascii: [Option<Arc<egui::Galley>>; 128] = [const { None }; 128];
            for row in 0..size.rows {
                let line = Line(row as i32 - content.display_offset as i32);
                let y = rect.top() + row as f32 * cell.y;
                let mut span_start = 0;
                let mut span_color = bg;
                let mut finish_span = |start: usize, end: usize, fill| {
                    if fill != bg {
                        let left = rect.left() + start as f32 * cell.x;
                        let right = rect.left() + end as f32 * cell.x;
                        backgrounds.add_colored_rect(
                            Rect::from_min_max(egui::pos2(left, y), egui::pos2(right, y + cell.y)),
                            fill,
                        );
                    }
                };
                for (col, c) in grid.grid()[line][..].iter().enumerate() {
                    let inverse = c.flags.contains(Flags::INVERSE);
                    let mut back = color(if inverse { c.fg } else { c.bg });
                    if content
                        .selection
                        .is_some_and(|s| s.contains(Point::new(line, Column(col))))
                    {
                        back = Color32::from_rgb(49, 86, 114);
                    }
                    if back != span_color {
                        finish_span(span_start, col, span_color);
                        span_start = col;
                        span_color = back;
                    }
                    if c.c == ' ' || c.flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let mut layout = || {
                        let mut text = c.c.to_string();
                        if let Some(extra) = c.zerowidth() {
                            text.extend(extra);
                        }
                        fonts.layout_no_wrap(text, font.clone(), Color32::PLACEHOLDER)
                    };
                    let galley = if c.c.is_ascii() && c.zerowidth().is_none() {
                        ascii[c.c as usize].get_or_insert_with(layout).clone()
                    } else {
                        layout()
                    };
                    let pos = egui::pos2(rect.left() + col as f32 * cell.x, y);
                    glyphs.push(egui::Shape::galley(
                        pos,
                        galley,
                        color(if inverse { c.bg } else { c.fg }),
                    ));
                }
                finish_span(span_start, size.cols, span_color);
            }
            glyphs
        });
        if !backgrounds.is_empty() {
            painter.add(egui::Shape::mesh(backgrounds));
        }
        painter.extend(glyphs);
        if content.cursor.shape != CursorShape::Hidden {
            let pt = content.cursor.point;
            let pos = rect.min
                + Vec2::new(
                    pt.column.0 as f32 * cell.x,
                    (pt.line.0 + content.display_offset as i32) as f32 * cell.y,
                );
            painter.line_segment(
                [pos + Vec2::new(0., cell.y - 1.), pos + cell],
                egui::Stroke::new(2_f32, Color32::LIGHT_GREEN),
            );
        }
        drop(grid);
        if let Some(text) = copied.filter(|s| !s.is_empty())
            && let Err(e) = crate::rdp::clipboard::set_text(text)
        {
            session.error(e.to_string());
        }
        rect
    }
    pub fn clear_selection(&self) {
        self.grid.lock().selection = None;
    }
}
fn color(c: Color) -> Color32 {
    let id = match c {
        Color::Spec(rgb) => return Color32::from_rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(i) => i as usize,
        Color::Named(n) => n as usize,
    };
    const BASE: [u32; 16] = [
        0x161c23, 0xe87575, 0x91c797, 0xe5c985, 0x81a9df, 0xc99cd6, 0x80c5be, 0xd5dae0, 0x737e8d,
        0xff9494, 0xaee5ac, 0xffe39e, 0xa1c4ff, 0xe9b4fa, 0x9ce2d9, 0xffffff,
    ];
    let rgb = match id {
        0..16 => BASE[id],
        16..232 => {
            let n = id - 16;
            let v = |k| if k == 0 { 0 } else { 55 + 40 * k };
            (v(n / 36) << 16 | v(n / 6 % 6) << 8 | v(n % 6)) as u32
        }
        232..=255 => 0x010101 * (8 + (id as u32 - 232) * 10),
        257 => 0x10151b,
        _ => 0xd5dae0,
    };
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchpad_deltas_accumulate_across_frames_in_both_directions() {
        let mut remainder = 0.;
        for delta in [0.5, -0.5] {
            let lines: i32 = (0..40)
                .map(|_| wheel_lines(&mut remainder, delta, 20.))
                .sum();
            assert_eq!(lines, delta.signum() as i32);
            assert_eq!(remainder, 0.);
        }
        assert_eq!(wheel_lines(&mut remainder, 14., 20.), 1);
        assert_eq!(wheel_lines(&mut remainder, 26., 20.), 1);
    }

    #[test]
    fn shift_navigation_scrolls_only_the_primary_screen() {
        let (input, _rx) = mpsc::unbounded_channel();
        let mut grid = Term::new(
            Config::default(),
            &Size { cols: 20, rows: 4 },
            Listener(input.clone()),
        );
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut grid, &b"line\r\n".repeat(20));
        let history = grid.history_size();
        let term = Terminal {
            grid: Mutex::new(grid),
            input,
            connection: Default::default(),
        };
        for (key, offset) in [
            (NamedKey::PageUp, 4),
            (NamedKey::Home, history),
            (NamedKey::PageDown, history - 4),
            (NamedKey::End, 0),
        ] {
            assert!(term.scroll_key(&Key::Named(key), ModifiersState::SHIFT));
            assert_eq!(term.grid.lock().grid().display_offset(), offset);
        }
        let page = Key::Named(NamedKey::PageUp);
        assert!(!term.scroll_key(&page, ModifiersState::empty()));
        assert!(!term.scroll_key(&page, ModifiersState::SHIFT | ModifiersState::CONTROL));
        parser.advance(&mut *term.grid.lock(), b"\x1b[?1049h");
        assert!(!term.scroll_key(&page, ModifiersState::SHIFT));
    }

    #[test]
    fn confirmed_multiline_input_respects_remote_paste_mode() {
        let (input, mut rx) = mpsc::unbounded_channel();
        let grid = Term::new(
            Config::default(),
            &Size { cols: 80, rows: 24 },
            Listener(input.clone()),
        );
        let term = Terminal {
            grid: Mutex::new(grid),
            input,
            connection: Default::default(),
        };
        term.paste("one\n  two\n");
        assert!(matches!(rx.try_recv(), Ok(Input::Data(bytes)) if bytes == b"one\r  two\r"));
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut *term.grid.lock(), b"\x1b[?2004h");
        term.paste("one\n  two\n");
        assert!(
            matches!(rx.try_recv(), Ok(Input::Data(bytes)) if bytes == b"\x1b[200~one\n  two\n\x1b[201~")
        );
    }

    #[test]
    fn classifies_clipboard_line_endings_without_losing_script_whitespace() {
        for input in ["echo ok", "echo ok\n", "echo ok\r\n", "echo ok\r"] {
            assert_eq!(
                ClipboardText::classify(input.into()),
                ClipboardText::Single("echo ok".into())
            );
        }
        for input in ["one\r\n  two\r\n\r\n", "one\r  two\n\n"] {
            assert_eq!(
                ClipboardText::classify(input.into()),
                ClipboardText::Multi("one\n  two\n\n".into())
            );
        }
        assert_eq!(
            ClipboardText::classify("a\n\n".into()),
            ClipboardText::Multi("a\n\n".into())
        );
    }
}
