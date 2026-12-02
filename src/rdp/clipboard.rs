use super::{Command, Desktop};
use crate::session::{Progress, Session};
use anyhow::{Context, Result, bail, ensure};
use arboard::{Clipboard, ImageData};
use crossbeam_channel::Receiver;
use image::{
    DynamicImage, ImageDecoder, ImageEncoder,
    codecs::bmp::{BmpDecoder, BmpEncoder},
};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Weak},
    time::Duration,
};
use tempfile::TempDir;

pub(crate) const FILE_LIMIT: u64 = 50 * 1024 * 1024;
const CHUNK: u32 = 256 * 1024;
const DESCRIPTOR: usize = 592;
const FILE_FORMAT: u32 = 0xc001;
const OK: u32 = 1;
const FAIL: u32 = 2;

#[derive(Default)]
pub(super) struct Packet {
    pub op: u32,
    pub id: u32,
    pub index: u32,
    pub flags: u32,
    pub offset: u64,
    pub count: u32,
    pub data: Vec<u8>,
    pub delivered: Option<(Progress, u64)>,
}
pub(super) enum ClipEvent {
    Wire(Packet),
    Refresh(bool),
    Activate,
    Reset(crossbeam_channel::Sender<()>),
}

// Keep ownership of the native clipboard and staged paths after disconnect.
static SYSTEM: LazyLock<Mutex<Option<Clipboard>>> = LazyLock::new(Default::default);
// A passive refresh in a different desktop must not advertise another host's clipboard.
type ClipboardOrigin = (Weak<parking_lot::RwLock<bool>>, u64);
static LAST_REMOTE: Mutex<Option<ClipboardOrigin>> = Mutex::new(None);
static STAGED: Mutex<Option<std::sync::Arc<TempDir>>> = Mutex::new(None);
fn system<T>(f: impl FnOnce(&mut Clipboard) -> Result<T>) -> Result<T> {
    let mut slot = SYSTEM.lock();
    if slot.is_none() {
        *slot = Some(Clipboard::new()?);
    }
    f(slot.as_mut().context("无法打开系统剪贴板")?)
}

pub(crate) fn safe_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.ends_with([' ', '.'])
            && !name
                .chars()
                .any(|c| c.is_control() || r#"/\:*?"<>|"#.contains(c)),
        "不安全的文件名 {name:?}"
    );
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()),
        "无法跨平台保存文件名 {name:?}"
    );
    Ok(())
}

#[derive(Default)]
struct Ranges(Vec<(u64, u64)>);
impl Ranges {
    fn add(&mut self, start: u64, end: u64) -> u64 {
        self.0.push((start, end));
        self.0.sort_unstable();
        let mut n = 0;
        for i in 0..self.0.len() {
            let (lo, hi) = self.0[i];
            if n > 0 && self.0[n - 1].1 >= lo {
                self.0[n - 1].1 = self.0[n - 1].1.max(hi);
            } else {
                self.0[n] = (lo, hi);
                n += 1;
            }
        }
        self.0.truncate(n);
        self.0.iter().map(|(a, b)| b - a).sum()
    }
}

