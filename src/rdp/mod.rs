pub(crate) mod clipboard;
pub mod surface;
#[cfg(target_os = "linux")]
mod x11;
use crate::{
    session::{Event, Session},
    ssh,
};
use anyhow::{Context, Result, bail, ensure};
use clipboard::{ClipEvent, Packet};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr::NonNull,
    sync::Arc,
};
use surface::{Area, Surface};
use tokio::runtime::Handle;
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Zeroizing<String>,
    pub domain: String,
    pub share: Option<std::path::PathBuf>,
    pub size: [u16; 2],
}

#[repr(C)]
struct Options {
    host: *const c_char,
    user: *const c_char,
    password: *const c_char,
    domain: *const c_char,
    share: *const c_char,
    port: u16,
    width: u16,
    height: u16,
    tunnel: c_int,
}

unsafe extern "C" {
    fn z_new(state: *const c_void, opts: &Options) -> *mut c_void;
    fn z_free(ctx: *mut c_void);
    fn z_wake_new() -> *mut c_void;
    fn z_wake(handle: *mut c_void);
    fn z_wake_reset(handle: *mut c_void);
    fn z_wake_free(handle: *mut c_void);
    fn z_connect(ctx: *mut c_void) -> c_int;
    fn z_abort(ctx: *mut c_void);
    fn z_disconnect(ctx: *mut c_void);
    fn z_error(ctx: *mut c_void) -> *const c_char;
    fn z_reactivating(ctx: *mut c_void) -> c_int;
    fn z_dispatch(ctx: *mut c_void, wake: *mut c_void) -> c_int;
    fn z_key(ctx: *mut c_void, code: u16, down: c_int, repeat: c_int) -> c_int;
    fn z_mouse(ctx: *mut c_void, flags: u16, x: u16, y: u16) -> c_int;
    fn z_unicode(ctx: *mut c_void, unit: u16, down: c_int) -> c_int;
    fn z_resize(ctx: *mut c_void, w: u16, h: u16) -> c_int;
    fn z_clip_send(
        ctx: *mut c_void,
        op: u32,
        id: u32,
        index: u32,
        flags: u32,
        offset: u64,
        count: u32,
        data: *const u8,
        len: u32,
    ) -> c_int;
}

#[derive(Clone, Debug)]
pub enum Input {
    Mouse(u16, u16, u16),
    Key(u16, bool, bool),
    Text(String),
    Resize([u16; 2]),
    PasteBarrier,
}
enum Command {
    Input(Input),
    Clip(Packet),
    Synced,
}
struct Wake(NonNull<c_void>);
// SAFETY: WinPR events permit concurrent SetEvent/wait. The last Arc closes the handle.
unsafe impl Sync for Wake {}
unsafe impl Send for Wake {}
impl Drop for Wake {
    fn drop(&mut self) {
        unsafe { z_wake_free(self.0.as_ptr()) };
    }
}

pub struct Desktop {
    queue: Mutex<VecDeque<Command>>,
    wake: Wake,
    pub frame: Mutex<Surface>,
    #[cfg(target_os = "linux")]
    native_wake: Mutex<Option<Sender<()>>>,
    pub local_scaling: std::sync::atomic::AtomicBool,
    clip: Sender<ClipEvent>,
}
impl Desktop {
    fn push(&self, command: Command) {
        let mut q = self.queue.lock();
        if matches!(command, Command::Input(Input::Mouse(0x800, ..)))
            && matches!(q.back(), Some(Command::Input(Input::Mouse(0x800, ..))))
        {
            q.pop_back();
        }
        q.push_back(command);
        drop(q);
        // SAFETY: the handle lives as long as self.
        unsafe { z_wake(self.wake.0.as_ptr()) };
    }
    pub fn input(&self, input: Input) {
        self.push(Command::Input(input));
    }
    pub fn refresh_clipboard(&self) {
        let _ = self.clip.send(ClipEvent::Refresh(false));
    }
}

struct Bridge {
    desktop: Arc<Desktop>,
    session: Session,
    target: (String, u16),
    runtime: Handle,
    jump: Option<ssh::Connection>,
}

