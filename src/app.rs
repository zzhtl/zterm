mod hosts;
mod terminal_view;
use crate::{
    files::{Access, FilePanel},
    input::{self, Router, Target},
    rdp::{self, DesktopSession, Input, surface::DesktopTexture},
    session::{Event, Progress, Session},
    ssh,
    terminal::Terminal,
};
use anyhow::{Context, Result, ensure};
use crossbeam_channel::Receiver;
use eframe::egui::{self, Color32};
use hosts::{History, Host};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use terminal_view::TerminalView;
use tokio::{runtime::Runtime, sync::oneshot};
use tokio_util::task::TaskTracker;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Hash, PartialEq, Serialize, Deserialize)]
enum Mode {
    Desktop,
    Terminal,
}
#[derive(Clone, Copy, Default, PartialEq, Debug, Serialize, Deserialize)]
enum Resolution {
    #[default]
    Auto,
    Hd,
    FullHd,
    Qhd,
    Uhd,
}
impl Resolution {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto · 自动适配",
            Self::Hd => "1280 × 720",
            Self::FullHd => "1920 × 1080",
            Self::Qhd => "2560 × 1440",
            Self::Uhd => "3840 × 2160",
        }
    }
    fn pixels(self, auto: egui::Vec2) -> [u16; 2] {
        match self {
            Self::Auto => [
                (auto.x.round().clamp(200., 8192.) as u16) & !1,
                auto.y.round().clamp(200., 8192.) as u16,
            ],
            Self::Hd => [1280, 720],
            Self::FullHd => [1920, 1080],
            Self::Qhd => [2560, 1440],
            Self::Uhd => [3840, 2160],
        }
    }
    fn combo(&mut self, ui: &mut egui::Ui) {
        egui::ComboBox::from_id_salt("resolution")
            .selected_text(self.label())
            .show_ui(ui, |ui| {
                for r in [Self::Auto, Self::Hd, Self::FullHd, Self::Qhd, Self::Uhd] {
                    ui.selectable_value(self, r, r.label());
                }
            });
    }
}
#[derive(Clone)]
struct SshForm {
    host: String,
    port: String,
    user: String,
    key: String,
    secret: Zeroizing<String>,
}
impl Default for SshForm {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: "22".into(),
            user: String::new(),
            key: String::new(),
            secret: Default::default(),
        }
    }
}
impl SshForm {
    fn login(&self, default_host: &str, default_user: &str) -> Result<ssh::Login> {
        let host = if self.host.trim().is_empty() {
            default_host
        } else {
            self.host.trim()
        };
        let user = if self.user.trim().is_empty() {
            default_user
        } else {
            self.user.trim()
        };
        ensure!(
            !host.is_empty() && !user.is_empty(),
            "请填写 SSH 地址和用户名"
        );
        Ok(ssh::Login {
            host: host.into(),
            port: port(&self.port)?,
            user: user.into(),
            key: (!self.key.trim().is_empty()).then(|| PathBuf::from(self.key.trim())),
            secret: self.secret.clone(),
        })
    }
    fn credentials(&mut self, ui: &mut egui::Ui, user_hint: &str) {
        row(ui, "用户名", &mut self.user, user_hint);
        let label = if self.key.trim().is_empty() {
            "密码"
        } else {
            "私钥口令"
        };
        secret(ui, label, &mut self.secret);
    }
    fn options(&mut self, ui: &mut egui::Ui) {
        row(ui, "SSH 端口", &mut self.port, "22");
        ui.label("SSH 私钥");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.key)
                    .hint_text("私钥路径，可留空")
                    .desired_width(230.),
            );
            if ui.button("浏览…").clicked()
                && let Some(path) = rfd::FileDialog::new().pick_file()
            {
                self.key = path.display().to_string();
            }
        });
        ui.end_row();
    }
    fn show(&mut self, ui: &mut egui::Ui, host_hint: &str, user_hint: &str, has_host: bool) {
        egui::Grid::new("ssh-login")
            .num_columns(2)
            .spacing([20., 8.])
            .show(ui, |ui| {
                if has_host {
                    row(ui, "SSH 主机", &mut self.host, host_hint);
                }
                self.credentials(ui, user_hint);
                self.options(ui);
            });
    }
}
fn row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) -> bool {
    ui.label(label);
    let changed = ui
        .add(
            egui::TextEdit::singleline(value)
                .hint_text(hint)
                .desired_width(290.),
        )
        .changed();
    ui.end_row();
    changed
}
fn secret(ui: &mut egui::Ui, label: &str, value: &mut Zeroizing<String>) {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(&mut **value)
            .password(true)
            .desired_width(290.),
    );
    ui.end_row();
}
fn port(s: &str) -> Result<u16> {
    let n = s.trim().parse::<u16>().context("端口须为 1–65535")?;
    ensure!(n > 0, "端口须为 1–65535");
    Ok(n)
}