struct LocalFile {
    path: PathBuf,
    name: String,
    file: File,
    size: u64,
    ranges: Ranges,
    task: Option<Progress>,
}
enum Local {
    Empty,
    Text(String),
    Image(ImageData<'static>),
    Files(Vec<LocalFile>),
}
impl Local {
    fn kind(&self) -> u32 {
        match self {
            Self::Empty => 0,
            Self::Text(_) => 1,
            Self::Image(_) => 2,
            Self::Files(_) => 3,
        }
    }
}

fn file_name(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .context("无效的文件名")?;
    safe_name(name)?;
    ensure!(name.encode_utf16().count() < 260, "剪贴板文件名过长");
    Ok(name.to_owned())
}
fn open_local(paths: Vec<PathBuf>) -> Result<Vec<LocalFile>> {
    paths
        .into_iter()
        .map(|path| {
            let name = file_name(&path)?;
            ensure!(path.is_file(), "请选择普通文件 · {name}");
            let file = File::open(&path)?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= FILE_LIMIT,
                "{name} 超过剪贴板单文件 50 MiB 上限，请使用文件面板"
            );
            Ok(LocalFile {
                path,
                name,
                file,
                size: meta.len(),
                ranges: Default::default(),
                task: None,
            })
        })
        .collect()
}
fn local_clip() -> Result<(Local, u64)> {
    system(|cb| {
        let local = if let Ok(paths) = cb.get().file_list()
            && !paths.is_empty()
        {
            Local::Files(open_local(paths)?)
        } else if let Ok(image) = cb.get_image() {
            Local::Image(image)
        } else if let Ok(s) = cb.get_text() {
            Local::Text(s)
        } else {
            Local::Empty
        };
        snapshot(local)
    })
}
fn snapshot(local: Local) -> Result<(Local, u64)> {
    let mut hash = DefaultHasher::new();
    local.kind().hash(&mut hash);
    match &local {
        Local::Text(text) => text.hash(&mut hash),
        Local::Image(image) => {
            image.width.hash(&mut hash);
            image.height.hash(&mut hash);
            image.bytes.hash(&mut hash);
        }
        Local::Files(files) => {
            for f in files {
                f.path.hash(&mut hash);
                f.size.hash(&mut hash);
                f.file.metadata()?.modified().ok().hash(&mut hash);
            }
        }
        Local::Empty => (),
    }
    Ok((local, hash.finish()))
}
fn field(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}
fn descriptors(files: &[LocalFile]) -> Vec<u8> {
    let mut out = (files.len() as u32).to_le_bytes().to_vec();
    for f in files {
        let mut d = [0u8; DESCRIPTOR];
        d[..4].copy_from_slice(&0x44u32.to_le_bytes()); // FD_ATTRIBUTES | FD_FILESIZE
        d[36..40].copy_from_slice(&0x80u32.to_le_bytes());
        d[68..72].copy_from_slice(&(f.size as u32).to_le_bytes());
        for (i, u) in f.name.encode_utf16().enumerate() {
            d[72 + i * 2..74 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&d);
    }
    out
}

struct RemoteFile {
    index: u32,
    name: String,
    size: Option<u64>,
}
fn parse_files(data: &[u8]) -> Result<VecDeque<RemoteFile>> {
    ensure!(
        data.len() >= 4
            && (data.len() - 4).is_multiple_of(DESCRIPTOR)
            && (data.len() - 4) / DESCRIPTOR == field(data, 0) as usize,
        "无效的 RDP 文件列表"
    );
    data[4..]
        .as_chunks::<DESCRIPTOR>()
        .0
        .iter()
        .enumerate()
        .map(|(index, d)| {
            ensure!(field(d, 36) & 0x10 == 0, "剪贴板支持普通文件，请按文件选择");
            let units: Vec<_> = d[72..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .take_while(|c| *c != 0)
                .collect();
            let name = String::from_utf16(&units)?;
            safe_name(&name)?;
            let size = (field(d, 0) & 0x40 != 0)
                .then(|| (u64::from(field(d, 64)) << 32) | u64::from(field(d, 68)));
            ensure!(
                size.is_none_or(|s| s <= FILE_LIMIT),
                "{name} 超过剪贴板单文件 50 MiB 上限"
            );
            Ok(RemoteFile {
                index: index as u32,
                name,
                size,
            })
        })
        .collect()
}
struct Download {
    dir: TempDir,
    files: VecDeque<RemoteFile>,
    paths: Vec<PathBuf>,
    current: Option<(File, Progress)>,
    staged: Vec<Progress>,
    offset: u64,
    stream: u32,
}
#[derive(Default)]
struct ClipState {
    local: Option<(Local, u64)>,
    pending: Option<(u32, u32)>,
    next_offer: Option<(u32, u32)>,
    deferred: Option<(Local, Option<TempDir>)>,
    last_staged: Option<std::sync::Arc<TempDir>>,
    stale: bool,
    incoming: Option<Download>,
    sequence: u32,
    ready: bool,
}
impl ClipState {
    fn interrupt_files(&mut self, why: &str) {
        if let Some(d) = self.incoming.take() {
            if let Some((_, task)) = d.current {
                task.finish(why);
            }
            for task in d.staged {
                task.finish(why);
            }
        }
    }
    fn clear_source(&mut self) {
        if let Some((Local::Files(files), _)) = self.local.take() {
            for f in files {
                if let Some(t) = f.task {
                    t.finish("剪贴板已更换");
                }
            }
        }
    }
    fn refresh(&mut self, d: &Desktop, s: &Session, force: bool, explicit: bool) -> Result<()> {
        if !self.ready {
            return Ok(());
        }
        if !*s.foreground.read() {
            if force {
                d.push(Command::Clip(Packet::default()));
            }
            return Ok(());
        }
        let result = local_clip();
        let visible = s.foreground.read();
        if !*visible {
            if force {
                d.push(Command::Clip(Packet::default()));
            }
            return Ok(());
        }
        let (local, hash) = match result {
            Ok(pair) => pair,
            Err(e) => {
                self.clear_source();
                d.push(Command::Clip(Packet::default()));
                return Err(e);
            }
        };
        if !explicit
            && LAST_REMOTE.lock().as_ref().is_some_and(|(owner, last)| {
                *last == hash && !owner.ptr_eq(&std::sync::Arc::downgrade(&s.foreground))
            })
        {
            if force {
                d.push(Command::Clip(Packet::default()));
            }
            return Ok(());
        }
        if !force && self.local.as_ref().is_some_and(|(_, h)| *h == hash) {
            if let Some((Local::Files(files), _)) = &self.local {
                let mut reoffer = false;
                for file in files {
                    if let Some(task) = &file.task
                        && task.cancel.is_cancelled()
                        && (explicit || !task.is_finished())
                    {
                        task.finish("已取消");
                        reoffer = true;
                    }
                }
                if reoffer {
                    d.push(Command::Clip(Packet {
                        id: 3,
                        ..Default::default()
                    }));
                }
            }
            return Ok(());
        }
        self.interrupt_files("剪贴板已更换");
        self.stale = self.pending.is_some();
        self.next_offer = None;
        self.clear_source();
        let kind = local.kind();
        self.local = Some((local, hash));
        d.push(Command::Clip(Packet {
            id: kind,
            ..Default::default()
        }));
        Ok(())
    }
    fn request(&mut self, d: &Desktop, offer: (u32, u32)) {
        self.stale = false;
        if offer.0 == 0 {
            return;
        }
        self.pending = Some(offer);
        d.push(Command::Clip(Packet {
            op: 1,
            id: offer.1,
            ..Default::default()
        }));
    }
    fn wire(&mut self, d: &Desktop, s: &Session, p: Packet) -> Result<()> {
        match p.op {
            0 => {
                self.ready = true;
                self.refresh(d, s, true, false)?;
            }
            1 => {
                self.interrupt_files("远端剪贴板已更换");
                self.deferred = None;
                if self.pending.is_some() || !*s.foreground.read() {
                    self.stale = self.pending.is_some();
                    self.next_offer = Some((p.flags, p.id));
                } else {
                    self.next_offer = None;
                    self.request(d, (p.flags, p.id));
                }
            }
            2 => {
                let result = self.format_data(p.id);
                d.push(Command::Clip(Packet {
                    op: 2,
                    flags: if result.is_ok() { OK } else { FAIL },
                    data: result.unwrap_or_default(),
                    ..Default::default()
                }));
            }
            3 => {
                let Some((kind, _)) = self.pending.take() else {
                    return Ok(());
                };
                if !self.stale {
                    ensure!(p.flags & OK != 0, "远端拒绝剪贴板数据请求");
                    self.receive(kind, p.data, d, s)?;
                }
                if *s.foreground.read()
                    && let Some(next) = self.next_offer.take()
                {
                    self.request(d, next);
                }
            }
            4 => match self.serve_range(&p, s) {
                Ok(response) => d.push(Command::Clip(response)),
                Err(e) => {
                    if let Some((Local::Files(files), _)) = &self.local
                        && let Some(task) =
                            files.get(p.index as usize).and_then(|f| f.task.as_ref())
                    {
                        task.finish(format!("发送失败 · {e}"));
                    }
                    d.push(Command::Clip(Packet {
                        op: 4,
                        id: p.id,
                        flags: FAIL,
                        ..Default::default()
                    }));
                    return Err(e);
                }
            },
            5 => self.receive_chunk(p, d, s)?,
            6 => bail!("远端拒绝剪贴板格式"),
            _ => (),
        }
        Ok(())
    }
    fn format_data(&self, id: u32) -> Result<Vec<u8>> {
        match (id, self.local.as_ref().map(|v| &v.0)) {
            (13, Some(Local::Text(text))) => Ok(text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()),
            (8, Some(Local::Image(image))) => {
                let mut bmp = Vec::new();
                // CF_DIB readers including xrdp expect a 40-byte BITMAPINFOHEADER.
                let rgb: Vec<u8> = image
                    .bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|pixel| pixel[..3].iter().copied())
                    .collect();
                BmpEncoder::new(&mut bmp).write_image(
                    &rgb,
                    image.width as u32,
                    image.height as u32,
                    image::ExtendedColorType::Rgb8,
                )?;
                // xrdp 0.9.24 prepends a 14-byte BMP header but publishes
                // the original DIB length. Unreferenced tail padding preserves
                // its last scanline; standard readers use biSizeImage.
                bmp.resize(bmp.len() + 14, 0);
                Ok(bmp.split_off(14))
            }
            (FILE_FORMAT, Some(Local::Files(files))) => {
                for file in files {
                    if let Some(task) = &file.task
                        && task.cancel.is_cancelled()
                    {
                        task.finish("已取消");
                    }
                }
                Ok(descriptors(files))
            }
            _ => bail!("剪贴板格式已变更"),
        }
    }
    fn serve_range(&mut self, p: &Packet, s: &Session) -> Result<Packet> {
        let Some((Local::Files(files), _)) = self.local.as_mut() else {
            bail!("源文件已变更");
        };
        let f = files.get_mut(p.index as usize).context("无效的文件序号")?;
        ensure!(f.file.metadata()?.len() == f.size, "源文件大小已变更");
        ensure!(
            p.flags == 1 || (p.flags == 2 && p.offset <= f.size),
            "无效的文件请求范围"
        );
        let starts_file = p.flags == 1 || p.offset == 0;
        if let Some(previous) = &f.task {
            if previous.cancel.is_cancelled() {
                if !previous.is_finished() {
                    previous.finish("已取消");
                    ensure!(
                        p.flags == 1 || (starts_file && !f.ranges.0.is_empty()),
                        "文件发送已取消"
                    );
                }
                ensure!(starts_file, "文件发送已取消");
            }
            if starts_file && previous.is_finished() {
                f.task = None;
                f.ranges = Ranges::default();
            }
        }
        let task = f
            .task
            .get_or_insert_with(|| Progress::new(s, format!("发送 · {}", f.name), f.size));
        if p.flags == 1 {
            return Ok(Packet {
                op: 4,
                id: p.id,
                flags: OK,
                data: f.size.to_le_bytes().to_vec(),
                delivered: (f.size == 0).then(|| (task.clone(), 0)),
                ..Default::default()
            });
        }
        let n = (f.size - p.offset).min(u64::from(p.count)) as usize;
        f.file.seek(SeekFrom::Start(p.offset))?;
        let mut bytes = vec![0; n];
        f.file.read_exact(&mut bytes)?;
        let done = f.ranges.add(p.offset, p.offset + n as u64);
        Ok(Packet {
            op: 4,
            id: p.id,
            flags: OK,
            data: bytes,
            delivered: Some((task.clone(), done)),
            ..Default::default()
        })
    }
    fn receive(&mut self, kind: u32, data: Vec<u8>, d: &Desktop, s: &Session) -> Result<()> {
        let published = match kind {
            1 => {
                ensure!(data.len().is_multiple_of(2), "无效的 Unicode 剪贴板");
                let units: Vec<_> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .take_while(|u| *u != 0)
                    .collect();
                let text = String::from_utf16_lossy(&units);
                Local::Text(text)
            }
            2 => {
                let decoder = BmpDecoder::new_without_file_header(Cursor::new(data))?;
                let (w, h) = decoder.dimensions();
                ensure!(
                    u64::from(w) * u64::from(h) <= 32 * 1024 * 1024,
                    "剪贴板图片尺寸过大"
                );
                let img = DynamicImage::from_decoder(decoder)?.into_rgba8();
                let image = ImageData {
                    width: w as usize,
                    height: h as usize,
                    bytes: img.into_raw().into(),
                };
                Local::Image(image)
            }
            3 => {
                let files = parse_files(&data)?;
                if files.is_empty() {
                    return Ok(());
                }
                self.incoming = Some(Download {
                    dir: tempfile::Builder::new()
                        .prefix("zterm-clipboard-")
                        .tempdir()?,
                    files,
                    paths: vec![],
                    current: None,
                    staged: Vec::new(),
                    offset: 0,
                    stream: 0,
                });
                return self.next_chunk(d, s);
            }
            _ => return Ok(()),
        };
        self.publish(s, published, None)?;
        Ok(())
    }
    fn publish(&mut self, s: &Session, value: Local, dir: Option<TempDir>) -> Result<bool> {
        let visible = s.foreground.read();
        if !*visible {
            // A transfer already in progress may finish in the background. Keep
            // its data with this desktop until it owns the clipboard again.
            self.deferred = Some((value, dir));
            return Ok(false);
        }
        let (value, hash) = snapshot(value)?;
        system(|cb| {
            match &value {
                Local::Text(text) => cb.set_text(text)?,
                Local::Image(image) => cb.set_image(ImageData {
                    width: image.width,
                    height: image.height,
                    bytes: (&*image.bytes).into(),
                })?,
                Local::Files(files) => cb
                    .set()
                    .file_list(&files.iter().map(|f| &f.path).collect::<Vec<_>>())?,
                Local::Empty => return Ok(()),
            }
            *LAST_REMOTE.lock() = Some((std::sync::Arc::downgrade(&s.foreground), hash));
            Ok(())
        })?;
        if let Some(dir) = dir {
            let dir = std::sync::Arc::new(dir);
            self.last_staged = Some(dir.clone());
            *STAGED.lock() = Some(dir);
        }
        self.clear_source();
        self.local = Some((value, hash));
        Ok(true)
    }
    fn activate(&mut self, d: &Desktop, s: &Session) -> Result<()> {
        if !*s.foreground.read() {
            return Ok(());
        }
        if let Some((value, dir)) = self.deferred.take() {
            self.publish(s, value, dir)?;
        }
        if self.pending.is_none()
            && let Some(next) = self.next_offer.take()
        {
            self.request(d, next);
        }
        Ok(())
    }
    fn next_chunk(&mut self, d: &Desktop, s: &Session) -> Result<()> {
        let dl = self.incoming.as_mut().context("没有接收任务")?;
        loop {
            let Some(f) = dl.files.front() else {
                let finished = self.incoming.take().context("接收任务已关闭")?;
                let result = open_local(finished.paths)
                    .and_then(|files| self.publish(s, Local::Files(files), Some(finished.dir)));
                for task in finished.staged {
                    task.finish(match &result {
                        Ok(true) => "已接收 · 可粘贴".into(),
                        Ok(false) => "已接收 · 切回主机后可粘贴".into(),
                        Err(e) => format!("失败 · {e}"),
                    });
                }
                result?;
                return Ok(());
            };
            self.sequence = self.sequence.wrapping_add(1);
            dl.stream = self.sequence;
            let mut request = Packet {
                op: 3,
                id: dl.stream,
                index: f.index,
                flags: 1,
                count: 8,
                ..Default::default()
            };
            if let Some(size) = f.size {
                if dl.current.is_none() {
                    let path = dl.dir.path().join(&f.name);
                    let output = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    dl.paths.push(path);
                    dl.current =
                        Some((output, Progress::new(s, format!("接收 · {}", f.name), size)));
                }
                if dl.offset == size {
                    if let Some((mut output, task)) = dl.current.take() {
                        output.flush()?;
                        dl.staged.push(task);
                    }
                    dl.files.pop_front();
                    dl.offset = 0;
                    continue;
                }
                request.flags = 2;
                request.offset = dl.offset;
                request.count = (size - dl.offset).min(CHUNK.into()) as u32;
            }
            d.push(Command::Clip(request));
            return Ok(());
        }
    }
    fn receive_chunk(&mut self, p: Packet, d: &Desktop, s: &Session) -> Result<()> {
        let Some(dl) = self.incoming.as_mut() else {
            return Ok(());
        };
        if p.id != dl.stream {
            return Ok(());
        }
        ensure!(p.flags & OK != 0, "远端读取文件失败");
        let f = dl.files.front_mut().context("无效的文件响应")?;
        if let Some(size) = f.size {
            ensure!(
                !p.data.is_empty()
                    && p.data.len() <= CHUNK as usize
                    && p.data.len() as u64 <= size - dl.offset,
                "远端返回了无效的文件数据"
            );
            let (file, task) = dl.current.as_mut().context("没有目标文件")?;
            ensure!(!task.cancel.is_cancelled(), "文件接收已取消");
            file.write_all(&p.data)?;
            dl.offset += p.data.len() as u64;
            task.update(dl.offset);
        } else {
            let size = u64::from_le_bytes(p.data.as_slice().try_into().context("无效的文件大小")?);
            ensure!(
                size <= FILE_LIMIT,
                "{} 超过剪贴板单文件 50 MiB 上限",
                f.name
            );
            f.size = Some(size);
        }
        self.next_chunk(d, s)
    }
}

pub(super) fn run(rx: Receiver<ClipEvent>, desktop: Weak<Desktop>, s: Session) {
    let mut state = ClipState::default();
    while !s.stop.is_cancelled() {
        let event = match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(e) => e,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        };
        let Some(d) = desktop.upgrade() else {
            break;
        };
        let result = match event {
            ClipEvent::Reset(reply) => {
                state.interrupt_files("桌面正在重连");
                state.clear_source();
                state = ClipState::default();
                let _ = reply.send(());
                Ok(())
            }
            ClipEvent::Wire(p) => state.wire(&d, &s, p),
            ClipEvent::Activate => state.activate(&d, &s),
            ClipEvent::Refresh(barrier) => {
                let result = state.refresh(&d, &s, false, barrier);
                if barrier {
                    d.push(Command::Synced);
                }
                result
            }
        };
        if let Err(e) = result {
            state.interrupt_files(&format!("失败 · {e}"));
            s.error(format!("剪贴板 · {e:#}"));
        }
    }
    state.interrupt_files("连接已关闭");
    state.clear_source();
}

