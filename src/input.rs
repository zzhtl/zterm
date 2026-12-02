use crate::{
    rdp::{Desktop, Input},
    session::Session,
    terminal::Terminal,
};
use eframe::egui::{Pos2, Rect};
use parking_lot::Mutex;
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, Ime, MouseButton, MouseScrollDelta, StartCause, WindowEvent},
    event_loop::ActiveEventLoop,
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
    window::WindowId,
};

pub enum Target {
    Desktop(Arc<Desktop>, [usize; 2]),
    Terminal(Arc<Terminal>),
}
#[derive(Default)]
pub struct Router {
    target: Option<Target>,
    rect: RectPixels,
    files: Option<(
        crossbeam_channel::Sender<crate::files::Shortcut>,
        RectPixels,
    )>,
    files_active: bool,
    editor_active: bool,
    cursor: [f64; 2],
    active: bool,
    keys: BTreeSet<u16>,
    buttons: HashSet<u16>,
    modifiers: ModifiersState,
    wheel: [f64; 2],
    pub session: Option<Session>,
}
#[derive(Default)]
struct RectPixels {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}
impl RectPixels {
    fn new(rect: Rect, scale: f32) -> Self {
        let point = rect.min * scale;
        let size = rect.size() * scale;
        Self {
            left: point.x.into(),
            top: point.y.into(),
            width: size.x.into(),
            height: size.y.into(),
        }
    }
    fn contains(&self, [x, y]: [f64; 2]) -> bool {
        x >= self.left && y >= self.top && x < self.left + self.width && y < self.top + self.height
    }
}
impl Router {
    pub fn file_view(
        &mut self,
        view: Option<(crossbeam_channel::Sender<crate::files::Shortcut>, Rect)>,
        scale: f32,
    ) {
        self.files = view.map(|(tx, rect)| (tx, RectPixels::new(rect, scale)));
        if self.files.is_none() {
            self.files_active = false;
        }
    }
    pub fn view(&mut self, target: Target, rect: Rect, scale: f32) {
        self.rect = RectPixels::new(rect, scale);
        if self.target.is_none() && !self.files_active {
            self.active = true;
        }
        self.target = Some(target);
    }
    pub fn keyboard_focus(&mut self, editor: bool, return_to_terminal: bool) {
        if editor && !self.editor_active {
            self.release();
        }
        self.editor_active = editor;
        if return_to_terminal {
            self.active = self.target.is_some();
            self.files_active = false;
        }
    }
    pub fn clear(&mut self) {
        self.release();
        self.active = false;
        self.target = None;
        self.editor_active = false;
        self.files = None;
        self.files_active = false;
    }
    fn inside(&self) -> bool {
        self.rect.contains(self.cursor)
    }
    fn position(&self, size: [usize; 2]) -> [u16; 2] {
        let scale = |v: f64, lo: f64, len: f64, n: usize| {
            (((v - lo) * n as f64 / len.max(1.))
                .floor()
                .clamp(0., n.saturating_sub(1) as f64)) as u16
        };
        [
            scale(self.cursor[0], self.rect.left, self.rect.width, size[0]),
            scale(self.cursor[1], self.rect.top, self.rect.height, size[1]),
        ]
    }
    fn release(&mut self) {
        if let Some(Target::Desktop(d, size)) = &self.target {
            let [x, y] = self.position(*size);
            for k in &self.keys {
                d.input(Input::Key(*k, false, false));
            }
            for b in &self.buttons {
                d.input(Input::Mouse(*b, x, y));
            }
        }
        self.keys.clear();
        self.buttons.clear();
        self.modifiers = ModifiersState::empty();
    }
    fn event(&mut self, e: &WindowEvent) -> bool {
        match e {
            WindowEvent::Focused(false) => {
                self.release();
                self.active = false;
            }
            WindowEvent::Focused(true) => {
                self.active = self.target.is_some() && !self.files_active;
                if let Some(Target::Desktop(d, _)) = &self.target {
                    d.refresh_clipboard();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = [position.x, position.y];
                if let Some(Target::Desktop(d, size)) = &self.target
                    && (self.inside() || !self.buttons.is_empty())
                {
                    let [x, y] = self.position(*size);
                    d.input(Input::Mouse(0x800, x, y));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let down = state.is_pressed();
                if down {
                    self.files_active = self
                        .files
                        .as_ref()
                        .is_some_and(|(_, r)| r.contains(self.cursor));
                    self.active = self.target.is_some() && !self.files_active && self.inside();
                    if !self.active {
                        self.release();
                        return false;
                    }
                }
                if let Some(Target::Desktop(d, size)) = &self.target {
                    let flag = match button {
                        MouseButton::Left => 0x1000,
                        MouseButton::Right => 0x2000,
                        MouseButton::Middle => 0x4000,
                        _ => return false,
                    };
                    if down {
                        self.buttons.insert(flag);
                    } else if !self.buttons.remove(&flag) {
                        return false;
                    }
                    let [x, y] = self.position(*size);
                    d.input(Input::Mouse(flag | if down { 0x8000 } else { 0 }, x, y));
                }
            }
            WindowEvent::MouseWheel { delta, .. } if self.inside() => {
                if let Some(Target::Desktop(d, size)) = &self.target {
                    let [x, y] = self.position(*size);
                    let (horizontal, vertical) = match delta {
                        MouseScrollDelta::LineDelta(h, v) => {
                            (f64::from(*h) * 120., f64::from(*v) * 120.)
                        }
                        MouseScrollDelta::PixelDelta(p) => (p.x * 3., p.y * 3.),
                    };
                    for (i, amount) in [vertical, horizontal].into_iter().enumerate() {
                        self.wheel[i] += amount;
                        let mut steps = self.wheel[i].trunc().clamp(-12000., 12000.) as i32;
                        self.wheel[i] -= self.wheel[i].trunc();
                        while steps != 0 {
                            let n = steps.clamp(-255, 255);
                            steps -= n;
                            let flags = if i == 0 { 0x200 } else { 0x400 };
                            d.input(Input::Mouse(flags | ((n as u16) & 0x1ff), x, y));
                        }
                    }
                    return true;
                }
            }
            WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) if self.editor_active => {
                return false;
            }
            WindowEvent::KeyboardInput { event, .. } if self.files_active => {
                if let Some((tx, _)) = &self.files
                    && (self.modifiers.control_key() || self.modifiers.super_key())
                    && let PhysicalKey::Code(code @ (KeyCode::KeyC | KeyCode::KeyV)) =
                        event.physical_key
                {
                    if event.state.is_pressed() && !event.repeat {
                        let key = if code == KeyCode::KeyV {
                            crate::files::Shortcut::Paste
                        } else {
                            crate::files::Shortcut::Copy
                        };
                        let _ = tx.send(key);
                        if let Some(s) = &self.session {
                            s.ui.request_repaint();
                        }
                    }
                    return true;
                }
            }
            WindowEvent::KeyboardInput { event, .. } if self.active => match &self.target {
                Some(Target::Desktop(d, _)) => {
                    if let PhysicalKey::Code(code) = event.physical_key
                        && let Some(scan) = scancode(code)
                    {
                        let down = event.state.is_pressed();
                        if down
                            && !event.repeat
                            && code == KeyCode::KeyV
                            && (self.modifiers.control_key() || self.modifiers.super_key())
                        {
                            d.input(Input::PasteBarrier);
                        }
                        if down {
                            self.keys.insert(scan);
                        } else {
                            self.keys.remove(&scan);
                        }
                        d.input(Input::Key(scan, down, event.repeat));
                    } else if event.state.is_pressed()
                        && let Some(text) = &event.text
                    {
                        d.input(Input::Text(text.to_string()));
                    }
                    return true;
                }
                Some(Target::Terminal(t)) => {
                    match t.key(event, self.modifiers) {
                        Ok(Some(edit)) => {
                            self.editor_active = true;
                            if let Some(s) = &self.session {
                                s.send(crate::session::Event::Edit(edit));
                            }
                        }
                        Err(e) => {
                            if let Some(s) = &self.session {
                                s.error(e.to_string());
                            }
                        }
                        Ok(None) => (),
                    }
                    return true;
                }
                None => (),
            },
            WindowEvent::Ime(Ime::Commit(text)) if self.active => {
                match &self.target {
                    Some(Target::Desktop(d, _)) => d.input(Input::Text(text.clone())),
                    Some(Target::Terminal(t)) => t.text(text),
                    None => return false,
                }
                return true;
            }
            _ => (),
        }
        false
    }
}

// Standard PC set-1 scancodes. The ninth bit is FreeRDP's extended-key flag.
// Winit's physical key names are portable; native Linux and macOS scancodes are not.
fn scancode(code: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match code {
        Escape => 1,
        Digit1 => 2,
        Digit2 => 3,
        Digit3 => 4,
        Digit4 => 5,
        Digit5 => 6,
        Digit6 => 7,
        Digit7 => 8,
        Digit8 => 9,
        Digit9 => 10,
        Digit0 => 11,
        Minus => 12,
        Equal => 13,
        Backspace => 14,
        Tab => 15,
        KeyQ => 16,
        KeyW => 17,
        KeyE => 18,
        KeyR => 19,
        KeyT => 20,
        KeyY => 21,
        KeyU => 22,
        KeyI => 23,
        KeyO => 24,
        KeyP => 25,
        BracketLeft => 26,
        BracketRight => 27,
        Enter => 28,
        ControlLeft => 29,
        KeyA => 30,
        KeyS => 31,
        KeyD => 32,
        KeyF => 33,
        KeyG => 34,
        KeyH => 35,
        KeyJ => 36,
        KeyK => 37,
        KeyL => 38,
        Semicolon => 39,
        Quote => 40,
        Backquote => 41,
        ShiftLeft => 42,
        Backslash => 43,
        KeyZ => 44,
        KeyX => 45,
        KeyC => 46,
        KeyV => 47,
        KeyB => 48,
        KeyN => 49,
        KeyM => 50,
        Comma => 51,
        Period => 52,
        Slash => 53,
        ShiftRight => 54,
        NumpadMultiply => 55,
        AltLeft => 56,
        Space => 57,
        CapsLock => 58,
        F1 => 59,
        F2 => 60,
        F3 => 61,
        F4 => 62,
        F5 => 63,
        F6 => 64,
        F7 => 65,
        F8 => 66,
        F9 => 67,
        F10 => 68,
        NumLock => 69,
        ScrollLock => 70,
        Numpad7 => 71,
        Numpad8 => 72,
        Numpad9 => 73,
        NumpadSubtract => 74,
        Numpad4 => 75,
        Numpad5 => 76,
        Numpad6 => 77,
        NumpadAdd => 78,
        Numpad1 => 79,
        Numpad2 => 80,
        Numpad3 => 81,
        Numpad0 => 82,
        NumpadDecimal => 83,
        IntlBackslash => 86,
        F11 => 87,
        F12 => 88,
        NumpadEnter => 0x11c,
        ControlRight => 0x11d,
        NumpadDivide => 0x135,
        PrintScreen => 0x137,
        AltRight => 0x138,
        Home => 0x147,
        ArrowUp => 0x148,
        PageUp => 0x149,
        ArrowLeft => 0x14b,
        ArrowRight => 0x14d,
        End => 0x14f,
        ArrowDown => 0x150,
        PageDown => 0x151,
        Insert => 0x152,
        Delete => 0x153,
        SuperLeft => 0x15b,
        SuperRight => 0x15c,
        ContextMenu => 0x15d,
        _ => return None,
    })
}

