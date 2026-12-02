//! Opt-in tests against explicitly configured test servers (see README).
use crate::{
    files, rdp,
    session::{Event, Session},
    ssh,
};
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    path::PathBuf,
    time::{Duration, Instant},
};

pub(crate) fn ssh_login() -> Result<ssh::Login> {
    Ok(ssh::Login {
        host: env::var("ZTERM_TEST_SSH_HOST")?,
        port: env::var("ZTERM_TEST_SSH_PORT")?.parse()?,
        user: env::var("ZTERM_TEST_SSH_USER")?,
        key: Some(env::var("ZTERM_TEST_SSH_KEY")?.into()),
        secret: Default::default(),
    })
}
pub(crate) fn test_session() -> Session {
    let (s, events) = Session::new(&Default::default());
    std::thread::spawn(move || {
        while let Ok(e) = events.recv() {
            match e {
                Event::Failed { details, .. } => eprintln!("{details}"),
                Event::Trust { answer, .. } => {
                    let _ = answer.send(true);
                }
                Event::End(s) | Event::Error(s) | Event::Status(s) | Event::Connected(s) => {
                    eprintln!("{s}")
                }
                _ => (),
            }
        }
    });
    s
}
#[tokio::test]
#[ignore = "requires explicitly configured SSH/SFTP test account"]
async fn sftp_roundtrip_and_pty() -> Result<()> {
    let s = test_session();
    let _cancel = s.stop.clone().drop_guard();
    let login = ssh_login()?;
    let conn = ssh::connect(&login, None, &s).await?;
    let file = files::sftp(&conn).await?;
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("边界.bin");
    let mut input = fs::File::create(&src)?;
    std::io::Write::write_all(&mut input, b"zterm file prefix")?;
    input.set_len(50 * 1024 * 1024 + 1)?;
    std::io::Seek::seek(&mut input, std::io::SeekFrom::End(-7))?;
    std::io::Write::write_all(&mut input, b"trailer")?;
    drop(input);
    let remote = env::var("ZTERM_TEST_REMOTE_DIR")?;
    let remote_dir = format!(
        "{}/{}",
        remote.trim_end_matches('/'),
        dir.path().file_name().unwrap().to_string_lossy()
    );
    file.create_dir(&remote_dir).await?;
    let result = async {
        ensure!(
            files::upload(&file, &src, &remote_dir, true, &s)
                .await
                .is_err(),
            "paste exceeded limit"
        );
        files::upload(&file, &src, &remote_dir, false, &s).await?;
        let out = dir.path().join("out");
        fs::create_dir(&out)?;
        files::download(&file, &format!("{remote_dir}/边界.bin"), &out, false, &s).await?;
        ensure!(
            fs::read(src)? == fs::read(out.join("边界.bin"))?,
            "file contents differ"
        );
        let mut ch = conn.channel_open_session().await?;
        ch.request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
            .await?;
        ch.request_shell(true).await?;
        ch.window_change(100, 35, 0, 0).await?;
        ch.data_bytes(b"stty size; printf 'zterm-%s' pty-ok; exit\n".to_vec())
            .await?;
        let mut data = Vec::new();
        tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(msg) = ch.wait().await {
                if let russh::ChannelMsg::Data { data: b } = msg {
                    data.extend_from_slice(&b);
                }
            }
        })
        .await?;
        let output = String::from_utf8_lossy(&data);
        ensure!(
            output.contains("zterm-pty-ok") && output.contains("35 100"),
            "PTY response or resize failed"
        );
        anyhow::Ok(())
    }
    .await;
    let _ = file.remove_file(format!("{remote_dir}/边界.bin")).await;
    file.remove_dir(remote_dir).await?;
    result
}

