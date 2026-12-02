use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use parking_lot::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub enum Event {
    Edit(crate::terminal::Edit),
    Status(String),
    Connected(String),
    Error(String),
    End(String),
    Failed {
        message: String,
        details: String,
    },
    Trust {
        description: String,
        answer: oneshot::Sender<bool>,
    },
    Transfer(Progress),
}

#[derive(Clone)]
pub struct Session {
    tx: Sender<Event>,
    pub ui: egui::Context,
    pub stop: CancellationToken,
    pub foreground: Arc<parking_lot::RwLock<bool>>,
}

impl Session {
    pub fn new(ui: &egui::Context) -> (Self, Receiver<Event>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (
            Self {
                tx,
                ui: ui.clone(),
                stop: CancellationToken::new(),
                foreground: Arc::new(parking_lot::RwLock::new(true)),
            },
            rx,
        )
    }
    pub fn set_foreground(&self, visible: bool) {
        *self.foreground.write() = visible;
    }
    pub fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            self.ui.request_repaint();
        }
    }
    pub fn error(&self, text: impl Into<String>) {
        self.send(Event::Error(text.into()));
    }
    pub async fn trust(&self, description: String) -> bool {
        let (answer, rx) = oneshot::channel();
        self.send(Event::Trust {
            description,
            answer,
        });
        tokio::select! { _ = self.stop.cancelled() => false, reply = rx => reply.unwrap_or(false) }
    }
}

#[derive(Clone)]
pub struct Progress {
    pub label: String,
    pub total: u64,
    bytes: Arc<AtomicU64>,
    state: Arc<Mutex<String>>,
    pub cancel: CancellationToken,
    ui: egui::Context,
}

impl Progress {
    pub fn new(session: &Session, label: String, total: u64) -> Self {
        let task = Self {
            label,
            total,
            bytes: Arc::default(),
            state: Arc::new(Mutex::new(String::new())),
            cancel: session.stop.child_token(),
            ui: session.ui.clone(),
        };
        session.send(Event::Transfer(task.clone()));
        task
    }
    pub fn update(&self, done: u64) {
        self.bytes.store(done, Ordering::Relaxed);
        self.ui
            .request_repaint_after(std::time::Duration::from_millis(50));
    }
    pub fn finish(&self, message: impl Into<String>) {
        let mut state = self.state.lock();
        if state.is_empty() {
            *state = message.into();
        }
        self.ui.request_repaint();
    }
    pub fn is_finished(&self) -> bool {
        !self.state.lock().is_empty()
    }
    pub fn snapshot(&self) -> (u64, String) {
        (
            self.bytes.load(Ordering::Relaxed),
            self.state.lock().clone(),
        )
    }
}
