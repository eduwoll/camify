//! Processos externos: o `--list-usb`, o daemon e o viewer.
//!
//! Nada aqui bloqueia a UI: a descoberta USB roda numa thread, e
//! stdout/stderr do daemon e do viewer são drenados por threads que enviam
//! linhas por um canal.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::parse::{parse_usb_devices, Device};

/// Tamanho do thumbnail de preview na listagem.
pub const PREVIEW_WIDTH: u32 = 320;
pub const PREVIEW_HEIGHT: u32 = 180;

/// Um frame RGBA pronto para virar textura na GUI.
pub struct PreviewFrame {
    pub source_id: u64,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Eventos entregues à UI pelo canal.
pub enum Event {
    /// Uma linha do stdout/stderr do daemon (sessão).
    DaemonLine {
        source: u64,
        generation: u64,
        text: String,
        stderr: bool,
    },
    /// Uma linha do processo de controle AOA persistente.
    ControlLine {
        source: u64,
        generation: u64,
        text: String,
        stderr: bool,
    },
    /// Uma linha do stdout/stderr do viewer.
    ViewerLine { text: String, stderr: bool },
    /// Resultado da descoberta USB (`camifyd --list-usb`).
    Devices(Result<Vec<Device>, String>),
    /// Saída do processo de reset (pkexec/mensagens de parada).
    ResetLine { text: String, stderr: bool },
    /// Fim do reset do v4l2.
    ResetFinished {
        success: bool,
        exit_code: Option<i32>,
    },
    /// Frame do preview (ffmpeg lendo o /dev/videoN da fonte ativa).
    PreviewFrame(PreviewFrame),
}

/// Parâmetros para iniciar o `camifyd`.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub binary: String,
    pub serial: Option<String>,
    /// IP/nome do aparelho no modo Wi-Fi (TCP direto).
    pub host: Option<String>,
    /// Porta TCP: ponte AOA local ou porta do app no Wi-Fi.
    pub port: u16,
    pub v4l2: String,
    pub camera: Option<String>,
    pub mode: Option<String>,
    /// Decodificador do ffmpeg: `cpu` (padrão) ou `nvdec`.
    pub decoder: String,
    /// Sessão conectada a um `camifyd --control` já ativo.
    pub attach: bool,
}