struct Form {
    mode: Mode,
    host: String,
    rdp_port: String,
    user: String,
    password: Zeroizing<String>,
    domain: String,
    ssh: SshForm,
    jump: SshForm,
    tunnel: bool,
    custom_ssh: bool,
    share: Option<PathBuf>,
    res: Resolution,
}
impl Default for Form {
    fn default() -> Self {
        Self {
            mode: Mode::Desktop,
            host: String::new(),
            rdp_port: "3389".into(),
            user: String::new(),
            password: Default::default(),
            domain: String::new(),
            ssh: Default::default(),
            jump: Default::default(),
            tunnel: false,
            custom_ssh: false,
            share: None,
            res: Default::default(),
        }
    }
}
impl Form {
    fn desktop_ssh(&self) -> Result<ssh::Login> {
        if self.custom_ssh {
            return self.ssh.login(self.host.trim(), self.user.trim());
        }
        Ok(ssh::Login {
            host: self.host.trim().into(),
            port: 22,
            user: self.user.trim().into(),
            secret: self.password.clone(),
            key: None,
        })
    }
    fn share_picker(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            if ui.button("选择本地共享目录…").clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                self.share = Some(path);
                changed = true;
            }
            if let Some(p) = &self.share {
                ui.label(p.display().to_string());
                if ui.small_button("移除").clicked() {
                    self.share = None;
                    changed = true;
                }
            }
        });
        changed
    }
    fn show(&mut self, ui: &mut egui::Ui) -> bool {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.mode, Mode::Desktop, "远程桌面");
            ui.selectable_value(&mut self.mode, Mode::Terminal, "SSH 终端");
        });
        ui.add_space(14.);
        ui.push_id(self.mode, |ui| {
            egui::Grid::new("connection")
                .num_columns(2)
                .spacing([20., 8.])
                .show(ui, |ui| {
                    if row(ui, "服务器 IP", &mut self.host, "IP 地址或主机名") {
                        self.share = None;
                    }
                    match self.mode {
                        Mode::Desktop => {
                            row(ui, "用户名", &mut self.user, "远端账户");
                            secret(ui, "密码", &mut self.password);
                        }
                        Mode::Terminal => self.ssh.credentials(ui, "远端账户"),
                    }
                });
            ui.add_space(12.);
            ui.collapsing("高级选项", |ui| self.advanced_options(ui));
        });
        ui.add_space(18.);
        ui.add_sized(
            [140., 35.],
            egui::Button::new(if self.mode == Mode::Desktop {
                "连接桌面"
            } else {
                "连接终端"
            }),
        )
        .clicked()
    }
    fn advanced_options(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("connection-options")
            .num_columns(2)
            .spacing([20., 8.])
            .show(ui, |ui| match self.mode {
                Mode::Desktop => {
                    row(ui, "RDP 端口", &mut self.rdp_port, "3389");
                    row(ui, "域", &mut self.domain, "可选");
                    ui.label("分辨率");
                    self.res.combo(ui);
                    ui.end_row();
                }
                Mode::Terminal => self.ssh.options(ui),
            });
        if self.mode == Mode::Desktop {
            ui.label("默认直连 RDP，桌面端口不可达时通过同机 SSH 转发。");
        }
        ui.checkbox(&mut self.tunnel, "使用指定 SSH 跳板");
        if self.tunnel {
            ui.push_id("jump", |ui| {
                self.jump.show(ui, &self.host, "跳板账户", true)
            });
        }
        if self.mode == Mode::Desktop {
            ui.checkbox(&mut self.custom_ssh, "单独设置目标 SSH 账户、私钥或端口");
            if self.custom_ssh {
                ui.push_id("sftp", |ui| self.ssh.show(ui, "", &self.user, false));
            }
            ui.add_space(8.);
            self.share_picker(ui);
        }
    }
}
enum Content {
    Desktop {
        link: DesktopSession,
        texture: Box<DesktopTexture>,
        desired: [u16; 2],
        pending: Option<([u16; 2], Instant)>,
    },
    Terminal(Box<TerminalView>),
}
struct Live {
    content: Content,
    session: Session,
    events: Receiver<Event>,
    files: FilePanel,
    show_files: bool,
    failure: Option<String>,
    host: Host,
    connected: bool,
    status: String,
    ended: bool,
    trust: VecDeque<(String, oneshot::Sender<bool>)>,
    tasks: Vec<Progress>,
    show_tasks: bool,
}
impl Drop for Live {
    fn drop(&mut self) {
        self.session.stop.cancel();
    }
}
#[derive(Default)]
struct Page {
    id: u64,
    form: Form,
    live: Option<Live>,
    error: String,
}
impl Page {
    fn foreground(&mut self, visible: bool) {
        if let Some(l) = &mut self.live {
            l.session.set_foreground(visible);
            if !visible {
                l.files.discard_shortcuts();
            }
            if let Content::Desktop { link, texture, .. } = &mut l.content {
                if visible {
                    link.activate_clipboard();
                } else {
                    texture.native(None, 1.0);
                }
            }
        }
    }
    fn poll(&mut self, history: &mut History) {
        let Some(l) = &mut self.live else {
            return;
        };
        while let Ok(event) = l.events.try_recv() {
            match event {
                Event::Connected(status) => {
                    l.status = status;
                    if !l.connected
                        && let Err(e) = history.remember(&l.host)
                    {
                        self.error = format!("保存最近主机失败 · {e:#}");
                    }
                    l.connected = true;
                }
                Event::Status(status) => l.status = status,
                Event::Error(s) => self.error = s,
                Event::End(s) => {
                    l.status = s;
                    l.ended = true;
                    l.trust.clear();
                }
                Event::Failed { message, details } => {
                    l.status = message;
                    l.failure = Some(details);
                    l.ended = true;
                    l.trust.clear();
                }
                Event::Trust {
                    description,
                    answer,
                } => l.trust.push_back((description, answer)),
                Event::Edit(edit) => {
                    if let Content::Terminal(view) = &mut l.content {
                        view.edit(edit);
                    }
                }
                Event::Transfer(task) => {
                    l.tasks.push(task);
                    l.show_tasks = true;
                }
            }
        }
        l.trust.retain(|(_, reply)| !reply.is_closed());
        l.files.poll();
    }
}
enum Choice {
    Page(usize),
    New,
    Recent(usize),
}