#[test]
#[ignore = "requires RDP server displaying tests/fixtures/echo.c"]
fn rdp_input_to_decoded_pixel() -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let s = test_session();
    let _cancel = s.stop.clone().drop_guard();
    let via = env::var_os("ZTERM_TEST_TUNNEL")
        .map(|_| ssh_login())
        .transpose()?;
    let cfg = rdp::Config {
        host: env::var("ZTERM_TEST_RDP_HOST")?,
        port: env::var("ZTERM_TEST_RDP_PORT")?.parse()?,
        user: env::var("ZTERM_TEST_RDP_USER")?,
        password: env::var("ZTERM_TEST_RDP_PASSWORD")
            .unwrap_or_default()
            .into(),
        domain: String::new(),
        share: env::var_os("ZTERM_TEST_SHARE").map(PathBuf::from),
        size: [1920, 1080],
    };
    let target = ssh::Login {
        host: cfg.host.clone(),
        port: 22,
        user: cfg.user.clone(),
        secret: cfg.password.clone(),
        key: None,
    };
    let (d, _) = rdp::start(cfg, via, target, s.clone(), rt.handle())?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !d.frame.lock().rgb(3, 3).is_some_and(|[r, g, b]| {
        r.abs_diff(0x24) < 12 && g.abs_diff(0xab) < 12 && b.abs_diff(0x31) < 12
    }) {
        ensure!(
            !s.stop.is_cancelled() && Instant::now() < deadline,
            "no RDP frame"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    d.input(rdp::Input::Mouse(0x0800, 20, 20));
    d.input(rdp::Input::Mouse(0x9000, 20, 20));
    d.input(rdp::Input::Mouse(0x1000, 20, 20));
    let mut timings = Vec::new();
    for _ in 0..32 {
        let before = d.frame.lock().sample(20, 20).context("missing pixel")?;
        let start = Instant::now();
        d.input(rdp::Input::Key(0x39, true, false));
        d.input(rdp::Input::Key(0x39, false, false));
        while d.frame.lock().sample(20, 20) == Some(before) {
            ensure!(
                !s.stop.is_cancelled() && start.elapsed() < Duration::from_secs(3),
                "no response to space"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        timings.push(start.elapsed());
    }
    if env::var_os("ZTERM_TEST_INPUT").is_some() {
        let counters = |frame: &rdp::surface::Surface| -> Option<[u8; 3]> {
            let mut result = [0u8; 3];
            for (i, n) in result.iter_mut().enumerate() {
                for bit in 0..8 {
                    if frame.sample(86 + (i * 8 + bit) * 12, 6)? > 127 {
                        *n |= 1 << bit;
                    }
                }
            }
            Some(result)
        };
        let [keys, _, wheel] = counters(&d.frame.lock()).context("missing input counters")?;
        let expected = [keys.wrapping_add(48), 202, wheel.wrapping_add(1)];
        for _ in 0..48 {
            d.input(rdp::Input::Key(0x1e, true, false));
            d.input(rdp::Input::Key(0x1e, false, false));
        }
        // Mirror the window event sequence: position the pointer before pressing.
        d.input(rdp::Input::Mouse(0x0800, 40, 40));
        d.input(rdp::Input::Mouse(0x9000, 40, 40));
        for x in 40..140 {
            d.input(rdp::Input::Mouse(0x0800, x, 40));
        }
        d.input(rdp::Input::Mouse(0x1000, 139, 40));
        d.input(rdp::Input::Mouse(0x0200 | 120, 139, 40));
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            let observed = counters(&d.frame.lock());
            if observed == Some(expected) {
                break;
            }
            ensure!(
                Instant::now() < until,
                "input counters: expected {expected:?}, observed {observed:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if env::var_os("ZTERM_TEST_RESIZE").is_some() {
        for size in [[1280u16, 720u16], [1920u16, 1080u16]] {
            if d.local_scaling.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            d.input(rdp::Input::Resize(size));
            let until = Instant::now() + Duration::from_secs(6);
            while d.frame.lock().size != size.map(usize::from) {
                ensure!(Instant::now() < until, "remote desktop resize failed");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    s.stop.cancel();
    timings.sort_unstable();
    eprintln!(
        "1080p / 32 samples / input to decoded pixel p50 {:?}, p95 {:?}",
        timings[15], timings[30]
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs two isolated X11 displays, xclip, and xrdp-chansrv with FUSE"]
fn xrdp_native_clipboard() -> Result<()> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    fn wait<T>(label: &str, mut f: impl FnMut() -> Option<T>) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(v) = f() {
                return Ok(v);
            }
            ensure!(Instant::now() < deadline, "timed out: {label}");
            std::thread::sleep(Duration::from_millis(60));
        }
    }
    let display = env::var("ZTERM_TEST_REMOTE_DISPLAY")?;
    ensure!(
        env::var("DISPLAY")? != display,
        "use separate client and server displays"
    );
    let read = |format: &str| -> Option<Vec<u8>> {
        let out = Command::new("timeout")
            .args([
                "2",
                "xclip",
                "-display",
                &display,
                "-selection",
                "clipboard",
                "-o",
                "-target",
                format,
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    let write = |format: &str, data: &[u8]| -> Result<()> {
        let mut child = Command::new("xclip")
            .args([
                "-display",
                &display,
                "-selection",
                "clipboard",
                "-i",
                "-target",
                format,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        child.stdin.take().context("stdin")?.write_all(data)?;
        ensure!(child.wait()?.success(), "remote clipboard");
        Ok(())
    };
    let rt = tokio::runtime::Runtime::new()?;
    let s = test_session();
    let _cancel = s.stop.clone().drop_guard();
    let tmp = tempfile::tempdir()?;
    let cfg = rdp::Config {
        host: env::var("ZTERM_TEST_RDP_HOST")?,
        port: env::var("ZTERM_TEST_RDP_PORT")?.parse()?,
        user: env::var("ZTERM_TEST_RDP_USER")?,
        password: env::var("ZTERM_TEST_RDP_PASSWORD")
            .unwrap_or_default()
            .into(),
        domain: String::new(),
        share: Some(tmp.path().into()),
        size: [1920, 1080],
    };
    let target = ssh::Login {
        host: cfg.host.clone(),
        port: 22,
        user: cfg.user.clone(),
        secret: cfg.password.clone(),
        key: None,
    };
    let (d, _) = rdp::start(cfg, None, target, s.clone(), rt.handle())?;
    wait("first frame", || d.frame.lock().sample(0, 0))?;
    let text = "zterm 文字 from local";
    rdp::clipboard::set_text(text.into())?;
    wait("local -> remote text", || {
        d.refresh_clipboard();
        (read("UTF8_STRING")? == text.as_bytes()).then_some(())
    })?;
    write("UTF8_STRING", "remote 文字".as_bytes())?;
    wait("remote -> local text", || {
        (arboard::Clipboard::new().ok()?.get_text().ok()? == "remote 文字").then_some(())
    })?;

    // A parked host must not read the other view's clipboard or publish over it.
    s.set_foreground(false);
    rdp::clipboard::set_text("foreground host text".into())?;
    write("UTF8_STRING", b"parked host text")?;
    d.refresh_clipboard();
    std::thread::sleep(Duration::from_millis(250));
    ensure!(
        arboard::Clipboard::new()?.get_text()? == "foreground host text",
        "parked host replaced the local clipboard"
    );
    ensure!(
        read("UTF8_STRING").as_deref() == Some(b"parked host text"),
        "parked host received another view's clipboard"
    );
    s.set_foreground(true);
    d.activate_clipboard();
    wait("resumed host clipboard", || {
        (arboard::Clipboard::new().ok()?.get_text().ok()? == "parked host text").then_some(())
    })?;
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_image(arboard::ImageData {
        width: 2,
        height: 1,
        bytes: vec![17, 34, 51, 255, 68, 85, 102, 255].into(),
    })?;
    d.refresh_clipboard();
    wait("local -> remote bitmap", || {
        let bmp = read("image/bmp")?;
        let pixels = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
            .ok()?
            .into_rgb8();
        (pixels.as_raw() == &[17, 34, 51, 68, 85, 102]).then_some(())
    })?;
    let mut bmp = Vec::new();
    image::codecs::bmp::BmpEncoder::new(&mut bmp).encode(
        &[154, 33, 77],
        1,
        1,
        image::ExtendedColorType::Rgb8,
    )?;
    write("image/bmp", &bmp)?;
    wait("remote -> local bitmap", || {
        (clipboard.get_image().ok()?.bytes.get(..3)? == [154, 33, 77]).then_some(())
    })?;

    let path = tmp.path().join("from-local.bin");
    let bytes = (0..(50 * 1024 * 1024))
        .map(|n| (n % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(&path, &bytes)?;
    rdp::clipboard::set_paths(&[path])?;
    d.refresh_clipboard();
    let uri = wait("local -> remote file offer", || {
        String::from_utf8(read("text/uri-list")?)
            .ok()?
            .lines()
            .next()
            .map(str::to_owned)
    })?;
    let mounted = uri
        .trim()
        .strip_prefix("file://")
        .context("remote file URI")?;
    ensure!(fs::read(mounted)? == bytes, "remote pasted file differs");

    let path = tmp.path().join("from-remote.bin");
    fs::write(&path, &bytes)?;
    write(
        "text/uri-list",
        format!("file://{}\r\n", path.display()).as_bytes(),
    )?;
    let local = wait("remote -> local file clipboard", || {
        clipboard
            .get()
            .file_list()
            .ok()?
            .into_iter()
            .find(|p| p.file_name() == path.file_name() && p != &path)
    })?;
    ensure!(fs::read(local)? == bytes, "local pasted file differs");

    let drive = PathBuf::from(env::var("ZTERM_TEST_MAPPED_DRIVE")?);
    ensure!(
        fs::read(drive.join("from-remote.bin"))? == bytes,
        "redirected drive read failed"
    );
    fs::write(drive.join("drive-return.bin"), &bytes)?;
    ensure!(
        fs::read(tmp.path().join("drive-return.bin"))? == bytes,
        "redirected drive write failed"
    );
    s.stop.cancel();
    Ok(())
}

fn fixture_rdp(host: String, password: String) -> Result<rdp::Config> {
    Ok(rdp::Config {
        host,
        port: env::var("ZTERM_TEST_RDP_PORT")?.parse()?,
        user: env::var("ZTERM_TEST_RDP_USER")?,
        password: password.into(),
        domain: String::new(),
        share: None,
        size: [1280, 720],
    })
}

#[test]
#[ignore = "requires isolated same-host SSH with RDP reachable only via its loopback"]
fn automatic_ssh_desktop_and_file_panel_share_connection() -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let session = test_session();
    let target = ssh_login()?;
    let cfg = fixture_rdp(target.host.clone(), env::var("ZTERM_TEST_RDP_PASSWORD")?)?;
    let (_desktop, route) = rdp::start(cfg, None, target.clone(), session.clone(), rt.handle())?;
    rt.block_on(async {
        let route = tokio::time::timeout(Duration::from_secs(20), route).await??;
        let rdp::Route::SameHost(tunnel) = &route else {
            anyhow::bail!("expected same-host SSH");
        };
        let connection = route.files(&target, &session).await?;
        ensure!(
            std::sync::Arc::ptr_eq(tunnel, &connection),
            "SFTP opened a second SSH login"
        );
        let sftp = files::sftp(&connection).await?;
        ensure!(
            !sftp.canonicalize(".").await?.is_empty(),
            "missing remote directory"
        );
        Ok(())
    })
}

#[test]
#[ignore = "requires a disposable RDP account; ZTERM_TEST_BAD_RDP_PASSWORD must be explicitly supplied"]
fn wrong_rdp_password_reports_code_without_trying_ssh() -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let (s, events) = Session::new(&Default::default());
    let password = env::var("ZTERM_TEST_BAD_RDP_PASSWORD")?;
    let cfg = fixture_rdp(env::var("ZTERM_TEST_RDP_HOST")?, password.clone())?;
    let ssh = ssh::Login {
        host: cfg.host.clone(),
        port: 1,
        user: cfg.user.clone(),
        secret: cfg.password.clone(),
        key: None,
    };
    let (_desktop, mut ready) = rdp::start(cfg, None, ssh, s, rt.handle())?;
    loop {
        match events.recv_timeout(Duration::from_secs(15))? {
            Event::Trust { answer, .. } => {
                let _ = answer.send(true);
            }
            Event::Status(text) => ensure!(
                !text.contains("正在连接同机 SSH"),
                "unexpected SSH fallback"
            ),
            Event::Failed { message, details } => {
                ensure!(
                    message.contains("密码")
                        && details.contains("RDP 直连")
                        && (details.contains("ERRCONNECT_LOGON_FAILURE (0x00020014)")
                            || details.contains("ERRCONNECT_WRONG_PASSWORD (0x00020015)")
                            || details.contains("ERRCONNECT_AUTHENTICATION_FAILED (0x00020009)")),
                    "{details}"
                );
                ensure!(!details.contains(&password), "password leaked");
                ensure!(
                    ready.try_recv().is_err(),
                    "published an authenticated file route"
                );
                break;
            }
            Event::End(reason) => anyhow::bail!(reason),
            _ => (),
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires an SSH/SFTP test account and writable ZTERM_TEST_REMOTE_DIR"]
async fn transfer_selected_folders_both_ways() -> Result<()> {
    let s = test_session();
    let conn = ssh::connect(&ssh_login()?, None, &s).await?;
    let sftp = files::sftp(&conn).await?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("资料");
    fs::create_dir_all(root.join("子目录/空目录"))?;
    fs::write(root.join("子目录/记录.bin"), [0, 255, 24])?;
    fs::write(root.join("empty"), b"")?;
    let remote = format!(
        "{}/{}",
        env::var("ZTERM_TEST_REMOTE_DIR")?.trim_end_matches('/'),
        tmp.path().file_name().unwrap().to_string_lossy()
    );
    let dest = format!("{remote}/资料");
    sftp.create_dir(&remote).await?;
    let result = async {
        ensure!(
            files::upload(&sftp, &root, &remote, true, &s)
                .await
                .is_err(),
            "directory pasted through file clipboard"
        );
        files::upload(&sftp, &root, &remote, false, &s).await?;
        ensure!(
            files::upload(&sftp, &root, &remote, false, &s)
                .await
                .is_err(),
            "overwrote directory"
        );
        let out = tmp.path().join("down");
        fs::create_dir(&out)?;
        files::download(&sftp, &dest, &out, false, &s).await?;
        ensure!(
            out.join("资料/子目录/空目录").is_dir(),
            "empty directory missing"
        );
        ensure!(
            fs::read(out.join("资料/子目录/记录.bin"))? == [0, 255, 24],
            "directory contents differ"
        );
        ensure!(
            out.join("资料/empty").metadata()?.len() == 0,
            "empty file missing"
        );
        ensure!(
            files::download(&sftp, &dest, &out, false, &s)
                .await
                .is_err(),
            "overwrote local directory"
        );
        let interrupted = tmp.path().join("interrupted");
        fs::create_dir(&interrupted)?;
        fs::File::create(interrupted.join("large"))?.set_len(8 * 1024 * 1024)?;
        let (cancel_session, events) = Session::new(&Default::default());
        let observer = tokio::task::spawn_blocking(move || {
            if let Ok(Event::Transfer(task)) = events.recv_timeout(Duration::from_secs(5)) {
                task.cancel.cancel();
            }
        });
        let cancelled = files::upload(&sftp, &interrupted, &remote, false, &cancel_session).await;
        observer.await?;
        ensure!(cancelled.is_err(), "cancelled directory was published");
        let names: Vec<_> = sftp
            .read_dir(&remote)
            .await?
            .map(|e| e.file_name())
            .collect();
        ensure!(
            !names
                .iter()
                .any(|n| n == "interrupted" || n.starts_with(".zterm-")),
            "partial folder left behind"
        );
        anyhow::Ok(())
    }
    .await;
    for f in ["子目录/记录.bin", "empty"] {
        let _ = sftp.remove_file(format!("{dest}/{f}")).await;
    }
    for d in [
        format!("{dest}/子目录/空目录"),
        format!("{dest}/子目录"),
        dest,
        remote,
    ] {
        let _ = sftp.remove_dir(d).await;
    }
    result
}

#[tokio::test]
#[ignore = "timing regression: listens on an ephemeral loopback socket for the SSH handshake deadline"]
async fn ssh_silent_banner_times_out() -> Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, BufReader},
        net::TcpListener,
        time::timeout,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let login = ssh::Login {
        host: "127.0.0.1".into(),
        port: listener.local_addr()?.port(),
        user: "fixture".into(),
        key: None,
        secret: Default::default(),
    };
    let session = test_session();
    let started = Instant::now();
    let accepted = async {
        let (stream, _) = listener.accept().await?;
        let mut peer = BufReader::new(stream);
        let mut ident = String::new();
        peer.read_line(&mut ident).await?;
        ensure!(
            ident.starts_with("SSH-2.0-"),
            "client identification not received"
        );
        anyhow::Ok(peer)
    };
    // Keep the accepted socket open without sending the server identification.
    let (peer, result) = tokio::join!(
        timeout(Duration::from_secs(5), accepted),
        timeout(Duration::from_secs(7), ssh::connect(&login, None, &session))
    );
    let mut peer = peer??;
    let result = result.context(
        "TCP accepted and client identification received, but zterm was still waiting after 7 seconds",
    )?;
    let error = result.err().context("silent endpoint authenticated")?;
    ensure!(
        error.to_string().contains("SSH 握手超时") && error.to_string().contains("5 秒"),
        "{error:#}"
    );
    let elapsed = started.elapsed();
    ensure!(
        elapsed >= Duration::from_secs(5),
        "early timeout: {elapsed:?}"
    );
    let mut byte = [0];
    let count = timeout(Duration::from_secs(2), peer.read(&mut byte))
        .await
        .context("silent SSH connection stayed open after timeout")??;
    ensure!(count == 0, "expected EOF after SSH timeout");
    eprintln!(
        "silent SSH endpoint: {error:#} (elapsed {:.2}s)",
        elapsed.as_secs_f64()
    );
    Ok(())
}

#[test]
#[ignore = "requires the loopback redirect broker, real SSH jump, desktop backend and fresh fixture trust store"]
fn rdp_broker_redirect_via_ssh() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let (session, events) = Session::new(&Default::default());
    let _cancel = session.stop.clone().drop_guard();
    let jump = ssh_login()?;
    let config = fixture_rdp(
        env::var("ZTERM_TEST_RDP_HOST")?,
        env::var("ZTERM_TEST_RDP_PASSWORD")?,
    )?;
    let broker = format!("{}:{}", config.host, config.port);
    let backend = env::var("ZTERM_TEST_REDIRECT_BACKEND")?;
    let broker_fp = env::var("ZTERM_TEST_BROKER_FP")?.to_ascii_lowercase();
    let backend_fp = env::var("ZTERM_TEST_BACKEND_FP")?.to_ascii_lowercase();
    let automatic = env::var_os("ZTERM_TEST_AUTO_TUNNEL").is_some();
    let reject_backend = env::var("ZTERM_TEST_REJECT_BACKEND").as_deref() == Ok("1");
    let (desktop, _) = rdp::start(
        config,
        (!automatic).then(|| jump.clone()),
        jump,
        session.clone(),
        runtime.handle(),
    )?;
    let deadline = Instant::now() + Duration::from_secs(25);
    let (mut verified_broker, mut verified_backend) = (false, false);
    loop {
        match events.recv_timeout(Duration::from_millis(20)) {
            Ok(Event::Trust {
                description,
                answer,
            }) => {
                let cert = description.to_ascii_lowercase();
                let expected = if cert.contains(&broker_fp) {
                    verified_broker = true;
                    &broker
                } else if cert.contains(&backend_fp) {
                    verified_backend = true;
                    &backend
                } else {
                    let _ = answer.send(false);
                    anyhow::bail!("unexpected test server identity");
                };
                let matches = description
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .ends_with(expected.as_str());
                let _ = answer.send(matches && !(verified_backend && reject_backend));
                ensure!(matches, "certificate prompt does not identify {expected}");
                eprintln!("verified certificate for {expected}");
            }
            Ok(Event::Failed { details, .. }) if reject_backend && verified_backend => {
                ensure!(
                    details.contains(&backend),
                    "failure lost the actual destination: {details}"
                );
                eprintln!("rejected backend certificate; connection stopped at {backend}");
                return Ok(());
            }
            Ok(Event::Failed { details, .. }) => anyhow::bail!("{details}"),
            Ok(Event::End(message)) => anyhow::bail!("{message}"),
            _ => (),
        }
        if !reject_backend
            && verified_broker
            && verified_backend
            && desktop.frame.lock().rgb(3, 3).is_some_and(|[r, g, b]| {
                r.abs_diff(0x24) < 12 && g.abs_diff(0xab) < 12 && b.abs_diff(0x31) < 12
            })
        {
            eprintln!("redirected desktop marker received from {backend}");
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "redirect did not reach backend desktop (broker certificate={verified_broker}, backend certificate={verified_backend})"
        );
    }
}

#[tokio::test]
#[ignore = "requires a fresh SSH trust store and an independently verified fixture host key"]
async fn ssh_slow_host_confirmation_can_still_login() -> Result<()> {
    let login = ssh_login()?;
    let fingerprint = env::var("ZTERM_TEST_SSH_FP")?;
    let (session, events) = Session::new(&Default::default());
    let connection = ssh::connect(&login, None, &session);
    tokio::pin!(connection);
    let prompt = tokio::task::spawn_blocking(move || events.recv_timeout(Duration::from_secs(10)));
    let event = tokio::select! {
        _ = &mut connection => anyhow::bail!("expected first-use host confirmation"),
        event = prompt => event??,
    };
    let Event::Trust {
        description,
        answer,
    } = event
    else {
        anyhow::bail!("expected SSH host key prompt");
    };
    ensure!(
        description.contains(&fingerprint),
        "incorrect SSH fixture host key"
    );
    // Leave the dialog open longer than the production network deadline.
    tokio::select! {
        _ = &mut connection => anyhow::bail!("SSH handshake expired during the trust decision"),
        _ = tokio::time::sleep(Duration::from_secs(17)) => (),
    }
    ensure!(answer.send(true).is_ok(), "host confirmation expired");
    let connection = tokio::time::timeout(Duration::from_secs(10), connection).await??;
    let mut shell = connection.channel_open_session().await?;
    shell.exec(true, "printf zterm-trusted").await?;
    let mut output = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = shell.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => output.extend_from_slice(&data),
                russh::ChannelMsg::Close => break,
                _ => (),
            }
        }
    })
    .await?;
    ensure!(
        output == b"zterm-trusted",
        "SSH session did not execute the fixture command"
    );
    Ok(())
}
