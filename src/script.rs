//! Non-interactive scripts use a separate channel on the authenticated SSH session.
use crate::{session::Session, ssh, terminal::Terminal};
use anyhow::{Context, Result, anyhow, bail};
use eframe::egui;
use parking_lot::Mutex;
use russh::ChannelMsg;
use std::{
    io::{BufRead, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncWriteExt, BufWriter},
    runtime::Handle,
    sync::oneshot,
    time::Instant,
};

const PREVIEW: u64 = 1024 * 1024;
const PAGE: u64 = 8 * 1024;
const REFRESH: Duration = Duration::from_millis(120);

#[derive(Clone, Copy, Default, PartialEq)]
enum Shell {
    #[default]
    Sh,
    Bash,
}

impl Shell {
    fn command(self) -> &'static str {
        match self {
            Self::Sh => "sh -s",
            Self::Bash => "bash -s",
        }
    }
}

enum Source {
    Text(String),
    File(PathBuf),
}

impl Source {
    async fn input(
        self,
        session: &Session,
    ) -> Result<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
        match self {
            Self::Text(mut body) => {
                if body.starts_with('\u{feff}') {
                    body.drain(..3);
                }
                if body.contains("\r\n") {
                    body = body.replace("\r\n", "\n");
                }
                Ok(Box::new(std::io::Cursor::new(body.into_bytes())))
            }
            Self::File(path) => {
                let stop = session.stop.clone();
                let file = tokio::task::spawn_blocking(move || {
                    // Validate the complete source before opening an exec channel.
                    // The anonymous snapshot isolates the run from concurrent edits.
                    anyhow::ensure!(path.metadata()?.is_file(), "请选择普通脚本文件");
                    let mut src = std::io::BufReader::new(std::fs::File::open(path)?);
                    let mut dst = std::io::BufWriter::new(tempfile::tempfile()?);
                    let mut line = String::new();
                    let mut first = true;
                    while src.read_line(&mut line)? != 0 {
                        anyhow::ensure!(!stop.is_cancelled(), "连接已关闭");
                        let text = if first {
                            line.strip_prefix('\u{feff}').unwrap_or(&line)
                        } else {
                            &line
                        };
                        if let Some(text) = text.strip_suffix("\r\n") {
                            dst.write_all(text.as_bytes())?;
                            dst.write_all(b"\n")?;
                        } else {
                            dst.write_all(text.as_bytes())?;
                        }
                        line.clear();
                        first = false;
                    }
                    let mut file = dst.into_inner()?;
                    file.rewind()?;
                    Ok::<_, anyhow::Error>(file)
                })
                .await?
                .context("读取 UTF-8 脚本失败")?;
                Ok(Box::new(tokio::fs::File::from_std(file)))
            }
        }
    }
}

struct Log {
    file: NamedTempFile,
    length: AtomicU64,
    result: Mutex<Option<String>>,
    visible: AtomicBool,
}

impl Log {
    fn start(
        rt: &Handle,
        session: &Session,
        conn: ssh::Connection,
        shell: Shell,
        source: Source,
    ) -> Result<Arc<Self>> {
        let file = NamedTempFile::new().context("创建脚本日志失败")?;
        let output = tokio::fs::File::from_std(file.reopen()?);
        let log = Arc::new(Self {
            file,
            length: 0.into(),
            result: Mutex::new(None),
            visible: true.into(),
        });
        let job = log.clone();
        let session = session.clone();
        rt.spawn(async move {
            let mut sink = Output {
                file: BufWriter::with_capacity(128 * 1024, output),
                written: 0,
                error: None,
                dirty: false,
            };
            let result = tokio::select! {
                biased;
                status = execute(&conn, shell, source, &mut sink, &job, &session) => status,
                _ = session.stop.cancelled() => Err(anyhow!("连接中断，远端状态未知")),
            };
            sink.flush(&job).await;
            let mut summary = result.unwrap_or_else(|e| format!("{e:#}"));
            if let Some(error) = sink.error {
                summary.push_str(&format!(" · 日志不完整：{error}"));
            }
            *job.result.lock() = Some(summary);
            job.repaint(&session);
        });
        Ok(log)
    }

