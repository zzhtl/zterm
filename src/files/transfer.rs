use super::child;
use crate::{
    rdp::clipboard::{FILE_LIMIT, safe_name},
    session::{Progress, Session},
};
use anyhow::{Context, Result, bail, ensure};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use std::path::Path;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

struct Item {
    relative: String,
    bytes: Option<u64>,
} // Directories have no byte count.
impl Item {
    fn remote(&self, root: &str) -> String {
        if self.relative.is_empty() {
            root.into()
        } else {
            child(root, &self.relative)
        }
    }
    fn local(&self, root: &Path) -> std::path::PathBuf {
        if self.relative.is_empty() {
            root.into()
        } else {
            root.join(&self.relative)
        }
    }
}
fn relative(parent: &str, name: &str) -> Result<String> {
    safe_name(name)?;
    Ok(if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}/{name}")
    })
}
fn check_kind(dir: bool, regular: bool, size: Option<u64>, clipboard: bool) -> Result<Option<u64>> {
    if dir {
        ensure!(!clipboard, "文件夹请使用上传或下载按钮");
        return Ok(None);
    }
    ensure!(regular, "传输支持普通文件和目录，遇到符号链接或特殊文件");
    let size = size.context("无法确定文件大小")?;
    ensure!(
        !clipboard || size <= FILE_LIMIT,
        "剪贴板单文件上限为 50 MiB，请使用上传或下载按钮"
    );
    Ok(Some(size))
}

async fn local_tree(root: &Path, clip: bool, s: &Session) -> Result<Vec<Item>> {
    let mut pending = vec![String::new()];
    let mut items = vec![];
    while let Some(path) = pending.pop() {
        ensure!(!s.stop.is_cancelled(), "已取消");
        let mut item = Item {
            relative: path,
            bytes: None,
        };
        let full = item.local(root);
        let m = fs::symlink_metadata(&full).await?;
        let bytes = check_kind(m.is_dir(), m.is_file(), Some(m.len()), clip)
            .with_context(|| full.display().to_string())?;
        if m.is_dir() {
            let mut dir = fs::read_dir(&full).await?;
            while let Some(entry) = dir.next_entry().await? {
                pending.push(relative(
                    &item.relative,
                    entry.file_name().to_str().context("无效的文件名")?,
                )?);
            }
        }
        item.bytes = bytes;
        items.push(item);
    }
    Ok(items)
}

async fn remote_tree(sftp: &SftpSession, root: &str, clip: bool, s: &Session) -> Result<Vec<Item>> {
    let mut pending = vec![(String::new(), sftp.symlink_metadata(root).await?)];
    let mut items = vec![];
    while let Some((path, m)) = pending.pop() {
        ensure!(!s.stop.is_cancelled(), "已取消");
        let kind = m.file_type();
        let bytes = check_kind(kind.is_dir(), kind.is_file(), m.size, clip)
            .with_context(|| format!("{root}/{path}"))?;
        let item = Item {
            relative: path,
            bytes,
        };
        if kind.is_dir() {
            for entry in sftp.read_dir(item.remote(root)).await? {
                let name = entry.file_name();
                if name != "." && name != ".." {
                    pending.push((relative(&item.relative, &name)?, entry.metadata()));
                }
            }
        }
        items.push(item);
    }
    Ok(items)
}
fn total(items: &[Item]) -> Result<u64> {
    items
        .iter()
        .filter_map(|i| i.bytes)
        .try_fold(0u64, |sum, n| {
            sum.checked_add(n).context("传输大小超出范围")
        })
}

async fn copy_stream(
    mut src: impl AsyncRead + Unpin,
    mut dst: impl AsyncWrite + Unpin,
    size: u64,
    offset: u64,
    task: &Progress,
) -> Result<()> {
    let copied = async {
        let mut buffer = vec![0u8; 128 * 1024];
        let mut done = 0;
        loop {
            let n = tokio::select! {
                _=task.cancel.cancelled()=>bail!("已取消"),
                read=src.read(&mut buffer)=>read?,
            };
            if n == 0 {
                break;
            }
            done += n as u64;
            ensure!(done <= size, "源文件大小已变更");
            tokio::select! {
                _=task.cancel.cancelled()=>bail!("已取消"),
                written=dst.write_all(&buffer[..n])=>written?,
            }
            task.update(offset + done);
        }
        ensure!(done == size, "源文件传输不完整");
        dst.flush().await?;
        anyhow::Ok(())
    }
    .await;
    // Close the SFTP handle before trying to remove a partial upload, also on cancellation.
    let closed = dst.shutdown().await;
    copied?;
    Ok(closed?)
}

