use super::{Entry, child, entry_order};
use crate::{name_matches, session::Session, ssh};
use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use russh_sftp::{
    client::{RawSftpSession, error::Error},
    protocol::StatusCode,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{fs, runtime::Handle};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 1000;

#[derive(Default)]
pub(super) struct Filter {
    pub text: String,
    indices: Vec<usize>,
    pub search: Option<Search>,
    pub locate: Option<(SearchPath, OsString)>,
    pub scroll_to: Option<usize>,
}

impl Filter {
    pub fn rebuild(&mut self, entries: &[Entry], selection: &mut Option<usize>) {
        self.indices.clear();
        if self.text.is_empty() {
            return;
        }
        self.indices.extend(
            entries.iter().enumerate().filter_map(|(i, e)| {
                name_matches(&e.name.to_string_lossy(), &self.text).then_some(i)
            }),
        );
        if selection.is_some_and(|i| self.indices.binary_search(&i).is_err()) {
            *selection = None;
        }
    }

    pub fn index(&self, i: usize) -> usize {
        if self.text.is_empty() {
            i
        } else {
            self.indices[i]
        }
    }

    pub fn len(&self, entries: &[Entry]) -> usize {
        if self.text.is_empty() {
            entries.len()
        } else {
            self.indices.len()
        }
    }

    pub fn navigation(&mut self) {
        self.search = None;
        self.locate = None;
        self.scroll_to = None;
        self.text.clear();
        self.indices.clear();
    }

    pub fn listed(
        &mut self,
        root: &SearchPath,
        previous: Option<&[Entry]>,
        entries: &[Entry],
        selected: &mut Option<usize>,
    ) {
        if previous.is_none() {
            self.search = None;
        }
        if self.locate.as_ref().is_some_and(|(dir, _)| dir == root)
            && let Some((_, name)) = self.locate.take()
        {
            *selected = entries.iter().position(|e| e.name == name);
            self.scroll_to = *selected;
        } else {
            *selected = selected
                .and_then(|i| previous?.get(i))
                .and_then(|old| entries.binary_search_by(|e| entry_order(e, old)).ok());
        }
        self.rebuild(entries, selected);
    }
}

#[derive(Clone, PartialEq)]
pub(super) enum SearchPath {
    Local(PathBuf),
    Remote(String),
}

impl SearchPath {
    pub fn label(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Local(path) => path.to_string_lossy(),
            Self::Remote(path) => path.into(),
        }
    }

    pub fn location(&self, root: &SearchPath) -> Option<(SearchPath, OsString)> {
        match (root, self) {
            (SearchPath::Local(root), Self::Local(path)) => Some((
                SearchPath::Local(root.join(path.parent()?)),
                path.file_name()?.into(),
            )),
            (SearchPath::Remote(root), Self::Remote(path)) => {
                let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
                Some((
                    SearchPath::Remote(if dir.is_empty() {
                        root.clone()
                    } else {
                        child(root, dir)
                    }),
                    name.into(),
                ))
            }
            _ => None,
        }
    }
}

enum Update {
    Hits(Vec<SearchPath>),
    Done(String),
}

