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
pub struct Terminal {
    grid: Mutex<Term<Listener>>,
    input: mpsc::UnboundedSender<Input>,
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
                let _ = tx.send(Ok(connection.clone()));
                worker.run(&connection, rx, &session).await
            };
            let result = tokio::select! {
                _=session.stop.cancelled()=>Ok(()),
                result=connect=>result,
            };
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
    fn paste(&self, text: &str) {
        if self.grid.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            self.text(&format!(
                "\x1b[200~{}\x1b[201~",
                text.replace(['\x1b', '\x03'], "")
            ));
        } else {
            self.text(&text.replace("\r\n", "\n").replace('\n', "\r"));
        }
    }
    pub fn key(&self, event: &KeyEvent, mods: ModifiersState) -> Result<()> {
        if !event.state.is_pressed() {
            return Ok(());
        }
        let shortcut = mods.control_key() && mods.shift_key() || mods.super_key();
        if let Key::Character(s) = &event.logical_key {
            if shortcut && s.eq_ignore_ascii_case("c") {
                if let Some(text) = self.grid.lock().selection_to_string() {
                    crate::rdp::clipboard::set_text(text)?;
                }
                return Ok(());
            }
            if shortcut && s.eq_ignore_ascii_case("v") {
                self.paste(&arboard::Clipboard::new()?.get_text()?);
                return Ok(());
            }
            if mods.control_key() && s.len() == 1 {
                let c = s.as_bytes()[0].to_ascii_uppercase();
                if (b'@'..=b'_').contains(&c) || c == b' ' {
                    let _ = self.input.send(Input::Data(vec![c & 31]));
                    return Ok(());
                }
            }
        }
        use NamedKey::*;
        let app_cursor = self.grid.lock().mode().contains(TermMode::APP_CURSOR);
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
            self.grid.lock().scroll_display(Scroll::Bottom);
            if mods.alt_key() && !mods.control_key() {
                self.text("\x1b");
            }
            self.text(text);
        }
        Ok(())
    }
    pub fn show(&self, ui: &mut egui::Ui) -> Rect {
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
            let _ = self.input.send(Input::Resize(size));
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() >= 1. {
                grid.scroll_display(Scroll::Delta((scroll / cell.y).round() as i32));
            }
        }
        let point = |p: Pos2| {
            Point::new(
                Line(
                    ((p.y - rect.top()) / cell.y).clamp(0., size.rows as f32 - 1.) as i32
                        - grid.grid().display_offset() as i32,
                ),
                Column(((p.x - rect.left()) / cell.x).clamp(0., size.cols as f32 - 1.) as usize),
            )
        };
        let origin = ui.input(|i| i.pointer.press_origin()).map(point);
        let pointer = response.interact_pointer_pos().map(point);
        if response.drag_started()
            && let Some(pt) = origin
        {
            grid.selection = Some(Selection::new(SelectionType::Simple, pt, Side::Left));
        }
        if response.dragged()
            && let Some(pt) = pointer
            && let Some(sel) = &mut grid.selection
        {
            sel.update(pt, Side::Right);
        }
        if response.clicked() {
            grid.selection = None;
        }
        let content = grid.renderable_content();
        let bg = color(Color::Named(NamedColor::Background));
        painter.rect_filled(rect, 0., bg);
        for indexed in content.display_iter {
            let pos = rect.min
                + Vec2::new(
                    indexed.point.column.0 as f32 * cell.x,
                    (indexed.point.line.0 + content.display_offset as i32) as f32 * cell.y,
                );
            let mut fg = color(indexed.fg);
            let mut back = color(indexed.bg);
            if indexed.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut back);
            }
            if content.selection.is_some_and(|s| s.contains(indexed.point)) {
                back = Color32::from_rgb(49, 86, 114);
            }
            if back != bg {
                painter.rect_filled(Rect::from_min_size(pos, cell), 0., back);
            }
            if indexed.c != ' '
                && !indexed
                    .flags
                    .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
            {
                let mut glyph = indexed.c.to_string();
                if let Some(extra) = indexed.zerowidth() {
                    glyph.extend(extra);
                }
                painter.text(pos, egui::Align2::LEFT_TOP, glyph, font.clone(), fg);
            }
        }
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
        rect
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
