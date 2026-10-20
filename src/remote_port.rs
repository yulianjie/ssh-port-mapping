use crate::config::{ForwardKind, TunnelConfig};
use crate::ssh::connection_args;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SCRIPT: &str = include_str!("remote_port.py");
const REMOTE_COMMAND: &str = "if command -v python3 >/dev/null 2>&1; then if command -v sudo >/dev/null 2>&1 && sudo -n -- python3 -c 'import os' >/dev/null 2>&1; then exec sudo -n -- python3 -; else exec python3 -; fi; else echo 'PortWeave requires Linux and python3' >&2; exit 1; fi";
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Listener {
    pub address: String,
    pub port: u16,
    pub inode: String,
    pub state: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteProcess {
    pub pid: u32,
    pub uid: u32,
    pub comm: String,
    pub exe: String,
    pub start_ticks: u64,
    pub started: String,
    pub other_ports: Vec<u16>,
    pub children: Vec<u32>,
    pub connections: u64,
    pub close_wait: u64,
    pub is_ssh_session: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Inspection {
    pub version: u8,
    pub port: u16,
    pub listeners: Vec<Listener>,
    pub processes: Vec<RemoteProcess>,
    pub blockers: Vec<String>,
    pub can_terminate: bool,
    pub identity: serde_json::Value,
}

impl Inspection {
    pub fn can_confirm(&self, port: u16) -> bool {
        self.version == 1
            && self.port == port
            && self.can_terminate
            && self.blockers.is_empty()
            && !self.listeners.is_empty()
            && self.listeners.iter().all(|listener| listener.port == port)
            && self.processes.len() == 1
            && self.processes[0].is_ssh_session
            && self.processes[0].other_ports.is_empty()
            && self.processes[0].children.is_empty()
    }
}

pub fn is_forward_conflict(line: &str, port: u16) -> bool {
    line.trim() == format!("Error: remote port forwarding failed for listen port {port}")
}

pub fn inspect(config: &TunnelConfig) -> Result<Inspection, String> {
    let value = execute(
        config,
        serde_json::json!({"operation": "inspect", "port": config.bind_port}),
    )?;
    let inspection: Inspection =
        serde_json::from_value(value).map_err(|_| "远端返回的进程信息无效".to_string())?;
    if inspection.version != 1 || inspection.port != config.bind_port {
        return Err("远端检查结果与当前端口不匹配".into());
    }
    Ok(inspection)
}

pub fn terminate(config: &TunnelConfig, inspection: &Inspection) -> Result<(), String> {
    if !inspection.can_confirm(config.bind_port) {
        return Err("请先检查占用进程，再手动确认关闭".into());
    }
    let value = execute(
        config,
        serde_json::json!({
            "operation": "terminate", "port": config.bind_port, "expected": inspection
        }),
    )?;
    if value.get("released").and_then(|value| value.as_bool()) != Some(true) {
        return Err("未能确认端口已释放，请重新检查".into());
    }
    Ok(())
}

fn execute(config: &TunnelConfig, request: serde_json::Value) -> Result<serde_json::Value, String> {
    config.validate()?;
    if config.kind != ForwardKind::Remote {
        return Err("仅远程转发支持检查远端端口".into());
    }
    let mut command = Command::new("ssh");
    command.args([
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ConnectionAttempts=1",
        "-o",
        "RemoteCommand=none",
        "-o",
        "SessionType=default",
    ]);
    command.args(connection_args(config));
    command
        .arg(format!("{}@{}", config.user, config.host))
        .arg(REMOTE_COMMAND);
    let input = format!(
        "{SCRIPT}\nmain(json.loads(bytes.fromhex('{}')))\n",
        hex(&serde_json::to_vec(&request).map_err(|_| "无法编码远端请求")?)
    );
    let output = run_bounded(command, input.into_bytes(), TIMEOUT)?;
    let envelope: serde_json::Value = serde_json::from_slice(&output)
        .map_err(|_| "远端未返回有效结果；需要 Linux、python3 及读取进程信息的权限".to_string())?;
    if envelope.get("ok").and_then(|value| value.as_bool()) != Some(true) {
        return Err(envelope
            .get("error")
            .and_then(|value| value.as_str())
            .unwrap_or("远端操作失败，请重新检查")
            .to_string());
    }
    envelope
        .get("result")
        .cloned()
        .ok_or_else(|| "远端结果不完整".into())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn run_bounded(mut command: Command, input: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动检查连接：{error}"))?;
    let mut stdin = child.stdin.take().ok_or("无法写入检查请求")?;
    thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let stdout = child.stdout.take().ok_or("无法读取检查结果")?;
    let stderr = child.stderr.take().ok_or("无法读取连接错误")?;
    let (tx, rx) = mpsc::channel();
    for (kind, stream) in [
        (true, Box::new(stdout) as Box<dyn Read + Send>),
        (false, Box::new(stderr)),
    ] {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stream.take(1024 * 1024 + 1).read_to_end(&mut bytes);
            let _ = tx.send((kind, result.map(|_| bytes)));
        });
    }
    drop(tx);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(25)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if let Err(error) = result {
                    format!("无法检查连接状态：{error}")
                } else {
                    "远端操作超时，结果可能尚未返回；请重新检查后再决定，不会自动重复关闭".into()
                });
            }
        }
    };
    let mut output = Vec::new();
    for _ in 0..2 {
        let (is_stdout, bytes) = rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "远端输出读取超时，请重新检查")?;
        let bytes = bytes.map_err(|_| "无法读取远端结果")?;
        if bytes.len() > 1024 * 1024 {
            return Err("远端输出过大，已停止读取".into());
        }
        if is_stdout {
            output = bytes;
        }
    }
    if !status.success() {
        // OpenSSH stderr may contain ProxyCommand arguments or credentials; keep it out of UI/logs.
        return Err("检查连接失败；请确认 SSH 可连接、远端有 python3，且无需交互输入密码".into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Inspection {
        serde_json::from_value(serde_json::json!({
            "version": 1, "port": 17897, "listeners": [{"address": "127.0.0.1", "port": 17897, "inode": "100", "state": "0A"}],
            "processes": [{"pid": 123, "uid": 1000, "comm": "sshd", "exe": "/usr/sbin/sshd", "start_ticks": 1,
                "started": "2026-10-20T00:00:00Z", "other_ports": [], "children": [], "connections": 2,
                "close_wait": 1, "is_ssh_session": true}], "blockers": [], "can_terminate": true, "identity": {}
        })).unwrap()
    }

    #[test]
    fn refuses_confirmation_for_different_port_or_unsafe_report() {
        let original = report();
        assert!(original.can_confirm(17897));
        assert!(!original.can_confirm(17898));
        let mut changed = original.clone();
        changed.processes[0].children.push(456);
        assert!(!changed.can_confirm(17897));
        changed = original.clone();
        changed.processes[0].other_ports.push(9000);
        assert!(!changed.can_confirm(17897));
        changed = original.clone();
        changed.blockers.push("权限不足".into());
        assert!(!changed.can_confirm(17897));
        changed = original;
        changed.can_terminate = false;
        assert!(!changed.can_confirm(17897));
    }

    #[test]
    fn recognizes_only_the_configured_remote_forward_error() {
        assert!(is_forward_conflict(
            "Error: remote port forwarding failed for listen port 17897",
            17897
        ));
        assert!(!is_forward_conflict(
            "Error: remote port forwarding failed for listen port 17898",
            17897
        ));
        assert!(!is_forward_conflict(
            "bind [127.0.0.1]:17897: Address already in use",
            17897
        ));
    }

    #[test]
    fn hex_request_cannot_add_python_or_shell_statements() {
        assert_eq!(hex(b"'\n$()`"), "270a24282960");
    }
}