pub struct DesktopSession {
    pub desktop: Arc<Desktop>,
    stop: tokio_util::sync::CancellationToken,
    threads: Vec<std::thread::JoinHandle<()>>,
}
impl std::ops::Deref for DesktopSession {
    type Target = Desktop;
    fn deref(&self) -> &Desktop {
        &self.desktop
    }
}
impl Drop for DesktopSession {
    fn drop(&mut self) {
        self.stop.cancel();
        // FreeRDP and its TLS libraries must release their threads before
        // process-wide destructors run, including on immediate window close.
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

pub fn start(
    config: Config,
    via: Option<ssh::Login>,
    session: Session,
    runtime: &Handle,
) -> Result<DesktopSession> {
    // SAFETY: returns an owned WinPR event or NULL.
    let wake = Wake(NonNull::new(unsafe { z_wake_new() }).context("创建输入事件失败")?);
    let (tx, rx) = crossbeam_channel::unbounded();
    let desktop = Arc::new(Desktop {
        queue: Default::default(),
        frame: Default::default(),
        #[cfg(target_os = "linux")]
        native_wake: Default::default(),
        local_scaling: Default::default(),
        wake,
        clip: tx,
    });
    let weak = Arc::downgrade(&desktop);
    let clip_session = session.clone();
    let clipboard = std::thread::Builder::new()
        .name("rdp-clipboard".into())
        .spawn(move || clipboard::run(rx, weak, clip_session))?;
    let worker = desktop.clone();
    let rt = runtime.clone();
    let stop = session.stop.clone();
    let io = std::thread::Builder::new()
        .name("rdp-io".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let jump = if let Some(login) = via {
                    Some(rt.block_on(async {
                        tokio::select! {
                            _ = session.stop.cancelled() => bail!("已取消连接"),
                            r = ssh::connect(&login, None, &session) => r
                        }
                    })?)
                } else {
                    None
                };
                let bridge = Bridge {
                    desktop: worker,
                    session: session.clone(),
                    runtime: rt,
                    target: (config.host.clone(), config.port),
                    jump,
                };
                if let Some(size) = run(&config, &bridge, true)? {
                    session.send(Event::Status(
                        "远端在调整分辨率时中断，正在重新连接…".into(),
                    ));
                    let (reply, ack) = crossbeam_channel::bounded(1);
                    bridge
                        .desktop
                        .clip
                        .send(ClipEvent::Reset(reply))
                        .map_err(|_| anyhow::anyhow!("剪贴板已关闭"))?;
                    ack.recv()?;
                    bridge.desktop.queue.lock().clear();
                    bridge
                        .desktop
                        .local_scaling
                        .store(true, std::sync::atomic::Ordering::Release);
                    if !session.stop.is_cancelled() {
                        run(&Config { size, ..config }, &bridge, false)?;
                    }
                }
                Ok(())
            })();
            session.send(Event::End(match result {
                Ok(()) => "桌面连接已关闭".into(),
                Err(e) => format!("{e:#}"),
            }));
            session.stop.cancel();
        })?;
    Ok(DesktopSession {
        desktop,
        stop,
        threads: vec![io, clipboard],
    })
}

