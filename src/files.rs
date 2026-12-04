mod search;
mod transfer;
use crate::{session::Session, ssh};
use anyhow::{Context, Result};
use eframe::egui;
use russh_sftp::client::SftpSession;
use search::{Filter, Search, SearchPath};
use std::{ffi::OsString, path::PathBuf};
use tokio::{fs, runtime::Handle, sync::mpsc};
pub use transfer::{download, upload};
pub async fn sftp(connection: &ssh::Connection) -> Result<SftpSession> {
    let channel = connection.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    Ok(SftpSession::new(channel.into_stream()).await?)
}

fn child(dir: &str, name: &str) -> String {
    format!("{}/{}", dir.trim_end_matches('/'), name)
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    name: OsString,
    dir: bool,
    size: u64,
}
struct Listing {
    path: String,
    entries: Vec<Entry>,
}
enum LocalAction {
    Browse(PathBuf),
    Refresh,
}
enum Action {
    Remote(String),
    Refresh,
    Upload(Vec<PathBuf>, String, bool),
    Download(String, PathBuf, bool),
}
enum Reply {
    Connected(ssh::Connection),
    Local(PathBuf, Vec<Entry>),
    Remote(Listing),
    Unavailable(String),
    Refresh,
    Error(String),
}

async fn local_list(path: PathBuf) -> Result<Reply> {
    let mut dir = fs::read_dir(&path).await?;
    let mut entries = Vec::new();
    while let Some(e) = dir.next_entry().await? {
        if let Ok(m) = e.metadata().await {
            entries.push(Entry {
                name: e.file_name(),
                dir: m.is_dir(),
                size: m.len(),
            });
        }
    }
    entries.sort_by(entry_order);
    Ok(Reply::Local(path, entries))
}
async fn remote_list(fs: &SftpSession, path: &str) -> Result<Reply> {
    let path = fs.canonicalize(path).await?;
    let mut entries = fs
        .read_dir(&path)
        .await?
        .filter_map(|e| {
            let name = e.file_name();
            if name == "." || name == ".." || name.contains('/') {
                return None;
            }
            Some(Entry {
                name: name.into(),
                dir: e.file_type().is_dir(),
                size: e.metadata().size.unwrap_or_default(),
            })
        })
        .collect::<Vec<_>>();
    entries.sort_by(entry_order);
    Ok(Reply::Remote(Listing { path, entries }))
}
fn entry_order(a: &Entry, b: &Entry) -> std::cmp::Ordering {
    b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name))
}

fn session_error(error: &anyhow::Error) -> bool {
    use russh_sftp::client::error::Error;
    use russh_sftp::protocol::StatusCode;
    match error.downcast_ref::<Error>() {
        Some(Error::Status(status)) => matches!(
            status.status_code,
            StatusCode::ConnectionLost | StatusCode::NoConnection
        ),
        Some(
            Error::IO(_) | Error::Timeout | Error::UnexpectedBehavior(_) | Error::UnexpectedPacket,
        ) => true,
        _ => false,
    }
}

pub enum Access {
    Terminal(ssh::Connection),
    Desktop {
        route: crate::rdp::Route,
        login: ssh::Login,
    },
}
impl Access {
    async fn open(&self, session: &Session) -> Result<(ssh::Connection, SftpSession)> {
        let ssh = match self {
            Self::Terminal(ssh) => ssh.clone(),
            Self::Desktop { route, login } => route
                .files(login, session)
                .await
                .with_context(|| format!("目标主机 SSH {}:{}", login.host, login.port))?,
        };
        let channel = sftp(&ssh).await.context("打开 SFTP 子系统失败")?;
        Ok((ssh, channel))
    }
}