impl DaemonConfig {
    /// Linha de comando legível para o log.
    pub fn command_line(&self) -> String {
        let mut parts = vec![self.binary.clone()];
        if let Some(serial) = self.serial.as_deref().filter(|value| !value.is_empty()) {
            parts.push("--device".into());
            parts.push(serial.into());
        }
        if let Some(host) = self.host.as_deref().filter(|value| !value.trim().is_empty()) {
            parts.push("--host".into());
            parts.push(host.into());
        }
        parts.push("--port".into());
        parts.push(self.port.to_string());
        parts.push("--v4l2".into());
        parts.push(self.v4l2.clone());
        if self.attach {
            parts.push("--attach".into());
        }
        if let Some(camera) = self.camera.as_deref().filter(|value| !value.trim().is_empty()) {
            parts.push("--camera".into());
            parts.push(camera.into());
        }
        if let Some(mode) = self.mode.as_deref().filter(|value| !value.trim().is_empty()) {
            parts.push("--mode".into());
            parts.push(mode.into());
        }
        if !self.decoder.trim().is_empty() {
            parts.push("--decoder".into());
            parts.push(self.decoder.clone());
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

/// Roda `camifyd --list-usb` e devolve os aparelhos que suportam AOA.
pub fn list_devices(binary: &str) -> Result<Vec<Device>, String> {
    let binary = binary.trim();
    if binary.is_empty() {
        return Err("caminho do daemon vazio".to_string());
    }
    let output = Command::new(binary)
        .arg("--list-usb")
        .output()
        .map_err(|err| format!("não foi possível executar `{binary} --list-usb`: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!(
            "`--list-usb` falhou ({}): {}",
            output.status,
            if detail.is_empty() { "(sem saída)" } else { detail }
        ));
    }

    Ok(parse_usb_devices(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Dispara `--list-usb` numa thread e entrega o resultado pelo canal.
///
/// `reset_aoa` libera um aparelho preso em modo acessório (ex.: depois de um
/// probe interrompido). Não use com o daemon rodando, para não derrubar o
/// stream.
pub fn refresh_devices(
    binary: String,
    reset_aoa: bool,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        if reset_aoa && !binary.trim().is_empty() {
            let _ = Command::new(&binary)
                .arg("--reset-usb")
                .output();
        }
        let mut result = list_devices(&binary);
        // Após o reset o USB reenumera; a primeira listagem pode cair no
        // intervalo sem dispositivo. Tenta de novo por alguns segundos.
        if reset_aoa {
            for _ in 0..6 {
                let empty = matches!(&result, Ok(devices) if devices.is_empty());
                if !empty {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
                result = list_devices(&binary);
            }
        }
        let _ = tx.send(Event::Devices(result));
        ctx.request_repaint();
    });
}

/// Inicia o daemon com stdout/stderr conectados ao canal de eventos.
pub fn spawn_daemon(
    config: &DaemonConfig,
    source: u64,
    generation: u64,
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
    if let Some(host) = config.host.as_deref().filter(|value| !value.trim().is_empty()) {
        command.arg("--host").arg(host);
    }
    command.arg("--port").arg(config.port.to_string());
    command.arg("--v4l2").arg(&config.v4l2);
    if config.attach {
        command.arg("--attach");
    }
    if let Some(camera) = config.camera.as_deref().filter(|value| !value.trim().is_empty()) {
        command.arg("--camera").arg(camera);
    }
    if let Some(mode) = config.mode.as_deref().filter(|value| !value.trim().is_empty()) {
        command.arg("--mode").arg(mode);
    }
    command.arg("--decoder").arg(&config.decoder);

    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;

    if let Some(stdout) = child.stdout.take() {
        pump(stdout, false, true, source, generation, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, true, true, source, generation, tx, ctx);
    }

    Ok(child)
}

/// Sobe o processo de controle AOA persistente (`camifyd --control`).
pub fn spawn_control(
    binary: &str,
    serial: Option<&str>,
    port: u16,
    source: u64,
    generation: u64,
    cwd: &Path,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> std::io::Result<Child> {
    let binary = binary.trim();
    if binary.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "caminho do daemon vazio",
        ));
    }

    let mut command = Command::new(binary);
    if let Some(serial) = serial.filter(|value| !value.is_empty()) {
        command.arg("--device").arg(serial);
    }
    command
        .arg("--port")
        .arg(port.to_string())
        .arg("--control")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    if let Some(stdout) = child.stdout.take() {
        pump_control(stdout, false, source, generation, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump_control(stderr, true, source, generation, tx, ctx);
    }
    Ok(child)
}

/// Consulta as capacidades do aparelho no Wi-Fi (`camifyd --probe --host`).
///
/// É um processo único: conecta, lê o handshake de capacidades e encerra. A
/// GUI usa as linhas do stdout (`ControlLine`) para montar câmeras/modos.
pub fn spawn_wifi_probe(
    binary: &str,
    host: &str,
    port: u16,
    source: u64,
    generation: u64,
    cwd: &Path,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> std::io::Result<Child> {
    let binary = binary.trim();
    if binary.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "caminho do daemon vazio",
        ));
    }
    let host = host.trim();
    if host.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "IP do aparelho vazio",
        ));
    }

    let mut command = Command::new(binary);
    command
        .arg("--probe")
        .arg("--host")
        .arg(host)
        .arg("--port")
        .arg(port.to_string())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    if let Some(stdout) = child.stdout.take() {
        pump_control(stdout, false, source, generation, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump_control(stderr, true, source, generation, tx, ctx);
    }
    Ok(child)
}

fn pump_control<R: Read + Send + 'static>(
    stream: R,
    stderr: bool,
    source: u64,
    generation: u64,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    if tx
                        .send(Event::ControlLine {
                            source,
                            generation,
                            text,
                            stderr,
                        })
                        .is_err()
                    {
                        return;
                    }
                    ctx.request_repaint();
                }
                Err(err) => {
                    let _ = tx.send(Event::ControlLine {
                        source,
                        generation,
                        text: format!("[gui] erro lendo o controle: {err}"),
                        stderr: true,
                    });
                    ctx.request_repaint();
                    return;
                }
            }
        }
    });
}

/// Executa o viewer configurado, com cwd na pasta `desktop`.
///
/// `device` é o `/dev/videoN` da fonte aberta (antes o script assumia o
/// `/dev/video10` fixo). `title` vai em `CAMIFY_VIEWER_TITLE` para o script
/// usar como título da janela (o `view.sh` mostra o nome da fonte).
pub fn spawn_viewer(
    configured: &str,
    device: &str,
    title: &str,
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
        .arg(device)
        .env("CAMIFY_VIEWER_TITLE", title)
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
        pump(stdout, false, false, 0, 0, tx.clone(), ctx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, true, false, 0, 0, tx, ctx);
    }

    Ok(child)
}