fn run(config: &Config, bridge: &Bridge, dynamic: bool) -> Result<Option<[u16; 2]>> {
    let host = CString::new(config.host.as_str())?;
    let user = CString::new(config.user.as_str())?;
    let domain = CString::new(config.domain.as_str())?;
    let password = Zeroizing::new(CString::new(config.password.as_str())?.into_bytes_with_nul());
    let share = CString::new(
        config
            .share
            .as_deref()
            .map(|p| p.to_str().context("共享目录需要 Unicode 路径"))
            .transpose()?
            .unwrap_or(""),
    )?;
    let opts = Options {
        host: host.as_ptr(),
        user: user.as_ptr(),
        domain: domain.as_ptr(),
        password: password.as_ptr().cast(),
        share: share.as_ptr(),
        port: config.port,
        width: config.size[0],
        height: config.size[1],
        tunnel: bridge.jump.is_some().into(),
    };
    // SAFETY: FreeRDP copies the strings. All callbacks are joined by context_free
    // before the borrowed Bridge goes out of scope. Only abort is called concurrently.
    let ptr = NonNull::new(unsafe { z_new((bridge as *const Bridge).cast(), &opts) })
        .context("初始化 FreeRDP 失败")?;
    let live = Arc::new(Mutex::new(Some(ptr.as_ptr() as usize)));
    let guard = live.clone();
    let cancel = bridge.session.stop.clone();
    let abort = bridge.runtime.spawn(async move {
        cancel.cancelled().await;
        let held = guard.lock();
        if let Some(addr) = *held {
            unsafe { z_abort(addr as *mut c_void) };
        }
    });
    let ctx = ptr.as_ptr();
    let result = (|| -> Result<Option<[u16; 2]>> {
        ensure!(
            unsafe { z_connect(ctx) } != 0,
            "RDP 连接失败 · {}",
            last_error(ctx)
        );
        bridge.session.send(Event::Status(
            if dynamic {
                "桌面已连接"
            } else {
                "桌面已重连 · 本地缩放"
            }
            .into(),
        ));
        let desktop = &bridge.desktop;
        let mut held = VecDeque::new();
        let mut waiting = false;
        let mut requested = None;
        let mut last_resize = None;
        loop {
            if bridge.session.stop.is_cancelled() {
                break;
            }
            let mut batch = {
                let mut queue = desktop.queue.lock();
                // Reset under the queue lock so no enqueue can lose its wakeup.
                unsafe { z_wake_reset(desktop.wake.0.as_ptr()) };
                std::mem::take(&mut *queue)
            };
            while let Some(cmd) = batch.pop_front() {
                match cmd {
                    Command::Input(input) if waiting => held.push_back(Command::Input(input)),
                    Command::Input(Input::PasteBarrier) => {
                        waiting = desktop.clip.send(ClipEvent::Refresh(true)).is_ok();
                    }
                    Command::Synced => {
                        waiting = false;
                        held.append(&mut batch);
                        std::mem::swap(&mut held, &mut batch);
                    }
                    Command::Input(Input::Resize(size)) if dynamic => requested = Some(size),
                    Command::Input(input) => send_input(ctx, input)?,
                    Command::Clip(p) => {
                        let ok = unsafe {
                            z_clip_send(
                                ctx,
                                p.op,
                                p.id,
                                p.index,
                                p.flags,
                                p.offset,
                                p.count,
                                p.data.as_ptr(),
                                p.data.len() as u32,
                            )
                        };
                        if let Some((task, bytes)) = p.delivered {
                            if ok != 0 {
                                task.update(bytes);
                                if bytes == task.total {
                                    task.finish("已发送");
                                }
                            } else {
                                task.finish("通道发送失败");
                            }
                        }
                        if ok == 0 {
                            bridge.session.error("远端剪贴板通道未就绪或不支持该格式");
                        }
                    }
                }
            }
            if let Some([w, h]) = requested
                && unsafe { z_resize(ctx, w, h) } != 0
            {
                last_resize = Some(([w, h], std::time::Instant::now()));
                requested = None;
            }
            if unsafe { z_dispatch(ctx, desktop.wake.0.as_ptr()) } == 0 {
                if !bridge.session.stop.is_cancelled() {
                    // Some older xrdp servers send drawing orders during reactivation.
                    // Keep FreeRDP protocol checks intact and reopen once at the requested size.
                    if let Some((size, when)) = last_resize
                        && when.elapsed() < std::time::Duration::from_secs(5)
                        && unsafe { z_reactivating(ctx) } != 0
                    {
                        return Ok(Some(size));
                    }
                    bail!("桌面连接已结束 · {}", last_error(ctx));
                }
                break;
            }
        }
        Ok(None)
    })();
    *live.lock() = None;
    abort.abort();
    unsafe {
        z_disconnect(ctx);
        z_free(ctx);
    }
    result
}

fn send_input(ctx: *mut c_void, input: Input) -> Result<()> {
    // SAFETY: session thread exclusively owns the connected context.
    let ok = unsafe {
        match input {
            Input::Mouse(flags, x, y) => z_mouse(ctx, flags, x, y) != 0,
            Input::Key(code, down, repeat) => z_key(ctx, code, down.into(), repeat.into()) != 0,
            Input::Text(s) => s
                .encode_utf16()
                .all(|u| z_unicode(ctx, u, 1) != 0 && z_unicode(ctx, u, 0) != 0),
            _ => true,
        }
    };
    ensure!(ok, "发送 RDP 输入失败");
    Ok(())
}
fn c_string(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: callers receive NUL-terminated strings from FreeRDP.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}
fn last_error(ctx: *mut c_void) -> String {
    c_string(unsafe { z_error(ctx) })
}