    fn repaint(&self, session: &Session) {
        if self.visible.load(Ordering::Relaxed) && *session.foreground.read() {
            session.ui.request_repaint();
        }
    }

    fn read(&self, start: u64, end: u64) -> Result<String> {
        let mut f = self.file.reopen()?;
        // Read across both page boundaries so a UTF-8 scalar appears on exactly one page.
        let from = start.saturating_sub(3);
        let until = (end + 3).min(self.length.load(Ordering::Acquire));
        f.seek(SeekFrom::Start(from))?;
        let mut bytes = vec![0; (until - from) as usize];
        f.read_exact(&mut bytes)?;
        let boundary = |at: u64| {
            let at = (at - from) as usize;
            for prev in at.saturating_sub(3)..at {
                let width = match bytes[prev] {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => continue,
                };
                if prev + width > at
                    && bytes
                        .get(prev..prev + width)
                        .is_some_and(|s| std::str::from_utf8(s).is_ok())
                {
                    return prev + width;
                }
            }
            at
        };
        Ok(String::from_utf8_lossy(&bytes[boundary(start)..boundary(end)]).into_owned())
    }

    fn save(&self, dest: &Path) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(dest.parent().context("缺少目标目录")?)?;
        std::io::copy(&mut self.file.reopen()?, &mut tmp)?;
        tmp.flush()?;
        tmp.persist(dest)?;
        Ok(())
    }
}

struct Output {
    file: BufWriter<tokio::fs::File>,
    written: u64,
    error: Option<std::io::Error>,
    dirty: bool,
}

impl Output {
    async fn write(&mut self, bytes: &[u8]) {
        if self.error.is_some() {
            return;
        }
        match self.file.write_all(bytes).await {
            Ok(()) => {
                self.written += bytes.len() as u64;
                self.dirty = true;
            }
            Err(e) => self.error = Some(e),
        }
    }

    async fn flush(&mut self, log: &Log) {
        self.dirty = false;
        if self.error.is_none() {
            match self.file.flush().await {
                Ok(()) => {
                    log.length.store(self.written, Ordering::Release);
                }
                Err(e) => self.error = Some(e),
            }
        }
        if self.error.is_some()
            && let Ok(m) = self.file.get_ref().metadata().await
        {
            log.length.store(m.len(), Ordering::Release);
        }
    }
}

async fn execute(
    conn: &ssh::Connection,
    shell: Shell,
    source: Source,
    output: &mut Output,
    log: &Log,
    session: &Session,
) -> Result<String> {
    let mut input = source.input(session).await?;
    let channel = conn
        .channel_open_session()
        .await
        .context("打开脚本通道失败")?;
    channel
        .exec(true, shell.command())
        .await
        .context("发送脚本执行请求失败")?;
    let (mut rx, tx) = channel.split();
    let send = async {
        let mut writer = tx.make_writer();
        let copied = tokio::io::copy(&mut input, &mut writer).await;
        tx.eof().await?;
        copied?;
        anyhow::Ok(())
    };
    tokio::pin!(send);
    let mut sent = None;
    let mut exit = None;
    let mut refresh = Instant::now();
    loop {
        tokio::select! {
            result = &mut send, if sent.is_none() => sent = Some(result),
            _ = tokio::time::sleep_until(refresh), if output.dirty => {
                output.flush(log).await;
                log.repaint(session);
                refresh = Instant::now() + REFRESH;
            }
            msg = rx.wait() => match msg {
                Some(ChannelMsg::Data{data} | ChannelMsg::ExtendedData{data, ..}) => output.write(&data).await,
                Some(ChannelMsg::ExitStatus{exit_status}) => exit = Some(format!("退出码 {exit_status}")),
                Some(ChannelMsg::ExitSignal{signal_name, error_message, ..}) => exit = Some(format!("终止信号 {signal_name:?} {error_message}")),
                Some(ChannelMsg::Failure | ChannelMsg::OpenFailure(_)) => bail!("服务器拒绝执行脚本"),
                Some(ChannelMsg::Close) | None => break,
                _ => (),
            }
        }
    }
    if let Some(exit) = exit {
        return Ok(exit);
    }
    if let Some(Err(e)) = sent {
        return Err(e.context("下发中断，远端状态未知"));
    }
    bail!("连接中断，远端状态未知")
}

