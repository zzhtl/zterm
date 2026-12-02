pub(crate) mod clipboard;
mod connection;
pub use connection::Route;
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
use tokio::{runtime::Handle, sync::oneshot};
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

impl Config {
    fn normalize_login(&mut self) -> Result<()> {
        if let Some((domain, user)) = self.user.split_once('\\') {
            ensure!(
                !user.is_empty() && !user.contains('\\'),
                "请使用 域\\用户名 或 用户名@域 格式"
            );
            ensure!(
                domain.is_empty()
                    || self.domain.is_empty()
                    || domain.eq_ignore_ascii_case(&self.domain),
                "用户名包含的域与高级选项中的域不一致"
            );
            if self.domain.is_empty() {
                self.domain = domain.to_owned();
            }
            self.user = user.to_owned();
        }
        Ok(())
    }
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
    prepared: c_int,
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
    fn z_error_code(ctx: *mut c_void) -> u32;
    fn z_server_error(ctx: *mut c_void) -> u32;
    fn freerdp_get_last_error_name(code: u32) -> *const c_char;
    fn freerdp_get_last_error_string(code: u32) -> *const c_char;
    fn freerdp_get_error_info_name(code: u32) -> *const c_char;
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
    pub fn activate_clipboard(&self) {
        let _ = self.clip.send(ClipEvent::Activate);
    }
    pub fn refresh_clipboard(&self) {
        let _ = self.clip.send(ClipEvent::Refresh(false));
    }
}

#[derive(Default)]
struct ForwardStatus {
    redirected: Option<(String, u16)>,
    error: Option<String>,
}

struct Bridge {
    desktop: Arc<Desktop>,
    session: Session,
    target: (String, u16),
    runtime: Handle,
    route: Route,
    prepared: Mutex<Option<std::net::TcpStream>>,
    forward: Mutex<ForwardStatus>,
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
    mut config: Config,
    via: Option<ssh::Login>,
    target_ssh: ssh::Login,
    session: Session,
    runtime: &Handle,
) -> Result<(DesktopSession, oneshot::Receiver<Route>)> {
    config.normalize_login()?;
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
    let (route_tx, route_rx) = oneshot::channel();
    let io = std::thread::Builder::new()
        .name("rdp-io".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let (route, socket) = rt.block_on(async {
                    tokio::select! {
                        _ = session.stop.cancelled()=>bail!("已取消连接"),
                        r=connection::select(&config,&target_ssh,via.as_ref(),&session)=>r
                    }
                })?;
                let bridge = Bridge {
                    desktop: worker,
                    session: session.clone(),
                    runtime: rt,
                    target: (config.host.clone(), config.port),
                    route,
                    prepared: Mutex::new(socket),
                    forward: Default::default(),
                };
                let mut ready = Some(route_tx);
                if let Some(size) = run(&config, &bridge, true, &mut ready)? {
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
                        run(&Config { size, ..config }, &bridge, false, &mut ready)?;
                    }
                }
                Ok(())
            })();
            match result {
                Err(e) if !session.stop.is_cancelled() => session.send(Event::Failed {
                    message: e.to_string(),
                    details: format!("{e:#}"),
                }),
                _ => session.send(Event::End("桌面连接已关闭".into())),
            }
            session.stop.cancel();
        })?;
    Ok((
        DesktopSession {
            desktop,
            stop,
            threads: vec![io, clipboard],
        },
        route_rx,
    ))
}