#[unsafe(no_mangle)]
extern "C" fn z_verify(
    state: &Bridge,
    fingerprint: *const c_char,
    subject: *const c_char,
) -> c_int {
    state
        .runtime
        .block_on(state.session.trust(format!(
            "首次连接 RDP {}:{}\n{}\n{}\n请核对证书指纹。",
            state.target.0,
            state.target.1,
            c_string(subject),
            c_string(fingerprint)
        )))
        .into()
}
#[unsafe(no_mangle)]
extern "C" fn z_tunnel_socket(state: &Bridge) -> c_int {
    let Some(jump) = &state.jump else {
        return -1;
    };
    let result = state.runtime.block_on(async { tokio::select! {
        _ = state.session.stop.cancelled() => bail!("已取消隧道"),
        result = ssh::tunnel_socket(jump,&state.target.0,state.target.1,&state.session) => result
    }});
    match result {
        Ok(socket) => {
            #[cfg(unix)]
            {
                std::os::fd::IntoRawFd::into_raw_fd(socket)
            }
            #[cfg(windows)]
            {
                use std::os::windows::io::{AsRawSocket, IntoRawSocket};
                let Ok(raw) = i32::try_from(socket.as_raw_socket()) else {
                    return -1;
                };
                let _ = socket.into_raw_socket();
                raw
            }
        }
        Err(e) => {
            state.session.error(format!("SSH 隧道失败 · {e:#}"));
            -1
        }
    }
}
#[unsafe(no_mangle)]
extern "C" fn z_frame(
    state: &Bridge,
    pixels: *const u8,
    w: u32,
    h: u32,
    stride: u32,
    x: i32,
    y: i32,
    dw: i32,
    dh: i32,
) {
    if pixels.is_null()
        || w == 0
        || h == 0
        || w > 8192
        || h > 8192
        || stride < w * 4
        || stride > 8192 * 8
    {
        return;
    }
    let left = x.clamp(0, w as i32);
    let top = y.clamp(0, h as i32);
    let right = x.saturating_add(dw).clamp(0, w as i32);
    let bottom = y.saturating_add(dh).clamp(0, h as i32);
    if right <= left || bottom <= top {
        return;
    }
    // SAFETY: GDI's primary surface contains height rows of stride bytes until EndPaint returns.
    let pixels = unsafe { std::slice::from_raw_parts(pixels, stride as usize * h as usize) };
    let mut frame = state.desktop.frame.lock();
    let resized = frame.size != [w as usize, h as usize];
    frame.patch(
        [w as usize, h as usize],
        stride as usize,
        pixels,
        Area {
            x: left as usize,
            y: top as usize,
            w: (right - left) as usize,
            h: (bottom - top) as usize,
        },
    );
    drop(frame);
    #[cfg(target_os = "linux")]
    if let Some(wake) = state.desktop.native_wake.lock().as_ref() {
        let _ = wake.try_send(());
        if !resized {
            return;
        }
    }
    let _ = resized;
    state.session.ui.request_repaint();
}
#[unsafe(no_mangle)]
extern "C" fn z_clip_event(
    state: &Bridge,
    op: u32,
    id: u32,
    index: u32,
    flags: u32,
    offset: u64,
    count: u32,
    data: *const u8,
    len: u32,
) {
    let valid = len <= 128 * 1024 * 1024 && (len == 0 || !data.is_null());
    // SAFETY: callback data is valid for len bytes and copied before returning to FreeRDP.
    let bytes = if valid && len != 0 {
        unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec()
    } else {
        vec![]
    };
    let _ = state.desktop.clip.send(ClipEvent::Wire(Packet {
        op,
        id,
        index,
        flags: if valid { flags } else { 2 },
        offset,
        count,
        delivered: None,
        data: bytes,
    }));
}
