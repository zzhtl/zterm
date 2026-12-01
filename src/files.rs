use crate::{
    rdp::clipboard::{FILE_LIMIT, safe_name},
    session::{Progress, Session},
    ssh,
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui;
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    runtime::Handle,
    sync::mpsc,
};

pub async fn sftp(connection: &ssh::Connection) -> Result<SftpSession> {
    let channel = connection.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    Ok(SftpSession::new(channel.into_stream()).await?)
}

async fn copy_stream(
    mut src: impl AsyncRead + Unpin,
    mut dst: impl AsyncWrite + Unpin,
    task: &Progress,
) -> Result<()> {
    let mut buffer = vec![0u8; 128 * 1024];
    let mut done = 0;
    loop {
        let n = tokio::select! { _=task.cancel.cancelled()=>bail!("已取消"),r=src.read(&mut buffer)=>r? };
        if n == 0 {
            break;
        }
        done += n as u64;
        ensure!(done <= task.total, "源文件大小已变更");
        tokio::select! { _=task.cancel.cancelled()=>bail!("已取消"),r=dst.write_all(&buffer[..n])=>r? };
        task.update(done);
    }
    ensure!(done == task.total, "源文件传输不完整");
    dst.flush().await?;
    dst.shutdown().await?;
    Ok(())
}
fn child(dir: &str, name: &str) -> String {
    format!("{}/{}", dir.trim_end_matches('/'), name)
}

pub async fn upload(
    sftp: &SftpSession,
    local: &Path,
    dir: &str,
    clipboard: bool,
    session: &Session,
) -> Result<()> {
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .context("无效的文件名")?;
    safe_name(name)?;
    let mut src = fs::File::open(local).await?;
    let meta = src.metadata().await?;
    ensure!(meta.is_file(), "请选择普通文件");
    ensure!(
        !clipboard || meta.len() <= FILE_LIMIT,
        "剪贴板单文件上限为 50 MiB，请使用上传按钮"
    );
    let dest = child(dir, name);
    ensure!(
        !sftp.try_exists(&dest).await?,
        "远端已存在同名文件 · {name}"
    );
    let token = tempfile::Builder::new()
        .prefix(".zterm-")
        .suffix(".part")
        .tempfile()?;
    let temp = child(
        dir,
        &token
            .path()
            .file_name()
            .context("临时文件名")?
            .to_string_lossy(),
    );
    let mut output = sftp
        .open_with_flags(
            &temp,
            OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
        )
        .await?;
    let task = Progress::new(session, format!("上传 · {name}"), meta.len());
    let result = async {
        copy_stream(&mut src, &mut output, &task).await?;
        // SFTP v3 RENAME publishes the completed file and fails if the target exists.
        sftp.rename(&temp, &dest).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(err) = &result {
        drop(output);
        let cleanup = sftp.remove_file(&temp).await;
        task.finish(match cleanup {
            Ok(_) => err.to_string(),
            Err(e) => format!("{err} · 临时文件 {temp} 清理失败 · {e}"),
        });
    } else {
        task.finish("已完成");
    }
    result
}
pub async fn download(
    sftp: &SftpSession,
    remote: &str,
    dir: &Path,
    clipboard: bool,
    session: &Session,
) -> Result<()> {
    let name = remote.rsplit('/').next().context("无效的文件名")?;
    safe_name(name)?;
    let mut src = sftp.open(remote).await?;
    let meta = src.metadata().await?;
    ensure!(meta.file_type().is_file(), "请选择普通文件");
    let size = meta.size.context("服务器未提供文件大小")?;
    ensure!(
        !clipboard || size <= FILE_LIMIT,
        "剪贴板单文件上限为 50 MiB，请使用下载按钮"
    );
    let dest = dir.join(name);
    ensure!(!dest.try_exists()?, "本地已存在同名文件 · {name}");
    let tmp = tempfile::Builder::new()
        .prefix(".zterm-")
        .suffix(".part")
        .tempfile_in(dir)?;
    let mut out = fs::File::from_std(tmp.reopen()?);
    let task = Progress::new(session, format!("下载 · {name}"), size);
    let result = async {
        copy_stream(&mut src, &mut out, &task).await?;
        drop(out);
        tmp.persist_noclobber(dest)?;
        anyhow::Ok(())
    }
    .await;
    task.finish(match &result {
        Ok(_) => "已完成".into(),
        Err(e) => e.to_string(),
    });
    result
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
enum Action {
    Local(PathBuf),
    Remote(String),
    Upload(Vec<PathBuf>, String, bool),
    Download(String, PathBuf, bool),
}
enum Reply {
    Local(PathBuf, Vec<Entry>),
    Remote(Listing),
    Ready,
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
    sort(&mut entries);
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
    sort(&mut entries);
    Ok(Reply::Remote(Listing { path, entries }))
}
fn sort(entries: &mut [Entry]) {
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name)));
}