/// Lê um pipe linha a linha e envia os eventos para a UI.
fn pump<R: Read + Send + 'static>(
    stream: R,
    stderr: bool,
    from_daemon: bool,
    source: u64,
    generation: u64,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    let event = if from_daemon {
                        Event::DaemonLine {
                            source,
                            generation,
                            text,
                            stderr,
                        }
                    } else {
                        Event::ViewerLine { text, stderr }
                    };
                    if tx.send(event).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
                Err(err) => {
                    let source_name = if from_daemon { "daemon" } else { "viewer" };
                    let text = format!("[gui] erro lendo a saída do {source_name}: {err}");
                    let event = if from_daemon {
                        Event::DaemonLine {
                            source,
                            generation,
                            text,
                            stderr: true,
                        }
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

/// Argumentos do ffmpeg que gera o thumbnail RGBA do sink.
fn preview_args(device: &str) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-fflags".into(),
        "nobuffer".into(),
        "-flags".into(),
        "low_delay".into(),
        "-f".into(),
        "v4l2".into(),
        "-input_format".into(),
        "nv12".into(),
        "-video_size".into(),
        "1920x1080".into(),
        "-i".into(),
        device.to_string(),
        "-vf".into(),
        format!("fps=5,scale={PREVIEW_WIDTH}:{PREVIEW_HEIGHT}"),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "-".into(),
    ]
}

/// Sobe um ffmpeg só para o preview: lê o `/dev/videoN` em NV12 e entrega
/// frames RGBA reduzidos para virarem textura. Não bloqueia a UI.
pub fn spawn_preview(
    device: &str,
    source_id: u64,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> std::io::Result<Child> {
    let device = device.trim();
    if device.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "dispositivo v4l2 vazio",
        ));
    }

    let mut command = Command::new("ffmpeg");
    command
        .args(preview_args(device))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = command.spawn()?;
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || read_preview_frames(stdout, source_id, tx, ctx));
    }

    Ok(child)
}

/// Lê frames RGBA de tamanho fixo do pipe do ffmpeg e envia para a UI.
fn read_preview_frames<R: Read>(
    mut stream: R,
    source_id: u64,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    let frame_size = (PREVIEW_WIDTH * PREVIEW_HEIGHT * 4) as usize;
    let mut buffer = vec![0u8; frame_size];
    loop {
        if stream.read_exact(&mut buffer).is_err() {
            break;
        }
        let frame = PreviewFrame {
            source_id,
            width: PREVIEW_WIDTH as usize,
            height: PREVIEW_HEIGHT as usize,
            rgba: buffer.clone(),
        };
        if tx.send(Event::PreviewFrame(frame)).is_err() {
            break;
        }
        ctx.request_repaint();
    }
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

/// Recarrega o v4l2loopback via pkexec numa thread.
///
/// O daemon e o viewer já vêm com SIGTERM enviado pela UI; esta thread espera
/// os processos saírem (com SIGKILL de segurança) antes de chamar o pkexec.
/// `script` é montado em [`crate::sources::v4l2_module_script`] a partir das
/// fontes salvas (um `/dev/videoN` com rótulo `Camify (nome)` por fonte).
/// Nada aqui bloqueia a UI.
pub fn reset_v4l2_async(
    script: String,
    daemons: Vec<Child>,
    viewers: Vec<Child>,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        for child in daemons {
            stop_child_for_reset(child, "camifyd", &tx, &ctx);
        }
        for child in viewers {
            stop_child_for_reset(child, "viewer", &tx, &ctx);
        }

        reset_log(
            &tx,
            &ctx,
            format!("[reset] pkexec sh -c {script}"),
            false,
        );

        let output = Command::new("pkexec")
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .output();

        match output {
            Ok(output) => {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    if !line.trim().is_empty() {
                        reset_log(&tx, &ctx, line.to_string(), false);
                    }
                }
                for line in String::from_utf8_lossy(&output.stderr).lines() {
                    if !line.trim().is_empty() {
                        reset_log(&tx, &ctx, line.to_string(), true);
                    }
                }

                let code = output.status.code();
                let success = output.status.success();
                if success {
                    reset_log(&tx, &ctx, "[reset] pkexec concluído (código 0)", false);
                } else {
                    let reason = match code {
                        Some(126) => "autorização negada/cancelada",
                        Some(127) => "falha ao executar o pkexec",
                        Some(_) => "falha ao recarregar o módulo",
                        None => "processo encerrado por sinal",
                    };
                    reset_log(
                        &tx,
                        &ctx,
                        format!(
                            "[reset] pkexec falhou (código {}): {reason}",
                            code.map(|value| value.to_string())
                                .unwrap_or_else(|| "sinal".to_string())
                        ),
                        true,
                    );
                }

                let _ = tx.send(Event::ResetFinished { success, exit_code: code });
            }
            Err(err) => {
                reset_log(
                    &tx,
                    &ctx,
                    format!("[reset] não foi possível executar `pkexec`: {err}"),
                    true,
                );
                let _ = tx.send(Event::ResetFinished {
                    success: false,
                    exit_code: None,
                });
            }
        }
        ctx.request_repaint();
    });
}