pub enum Shortcut {
    Copy,
    Paste,
}
pub struct FilePanel {
    filters: [Filter; 2],
    show_search: bool,
    connection: Option<ssh::Connection>,
    runtime: Handle,
    session: Session,
    pub keyboard: crossbeam_channel::Sender<Shortcut>,
    shortcuts: crossbeam_channel::Receiver<Shortcut>,
    actions: mpsc::UnboundedSender<Action>,
    local_actions: mpsc::UnboundedSender<LocalAction>,
    replies: crossbeam_channel::Receiver<Reply>,
    local: PathBuf,
    left: Vec<Entry>,
    remote: Listing,
    left_selection: Option<usize>,
    right_selection: Option<usize>,
    active_remote: bool,
    copied_remote: Option<String>,
    pub ready: bool,
    pub message: String,
}

impl FilePanel {
    pub fn start(
        runtime: &Handle,
        workers: &tokio_util::task::TaskTracker,
        session: Session,
        access: impl Future<Output = Result<Access>> + Send + 'static,
    ) -> Self {
        let local = directories::BaseDirs::new()
            .map(|d| d.home_dir().to_owned())
            .unwrap_or_else(|| ".".into());
        let search_session = session.clone();
        let (actions, mut input) = mpsc::unbounded_channel();
        let (send, replies) = crossbeam_channel::unbounded();
        let (local_actions, mut local_input) = mpsc::unbounded_channel::<LocalAction>();
        let mut local_dir = local.clone();
        let ui = session.ui.clone();
        let local_tx = send.clone();
        runtime.spawn(async move {
            while let Some(action) = local_input.recv().await {
                let path = match action {
                    LocalAction::Browse(path) => path,
                    LocalAction::Refresh => local_dir.clone(),
                };
                let result = local_list(path)
                    .await
                    .unwrap_or_else(|e| Reply::Error(format!("本地目录 · {e:#}")));
                if let Reply::Local(path, _) = &result {
                    local_dir.clone_from(path);
                }
                if local_tx.send(result).is_err() {
                    break;
                }
                ui.request_repaint();
            }
        });
        let ui = session.ui.clone();
        let notify = move |reply| {
            let _ = send.send(reply);
            ui.request_repaint();
        };
        workers.spawn_on(
            async move {
                let access = tokio::select! {
                    _ = session.stop.cancelled() => {
                        notify(Reply::Unavailable("远端会话已结束".into()));return;
                    },
                    resolved = access => match resolved {
                        Ok(access) => access,
                        Err(e) => { notify(Reply::Unavailable(e.to_string())); return; }
                    }
                };
                let mut link: Option<(ssh::Connection, SftpSession)> = None;
                let mut remote_dir = String::from(".");
                loop {
                    let next = tokio::select! {
                        _=session.stop.cancelled()=>break,
                        command=input.recv()=>command,
                    };
                    let Some(action) = next else {
                        break;
                    };
                    if link.as_ref().is_none_or(|(conn, _)| conn.is_closed()) {
                        if !matches!(action, Action::Remote(_) | Action::Refresh) {
                            notify(Reply::Unavailable("SFTP 已断开，请刷新后再传输".into()));
                            continue;
                        }
                        let opened = tokio::select! {
                            _=session.stop.cancelled()=>break,
                            opened=access.open(&session)=>opened,
                        };
                        match opened {
                            Ok(pair) => {
                                notify(Reply::Connected(pair.0.clone()));
                                link = Some(pair);
                            }
                            Err(e) => {
                                notify(Reply::Unavailable(format!("远端 SFTP 不可用 · {e:#}")));
                                continue;
                            }
                        }
                    }
                    let Some((connection, fs)) = &link else {
                        continue;
                    };
                    let result = match action {
                        Action::Remote(path) => remote_list(fs, &path).await,
                        Action::Refresh => remote_list(fs, &remote_dir).await,
                        Action::Upload(paths, to, clip) => {
                            async {
                                for p in paths {
                                    upload(fs, &p, &to, clip, &session).await?;
                                }
                                Ok(Reply::Refresh)
                            }
                            .await
                        }
                        Action::Download(from, to, clip) => {
                            download(fs, &from, &to, clip, &session)
                                .await
                                .map(|_| Reply::Refresh)
                        }
                    };
                    match result {
                        Ok(reply) => {
                            if let Reply::Remote(listing) = &reply {
                                remote_dir.clone_from(&listing.path);
                            }
                            notify(reply);
                        }
                        Err(e) if connection.is_closed() || session_error(&e) => {
                            link = None;
                            notify(Reply::Unavailable(format!(
                                "SFTP 请求失败，点击刷新重连 · {e:#}"
                            )));
                        }
                        Err(e) => notify(Reply::Error(format!("{e:#}"))),
                    }
                }
                notify(Reply::Unavailable("远端会话已结束".into()));
            },
            runtime,
        );
        let (keyboard, shortcuts) = crossbeam_channel::unbounded();
        let panel = Self {
            filters: Default::default(),
            show_search: false,
            runtime: runtime.clone(),
            session: search_session,
            connection: None,
            keyboard,
            shortcuts,
            actions,
            local_actions,
            replies,
            local: local.clone(),
            left: vec![],
            remote: Listing {
                path: ".".into(),
                entries: vec![],
            },
            left_selection: None,
            right_selection: None,
            active_remote: false,
            copied_remote: None,
            ready: false,
            message: "正在连接 SFTP…".into(),
        };
        panel.browse_local(local);
        panel.send(Action::Remote(".".into()));
        panel
    }
    fn send(&self, a: Action) {
        let _ = self.actions.send(a);
    }
    fn browse_local(&self, path: PathBuf) {
        let _ = self.local_actions.send(LocalAction::Browse(path));
    }
    fn refresh(&self) {
        // Each worker resolves Refresh after any previously queued directory change.
        let _ = self.local_actions.send(LocalAction::Refresh);
        self.send(Action::Refresh);
    }
    fn navigate(&mut self, dir: SearchPath, select: Option<OsString>) {
        let side = usize::from(matches!(dir, SearchPath::Remote(_)));
        let filter = &mut self.filters[side];
        filter.navigation();
        filter.locate = select.map(|name| (dir.clone(), name));
        match dir {
            SearchPath::Local(path) => self.browse_local(path),
            SearchPath::Remote(path) => self.send(Action::Remote(path)),
        }
    }
    fn local_selection(&self) -> Option<PathBuf> {
        self.left_selection
            .and_then(|i| self.left.get(i))
            .map(|e| self.local.join(&e.name))
    }
    fn remote_selection(&self) -> Option<String> {
        self.right_selection
            .and_then(|i| self.remote.entries.get(i))
            .map(|e| child(&self.remote.path, &e.name.to_string_lossy()))
    }
    fn copy(&mut self) -> Result<()> {
        let selected = if self.active_remote {
            self.right_selection
                .and_then(|i| self.remote.entries.get(i))
        } else {
            self.left_selection.and_then(|i| self.left.get(i))
        };
        anyhow::ensure!(
            !selected.is_some_and(|e| e.dir),
            "文件夹请使用上传或下载按钮"
        );
        if self.active_remote {
            self.copied_remote = Some(self.remote_selection().context("请先选中远端文件")?);
        } else {
            let path = self.local_selection().context("请先选中本地文件")?;
            crate::rdp::clipboard::set_paths(&[path])?;
            self.copied_remote = None;
        }
        Ok(())
    }
    fn paste(&mut self) -> Result<()> {
        if self.active_remote {
            let paths = arboard::Clipboard::new()?.get().file_list()?;
            self.send(Action::Upload(paths, self.remote.path.clone(), true));
        } else {
            let remote = self
                .copied_remote
                .clone()
                .context("请先在右栏复制远端文件")?;
            self.send(Action::Download(remote, self.local.clone(), true));
        }
        Ok(())
    }
    pub fn discard_shortcuts(&self) {
        while self.shortcuts.try_recv().is_ok() {}
    }

