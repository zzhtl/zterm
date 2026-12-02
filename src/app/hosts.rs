use super::{Form, Mode, Resolution, SshForm};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

// This is the allowlist for disk persistence. Passwords, key passphrases and
// filesystem redirection grants belong exclusively to the in-memory session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SshSettings {
    host: String,
    port: String,
    user: String,
    key: String,
}

impl From<&SshForm> for SshSettings {
    fn from(f: &SshForm) -> Self {
        Self {
            host: f.host.trim().into(),
            port: f.port.trim().into(),
            user: f.user.trim().into(),
            key: f.key.trim().into(),
        }
    }
}
impl SshSettings {
    fn form(&self) -> SshForm {
        SshForm {
            host: self.host.clone(),
            port: self.port.clone(),
            user: self.user.clone(),
            key: self.key.clone(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Host {
    mode: Mode,
    host: String,
    port: String,
    user: String,
    domain: String,
    resolution: Resolution,
    ssh: Option<SshSettings>,
    jump: Option<SshSettings>,
}

impl Host {
    pub fn from_form(f: &Form) -> Self {
        let desktop = f.mode == Mode::Desktop;
        let (port, user) = if desktop {
            (&f.rdp_port, &f.user)
        } else {
            (&f.ssh.port, &f.ssh.user)
        };
        Self {
            mode: f.mode,
            host: f.host.trim().into(),
            port: port.trim().into(),
            user: user.trim().into(),
            domain: if desktop {
                f.domain.trim().into()
            } else {
                String::new()
            },
            resolution: f.res,
            ssh: (!desktop || f.custom_ssh).then(|| (&f.ssh).into()),
            jump: f.tunnel.then(|| (&f.jump).into()),
        }
    }
    pub fn form(&self) -> Form {
        let mut form = Form {
            mode: self.mode,
            host: self.host.clone(),
            domain: self.domain.clone(),
            res: self.resolution,
            tunnel: self.jump.is_some(),
            jump: self
                .jump
                .as_ref()
                .map(SshSettings::form)
                .unwrap_or_default(),
            ssh: self.ssh.as_ref().map(SshSettings::form).unwrap_or_default(),
            ..Default::default()
        };
        form.ssh.host.clear();
        if self.mode == Mode::Desktop {
            form.rdp_port = self.port.clone();
            form.user = self.user.clone();
            form.custom_ssh = self.ssh.is_some();
        } else {
            form.ssh.port = self.port.clone();
            form.ssh.user = self.user.clone();
        }
        form
    }
    fn account(&self) -> (&str, &str) {
        if self.mode == Mode::Desktop
            && let Some((domain, user)) = self.user.split_once('\\')
        {
            return (
                if self.domain.is_empty() {
                    domain
                } else {
                    &self.domain
                },
                user,
            );
        }
        (&self.domain, &self.user)
    }
    pub fn label(&self) -> String {
        let protocol = if self.mode == Mode::Desktop {
            "RDP"
        } else {
            "SSH"
        };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let (domain, name) = self.account();
        let user = if domain.is_empty() {
            name.to_owned()
        } else {
            format!("{domain}\\{name}")
        };
        let mut label = format!("{protocol} · {user}@{host}:{}", self.port);
        if let Some(j) = &self.jump {
            let via = if j.host.is_empty() {
                &self.host
            } else {
                &j.host
            };
            let who = if j.user.is_empty() {
                &self.user
            } else {
                &j.user
            };
            label.push_str(&format!("（经 {who}@{via}:{}）", j.port));
        }
        label
    }
    pub fn same_endpoint(&self, other: &Self) -> bool {
        let jump = |h: &Self| {
            h.jump.as_ref().map(|j| {
                let host = if j.host.is_empty() { &h.host } else { &j.host };
                let user = if j.user.is_empty() { &h.user } else { &j.user };
                (
                    host.to_ascii_lowercase(),
                    j.port.parse::<u16>().ok(),
                    user.clone(),
                )
            })
        };
        self.mode == other.mode
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port.parse::<u16>().ok() == other.port.parse::<u16>().ok()
            && self.account().1 == other.account().1
            && self.account().0.eq_ignore_ascii_case(other.account().0)
            && jump(self) == jump(other)
    }
}

#[derive(Default)]
pub(super) struct History {
    path: Option<PathBuf>,
    pub entries: Vec<Host>,
}
impl History {
    pub fn load() -> Result<Self> {
        let dirs = directories::ProjectDirs::from("", "", "zterm").context("找不到用户配置目录")?;
        Self::open(dirs.config_dir().join("hosts.json"))
    }
    fn read(path: &Path) -> Result<Vec<Host>> {
        match fs::File::open(path) {
            Ok(f) => Ok(serde_json::from_reader(f)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }
    fn open(path: PathBuf) -> Result<Self> {
        Ok(Self {
            entries: Self::read(&path)?,
            path: Some(path),
        })
    }
    pub fn remember(&mut self, host: &Host) -> Result<()> {
        let prepend = |list: &mut Vec<Host>| {
            list.retain(|old| !old.same_endpoint(host));
            list.insert(0, host.clone());
        };
        prepend(&mut self.entries);
        let Some(path) = &self.path else {
            return Ok(());
        };
        let dir = path.parent().context("主机记录目录无效")?;
        fs::create_dir_all(dir)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(dir.join("hosts.lock"))?;
        lock.lock()?;
        let mut entries = Self::read(path)?;
        prepend(&mut entries);
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(tmp.as_file_mut(), &entries)?;
        tmp.flush()?;
        tmp.persist(path)?;
        self.entries = entries;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_omits_secrets_and_drive_grants_and_deduplicates_by_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let mut history = History::open(path.clone()).unwrap();
        let mut form = Form {
            host: "rdp.example".into(),
            user: "alice".into(),
            password: String::from("test-secret-1").into(),
            tunnel: true,
            custom_ssh: true,
            share: Some("test-private-drive".into()),
            ..Default::default()
        };
        form.ssh.secret = String::from("test-secret-2").into();
        form.jump.secret = String::from("test-secret-3").into();
        form.jump.host = "bastion".into();
        form.ssh.key = "identity-file".into();
        let host = Host::from_form(&form);
        history.remember(&host).unwrap();
        form.res = Resolution::Hd;
        history.remember(&Host::from_form(&form)).unwrap();
        form.mode = Mode::Terminal;
        history.remember(&Host::from_form(&form)).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("test-secret") && !saved.contains("test-private-drive"));
        let h = History::open(path).unwrap();
        assert_eq!(h.entries.len(), 2);
        let restored = h.entries[1].form();
        assert!(
            restored.password.is_empty()
                && restored.ssh.secret.is_empty()
                && restored.jump.secret.is_empty()
                && restored.share.is_none()
        );
        assert_eq!(restored.ssh.key, "identity-file");
        assert_eq!(restored.jump.host, "bastion");
        assert_eq!(restored.res, Resolution::Hd);
    }
}