pub(super) struct Search {
    stop: CancellationToken,
    updates: Receiver<Update>,
    pub hits: Vec<SearchPath>,
    pub status: Option<String>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Search {
    pub fn start(
        rt: &Handle,
        session: &Session,
        root: SearchPath,
        connection: Option<ssh::Connection>,
        query: String,
    ) -> Self {
        let stop = session.stop.child_token();
        let cancel = stop.clone();
        let (tx, updates) = crossbeam_channel::unbounded();
        let session = session.clone();
        rt.spawn(async move {
            let mut results = Results {
                tx,
                session,
                query,
                batch: Vec::new(),
                count: 0,
                skipped: 0,
                last: Instant::now(),
            };
            let walk = async {
                match root {
                    SearchPath::Local(path) => results.local(&path).await,
                    SearchPath::Remote(path) => {
                        let conn = connection.ok_or_else(|| anyhow!("SFTP 已断开"))?;
                        results.remote(&conn, &path).await
                    }
                }
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                result = walk => Some(result),
            };
            results.flush();
            let mut message = match result {
                None => "已取消".into(),
                Some(Err(e)) => format!("搜索失败 · {e:#}"),
                Some(Ok(())) if results.count == LIMIT => {
                    format!("已达 {LIMIT} 项上限，请缩小关键词")
                }
                Some(Ok(())) => format!("找到 {} 项", results.count),
            };
            if results.skipped > 0 {
                message.push_str(&format!(" · 跳过 {} 个无法访问的目录", results.skipped));
            }
            results.notify(Update::Done(message));
        });
        Self {
            stop,
            updates,
            hits: vec![],
            status: None,
        }
    }

    pub fn poll(&mut self) {
        for update in self.updates.try_iter() {
            match update {
                Update::Hits(batch) => self.hits.extend(batch),
                Update::Done(status) => self.status = Some(status),
            }
        }
    }

    pub fn controls(&mut self, ui: &mut egui::Ui) -> bool {
        self.poll();
        if let Some(status) = &self.status {
            ui.label(status);
        } else {
            ui.label(format!("搜索中 · {} 项", self.hits.len()));
            if ui.small_button("取消").clicked() {
                self.stop.cancel();
            }
        }
        ui.small_button("返回目录").clicked()
    }
}

struct Results {
    tx: Sender<Update>,
    session: Session,
    query: String,
    batch: Vec<SearchPath>,
    count: usize,
    skipped: usize,
    last: Instant,
}

impl Results {
    fn notify(&self, update: Update) {
        if self.tx.send(update).is_ok() && *self.session.foreground.read() {
            self.session.ui.request_repaint();
        }
    }

    fn flush(&mut self) {
        if !self.batch.is_empty() {
            let batch = std::mem::take(&mut self.batch);
            self.notify(Update::Hits(batch));
            self.last = Instant::now();
        }
    }

    fn hit(&mut self, path: SearchPath) {
        self.count += 1;
        self.batch.push(path);
        if self.count == 1
            || self.batch.len() >= 64
            || self.last.elapsed() >= Duration::from_millis(100)
        {
            self.flush();
        }
    }

