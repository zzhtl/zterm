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

fn ssh_login() -> Result<ssh::Login> {
    Ok(ssh::Login {
        host: env::var("ZTERM_TEST_SSH_HOST")?,
        port: env::var("ZTERM_TEST_SSH_PORT")?.parse()?,
        user: env::var("ZTERM_TEST_SSH_USER")?,
        key: Some(env::var("ZTERM_TEST_SSH_KEY")?.into()),
        secret: Default::default(),
    })
}
fn test_session() -> Session {
    let (s, events) = Session::new(&Default::default());
    std::thread::spawn(move || {
        while let Ok(e) = events.recv() {
            match e {
                Event::Trust { answer, .. } => {
                    let _ = answer.send(true);
                }
                Event::End(s) | Event::Error(s) | Event::Status(s) => eprintln!("{s}"),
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
    let d = rdp::start(cfg, via, s.clone(), rt.handle())?;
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
        let keys = d.frame.lock().sample(85, 5).context("key counter")?;
        let wheel = d.frame.lock().sample(125, 5).context("wheel counter")?;
        for _ in 0..48 {
            d.input(rdp::Input::Key(0x1e, true, false));
            d.input(rdp::Input::Key(0x1e, false, false));
        }
        d.input(rdp::Input::Mouse(0x9000, 40, 40));
        for x in 40..140 {
            d.input(rdp::Input::Mouse(0x0800, x, 40));
        }
        d.input(rdp::Input::Mouse(0x1000, 139, 40));
        d.input(rdp::Input::Mouse(0x0200 | 120, 139, 40));
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            let frame = d.frame.lock();
            if frame.sample(85, 5) == Some(keys.wrapping_add(48))
                && frame.sample(105, 5) == Some(202)
                && frame.sample(125, 5) == Some(wheel.wrapping_add(1))
            {
                break;
            }
            drop(frame);
            ensure!(Instant::now() < until, "keyboard, drag or wheel lost");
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
    let d = rdp::start(cfg, None, s.clone(), rt.handle())?;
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