    pub fn poll(&mut self) {
        while let Ok(reply) = self.replies.try_recv() {
            match reply {
                Reply::Connected(conn) => self.connection = Some(conn),
                Reply::Unavailable(e) => {
                    self.ready = false;
                    self.message = e;
                    self.right_selection = None;
                    self.remote.entries.clear();
                    self.connection = None;
                    self.filters[1].navigation();
                }
                Reply::Local(p, l) => {
                    self.filters[0].listed(
                        &SearchPath::Local(p.clone()),
                        (self.local == p).then_some(&self.left),
                        &l,
                        &mut self.left_selection,
                    );
                    self.local = p;
                    self.left = l;
                }
                Reply::Remote(l) => {
                    self.ready = true;
                    self.message.clear();
                    self.filters[1].listed(
                        &SearchPath::Remote(l.path.clone()),
                        (self.remote.path == l.path).then_some(&self.remote.entries),
                        &l.entries,
                        &mut self.right_selection,
                    );
                    self.remote = l;
                }
                Reply::Refresh => self.refresh(),
                Reply::Error(e) => self.message = e,
            }
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui, live: bool) {
        while let Ok(key) = self.shortcuts.try_recv() {
            let result = match key {
                Shortcut::Copy => self.copy(),
                Shortcut::Paste if live && self.ready => self.paste(),
                Shortcut::Paste => continue,
            };
            if let Err(e) = result {
                self.message = e.to_string();
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    live && self.ready && self.local_selection().is_some(),
                    egui::Button::new("上传 →"),
                )
                .clicked()
                && let Some(p) = self.local_selection()
            {
                self.send(Action::Upload(vec![p], self.remote.path.clone(), false));
            }
            if ui
                .add_enabled(
                    live && self.ready && self.remote_selection().is_some(),
                    egui::Button::new("← 下载"),
                )
                .clicked()
                && let Some(p) = self.remote_selection()
            {
                self.send(Action::Download(p, self.local.clone(), false));
            }
            let copy = ui.button("复制").clicked();
            let paste = ui
                .add_enabled(live && self.ready, egui::Button::new("粘贴到当前栏"))
                .clicked();
            if copy && let Err(e) = self.copy() {
                self.message = e.to_string();
            }
            if paste && let Err(e) = self.paste() {
                self.message = e.to_string();
            }
            if ui.button("本地目录…").clicked()
                && let Some(p) = rfd::FileDialog::new().pick_folder()
            {
                self.navigate(SearchPath::Local(p), None);
            }
            if ui.button("刷新").clicked() {
                self.refresh();
            }
            if ui.toggle_value(&mut self.show_search, "查找文件").changed() && !self.show_search
            {
                for filter in &mut self.filters {
                    filter.navigation();
                }
            }
        });
        if !self.message.is_empty() {
            ui.label(&self.message);
        }
        ui.columns(2, |cols| {
            for (side, ui) in cols.iter_mut().enumerate() {
                let remote = side == 1;
                let path = if remote {
                    self.remote.path.clone()
                } else {
                    self.local.display().to_string()
                };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!remote || (live && self.ready), egui::Button::new("↑"))
                        .clicked()
                    {
                        self.active_remote = remote;
                        if remote {
                            self.navigate(SearchPath::Remote(child(&path, "..")), None);
                        } else if let Some(p) = self.local.parent() {
                            self.navigate(SearchPath::Local(p.into()), None);
                        }
                    }
                    if ui
                        .selectable_label(
                            self.active_remote == remote,
                            if remote { "远端" } else { "本地" },
                        )
                        .clicked()
                    {
                        self.active_remote = remote;
                    }
                    ui.add(egui::Label::new(path).truncate());
                });
                let entries = if remote {
                    &self.remote.entries
                } else {
                    &self.left
                };
                let selected = if remote {
                    &mut self.right_selection
                } else {
                    &mut self.left_selection
                };
                let root = || {
                    if remote {
                        SearchPath::Remote(self.remote.path.clone())
                    } else {
                        SearchPath::Local(self.local.clone())
                    }
                };
                let filter = &mut self.filters[side];
                if self.show_search {
                    ui.horizontal(|ui| {
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut filter.text)
                                .id_salt(("filter", side))
                                .desired_width((ui.available_width() - 100.).max(60.))
                                .hint_text("筛选文件名"),
                        );
                        if response.changed() {
                            filter.search = None;
                            filter.rebuild(entries, selected);
                            self.active_remote = remote;
                        }
                        if ui
                            .add_enabled(
                                !filter.text.is_empty() && (!remote || live && self.ready),
                                egui::Button::new("搜索子目录"),
                            )
                            .clicked()
                        {
                            *selected = None;
                            filter.search = Some(Search::start(
                                &self.runtime,
                                &self.session,
                                root(),
                                self.connection.clone(),
                                filter.text.clone(),
                            ));
                        }
                    });
                }
                if let Some(search) = &mut filter.search {
                    let back = ui.horizontal(|ui| search.controls(ui)).inner;
                    let mut location = None;
                    egui::ScrollArea::vertical()
                        .id_salt(("results", side))
                        .show_rows(ui, 22., search.hits.len(), |ui, rows| {
                            for i in rows {
                                let hit = &search.hits[i];
                                if ui
                                    .selectable_label(false, hit.label().as_ref())
                                    .on_hover_text("双击定位到所在目录")
                                    .double_clicked()
                                {
                                    location = hit.location(&root());
                                }
                            }
                        });
                    if back {
                        filter.search = None;
                    }
                    if let Some((dir, name)) = location {
                        self.active_remote = remote;
                        self.navigate(dir, Some(name));
                    }
                    continue;
                }
                let mut open = None;
                let mut scroll = egui::ScrollArea::vertical().id_salt(side);
                if let Some(index) = filter.scroll_to.take() {
                    scroll = scroll
                        .vertical_scroll_offset(index as f32 * (22. + ui.spacing().item_spacing.y));
                }
                scroll.show_rows(ui, 22., filter.len(entries), |ui, rows| {
                    for i in rows {
                        let i = filter.index(i);
                        let e = &entries[i];
                        let label = if e.dir {
                            format!("{}/", e.name.to_string_lossy())
                        } else {
                            e.name.to_string_lossy().into_owned()
                        };
                        let row = ui.selectable_label(*selected == Some(i), label);
                        let row = if e.dir {
                            row.on_hover_text("双击进入目录")
                        } else {
                            row.on_hover_text(format!("{} B", e.size))
                        };
                        if row.clicked() {
                            self.active_remote = remote;
                            *selected = Some(i);
                        }
                        if row.double_clicked() && e.dir {
                            open = Some(e.name.clone());
                        }
                    }
                });
                if let Some(name) = open {
                    if remote {
                        self.navigate(
                            SearchPath::Remote(child(&self.remote.path, &name.to_string_lossy())),
                            None,
                        );
                    } else {
                        self.navigate(SearchPath::Local(self.local.join(name)), None);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refreshed_listing_preserves_the_latest_visible_selection_in_the_same_directory() {
        let session = Session::new(&Default::default()).0;
        let mut panel = FilePanel::start(
            &Handle::current(),
            &tokio_util::task::TaskTracker::new(),
            session,
            std::future::pending(),
        );
        let (send, replies) = crossbeam_channel::unbounded();
        panel.replies = replies;
        let list = |path: &str, names: &[&str]| {
            let entries = names
                .iter()
                .map(|&name| Entry {
                    name: name.into(),
                    dir: false,
                    size: 0,
                })
                .collect();
            send.send(Reply::Remote(Listing {
                path: path.into(),
                entries,
            }))
            .unwrap();
        };

        list("/a", &["first", "last"]);
        panel.poll();
        panel.right_selection = Some(0);
        list("/a", &["added", "first", "last"]);
        panel.right_selection = Some(1); // Click while the refresh reply is queued.
        panel.poll();
        assert_eq!(panel.remote_selection().as_deref(), Some("/a/last"));

        list("/b", &["last"]);
        panel.poll();
        assert_eq!(panel.right_selection, None);
        panel.right_selection = Some(0);
        list("/b", &["other"]);
        panel.poll();
        assert_eq!(panel.right_selection, None);

        panel.right_selection = Some(0);
        panel.filters[1].text = "missing".into();
        list("/b", &["other"]);
        panel.poll();
        assert_eq!(panel.right_selection, None);
    }

    #[test]
    #[ignore = "requires a loopback OpenSSH fixture with ZTERM_TEST_REMOTE_DIR on the same filesystem"]
    fn background_transfer_navigation_and_shutdown_cleanup() -> Result<()> {
        use crate::live_tests::{ssh_login, test_session};
        use std::time::Duration;
        use tokio_util::task::TaskTracker;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()?;
        let workers = TaskTracker::new();
        let session = test_session();
        let fixture = tempfile::tempdir_in(std::env::var("ZTERM_TEST_REMOTE_DIR")?)?;
        let old = fixture.path().display().to_string();
        let next = fixture.path().join("next");
        std::fs::create_dir(&next)?;
        let small = tempfile::NamedTempFile::new()?;
        let large = tempfile::NamedTempFile::new()?;
        large.as_file().set_len(64 * 1024 * 1024)?;
        let panel = runtime.block_on(async {
            let connection = ssh::connect(&ssh_login()?, None, &session).await?;
            let mut panel =
                FilePanel::start(&Handle::current(), &workers, session.clone(), async move {
                    Ok(Access::Terminal(connection))
                });
            panel.send(Action::Remote(old.clone()));
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    panel.poll();
                    if panel.ready && panel.remote.path == old {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            panel.send(Action::Upload(
                vec![small.path().into()],
                old.clone(),
                false,
            ));
            panel.send(Action::Remote(next.display().to_string()));
            tokio::time::timeout(Duration::from_secs(10), async {
                while panel.replies.len() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            panel.poll();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(Reply::Remote(list)) = panel.replies.try_recv() {
                        anyhow::ensure!(
                            list.path == next.display().to_string(),
                            "transfer refresh undid navigation"
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            Ok::<_, anyhow::Error>(panel)
        })?;
        panel.send(Action::Upload(vec![large.path().into()], old, false));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if std::fs::read_dir(fixture.path())?.flatten().any(|entry| {
                entry.file_name().to_string_lossy().ends_with(".part")
                    && entry.metadata().is_ok_and(|m| m.len() > 0)
            }) {
                break;
            }
            anyhow::ensure!(std::time::Instant::now() < deadline, "upload did not start");
            std::thread::sleep(Duration::from_millis(2));
        }
        session.stop.cancel();
        drop(panel);
        workers.close();
        runtime.block_on(workers.wait());
        drop(runtime);
        anyhow::ensure!(
            !std::fs::read_dir(fixture.path())?
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".part")),
            "partial upload left on exit"
        );
        Ok(())
    }

    #[tokio::test]
    async fn local_browsing_survives_unavailable_sftp() {
        let session = Session::new(&Default::default()).0;
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("目录");
        fs::create_dir(&folder).await.unwrap();
        let panel = FilePanel::start(
            &Handle::current(),
            &tokio_util::task::TaskTracker::new(),
            session,
            async { anyhow::bail!("fixture unavailable") },
        );
        panel.browse_local(tmp.path().into());
        let mut offline = false;
        let mut listed = false;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !offline || !listed {
                while let Ok(reply) = panel.replies.try_recv() {
                    match reply {
                        Reply::Local(path, entries) if path == tmp.path() => {
                            listed = entries.iter().any(|e| e.name == "目录" && e.dir)
                        }
                        Reply::Unavailable(_) => offline = true,
                        _ => (),
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        panel.browse_local(folder.clone());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(Reply::Local(path, _)) = panel.replies.try_recv()
                    && path == folder
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}