pub async fn upload(
    sftp: &SftpSession,
    local: &Path,
    dir: &str,
    clipboard: bool,
    s: &Session,
) -> Result<()> {
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .context("请选择文件或目录")?;
    safe_name(name)?;
    let dest = child(dir, name);
    ensure!(
        !sftp.try_exists(&dest).await?,
        "远端已存在同名项目 · {name}"
    );
    let items = local_tree(local, clipboard, s).await?;
    let token = tempfile::Builder::new()
        .prefix(".zterm-")
        .suffix(".part")
        .tempfile()?;
    let staging = child(
        dir,
        &token
            .path()
            .file_name()
            .context("临时文件名")?
            .to_string_lossy(),
    );
    let task = Progress::new(s, format!("上传 · {name}"), total(&items)?);
    let mut created = Vec::new();
    let result = async {
        let mut done = 0;
        for item in &items {
            ensure!(!task.cancel.is_cancelled(), "已取消");
            let remote = item.remote(&staging);
            if let Some(size) = item.bytes {
                let source = item.local(local);
                ensure!(
                    fs::symlink_metadata(&source).await?.is_file(),
                    "源文件类型已变更"
                );
                let input = fs::File::open(source).await?;
                let out = sftp
                    .open_with_flags(
                        &remote,
                        OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
                    )
                    .await?;
                created.push((remote, false));
                copy_stream(input, out, size, done, &task).await?;
                done += size;
            } else {
                sftp.create_dir(&remote).await?;
                created.push((remote, true));
            }
        }
        ensure!(!task.cancel.is_cancelled(), "已取消");
        // Standard SFTP v3 RENAME must fail if a destination already exists.
        sftp.rename(&staging, &dest).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(mut error) = result {
        for (path, is_dir) in created.iter().rev() {
            let cleanup = if *is_dir {
                sftp.remove_dir(path).await
            } else {
                sftp.remove_file(path).await
            };
            if let Err(e) = cleanup {
                error = error.context(format!("未能清理临时项目 {staging} · {e}"));
                break;
            }
        }
        task.finish(if task.cancel.is_cancelled() {
            format!("{error:#}")
        } else {
            format!("失败 · {error:#}")
        });
        return Err(error);
    }
    task.finish("已完成");
    Ok(())
}

// Publish the whole staged tree with no-replace semantics, even if a second
// transfer creates the destination between the initial check and this rename.
#[cfg(unix)]
fn publish(source: &Path, dest: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, dest, RenameFlags::NOREPLACE).map_err(Into::into)
}
#[cfg(windows)]
fn publish(source: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let source = wide(source);
    let dest = wide(dest);
    // SAFETY: both pointers reference live NUL-terminated UTF-16 buffers.
    if unsafe { MoveFileW(source.as_ptr(), dest.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub async fn download(
    sftp: &SftpSession,
    remote: &str,
    dir: &Path,
    clipboard: bool,
    s: &Session,
) -> Result<()> {
    let name = remote.rsplit('/').next().context("请选择文件或目录")?;
    safe_name(name)?;
    let dest = dir.join(name);
    ensure!(!dest.try_exists()?, "本地已存在同名项目 · {name}");
    let items = remote_tree(sftp, remote, clipboard, s).await?;
    let temp = tempfile::Builder::new().prefix(".zterm-").tempdir_in(dir)?;
    let staging = temp.path().join("content");
    let task = Progress::new(s, format!("下载 · {name}"), total(&items)?);
    let result = async {
        let mut done = 0;
        for item in &items {
            ensure!(!task.cancel.is_cancelled(), "已取消");
            let local = item.local(&staging);
            if let Some(size) = item.bytes {
                let input = sftp.open(item.remote(remote)).await?;
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                let out = options.open(local).await?;
                copy_stream(input, out, size, done, &task).await?;
                done += size;
            } else {
                fs::create_dir(local).await?;
            }
        }
        ensure!(!task.cancel.is_cancelled(), "已取消");
        if items[0].bytes.is_some() {
            // Keep tempfile's hard-link fallback on filesystems without exclusive rename.
            tempfile::TempPath::try_from_path(&staging)?.persist_noclobber(&dest)?;
        } else {
            publish(&staging, &dest)?;
        }
        anyhow::Ok(())
    }
    .await;
    task.finish(match &result {
        Ok(()) => "已完成".into(),
        Err(e) if task.cancel.is_cancelled() => format!("{e:#}"),
        Err(e) => format!("失败 · {e:#}"),
    });
    result
}
