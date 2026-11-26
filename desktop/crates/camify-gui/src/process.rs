//! Processos externos: `adb`, o daemon e o viewer.
//!
//! Nada aqui bloqueia a UI: `adb` roda numa thread, e stdout/stderr do daemon
//! e do viewer são drenados por threads que enviam linhas por um canal.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;

use eframe::egui;

use crate::parse::{parse_adb_devices, Device};

/// Eventos entregues à UI pelo canal.
pub enum Event {
    /// Uma linha do stdout/stderr do daemon.
    DaemonLine { text: String, stderr: bool },
    /// Uma linha do stdout/stderr do viewer.
    ViewerLine { text: String, stderr: bool },
    /// Resultado de `adb devices -l`.
    Devices(Result<Vec<Device>, String>),
}

/// Parâmetros para iniciar o `camifyd`.
pub struct DaemonConfig {
    pub binary: String,
    pub serial: Option<String>,
    pub v4l2: String,
    pub mode: Option<String>,
    pub launch: bool,
}

impl DaemonConfig {
    /// Linha de comando legível para o log.
    pub fn command_line(&self) -> String {
        let mut parts = vec![self.binary.clone()];
        if let Some(serial) = self.serial.as_deref().filter(|value| !value.is_empty()) {
            parts.push("--device".into());
            parts.push(serial.into());
        }
        parts.push("--v4l2".into());
        parts.push(self.v4l2.clone());
        if let Some(mode) = self.mode.as_deref().filter(|value| !value.trim().is_empty()) {
            parts.push("--mode".into());
            parts.push(mode.into());
        }
        if self.launch {
            parts.push("--launch".into());
        }
        parts
            .into_iter()
            .map(|part| {
                if part.chars().any(char::is_whitespace) {
                    format!("{part:?}")
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Pasta `desktop/` do repositório, inferida a partir do executável.
pub fn desktop_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let is_target = bin_dir
                .file_name()
                .map(|name| name == "release" || name == "debug")
                .unwrap_or(false);
            if is_target {
                if let Some(desktop) = bin_dir.parent().and_then(Path::parent) {
                    return desktop.to_path_buf();
                }
            }
            return bin_dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Caminho padrão do daemon: ao lado da GUI, com fallback para
/// `desktop/target/release/camifyd` e, por último, o `camifyd` do PATH.
pub fn default_daemon_path() -> String {
    let desktop = desktop_dir();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("camifyd");
            if sibling.exists() {
                return sibling.display().to_string();
            }
            let release = desktop.join("target/release/camifyd");
            if release.exists() {
                return release.display().to_string();
            }
            let debug = desktop.join("target/debug/camifyd");
            if debug.exists() {
                return debug.display().to_string();
            }
            if dir
                .file_name()
                .map(|name| name == "release" || name == "debug")
                .unwrap_or(false)
            {
                return sibling.display().to_string();
            }
        }
    }
    "camifyd".to_string()
}

/// Roda `adb devices -l` e devolve os aparelhos.
pub fn list_devices() -> Result<Vec<Device>, String> {
    let output = Command::new("adb")
        .args(["devices", "-l"])
        .output()
        .map_err(|err| format!("não foi possível executar `adb devices -l`: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!(
            "`adb devices -l` falhou ({}): {}",
            output.status,
            if detail.is_empty() { "(sem saída)" } else { detail }
        ));
    }

    Ok(parse_adb_devices(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Dispara `adb devices -l` numa thread e entrega o resultado pelo canal.
pub fn refresh_devices(tx: Sender<Event>, ctx: egui::Context) {
    thread::spawn(move || {
        let result = list_devices();
        let _ = tx.send(Event::Devices(result));
        ctx.request_repaint();
    });
}

/// Inicia o daemon com stdout/stderr conectados ao canal de eventos.
pub fn spawn_daemon(
    config: &DaemonConfig,
    cwd: &Path,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> std::io::Result<Child> {
    if config.binary.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "caminho do daemon vazio",
        ));
    }

    let mut command = Command::new(&config.binary);
    if let Some(serial) = config.serial.as_deref().filter(|value| !value.is_empty()) {
        command.arg("--device").arg(serial);
    }
    command.arg("--v4l2").arg(&config.v4l2);
    if let Some(mode) = config.mode.as_deref().filter(|value| !value.trim().is_empty()) {
        command.arg("--mode").arg(mode);
    }
    if config.launch {
        command.arg("--launch");
    }

    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;

    if let Some(stdout) = child.stdout.take() {
        pump(stdout, false, true, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, true, true, tx, ctx);
    }

    Ok(child)
}

/// Executa o viewer configurado, com cwd na pasta `desktop`.
pub fn spawn_viewer(
    configured: &str,
    cwd: &Path,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> Result<Child, String> {
    let configured = configured.trim();
    if configured.is_empty() {
        return Err("caminho do viewer vazio".to_string());
    }

    let path = if Path::new(configured).is_absolute() {
        PathBuf::from(configured)
    } else {
        cwd.join(configured)
    };

    if !path.exists() {
        return Err(format!("viewer não encontrado: {}", path.display()));
    }

    let executable = path
        .metadata()
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);

    let mut command = if executable {
        Command::new(&path)
    } else {
        let mut command = Command::new("bash");
        command.arg(&path);
        command
    };

    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|err| {
        format!(
            "não foi possível executar o viewer {}: {err}",
            path.display()
        )
    })?;

    if let Some(stdout) = child.stdout.take() {
        pump(stdout, false, false, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, true, false, tx, ctx);
    }

    Ok(child)
}

/// Lê um pipe linha a linha e envia os eventos para a UI.
fn pump<R: Read + Send + 'static>(
    stream: R,
    stderr: bool,
    from_daemon: bool,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    let event = if from_daemon {
                        Event::DaemonLine { text, stderr }
                    } else {
                        Event::ViewerLine { text, stderr }
                    };
                    if tx.send(event).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
                Err(err) => {
                    let source = if from_daemon { "daemon" } else { "viewer" };
                    let text = format!("[gui] erro lendo a saída do {source}: {err}");
                    let event = if from_daemon {
                        Event::DaemonLine { text, stderr: true }
                    } else {
                        Event::ViewerLine { text, stderr: true }
                    };
                    let _ = tx.send(event);
                    ctx.request_repaint();
                    return;
                }
            }
        }
        ctx.request_repaint();
    });
}

/// Envia SIGTERM ao processo (Linux/Unix).
#[cfg(unix)]
pub fn send_sigterm(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    // `kill` é seguro aqui: só um pid válido de um filho nosso é passado.
    unsafe { kill(pid as i32, SIGTERM) == 0 }
}

#[cfg(not(unix))]
pub fn send_sigterm(_pid: u32) -> bool {
    false
}