type DiskResult<T> = oneshot::Receiver<Result<T>>;

fn disk<T: Send + 'static>(
    rt: &Handle,
    ctx: &egui::Context,
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> DiskResult<T> {
    let (tx, rx) = oneshot::channel();
    let ctx = ctx.clone();
    rt.spawn_blocking(move || {
        let _ = tx.send(f());
        ctx.request_repaint();
    });
    rx
}

fn take_result<T>(pending: &mut Option<DiskResult<T>>) -> Option<Result<T>> {
    match pending.as_mut()?.try_recv() {
        Ok(value) => {
            *pending = None;
            Some(value)
        }
        Err(oneshot::error::TryRecvError::Empty) => None,
        Err(_) => {
            *pending = None;
            Some(Err(anyhow!("文件任务已结束")))
        }
    }
}

#[derive(Default)]
struct Viewer {
    full: bool,
    offset: Option<u64>,
    requested: Option<(u64, u64)>,
    displayed: (u64, u64),
    text: String,
    read: Option<DiskResult<String>>,
    save: Option<DiskResult<()>>,
}

impl Viewer {
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        log: &Arc<Log>,
        rt: &Handle,
        message: &mut String,
    ) -> bool {
        let result = log.result.lock().clone();
        let length = log.length.load(Ordering::Acquire);
        let min = if self.full {
            0
        } else {
            length.saturating_sub(PREVIEW)
        };
        let mut start = self
            .offset
            .unwrap_or_else(|| length.saturating_sub(PAGE))
            .clamp(min, length);
        let close = ui
            .horizontal_wrapped(|ui| {
                ui.label(result.as_deref().unwrap_or("运行中…"));
                if ui.selectable_label(self.full, "完整日志").clicked() {
                    self.full = !self.full;
                    self.offset = self.full.then_some(0);
                }
                if ui
                    .add_enabled(start > min, egui::Button::new("上一页"))
                    .clicked()
                {
                    self.offset = Some(start.saturating_sub(PAGE).max(min));
                }
                if ui
                    .add_enabled(start + PAGE < length, egui::Button::new("下一页"))
                    .clicked()
                {
                    self.offset = Some(start + PAGE);
                }
                if ui.small_button("跟随末尾").clicked() {
                    self.offset = None;
                }
                if ui
                    .add_enabled(
                        result.is_some() && self.save.is_none(),
                        egui::Button::new("另存完整输出…"),
                    )
                    .clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_file_name("script.log")
                        .save_file()
                {
                    let log = log.clone();
                    self.save = Some(disk(rt, ui.ctx(), move || log.save(&path)));
                }
                ui.add_enabled(
                    result.is_some() && self.save.is_none(),
                    egui::Button::new("关闭结果"),
                )
                .clicked()
            })
            .inner;
        if let Some(result) = take_result(&mut self.save) {
            *message = result
                .map(|()| "输出已保存".into())
                .unwrap_or_else(|e| format!("保存失败 · {e:#}"));
        }
        let min = if self.full {
            0
        } else {
            length.saturating_sub(PREVIEW)
        };
        start = self
            .offset
            .unwrap_or_else(|| length.saturating_sub(PAGE))
            .clamp(min, length);
        let end = (start + PAGE).min(length);
        if let Some(result) = take_result(&mut self.read) {
            match result {
                Ok(text) => {
                    self.text = text;
                    self.displayed = self.requested.unwrap_or_default();
                }
                Err(e) => *message = format!("读取日志失败 · {e:#}"),
            }
        }
        if self.read.is_none() && length != 0 && self.requested != Some((start, end)) {
            let log = log.clone();
            self.read = Some(disk(rt, ui.ctx(), move || log.read(start, end)));
            self.requested = Some((start, end));
        }
        let (shown_start, shown_end) = self.displayed;
        ui.weak(format!(
            "输出 {length} B · 显示 {shown_start}–{shown_end} B"
        ));
        egui::ScrollArea::vertical()
            .id_salt("script-output")
            .max_height(125.)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&self.text).monospace())
                        .selectable(true)
                        .wrap(),
                );
            });
        close
    }
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    shell: Shell,
    body: String,
    path: Option<PathBuf>,
    job: Option<(Arc<Log>, Viewer)>,
    message: String,
}