pub enum Shortcut {
    Copy,
    Paste,
}
pub struct FilePanel {
    pub keyboard: crossbeam_channel::Sender<Shortcut>,
    shortcuts: crossbeam_channel::Receiver<Shortcut>,
    actions: mpsc::UnboundedSender<Action>,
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
        session: Session,
        connect: impl Future<Output = Result<ssh::Connection>> + Send + 'static,
    ) -> Self {
        let local = directories::BaseDirs::new()
            .map(|d| d.home_dir().to_owned())
            .unwrap_or_else(|| ".".into());
        let (actions, mut input) = mpsc::unbounded_channel();
        let (send, replies) = crossbeam_channel::unbounded();
        let ui = session.ui.clone();
        let notify = move |r| {
            let _ = send.send(r);
            ui.request_repaint();
        };
        let stop = session.stop.clone();
        runtime.spawn(async move {
            let connected=tokio::select!{
                _=stop.cancelled()=>return,
                result=async {let ssh=connect.await?;let fs=sftp(&ssh).await?;anyhow::Ok((ssh,fs))}=>result,
            };
            let (_connection,fs)=match connected {Ok(pair)=>pair,Err(e)=>{notify(Reply::Error(format!("SFTP · {e:#}")));return;}};
            let fs=Arc::new(fs);notify(Reply::Ready);
            loop {
                let cmd=tokio::select!{_=stop.cancelled()=>break,cmd=input.recv()=>match cmd {Some(c)=>c,None=>break}};
                // Transfers run off both the UI and the interactive terminal task.
                let result=match cmd {
                    Action::Local(p)=>local_list(p).await, Action::Remote(p)=>remote_list(&fs,&p).await,
                    Action::Upload(paths,to,clip)=>async {
                        for path in paths {upload(&fs,&path,&to,clip,&session).await?;} Ok(Reply::Refresh)
                    }.await,
                    Action::Download(from,to,clip)=>download(&fs,&from,&to,clip,&session).await.map(|_|Reply::Refresh)
                };
                notify(result.unwrap_or_else(|e|Reply::Error(format!("{e:#}"))));
            }
        });
        let (keyboard, shortcuts) = crossbeam_channel::unbounded();
        let panel = Self {
            keyboard,
            shortcuts,
            actions,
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
        panel.send(Action::Local(local));
        panel.send(Action::Remote(".".into()));
        panel
    }
    fn send(&self, a: Action) {
        let _ = self.actions.send(a);
    }
    fn refresh(&self) {
        self.send(Action::Local(self.local.clone()));
        self.send(Action::Remote(self.remote.path.clone()));
    }
    fn local_selection(&self) -> Option<PathBuf> {
        self.left_selection
            .and_then(|i| self.left.get(i))
            .filter(|e| !e.dir)
            .map(|e| self.local.join(&e.name))
    }
    fn remote_selection(&self) -> Option<String> {
        self.right_selection
            .and_then(|i| self.remote.entries.get(i))
            .filter(|e| !e.dir)
            .map(|e| child(&self.remote.path, &e.name.to_string_lossy()))
    }
    fn copy(&mut self) -> Result<()> {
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
    pub fn show(&mut self, ui: &mut egui::Ui) {
        while let Ok(key) = self.shortcuts.try_recv() {
            let result = match key {
                Shortcut::Copy => self.copy(),
                Shortcut::Paste => self.paste(),
            };
            if let Err(e) = result {
                self.message = e.to_string();
            }
        }
        while let Ok(reply) = self.replies.try_recv() {
            match reply {
                Reply::Ready => {
                    self.ready = true;
                    self.message.clear();
                }
                Reply::Local(p, l) => {
                    self.local = p;
                    self.left = l;
                    self.left_selection = None;
                }
                Reply::Remote(l) => {
                    self.remote = l;
                    self.right_selection = None;
                }
                Reply::Refresh => self.refresh(),
                Reply::Error(e) => self.message = e,
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.local_selection().is_some(),
                    egui::Button::new("上传 →"),
                )
                .clicked()
                && let Some(p) = self.local_selection()
            {
                self.send(Action::Upload(vec![p], self.remote.path.clone(), false));
            }
            if ui
                .add_enabled(
                    self.remote_selection().is_some(),
                    egui::Button::new("← 下载"),
                )
                .clicked()
                && let Some(p) = self.remote_selection()
            {
                self.send(Action::Download(p, self.local.clone(), false));
            }
            let copy = ui.button("复制").clicked()
                || ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
            let paste = ui.button("粘贴到当前栏").clicked()
                || ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))));
            if copy && let Err(e) = self.copy() {
                self.message = e.to_string();
            }
            if paste && let Err(e) = self.paste() {
                self.message = e.to_string();
            }
            if ui.button("本地目录…").clicked()
                && let Some(p) = rfd::FileDialog::new().pick_folder()
            {
                self.send(Action::Local(p));
            }
            if ui.button("刷新").clicked() {
                self.refresh();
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
                    if ui.button("↑").clicked() {
                        self.active_remote = remote;
                        if remote {
                            self.send(Action::Remote(child(&path, "..")));
                        } else if let Some(p) = self.local.parent() {
                            self.send(Action::Local(p.into()));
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
                    ui.label(path);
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
                let mut open = None;
                egui::ScrollArea::vertical().id_salt(side).show_rows(
                    ui,
                    22.,
                    entries.len(),
                    |ui, rows| {
                        for i in rows {
                            let e = &entries[i];
                            let label = if e.dir {
                                format!("▸ {}", e.name.to_string_lossy())
                            } else {
                                e.name.to_string_lossy().into_owned()
                            };
                            let row = ui
                                .selectable_label(*selected == Some(i), label)
                                .on_hover_text(format!("{} B", e.size));
                            if row.clicked() {
                                self.active_remote = remote;
                                *selected = Some(i);
                            }
                            if row.double_clicked() && e.dir {
                                open = Some(e.name.clone());
                            }
                        }
                    },
                );
                if let Some(name) = open {
                    if remote {
                        self.send(Action::Remote(child(
                            &self.remote.path,
                            &name.to_string_lossy(),
                        )));
                    } else {
                        self.send(Action::Local(self.local.join(name)));
                    }
                }
            }
        });
    }
}