pub struct App {
    pages: Vec<Page>,
    active: usize,
    next_id: u64,
    history: History,
    host_query: Option<String>,
    router: Arc<Mutex<Router>>,
    runtime: Runtime,
    file_workers: TaskTracker,
}
impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, router: Arc<Mutex<Router>>) -> Result<Self> {
        fonts(&cc.egui_ctx);
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10., 8.);
        style.visuals = egui::Visuals::dark();
        style.visuals.selection.bg_fill = Color32::from_rgb(42, 93, 96);
        style.visuals.hyperlink_color = Color32::from_rgb(110, 202, 189);
        cc.egui_ctx.set_style(style);
        let (history, error) = match History::load() {
            Ok(h) => (h, String::new()),
            Err(e) => (History::default(), format!("读取最近主机失败 · {e:#}")),
        };
        Ok(Self {
            pages: vec![Page {
                error,
                ..Default::default()
            }],
            active: 0,
            next_id: 1,
            history,
            host_query: None,
            file_workers: TaskTracker::new(),
            router,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(3)
                .build()?,
        })
    }
    fn connect(&mut self, ctx: &egui::Context, frame: &eframe::Frame) -> Result<()> {
        let page = &mut self.pages[self.active];
        let f = &page.form;
        let host = f.host.trim();
        ensure!(!host.is_empty(), "请填写服务器 IP 或主机名");
        let (s, events) = Session::new(ctx);
        let rt = self.runtime.handle();
        let jump = if f.tunnel {
            Some(f.jump.login(
                host,
                if f.mode == Mode::Desktop {
                    &f.user
                } else {
                    &f.ssh.user
                },
            )?)
        } else {
            None
        };
        let (content, files) = match f.mode {
            Mode::Desktop => {
                ensure!(!f.user.trim().is_empty(), "请填写远端用户名");
                let target_ssh = f.desktop_ssh()?;
                let render = frame
                    .wgpu_render_state()
                    .context("需要 wgpu 渲染设备")?
                    .clone();
                let size = f
                    .res
                    .pixels(ctx.content_rect().size() * ctx.pixels_per_point());
                let config = rdp::Config {
                    host: host.into(),
                    port: port(&f.rdp_port)?,
                    user: f.user.trim().into(),
                    domain: f.domain.trim().into(),
                    password: f.password.clone(),
                    share: f.share.clone(),
                    size,
                };
                let (link, connected) =
                    rdp::start(config, jump, target_ssh.clone(), s.clone(), rt)?;
                let files = FilePanel::start(rt, &self.file_workers, s.clone(), async move {
                    let route = connected.await.context("远程桌面未登录")?;
                    Ok(Access::Desktop {
                        route,
                        login: target_ssh,
                    })
                });
                (
                    Content::Desktop {
                        texture: Box::new(DesktopTexture::new(
                            render,
                            frame,
                            link.desktop.clone(),
                            ctx.clone(),
                        )),
                        link,
                        desired: size,
                        pending: None,
                    },
                    files,
                )
            }
            Mode::Terminal => {
                let login = f.ssh.login(host, "")?;
                let (terminal, connected) = Terminal::start(login, jump, s.clone(), rt);
                let files = FilePanel::start(rt, &self.file_workers, s.clone(), async move {
                    connected
                        .await
                        .context("SSH 会话已关闭")?
                        .map_err(anyhow::Error::msg)
                        .map(Access::Terminal)
                });
                (
                    Content::Terminal(Box::new(TerminalView::new(terminal))),
                    files,
                )
            }
        };
        self.router.lock().session = Some(s.clone());
        page.live = Some(Live {
            host: Host::from_form(f),
            connected: false,
            content,
            session: s,
            events,
            files,
            show_files: true,
            failure: None,
            status: "正在连接…".into(),
            ended: false,
            trust: Default::default(),
            tasks: vec![],
            show_tasks: false,
        });
        page.error.clear();
        Ok(())
    }
    fn activate(&mut self, index: usize) {
        if self.active == index {
            return;
        }
        let mut router = self.router.lock();
        router.clear();
        self.pages[self.active].foreground(false);
        self.active = index;
        let next = &mut self.pages[index];
        next.foreground(true);
        router.session = next.live.as_ref().map(|l| l.session.clone());
    }

    fn draft(&mut self) -> usize {
        if let Some(index) = self.pages.iter().position(|p| p.live.is_none()) {
            return index;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pages.push(Page {
            id,
            ..Default::default()
        });
        self.pages.len() - 1
    }
    fn choose(&mut self, choice: Choice) {
        match choice {
            Choice::Page(i) => self.activate(i),
            Choice::New => {
                let i = self.draft();
                self.activate(i);
            }
            Choice::Recent(i) => {
                let host = self.history.entries[i].clone();
                if let Some(i) = self.pages.iter().position(|p| {
                    p.live
                        .as_ref()
                        .is_some_and(|l| !l.ended && l.host.same_endpoint(&host))
                }) {
                    self.activate(i);
                    return;
                }
                let i = self.draft();
                self.activate(i);
                self.pages[i].id = self.next_id;
                self.next_id += 1;
                self.pages[i].form = host.form();
                self.pages[i].error.clear();
            }
        }
    }
    fn disconnect(&mut self) {
        let i = self.active;
        let profile = self.pages[i].live.as_ref().map(|l| l.host.clone());
        let next = self.draft();
        self.activate(next);
        self.pages.remove(i);
        if i < self.active {
            self.active -= 1;
        }
        let draft = &mut self.pages[self.active];
        if draft.form.host.is_empty()
            && let Some(profile) = profile
        {
            draft.form = profile.form();
        }
    }

    fn selector(&mut self, ui: &mut egui::Ui) -> Option<Choice> {
        let mut choice = None;
        let current = &self.pages[self.active];
        let label = current
            .live
            .as_ref()
            .map(|l| l.host.label())
            .unwrap_or_else(|| {
                if current.form.host.is_empty() {
                    "选择主机".into()
                } else {
                    current.form.host.clone()
                }
            });
        let popup = egui::ComboBox::from_id_salt("host-switcher")
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .selected_text(label)
            .width(245.)
            .height(360.)
            .show_ui(ui, |ui| {
                let opening = self.host_query.is_none();
                let query = self.host_query.get_or_insert_default();
                let edit =
                    ui.add(egui::TextEdit::singleline(query).hint_text("搜索主机、账户或协议"));
                if opening {
                    edit.request_focus();
                }
                for (i, page) in self.pages.iter().enumerate() {
                    if let Some(l) = &page.live {
                        let status = if l.ended {
                            "已断开"
                        } else if !l.trust.is_empty() {
                            "等待验证"
                        } else if l.connected {
                            "在线"
                        } else {
                            "连接中"
                        };
                        let label = l.host.label();
                        if !crate::name_matches(&label, query) {
                            continue;
                        }
                        let duplicate = self.pages.iter().enumerate().any(|(other, page)| {
                            other != i
                                && page
                                    .live
                                    .as_ref()
                                    .is_some_and(|l2| l.host.same_endpoint(&l2.host))
                        });
                        let suffix = if duplicate {
                            format!(" #{}", page.id)
                        } else {
                            String::new()
                        };
                        if ui
                            .selectable_label(
                                i == self.active,
                                format!("{label} · {status}{suffix}"),
                            )
                            .clicked()
                        {
                            choice = Some(Choice::Page(i));
                        }
                    }
                }
                let mut first = true;
                for (i, host) in self.history.entries.iter().enumerate() {
                    if self.pages.iter().any(|p| {
                        p.live
                            .as_ref()
                            .is_some_and(|l| !l.ended && l.host.same_endpoint(host))
                    }) {
                        continue;
                    }
                    let label = host.label();
                    if !crate::name_matches(&label, query) {
                        continue;
                    }
                    if first {
                        ui.separator();
                        ui.weak("最近连接");
                        first = false;
                    }
                    if ui.selectable_label(false, label).clicked() {
                        choice = Some(Choice::Recent(i));
                    }
                }
                ui.separator();
                let draft_label = if self
                    .pages
                    .iter()
                    .any(|p| p.live.is_none() && !p.form.host.is_empty())
                {
                    "继续填写连接"
                } else {
                    "新建连接"
                };
                if ui.button(draft_label).clicked() {
                    choice = Some(Choice::New);
                }
                if choice.is_some() {
                    ui.close();
                }
            });
        if popup.inner.is_none() {
            self.host_query = None;
        }
        choice
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        for page in &mut self.pages {
            page.poll(&mut self.history);
        }
        if self.pages[self.active]
            .live
            .as_ref()
            .is_some_and(|l| l.ended)
        {
            self.router.lock().clear();
        }
        let mut choice = None;
        let mut close = false;
        let mut connect = false;
        let mut reconnect = false;
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("zterm");
                ui.separator();
                choice = self.selector(ui);
                let page = &mut self.pages[self.active];
                if let Some(l) = &mut page.live {
                    ui.separator();
                    ui.toggle_value(&mut l.show_files, "文件");
                    if let Content::Terminal(view) = &mut l.content {
                        view.toolbar(ui, l.connected && !l.ended);
                    }
                    if matches!(l.content, Content::Desktop { .. }) {
                        page.form.res.combo(ui);
                    }
                    if !l.tasks.is_empty() {
                        ui.toggle_value(&mut l.show_tasks, format!("传输 ({})", l.tasks.len()));
                    }
                    close = ui
                        .button(if l.ended { "返回连接" } else { "断开" })
                        .clicked();
                }
            });
        });
        if let Some(choice) = choice {
            self.choose(choice);
            ctx.request_repaint();
        }
        let page = &mut self.pages[self.active];
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(l) = &page.live {
                    ui.label(&l.status);
                    if let Content::Desktop { link, .. } = &l.content {
                        let [w, h] = link.frame.lock().size;
                        if w > 0 {
                            ui.label(format!("{w} × {h}"));
                        }
                    }
                }
                if !page.error.is_empty() {
                    ui.colored_label(Color32::from_rgb(245, 170, 133), &page.error);
                    if ui.small_button("关闭提示").clicked() {
                        page.error.clear();
                    }
                }
            });
        });
        if let Some(details) = page.live.as_ref().and_then(|l| l.failure.as_ref()) {
            egui::TopBottomPanel::bottom("failure").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.collapsing("错误详情", |ui| {
                        ui.label(details);
                    });
                    if ui.button("复制错误详情").clicked() {
                        ctx.copy_text(details.clone());
                    }
                });
            });
        }
        if let Some(l) = &mut page.live
            && l.show_tasks
        {
            egui::TopBottomPanel::bottom("transfers")
                .resizable(true)
                .default_height(106.)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("文件传输");
                        if ui.small_button("收起").clicked() {
                            l.show_tasks = false;
                        }
                        if ui.small_button("清除已结束").clicked() {
                            l.tasks
                                .retain(|t| t.snapshot().1.is_empty() && !t.cancel.is_cancelled());
                        }
                    });
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for t in l.tasks.iter().rev() {
                            let (done, state) = t.snapshot();
                            ui.horizontal(|ui| {
                                ui.label(&t.label);
                                ui.add(
                                    egui::ProgressBar::new(if t.total == 0 {
                                        f32::from(!state.is_empty())
                                    } else {
                                        done as f32 / t.total as f32
                                    })
                                    .desired_width(90.),
                                );
                                ui.label(format!("{done} / {} B", t.total));
                                if state.is_empty() && !t.cancel.is_cancelled() {
                                    if ui.small_button("取消").clicked() {
                                        t.cancel.cancel();
                                    }
                                } else {
                                    ui.label(if state.is_empty() {
                                        "已取消"
                                    } else {
                                        &state
                                    });
                                }
                            });
                        }
                    });
                });
        }
        if let Some(l) = &mut page.live {
            if l.show_files {
                let max = (ctx.content_rect().height() * 0.48).max(100.);
                let panel = egui::TopBottomPanel::bottom("files")
                    .resizable(true)
                    .height_range(90.0..=max)
                    .default_height(max.min(235.))
                    .show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.strong(format!("文件传输 · {}", page.form.host));
                            if page.form.mode == Mode::Desktop {
                                let label = page
                                    .form
                                    .share
                                    .as_ref()
                                    .map(|p| format!("共享目录 · {}", p.display()))
                                    .unwrap_or("RDP 共享目录…".into());
                                if ui
                                    .small_button(label)
                                    .on_hover_text("选择本地目录并重新连接桌面")
                                    .clicked()
                                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                                {
                                    page.form.share = Some(p);
                                    reconnect = true;
                                }
                            }
                        });
                        ui.push_id(page.id, |ui| l.files.show(ui, !l.ended));
                        ui.allocate_space(egui::vec2(0., ui.available_height()));
                    });
                if l.trust.is_empty() && !l.ended {
                    self.router.lock().file_view(
                        Some((l.files.keyboard.clone(), panel.response.rect)),
                        ctx.pixels_per_point(),
                    );
                } else {
                    self.router.lock().file_view(None, 1.);
                }
            } else {
                self.router.lock().file_view(None, 1.);
            }
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(l) = &mut page.live else {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(22.);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - 575.).max(0.) * 0.5);
                        ui.vertical(|ui| {
                            ui.heading("新建连接");
                            ui.add_space(12.);
                            connect = ui.push_id(page.id, |ui| page.form.show(ui)).inner;
                        });
                    });
                });
                return;
            };
            if !l.trust.is_empty() || egui::Popup::is_any_open(ctx) {
                self.router.lock().clear();
            }
            if (!l.trust.is_empty() || l.ended)
                && let Content::Desktop { texture, .. } = &l.content
            {
                texture.native(None, ctx.pixels_per_point());
            }
            let allow_input = !l.ended && l.trust.is_empty() && !egui::Popup::is_any_open(ctx);
            match &mut l.content {
                Content::Terminal(view) => {
                    let (rect, restore, blocked) = ui
                        .push_id(page.id, |ui| {
                            view.show(ui, &l.session, !l.ended, &l.host, self.runtime.handle())
                        })
                        .inner;
                    let mut router = self.router.lock();
                    if allow_input && !blocked {
                        router.view(
                            Target::Terminal(view.term.clone()),
                            rect,
                            ctx.pixels_per_point(),
                        );
                        let editing = !restore && ctx.output(|o| o.ime.is_some());
                        router.keyboard_focus(editing, restore);
                        if !editing {
                            input::ime(ui, rect);
                        }
                    } else {
                        router.clear();
                    }
                }
                Content::Desktop {
                    link,
                    texture,
                    desired,
                    pending,
                } => {
                    let available = ui.available_rect_before_wrap();
                    let size = page
                        .form
                        .res
                        .pixels(available.size() * ctx.pixels_per_point());
                    if size != *desired {
                        let now = Instant::now();
                        if pending.as_ref().is_none_or(|p| p.0 != size) {
                            *pending = Some((size, now));
                        }
                        if pending
                            .is_some_and(|p| now.duration_since(p.1) >= Duration::from_millis(220))
                        {
                            link.input(Input::Resize(size));
                            *desired = size;
                            *pending = None;
                        } else {
                            ctx.request_repaint_after(Duration::from_millis(225));
                        }
                    } else {
                        *pending = None;
                    }
                    let actual = link.frame.lock().size;
                    if actual[0] > 0 && actual[1] > 0 {
                        let remote = egui::vec2(actual[0] as f32, actual[1] as f32);
                        let scale =
                            (available.width() / remote.x).min(available.height() / remote.y);
                        let rect = egui::Rect::from_center_size(available.center(), remote * scale);
                        let visible = allow_input;
                        if !texture.native(visible.then_some(rect), ctx.pixels_per_point())
                            && let Some(id) = texture.update(&mut link.frame.lock())
                        {
                            ui.painter().image(
                                id,
                                rect,
                                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                                Color32::WHITE,
                            );
                        }
                        if visible {
                            self.router.lock().view(
                                Target::Desktop(link.desktop.clone(), actual),
                                rect,
                                ctx.pixels_per_point(),
                            );
                            let editing = ctx.output(|o| o.ime.is_some());
                            self.router.lock().keyboard_focus(editing, false);
                            if !editing {
                                input::ime(ui, rect);
                            }
                        } else {
                            self.router.lock().clear();
                        }
                        ui.allocate_rect(rect, egui::Sense::hover());
                    } else {
                        ui.vertical_centered(|ui| {
                            ui.add_space(available.height() * 0.35);
                            if !l.ended {
                                ui.spinner();
                            }
                            ui.label(&l.status);
                        });
                    }
                }
            }
        });
        if let Some(l) = &mut page.live
            && let Some((msg, _)) = l.trust.front()
        {
            let mut reply = None;
            egui::Window::new("验证服务器身份")
                .id(egui::Id::new(("trust", page.id)))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(msg);
                    ui.horizontal(|ui| {
                        if ui.button("拒绝").clicked() {
                            reply = Some(false);
                        }
                        if ui.button("信任并保存").clicked() {
                            reply = Some(true);
                        }
                    });
                });
            if let Some(yes) = reply
                && let Some((_, answer)) = l.trust.pop_front()
            {
                let _ = answer.send(yes);
            }
        }
        if close {
            self.disconnect();
        } else {
            if reconnect {
                {
                    let mut router = self.router.lock();
                    router.clear();
                    router.session = None;
                }
                page.foreground(false);
                page.live = None;
            }
            if (connect || reconnect)
                && let Err(e) = self.connect(ctx, frame)
            {
                self.pages[self.active].error = format!("{e:#}");
            }
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        self.router.lock().clear();
        for page in &self.pages {
            if let Some(l) = &page.live {
                l.session.stop.cancel();
            }
        }
        self.pages.clear();
        self.file_workers.close();
        self.runtime.block_on(self.file_workers.wait());
        crate::rdp::clipboard::release_staged();
    }
}
fn fonts(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(target_os = "windows") {
        &["C:/Windows/Fonts/msyh.ttc", "C:/Windows/Fonts/simhei.ttf"]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ]
    };
    if let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) {
        let mut def = egui::FontDefinitions::default();
        def.font_data
            .insert("CJK".into(), Arc::new(egui::FontData::from_owned(bytes)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            def.families.entry(family).or_default().push("CJK".into());
        }
        ctx.set_fonts(def);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_files_and_automatic_tunnel_use_target_credentials() {
        let mut form = Form {
            host: " desk.example ".into(),
            user: " desktop ".into(),
            password: String::from("desktop-fixture").into(),
            ..Form::default()
        };
        let default = form.desktop_ssh().unwrap();
        assert_eq!(
            (default.host.as_str(), default.port, default.user.as_str()),
            ("desk.example", 22, "desktop")
        );
        assert!(default.secret.as_str() == "desktop-fixture" && default.key.is_none());
        form.custom_ssh = true;
        form.ssh.user = "files".into();
        form.ssh.port = "2222".into();
        form.ssh.key = "test-key".into();
        let separate = form.desktop_ssh().unwrap();
        assert_eq!(
            (
                separate.host.as_str(),
                separate.port,
                separate.user.as_str()
            ),
            ("desk.example", 2222, "files")
        );
        assert!(separate.secret.is_empty() && separate.key.is_some());
    }

    #[test]
    fn new_connections_show_only_basic_fields_in_both_modes() {
        let ctx = egui::Context::default();
        let mut form = Form::default();
        for (mode, button) in [(Mode::Desktop, "连接桌面"), (Mode::Terminal, "连接终端")] {
            form.mode = mode;
            let frame = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| form.show(ui));
            });
            let labels: Vec<_> = frame
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                    _ => None,
                })
                .collect();
            for label in ["服务器 IP", "用户名", "密码", "高级选项", button] {
                assert!(labels.contains(&label), "missing {label}");
            }
            for option in [
                "RDP 端口",
                "SSH 端口",
                "域",
                "分辨率",
                "SSH 私钥",
                "使用指定 SSH 跳板",
                "单独设置目标 SSH 账户、私钥或端口",
                "选择本地共享目录…",
            ] {
                assert!(!labels.contains(&option), "{option} should start collapsed");
            }
        }
    }
}