pub(crate) fn set_paths(paths: &[PathBuf]) -> Result<()> {
    system(|cb| {
        cb.set().file_list(paths)?;
        LAST_REMOTE.lock().take();
        Ok(())
    })
}
pub(crate) fn set_text(text: String) -> Result<()> {
    system(|cb| {
        cb.set_text(text)?;
        LAST_REMOTE.lock().take();
        Ok(())
    })
}

pub(crate) fn release_staged() {
    STAGED.lock().take();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_new_paste_restarts_a_cancelled_file_from_zero() {
        let (session, _events) = Session::new(&Default::default());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.txt");
        std::fs::write(&path, b"abcdefgh").unwrap();
        let local = snapshot(Local::Files(open_local(vec![path]).unwrap())).unwrap();
        let mut state = ClipState {
            local: Some(local),
            ..Default::default()
        };
        let range = |id, offset| Packet {
            op: 4,
            id,
            index: 0,
            flags: 2,
            count: 4,
            offset,
            ..Default::default()
        };
        let (old, _) = state
            .serve_range(&range(1, 0), &session)
            .unwrap()
            .delivered
            .unwrap();
        old.cancel.cancel();
        assert!(state.serve_range(&range(2, 4), &session).is_err());
        let new = state.serve_range(&range(3, 0), &session).unwrap();
        assert_eq!(&new.data, b"abcd");
        let (task, n) = new.delivered.unwrap();
        assert!(!task.cancel.is_cancelled());
        assert_eq!(n, 4);
        assert_eq!(old.snapshot().1, "已取消");
        task.cancel.cancel();
        // A new paste may start at zero before the previous reader asks for another range.
        assert!(state.serve_range(&range(4, 0), &session).is_ok());
    }

    #[test]
    fn background_clipboard_keeps_completed_files_private_until_activation() {
        let (session, _events) = Session::new(&Default::default());
        session.set_foreground(false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfer.txt");
        std::fs::write(&path, b"complete").unwrap();
        let mut state = ClipState::default();
        assert!(
            !state
                .publish(
                    &session,
                    Local::Files(open_local(vec![path.clone()]).unwrap()),
                    Some(dir)
                )
                .unwrap()
        );
        assert!(state.local.is_none() && state.deferred.is_some() && path.exists());
    }

    #[test]
    fn duplicates_do_not_advance_progress() {
        let mut r = Ranges::default();
        assert_eq!(r.add(5, 10), 5);
        assert_eq!(r.add(7, 9), 5);
        assert_eq!(r.add(0, 6), 10);
    }
    #[test]
    fn descriptors_check_exact_limit_and_untrusted_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("报表.bin");
        File::create(&path).unwrap().set_len(FILE_LIMIT).unwrap();
        let files = open_local(vec![path.clone()]).unwrap();
        let mut data = descriptors(&files);
        assert_eq!(parse_files(&data).unwrap()[0].size, Some(FILE_LIMIT));
        data[72..76].copy_from_slice(&((FILE_LIMIT + 1) as u32).to_le_bytes());
        assert!(parse_files(&data).is_err());
        File::create(path.clone())
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert!(open_local(vec![path]).is_err());
        for name in ["../outside", "..\\outside", "/etc/file", "a:b", "COM1.txt"] {
            assert!(safe_name(name).is_err());
        }
    }
}
