use crate::{
    files::FilePanel,
    input::{self, Router, Target},
    rdp::{self, DesktopSession, Input, surface::DesktopTexture},
    session::{Event, Progress, Session},
    ssh,
    terminal::Terminal,
};
use anyhow::{Context, Result, ensure};
use crossbeam_channel::Receiver;
use eframe::egui::{self, Color32, RichText};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::oneshot};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Hash, PartialEq)]
enum Mode {
    Desktop,
    Terminal,
}
#[derive(Clone, Copy, Default, PartialEq, Debug)]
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
fn row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(290.),
    );
    ui.end_row();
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
    sftp: bool,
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
            sftp: false,
            share: None,
            res: Default::default(),
        }
    }
}
impl Form {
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
                    row(ui, "服务器 IP", &mut self.host, "IP 地址或主机名");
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
        ui.checkbox(&mut self.tunnel, "经 SSH 隧道或跳板连接");
        if self.tunnel {
            ui.push_id("jump", |ui| {
                self.jump.show(ui, &self.host, "跳板账户", true)
            });
        }
        if self.mode == Mode::Desktop {
            ui.checkbox(&mut self.sftp, "启用目标主机的 SFTP 文件面板");
            if self.sftp {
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
    Terminal(Arc<Terminal>),
}
struct Live {
    content: Content,
    session: Session,
    events: Receiver<Event>,
    files: Option<FilePanel>,
    file_tab: bool,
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
pub struct App {
    form: Form,
    live: Option<Live>,
    router: Arc<Mutex<Router>>,
    runtime: Runtime,
    error: String,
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
        Ok(Self {
            form: Default::default(),
            live: None,
            router,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(3)
                .build()?,
            error: String::new(),
        })
    }
    fn connect(&mut self, ctx: &egui::Context, frame: &eframe::Frame) -> Result<()> {
        let f = &self.form;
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
        let mut files = None;
        let content = match f.mode {
            Mode::Desktop => {
                ensure!(!f.user.trim().is_empty(), "请填写远端用户名");
                let ssh = if f.sftp {
                    Some(f.ssh.login(host, &f.user)?)
                } else {
                    None
                };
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
                let link = rdp::start(config, jump.clone(), s.clone(), rt)?;
                if let Some(login) = ssh {
                    let session = s.clone();
                    files = Some(FilePanel::start(rt, s.clone(), async move {
                        let via = if let Some(j) = jump {
                            Some(ssh::connect(&j, None, &session).await?)
                        } else {
                            None
                        };
                        ssh::connect(&login, via.as_ref(), &session).await
                    }));
                }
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
                }
            }
            Mode::Terminal => {
                let login = f.ssh.login(host, "")?;
                let (terminal, connected) = Terminal::start(login, jump, s.clone(), rt);
                files = Some(FilePanel::start(rt, s.clone(), async move {
                    connected
                        .await
                        .context("SSH 会话已关闭")?
                        .map_err(anyhow::Error::msg)
                }));
                Content::Terminal(terminal)
            }
        };
        self.router.lock().session = Some(s.clone());
        self.live = Some(Live {
            content,
            session: s,
            events,
            files,
            file_tab: false,
            status: "正在连接…".into(),
            ended: false,
            trust: Default::default(),
            tasks: vec![],
            show_tasks: false,
        });
        self.error.clear();
        Ok(())
    }
    fn close(&mut self) {
        let mut router = self.router.lock();
        router.clear();
        router.session = None;
        drop(router);
        self.live = None;
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Some(l) = &mut self.live {
            while let Ok(e) = l.events.try_recv() {
                match e {
                    Event::Status(s) => l.status = s,
                    Event::Error(s) => self.error = s,
                    Event::End(s) => {
                        l.status = s;
                        l.ended = true;
                        l.trust.clear();
                        self.router.lock().clear();
                    }
                    Event::Trust {
                        description,
                        answer,
                    } => l.trust.push_back((description, answer)),
                    Event::Transfer(t) => {
                        l.tasks.push(t);
                        l.show_tasks = true;
                    }
                }
            }
        }
        let mut close = false;
        let mut connect = false;
        let mut reconnect = false;
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("zterm");
                if let Some(l) = &mut self.live {
                    ui.separator();
                    ui.label(RichText::new(&self.form.host).strong());
                    ui.separator();
                    ui.selectable_value(
                        &mut l.file_tab,
                        false,
                        if self.form.mode == Mode::Desktop {
                            "桌面"
                        } else {
                            "终端"
                        },
                    );
                    ui.selectable_value(&mut l.file_tab, true, "文件");
                    if matches!(l.content, Content::Desktop { .. }) && !l.file_tab {
                        self.form.res.combo(ui);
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
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(l) = &self.live {
                    ui.label(&l.status);
                    if let Content::Desktop { link, .. } = &l.content {
                        let [w, h] = link.frame.lock().size;
                        if w > 0 {
                            ui.label(format!("{w} × {h}"));
                        }
                    }
                }
                if !self.error.is_empty() {
                    ui.colored_label(Color32::from_rgb(245, 170, 133), &self.error);
                    if ui.small_button("关闭提示").clicked() {
                        self.error.clear();
                    }
                }
            });
        });
        if let Some(l) = &mut self.live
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
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(l) = &mut self.live else {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(22.);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - 575.).max(0.) * 0.5);
                        ui.vertical(|ui| {
                            ui.heading("新建连接");
                            ui.add_space(12.);
                            connect = self.form.show(ui);
                        });
                    });
                });
                return;
            };
            if !l.trust.is_empty() {
                self.router.lock().clear();
            }
            if (l.file_tab || !l.trust.is_empty() || l.ended)
                && let Content::Desktop { texture, .. } = &l.content
            {
                texture.native(None, ctx.pixels_per_point());
            }
            if l.file_tab {
                if l.files.is_none() || !l.trust.is_empty() {
                    self.router.lock().clear();
                }
                if self.form.mode == Mode::Desktop {
                    ui.strong("RDP 共享目录");
                    if let Some(p) = &self.form.share {
                        ui.label(format!(
                            "{}  →  远端文件管理器中的 zterm 驱动器",
                            p.display()
                        ));
                    }
                    if ui.button("选择目录并重新连接桌面…").clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_folder()
                    {
                        self.form.share = Some(p);
                        reconnect = true;
                    }
                }
                if let Some(panel) = &mut l.files {
                    ui.separator();
                    ui.strong(format!("SFTP · {}", self.form.host));
                    if l.trust.is_empty() && !l.ended {
                        self.router.lock().view(
                            Target::Files(panel.keyboard.clone()),
                            ui.available_rect_before_wrap(),
                            ctx.pixels_per_point(),
                        );
                    }
                    panel.show(ui);
                }
                return;
            }
            let allow_input = !l.ended && l.trust.is_empty();
            match &mut l.content {
                Content::Terminal(t) => {
                    let rect = t.show(ui);
                    if allow_input {
                        self.router.lock().view(
                            Target::Terminal(t.clone()),
                            rect,
                            ctx.pixels_per_point(),
                        );
                        input::ime(ui, rect);
                    }
                }
                Content::Desktop {
                    link,
                    texture,
                    desired,
                    pending,
                } => {
                    let available = ui.available_rect_before_wrap();
                    let size = self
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
                        let visible = allow_input && !egui::Popup::is_any_open(ctx);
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
                            input::ime(ui, rect);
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
        if let Some(l) = &mut self.live
            && let Some((msg, _)) = l.trust.front()
        {
            let mut reply = None;
            egui::Modal::new(egui::Id::new("trust")).show(ctx, |ui| {
                ui.heading("验证服务器身份");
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
        if close || reconnect {
            self.close();
        }
        if (connect || reconnect)
            && let Err(e) = self.connect(ctx, frame)
        {
            self.error = format!("{e:#}");
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        self.close();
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
                "经 SSH 隧道或跳板连接",
                "启用目标主机的 SFTP 文件面板",
                "选择本地共享目录…",
            ] {
                assert!(!labels.contains(&option), "{option} should start collapsed");
            }
        }
    }
}