    async fn local(&mut self, root: &Path) -> Result<()> {
        let mut dirs = vec![PathBuf::new()];
        while let Some(relative) = dirs.pop() {
            let mut dir = match fs::read_dir(root.join(&relative)).await {
                Ok(dir) => dir,
                Err(e)
                    if !relative.as_os_str().is_empty()
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                        ) =>
                {
                    self.skipped += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            while let Some(entry) = dir.next_entry().await? {
                let kind = entry.file_type().await?;
                if !kind.is_file() && !kind.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                if name_matches(&name.to_string_lossy(), &self.query) {
                    self.hit(SearchPath::Local(relative.join(&name)));
                    if self.count == LIMIT {
                        return Ok(());
                    }
                }
                if kind.is_dir() {
                    dirs.push(relative.join(name));
                }
            }
        }
        Ok(())
    }

    async fn remote(&mut self, conn: &ssh::Connection, root: &str) -> Result<()> {
        let channel = conn.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        let fs = RawSftpSession::new(channel.into_stream());
        fs.init().await?;
        let mut dirs = vec![String::new()];
        while let Some(relative) = dirs.pop() {
            let path = if relative.is_empty() {
                root.to_owned()
            } else {
                child(root, &relative)
            };
            let handle = match fs.opendir(path.as_str()).await {
                Ok(h) => h.handle,
                Err(Error::Status(s))
                    if !relative.is_empty()
                        && matches!(
                            s.status_code,
                            StatusCode::PermissionDenied | StatusCode::NoSuchFile
                        ) =>
                {
                    self.skipped += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            loop {
                let page = match fs.readdir(handle.as_str()).await {
                    Ok(page) => page,
                    Err(Error::Status(s)) if s.status_code == StatusCode::Eof => break,
                    Err(Error::Status(s)) if s.status_code == StatusCode::PermissionDenied => {
                        self.skipped += 1;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                for entry in page.files {
                    let name = entry.filename;
                    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                        continue;
                    }
                    let kind = if entry.attrs.permissions.is_some() {
                        entry.attrs.file_type()
                    } else {
                        match fs.lstat(child(&path, &name)).await {
                            Ok(attrs) => attrs.attrs.file_type(),
                            Err(Error::Status(s))
                                if matches!(
                                    s.status_code,
                                    StatusCode::NoSuchFile | StatusCode::PermissionDenied
                                ) =>
                            {
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    };
                    if !kind.is_file() && !kind.is_dir() {
                        continue;
                    }
                    let matched = name_matches(&name, &self.query);
                    if !matched && !kind.is_dir() {
                        continue;
                    }
                    let relative = if relative.is_empty() {
                        name
                    } else {
                        child(&relative, &name)
                    };
                    if matched {
                        self.hit(SearchPath::Remote(relative.clone()));
                        if self.count == LIMIT {
                            return Ok(());
                        }
                    }
                    if kind.is_dir() {
                        dirs.push(relative);
                    }
                }
            }
            fs.close(handle).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn filter_keeps_original_indices_and_clears_hidden_selections() {
        let entries: Vec<_> = (0..100000)
            .map(|i| Entry {
                name: format!("日志-{i:05}.TXT").into(),
                dir: false,
                size: 0,
            })
            .collect();
        let mut filter = Filter {
            text: "志-99".into(),
            ..Default::default()
        };
        let mut selected = Some(99100);
        let now = Instant::now();
        filter.rebuild(&entries, &mut selected);
        eprintln!("100k directory filter: {:?}", now.elapsed());
        assert_eq!(
            (filter.len(&entries), filter.index(100), selected),
            (1000, 99100, Some(99100))
        );
        filter.text = "00001.txt".into();
        filter.rebuild(&entries, &mut selected);
        assert_eq!((filter.index(0), selected), (1, None));
        filter.text.clear();
        filter.rebuild(&entries, &mut selected);
        assert_eq!(filter.index(99100), 99100);
    }

    async fn finish(search: &mut Search) {
        tokio::time::timeout(Duration::from_secs(12), async {
            while search.status.is_none() {
                search.poll();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn local_recursive_limit_symlinks_locate_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = SearchPath::Local(dir.path().into());
        let nested = dir.path().join("folder");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("目标.TxT"), "fixture").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), nested.join("cycle")).unwrap();
        let s = Session::new(&Default::default()).0;
        let rt = Handle::current();
        let mut search = Search::start(&rt, &s, root.clone(), None, ".txt".into());
        finish(&mut search).await;
        assert_eq!(search.hits.len(), 1);
        assert!(
            matches!(search.hits[0].location(&root), Some((SearchPath::Local(p), n)) if p == nested && n == "目标.TxT")
        );
        for i in 0..LIMIT + 2 {
            std::fs::write(nested.join(format!("f{i}.txt")), "").unwrap();
        }
        let mut many = Search::start(&rt, &s, root.clone(), None, "txt".into());
        finish(&mut many).await;
        assert_eq!(many.hits.len(), LIMIT);
        assert!(many.status.as_deref().unwrap().contains("上限"));
        let mut cancelled = Search::start(&rt, &s, root, None, "".into());
        cancelled.stop.cancel();
        finish(&mut cancelled).await;
        assert_eq!(cancelled.status.as_deref(), Some("已取消"));
    }

    #[tokio::test]
    #[ignore = "requires a loopback SSH/SFTP account and shared test directory"]
    async fn sftp_recursive_search_reuses_connection_and_locates() -> Result<()> {
        let s = crate::live_tests::test_session();
        let conn = ssh::connect(&crate::live_tests::ssh_login()?, None, &s).await?;
        let dir = tempfile::tempdir_in(std::env::var("ZTERM_TEST_REMOTE_DIR")?)?;
        let base = dir.path().to_str().unwrap();
        let root = SearchPath::Remote(base.into());
        std::fs::create_dir(dir.path().join("sub"))?;
        std::fs::write(dir.path().join("sub/目标.TxT"), "test")?;
        let mut search = Search::start(
            &Handle::current(),
            &s,
            root.clone(),
            Some(conn.clone()),
            "txt".into(),
        );
        finish(&mut search).await;
        assert_eq!(search.hits.len(), 1, "{:?}", search.status);
        assert!(
            matches!(search.hits[0].location(&root),Some((SearchPath::Remote(p), n)) if p == format!("{base}/sub") && n == "目标.TxT")
        );
        assert!(!conn.is_closed());
        Ok(())
    }
}