impl Panel {
    pub fn has_result(&self) -> bool {
        self.job.is_some()
    }

    pub fn visibility(&self) {
        if let Some((log, _)) = &self.job {
            log.visible.store(self.open, Ordering::Relaxed);
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        term: &Terminal,
        target: String,
        session: &Session,
        live: bool,
        rt: &Handle,
    ) {
        egui::ScrollArea::vertical()
            .id_salt("script-panel")
            .max_height((ui.available_height() * 0.62).max(75.))
            .show(ui, |ui| {
                ui.label(format!("脚本执行 · {target}"));
                if let Some((log, viewer)) = &mut self.job {
                    if viewer.show(ui, log, rt, &mut self.message) {
                        self.job = None;
                        self.message.clear();
                    }
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.selectable_value(&mut self.shell, Shell::Sh, "sh");
                        ui.selectable_value(&mut self.shell, Shell::Bash, "bash");
                        if ui.button("选择本地脚本…").clicked()
                            && let Some(path) = rfd::FileDialog::new().pick_file()
                        {
                            self.path = Some(path);
                            self.message.clear();
                        }
                        if ui
                            .add_enabled(
                                live && (self.path.is_some() || !self.body.is_empty()),
                                egui::Button::new("执行"),
                            )
                            .clicked()
                        {
                            self.message.clear();
                            let source = match &self.path {
                                Some(path) => Source::File(path.clone()),
                                None => Source::Text(self.body.clone()),
                            };
                            let connection = term.connection.lock().clone();
                            let result = connection
                                .context("SSH 已断开")
                                .and_then(|conn| Log::start(rt, session, conn, self.shell, source));
                            match result {
                                Ok(log) => self.job = Some((log, Viewer::default())),
                                Err(e) => self.message = format!("{e:#}"),
                            }
                        }
                    });
                    if let Some(path) = &self.path {
                        if ui
                            .horizontal(|ui| {
                                ui.label(path.display().to_string());
                                ui.small_button("改用粘贴脚本").clicked()
                            })
                            .inner
                        {
                            self.path = None;
                        }
                    } else {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.body)
                                .code_editor()
                                .desired_rows(3)
                                .desired_width(f32::INFINITY)
                                .hint_text("粘贴 Shell 脚本"),
                        );
                    }
                }
                if !self.message.is_empty() {
                    ui.label(&self.message);
                }
            });
        ui.separator();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn pages_join_cleanly_across_multibyte_boundaries_and_logs_are_removed() -> Result<()> {
        let mut log = Log {
            file: NamedTempFile::new()?,
            length: 0.into(),
            result: Mutex::new(None),
            visible: false.into(),
        };
        let data = "中🙂文𠀀h".repeat(4000);
        log.file.write_all(data.as_bytes())?;
        log.length.store(data.len() as u64, Ordering::Release);
        let mut preview = String::new();
        for start in (0..data.len() as u64).step_by(PAGE as usize) {
            preview.push_str(&log.read(start, (start + PAGE).min(data.len() as u64))?);
        }
        assert_eq!(preview, data);
        let path = log.file.path().to_owned();
        drop(log);
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_file_source_is_rejected_before_execution() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        file.write_all(b"echo first\n\xff")?;
        let session = Session::new(&Default::default()).0;
        assert!(
            Source::File(file.path().into())
                .input(&session)
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn full_disk_marks_output_incomplete() -> Result<()> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .await?;
        let log = Log {
            file: NamedTempFile::new()?,
            length: 0.into(),
            result: Mutex::new(None),
            visible: false.into(),
        };
        let mut sink = Output {
            file: BufWriter::new(file),
            written: 0,
            error: None,
            dirty: false,
        };
        sink.write(b"first output").await;
        sink.flush(&log).await;
        assert_eq!(
            sink.error.as_ref().and_then(|e| e.raw_os_error()),
            Some(rustix::io::Errno::NOSPC.raw_os_error())
        );
        assert_eq!(log.length.load(Ordering::Acquire), 0);
        Ok(())
    }

    async fn result(log: &Log) -> Result<String> {
        Ok(tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                if let Some(s) = &*log.result.lock() {
                    return s.clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?)
    }

    #[tokio::test]
    #[ignore = "requires a loopback SSH test account with sh and bash"]
    async fn script_exec_duplex_complete_output_and_disconnect() -> Result<()> {
        let session = crate::live_tests::test_session();
        let conn = ssh::connect(&crate::live_tests::ssh_login()?, None, &session).await?;
        let rt = Handle::current();
        let sh = "printf '中文 stdout\\n'; printf 'stderr\\n' >&2; exit 7";
        let small = Log::start(
            &rt,
            &session,
            conn.clone(),
            Shell::Sh,
            Source::Text(sh.into()),
        )?;
        assert_eq!(result(&small).await?, "退出码 7");
        let text = std::fs::read_to_string(small.file.path())?;
        assert!(text.contains("中文 stdout\n") && text.contains("stderr\n"));

        // Fill the inbound window before the shell reads the remaining source.
        let mut script = String::from("head -c 104857600 /dev/zero\n");
        for _ in 0..24000 {
            script.push_str("# a block of script input to keep sending while output is read\n");
        }
        script.push_str("printf 'END'\n");
        let mut file = NamedTempFile::new()?;
        file.write_all(b"\xef\xbb\xbf")?;
        file.write_all(script.replace('\n', "\r\n").as_bytes())?;
        let big = Log::start(
            &rt,
            &session,
            conn.clone(),
            Shell::Bash,
            Source::File(file.path().into()),
        )?;
        assert_eq!(result(&big).await?, "退出码 0");
        assert_eq!(big.length.load(Ordering::Acquire), 104857603);
        let dir = tempfile::tempdir()?;
        let copy = dir.path().join("saved.log");
        big.save(&copy)?;
        let mut saved = std::io::BufReader::new(std::fs::File::open(copy)?);
        let mut count = 0;
        while count < 104857600 {
            let buf = saved.fill_buf()?;
            let size = buf.len().min(104857600 - count);
            assert!(size > 0 && buf[..size].iter().all(|b| *b == 0));
            saved.consume(size);
            count += size;
        }
        let mut end = String::new();
        saved.read_to_string(&mut end)?;
        assert_eq!(end, "END");
        let interrupted = Log::start(
            &rt,
            &session,
            conn.clone(),
            Shell::Sh,
            Source::Text("printf ready; sleep 2".into()),
        )?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while interrupted.length.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        conn.disconnect(russh::Disconnect::ByApplication, "fixture disconnect", "")
            .await?;
        assert!(result(&interrupted).await?.contains("远端状态未知"));
        Ok(())
    }
}