/// Espera um filho encerrar; força SIGKILL depois de 2 s.
fn stop_child_for_reset(mut child: Child, name: &str, tx: &Sender<Event>, ctx: &egui::Context) {
    let pid = child.id();
    let _ = send_sigterm(pid);
    reset_log(
        tx,
        ctx,
        format!("[reset] aguardando {name} (pid {pid}) encerrar para liberar o v4l2…"),
        false,
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                reset_log(
                    tx,
                    ctx,
                    format!("[reset] {name} encerrado ({status})"),
                    false,
                );
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let status = child.wait();
                    reset_log(
                        tx,
                        ctx,
                        format!(
                            "[reset] {name} não saiu em 2 s; SIGKILL enviado ({})",
                            status
                                .map(|status| status.to_string())
                                .unwrap_or_else(|err| format!("erro: {err}"))
                        ),
                        true,
                    );
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                reset_log(
                    tx,
                    ctx,
                    format!("[reset] erro ao esperar {name} (pid {pid}): {err}"),
                    true,
                );
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn reset_log(tx: &Sender<Event>, ctx: &egui::Context, text: impl Into<String>, stderr: bool) {
    let _ = tx.send(Event::ResetLine {
        text: text.into(),
        stderr,
    });
    ctx.request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comando_nao_usa_adb_nem_launch() {
        let config = DaemonConfig {
            binary: "camifyd".to_string(),
            serial: Some("ABC".to_string()),
            host: None,
            port: 5000,
            v4l2: "/dev/video10".to_string(),
            camera: None,
            mode: Some("1920x1080@30:h264".to_string()),
            decoder: "cpu".to_string(),
            attach: true,
        };
        let line = config.command_line();
        assert!(line.contains("--mode 1920x1080@30:h264"));
        assert!(line.contains("--decoder cpu"));
        assert!(line.contains("--port 5000"));
        assert!(!line.contains("--launch"));
        assert!(!line.contains("--transport"));

        let mut nvdec = config.clone();
        nvdec.decoder = "nvdec".to_string();
        assert!(nvdec.command_line().contains("--decoder nvdec"));
    }

    #[test]
    fn comando_wifi_usa_host_sem_attach() {
        let config = DaemonConfig {
            binary: "camifyd".to_string(),
            serial: None,
            host: Some("192.168.0.42".to_string()),
            port: 5000,
            v4l2: "/dev/video10".to_string(),
            camera: Some("1".to_string()),
            mode: Some("1280x720@30:h264".to_string()),
            decoder: "cpu".to_string(),
            attach: false,
        };
        let line = config.command_line();
        assert!(line.contains("--host 192.168.0.42"));
        assert!(!line.contains("--device"));
        assert!(!line.contains("--attach"));
    }

    #[test]
    fn argumentos_do_preview() {
        let args = super::preview_args("/dev/video11");
        assert!(args.iter().any(|arg| arg == "/dev/video11"));
        assert!(args
            .iter()
            .any(|arg| arg == "fps=5,scale=320:180"));
        assert!(args.iter().any(|arg| arg == "rgba"));
        assert!(args.iter().any(|arg| arg == "rawvideo"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn viewer_recebe_nome_da_fonte_no_titulo() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let script = std::env::temp_dir().join(format!(
            "camify-viewer-title-{}.sh",
            std::process::id()
        ));
        std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$CAMIFY_VIEWER_TITLE\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let cwd = std::env::temp_dir();
        let mut child = spawn_viewer(
            script.to_str().unwrap(),
            "/dev/video10",
            "Sala",
            &cwd,
            tx,
            ctx,
        )
        .unwrap();
        let _ = child.wait();

        let mut titulo = None;
        while titulo.is_none() {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Event::ViewerLine { text, .. }) => titulo = Some(text),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = std::fs::remove_file(&script);
        assert_eq!(titulo.as_deref(), Some("Sala"));
    }

    #[test]
    fn le_frames_do_preview() {
        use std::io::Cursor;
        let frame_size = (super::PREVIEW_WIDTH * super::PREVIEW_HEIGHT * 4) as usize;
        let data = vec![7u8; frame_size * 2];
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        super::read_preview_frames(Cursor::new(data), 42, tx, ctx);

        let mut frames = 0;
        while let Ok(event) = rx.try_recv() {
            if let Event::PreviewFrame(frame) = event {
                assert_eq!(frame.source_id, 42);
                assert_eq!(frame.width as usize * frame.height as usize * 4, frame_size);
                frames += 1;
            }
        }
        assert_eq!(frames, 2);
    }
}