fn run(
    config: &Config,
    bridge: &Bridge,
    dynamic: bool,
    ready: &mut Option<oneshot::Sender<Route>>,
) -> Result<Option<[u16; 2]>> {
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
        tunnel: (!matches!(bridge.route, Route::Direct)).into(),
        prepared: bridge.prepared.lock().is_some().into(),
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
        bridge.session.send(Event::Status(format!(
            "正在验证远程桌面账户 · {}",
            bridge.route.label()
        )));
        if unsafe { z_connect(ctx) } == 0 {
            return Err(last_error(ctx, bridge, "RDP 连接失败"));
        }
        if let Some(ready) = ready.take() {
            let _ = ready.send(bridge.route.clone());
        }
        let status = if dynamic {
            "桌面已连接"
        } else {
            "桌面已重连 · 本地缩放"
        };
        bridge.session.send(Event::Connected(format!(
            "{status} · {}",
            bridge.route.label()
        )));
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
                    return Err(last_error(ctx, bridge, "桌面连接已中断"));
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
fn last_error(ctx: *mut c_void, bridge: &Bridge, fallback: &'static str) -> anyhow::Error {
    // SAFETY: the RDP thread reads these public getters before freeing its context.
    let (code, server) = unsafe { (z_error_code(ctx), z_server_error(ctx)) };
    let name = c_string(unsafe { freerdp_get_last_error_name(code) });
    let mut details = format!(
        "目标 {}:{} · {}",
        bridge.target.0,
        bridge.target.1,
        bridge.route.label()
    );
    if code != 0 {
        let text = c_string(unsafe { freerdp_get_last_error_string(code) });
        details.push_str(&format!("\nFreeRDP {name} (0x{code:08X}) · {text}"));
    } else {
        details.push_str("\nFreeRDP 未提供连接错误码");
    }
    if server != 0 {
        let symbol = c_string(unsafe { freerdp_get_error_info_name(server) });
        details.push_str(&format!("\n服务端 {symbol} (0x{server:08X})"));
    }
    let mut message = connection::reason(&name, fallback).to_owned();
    let forward = bridge.forward.lock();
    if let Some((host, port)) = &forward.redirected {
        details.push_str(&format!("\nRDP 重定向目标 {host}:{port}"));
    }
    if let Some(cause) = &forward.error {
        details.push_str(&format!("\nSSH 转发 · {cause}"));
        message = "SSH 已登录，但远程桌面端口转发失败".into();
    }
    anyhow::anyhow!(details).context(message)
}

fn raw_socket(socket: std::net::TcpStream) -> c_int {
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

#[unsafe(no_mangle)]
extern "C" fn z_take_socket(state: &Bridge, host: *const c_char, port: c_int) -> c_int {
    if !c_string(host).eq_ignore_ascii_case(&state.target.0) || port != i32::from(state.target.1) {
        return -1;
    }
    state.prepared.lock().take().map_or(-1, raw_socket)
}

#[unsafe(no_mangle)]
extern "C" fn z_verify(
    state: &Bridge,
    host: *const c_char,
    port: u16,
    fingerprint: *const c_char,
    subject: *const c_char,
) -> c_int {
    state
        .runtime
        .block_on(state.session.trust(format!(
            "首次连接 RDP {}:{}\n{}\n{}\n请核对证书指纹。",
            c_string(host),
            port,
            c_string(subject),
            c_string(fingerprint)
        )))
        .into()
}
#[unsafe(no_mangle)]
extern "C" fn z_tunnel_socket(state: &Bridge, host: *const c_char, port: c_int) -> c_int {
    let host = c_string(host);
    let result = state.runtime.block_on(async {
        let port = u16::try_from(port).context("RDP 转发端口无效")?;
        ensure!(!host.is_empty() && port != 0, "RDP 转发目标为空或端口无效");
        let (original_host, original_port) = &state.target;
        let redirected = !host.eq_ignore_ascii_case(original_host) || port != *original_port;
        state.forward.lock().redirected = redirected.then(|| (host.clone(), port));
        let forward =
            state
                .route
                .forward((original_host, *original_port), &host, port, &state.session);
        tokio::select! {
            _ = state.session.stop.cancelled() => bail!("已取消隧道"),
            result = forward => result,
        }
    });
    let mut status = state.forward.lock();
    match result {
        Ok(socket) => {
            status.error = None;
            raw_socket(socket)
        }
        Err(e) => {
            status.error = Some(format!("{e:#}"));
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
    if !*state.session.foreground.read() {
        return;
    }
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

#[cfg(test)]
mod login_tests {
    use super::*;
    #[test]
    fn accepts_qualified_usernames_without_overriding_a_conflicting_domain() {
        let mut config = Config {
            host: "host".into(),
            port: 3389,
            user: r"LAB\alice".into(),
            domain: String::new(),
            password: Default::default(),
            share: None,
            size: [1280, 720],
        };
        config.normalize_login().unwrap();
        assert_eq!((&*config.user, &*config.domain), ("alice", "LAB"));
        config.user = r"OTHER\alice".into();
        assert!(config.normalize_login().is_err());
        config.domain.clear();
        config.user = "alice@lab.example".into();
        config.normalize_login().unwrap();
        assert_eq!((&*config.user, &*config.domain), ("alice@lab.example", ""));
    }
}