pub struct NativeApp<A> {
    pub app: A,
    pub router: Arc<Mutex<Router>>,
}
impl<A: ApplicationHandler<eframe::UserEvent>> ApplicationHandler<eframe::UserEvent>
    for NativeApp<A>
{
    fn resumed(&mut self, e: &ActiveEventLoop) {
        self.app.resumed(e);
    }
    fn window_event(&mut self, e: &ActiveEventLoop, w: WindowId, v: WindowEvent) {
        let consumed = self.router.lock().event(&v);
        if !consumed {
            self.app.window_event(e, w, v);
        }
    }
    fn user_event(&mut self, e: &ActiveEventLoop, v: eframe::UserEvent) {
        self.app.user_event(e, v);
    }
    fn new_events(&mut self, e: &ActiveEventLoop, v: StartCause) {
        self.app.new_events(e, v);
    }
    fn device_event(&mut self, e: &ActiveEventLoop, d: DeviceId, v: DeviceEvent) {
        self.app.device_event(e, d, v);
    }
    fn about_to_wait(&mut self, e: &ActiveEventLoop) {
        self.app.about_to_wait(e);
    }
    fn suspended(&mut self, e: &ActiveEventLoop) {
        self.app.suspended(e);
    }
    fn exiting(&mut self, e: &ActiveEventLoop) {
        self.app.exiting(e);
    }
    fn memory_warning(&mut self, e: &ActiveEventLoop) {
        self.app.memory_warning(e);
    }
}

pub fn ime(ui: &mut eframe::egui::Ui, rect: Rect) {
    ui.output_mut(|o| {
        o.ime = Some(eframe::egui::output::IMEOutput {
            rect,
            cursor_rect: Rect::from_min_size(
                Pos2::new(rect.left(), rect.bottom() - 18.),
                eframe::egui::vec2(2., 16.),
            ),
        })
    });
}
