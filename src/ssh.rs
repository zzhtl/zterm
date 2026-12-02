use crate::session::Session;
use anyhow::{Context, Result, bail, ensure};
use russh::{
    client,
    keys::{self, PrivateKeyWithHashAlg, PublicKeyOrCertificate},
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    sync::watch,
    time::timeout,
};
use zeroize::Zeroizing;

mod handshake;

#[derive(Clone)]
pub struct Login {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub secret: Zeroizing<String>,
    pub key: Option<PathBuf>,
}

pub type Connection = Arc<client::Handle<HostKey>>;
pub struct HostKey {
    host: String,
    port: u16,
    store: PathBuf,
    session: Session,
    confirming: Option<watch::Sender<bool>>,
}

impl client::Handler for HostKey {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, presented: &PublicKeyOrCertificate) -> Result<bool> {
        let confirming = self.confirming.take();
        if confirming.as_ref().is_some_and(watch::Sender::is_closed) {
            return Ok(false);
        }
        let PublicKeyOrCertificate::PublicKey { key, .. } = presented else {
            bail!("SSH 主机使用证书，请配置普通主机公钥");
        };
        if self.store.try_exists()? {
            std::fs::File::open(&self.store)?;
        }
        if keys::check_known_hosts_path(&self.host, self.port, key, &self.store)
            .context("SSH 主机密钥校验失败，请核对服务器身份")?
        {
            return Ok(true);
        }
        let message = format!(
            "首次连接 SSH {}:{}\n{}\n请与服务器管理员核对主机指纹。",
            self.host,
            self.port,
            key.fingerprint(keys::HashAlg::Sha256)
        );
        let accepted = if let Some(confirming) = confirming {
            if confirming.send(true).is_err() {
                return Ok(false);
            }
            let answer = tokio::select! {
                answer = self.session.trust(message) => answer,
                _ = confirming.closed() => false,
            };
            let _ = confirming.send(false);
            answer
        } else {
            self.session.trust(message).await
        };
        if !accepted {
            return Ok(false);
        }
        keys::known_hosts::learn_known_hosts_path(&self.host, self.port, key, &self.store)?;
        Ok(true)
    }
}

const HANDSHAKE_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn connect(
    login: &Login,
    jump: Option<&Connection>,
    session: &Session,
) -> Result<Connection> {
    let dirs = directories::ProjectDirs::from("", "", "zterm").context("找不到用户配置目录")?;
    let (confirming, dialog) = watch::channel(false);
    let check = HostKey {
        confirming: Some(confirming),
        host: login.host.clone(),
        port: login.port,
        store: dirs.config_dir().join("known_hosts"),
        session: session.clone(),
    };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(20)),
        ..Default::default()
    });
    let mut handle = if let Some(jump) = jump {
        let ch = timeout(
            Duration::from_secs(15),
            jump.channel_open_direct_tcpip(&login.host, login.port.into(), "127.0.0.1", 0),
        )
        .await??;
        handshake::connect(
            config,
            ch.into_stream(),
            check,
            dialog,
            HANDSHAKE_IDLE_TIMEOUT,
        )
        .await?
    } else {
        let tcp = timeout(
            Duration::from_secs(15),
            TcpStream::connect((login.host.as_str(), login.port)),
        )
        .await??;
        tcp.set_nodelay(true)?;
        handshake::connect(config, tcp, check, dialog, HANDSHAKE_IDLE_TIMEOUT).await?
    };
    let auth = if let Some(path) = &login.key {
        let key = keys::load_secret_key(
            path,
            (!login.secret.is_empty()).then_some(login.secret.as_str()),
        )
        .context("读取 SSH 私钥失败")?;
        let alg = handle.best_supported_rsa_hash().await?.flatten();
        handle
            .authenticate_publickey(&login.user, PrivateKeyWithHashAlg::new(Arc::new(key), alg))
            .await?
    } else {
        handle
            .authenticate_password(&login.user, login.secret.as_str())
            .await?
    };
    if !auth.success() {
        if login.key.is_some() {
            bail!("SSH 公钥认证被拒绝，请核对 SSH 用户名和私钥");
        }
        bail!("SSH 密码认证被拒绝，请核对 SSH 用户名、密码以及服务器是否允许密码登录");
    }
    Ok(Arc::new(handle))
}

/// Give FreeRDP one end of a private, already-connected socket pair. Only the
/// direct-tcpip transport is substituted; TLS and NLA still see the target name.
pub async fn tunnel_socket(
    connection: &Connection,
    host: &str,
    port: u16,
    session: &Session,
) -> Result<std::net::TcpStream> {
    let ch = timeout(
        Duration::from_secs(15),
        connection.channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0),
    )
    .await??;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let client = TcpStream::connect(listener.local_addr()?).await?;
    let (mut peer, addr) = listener.accept().await?;
    ensure!(addr == client.local_addr()?, "隧道套接字身份不匹配");
    client.set_nodelay(true)?;
    peer.set_nodelay(true)?;
    let stop = session.stop.clone();
    tokio::spawn(async move {
        let mut ssh = ch.into_stream();
        tokio::select! { _ = stop.cancelled() => (), _ = copy_bidirectional(&mut peer, &mut ssh) => () }
    });
    let socket = client.into_std()?;
    socket.set_nonblocking(false)?;
    Ok(socket)
}
