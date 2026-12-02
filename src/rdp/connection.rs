use super::Config;
use crate::{
    session::{Event, Session},
    ssh,
};
use anyhow::{Context, Result, bail};
use std::{io, net::TcpStream, time::Duration};
use tokio::time::timeout;

#[derive(Clone)]
pub enum Route {
    Direct,
    SameHost(ssh::Connection),
    Jump(ssh::Connection),
}

impl Route {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Direct => "RDP 直连",
            Self::SameHost(_) => "同机 SSH 隧道",
            Self::Jump(_) => "SSH 跳板",
        }
    }

    pub(super) async fn forward(
        &self,
        original: (&str, u16),
        host: &str,
        port: u16,
        session: &Session,
    ) -> Result<TcpStream> {
        let (jump, destination) = match self {
            Self::Direct => bail!("当前会话没有 SSH 隧道"),
            Self::SameHost(conn) if host.eq_ignore_ascii_case(original.0) && port == original.1 => {
                (conn, "127.0.0.1")
            }
            Self::SameHost(conn) | Self::Jump(conn) => (conn, host),
        };
        ssh::tunnel_socket(jump, destination, port, session)
            .await
            .with_context(|| format!("SSH 转发到 {destination}:{port} 失败"))
    }

    pub async fn files(&self, login: &ssh::Login, session: &Session) -> Result<ssh::Connection> {
        match self {
            Self::Direct => ssh::connect(login, None, session).await,
            Self::SameHost(connection) => Ok(connection.clone()),
            Self::Jump(jump) => ssh::connect(login, Some(jump), session).await,
        }
    }
}

pub(super) async fn select(
    config: &Config,
    target_ssh: &ssh::Login,
    jump: Option<&ssh::Login>,
    session: &Session,
) -> Result<(Route, Option<TcpStream>)> {
    if let Some(jump) = jump {
        session.send(Event::Status("正在连接 SSH 跳板…".into()));
        let conn = ssh::connect(jump, None, session)
            .await
            .with_context(|| format!("SSH 跳板 {}:{} 连接失败", jump.host, jump.port))?;
        return Ok((Route::Jump(conn), None));
    }
    session.send(Event::Status(format!(
        "正在直连 RDP {}:{}…",
        config.host, config.port
    )));
    let lookup = tokio::net::lookup_host((config.host.as_str(), config.port));
    let addresses: Vec<_> = timeout(Duration::from_secs(5), lookup)
        .await
        .with_context(|| format!("解析 RDP 主机 {} 超时", config.host))?
        .with_context(|| format!("无法解析 RDP 主机 {}", config.host))?
        .collect();
    anyhow::ensure!(
        !addresses.is_empty(),
        "RDP 主机 {} 没有可用地址",
        config.host
    );
    let tcp = timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addresses[..]),
    )
    .await
    .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut)));
    match tcp {
        Ok(socket) => {
            socket.set_nodelay(true)?;
            let socket = socket.into_std()?;
            socket.set_nonblocking(false)?;
            Ok((Route::Direct, Some(socket)))
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
            ) =>
        {
            let why = format!("RDP {}:{} 直连失败（{e}）", config.host, config.port);
            session.send(Event::Status(format!("{why}，正在连接同机 SSH…")));
            let connection = ssh::connect(target_ssh, None, session)
                .await
                .map_err(|cause| {
                    anyhow::anyhow!(
                        "{why}\nSSH {}:{} · {cause:#}",
                        target_ssh.host,
                        target_ssh.port
                    )
                    .context(format!("同机 SSH 连接失败 · {cause}"))
                })?;
            Ok((Route::SameHost(connection), None))
        }
        Err(e) => bail!(
            "RDP {}:{} 建立 TCP 连接失败 · {e}",
            config.host,
            config.port
        ),
    }
}

pub(super) fn reason(name: &str, default: &'static str) -> &'static str {
    match name {
        "ERRCONNECT_WRONG_PASSWORD" => "RDP 密码错误，请重新输入远程桌面账户的密码",
        "ERRCONNECT_LOGON_FAILURE" | "ERRCONNECT_AUTHENTICATION_FAILED" => {
            "RDP 登录被拒绝，用户名或密码可能错误，请核对远程桌面账户和域"
        }
        "ERRCONNECT_NO_OR_MISSING_CREDENTIALS" => "RDP 登录缺少凭据，请检查远程桌面账户和密码",
        "ERRCONNECT_PASSWORD_EXPIRED"
        | "ERRCONNECT_PASSWORD_CERTAINLY_EXPIRED"
        | "ERRCONNECT_PASSWORD_MUST_CHANGE" => "远程桌面账户的密码已到期或需要更改",
        "ERRCONNECT_ACCOUNT_DISABLED" => "远程桌面账户已停用",
        "ERRCONNECT_ACCOUNT_LOCKED_OUT" => "远程桌面账户已锁定",
        "ERRCONNECT_ACCOUNT_EXPIRED" => "远程桌面账户已到期",
        "ERRCONNECT_ACCOUNT_RESTRICTION" => "账户策略限制了远程桌面登录",
        "ERRCONNECT_LOGON_TYPE_NOT_GRANTED" | "ERRCONNECT_INSUFFICIENT_PRIVILEGES" => {
            "此账户没有远程桌面登录权限"
        }
        "ERRCONNECT_ACCESS_DENIED" => "远程桌面服务器拒绝访问，请检查账户权限",
        "ERRCONNECT_TLS_CONNECT_FAILED" => "RDP TLS 握手失败，请检查证书和服务端 TLS 配置",
        "ERRCONNECT_SECURITY_NEGO_CONNECT_FAILED" => "RDP 安全协议协商失败，请检查服务端的安全模式",
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrong_password_and_generic_auth_rejection_have_different_messages() {
        assert!(reason("ERRCONNECT_WRONG_PASSWORD", "").contains("密码错误"));
        let generic = reason("ERRCONNECT_LOGON_FAILURE", "");
        assert!(generic.contains("用户名或密码可能错误"));
        assert_ne!(generic, reason("ERRCONNECT_ACCOUNT_LOCKED_OUT", ""));
        assert_eq!(reason("UNKNOWN", "桌面连接已中断"), "桌面连接已中断");
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::live_tests::{ssh_login, test_session};
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    #[ignore = "requires an isolated SSH jump with the alternate-port marker service"]
    async fn changed_port_over_real_ssh() -> Result<()> {
        let session = test_session();
        let conn = ssh::connect(&ssh_login()?, None, &session).await?;
        for route in [Route::Jump(conn.clone()), Route::SameHost(conn)] {
            let socket = route
                .forward(("127.0.0.3", 3390), "127.0.0.3", 3391, &session)
                .await?;
            socket.set_nonblocking(true)?;
            let mut socket = tokio::net::TcpStream::from_std(socket)?;
            const EXPECTED: &[u8] = b"zterm alternate port\n";
            let mut response = [0; EXPECTED.len()];
            timeout(Duration::from_secs(3), socket.read_exact(&mut response)).await??;
            anyhow::ensure!(response == EXPECTED, "unexpected target port");
        }
        Ok(())
    }
}
