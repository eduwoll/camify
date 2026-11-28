//! Dashboard nativo do daemon `camifyd`.
//!
//! A UI nunca bloqueia: a descoberta USB/daemon roda em thread e as saídas
//! do daemon/viewer chegam por um `mpsc`. O `update` só drena o canal e
//! desenha o estado.

use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText};

use crate::parse::{
    parse_camera_modes_line, parse_cameras_line, parse_default_camera_line, parse_modes_line,
    parse_stats, update_handshake, video_nr_from_path, Camera, Device, Handshake, Stats,
};
use crate::process::{self, DaemonConfig, Event};

const LOG_LIMIT: usize = 500;
/// Porta TCP usada pelo app no modo Wi-Fi (constante do protocolo).
const WIFI_PORT: u16 = 5000;

const BG: Color32 = Color32::from_rgb(17, 19, 23);
const CARD_BG: Color32 = Color32::from_rgb(27, 30, 37);
const BORDER: Color32 = Color32::from_rgb(45, 50, 60);
const HEADER_BG: Color32 = Color32::from_rgb(21, 24, 30);
const MUTED: Color32 = Color32::from_rgb(142, 150, 163);
const ACCENT: Color32 = Color32::from_rgb(120, 186, 245);
const GREEN: Color32 = Color32::from_rgb(111, 207, 151);
const YELLOW: Color32 = Color32::from_rgb(235, 193, 92);
const ORANGE: Color32 = Color32::from_rgb(240, 155, 84);
const RED: Color32 = Color32::from_rgb(245, 120, 120);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Usb,
    Wifi,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB (AOA)",
            Self::Wifi => "Wi-Fi (TCP)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Stopped,
    Starting,
    Ready,
    Connected,
    Reconnecting,
    Stopping,
    Resetting,
}

impl RunState {
    fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Parado",
            Self::Starting => "Conectando",
            Self::Ready => "Pronto",
            Self::Connected => "Conectado",
            Self::Reconnecting => "Reconectando",
            Self::Stopping => "Parando",
            Self::Resetting => "Resetando v4l2…",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Stopped => MUTED,
            Self::Starting | Self::Stopping => YELLOW,
            Self::Ready => GREEN,
            Self::Connected => GREEN,
            Self::Reconnecting => ORANGE,
            Self::Resetting => ORANGE,
        }
    }
}

#[derive(Clone, Copy)]
enum LogKind {
    Normal,
    Info,
    Warn,
    Error,
}

impl LogKind {
    fn color(self) -> Color32 {
        match self {
            Self::Normal => Color32::from_rgb(200, 206, 214),
            Self::Info => Color32::from_rgb(132, 172, 210),
            Self::Warn => YELLOW,
            Self::Error => RED,
        }
    }
}

struct LogLine {
    text: String,
    kind: LogKind,
}

struct CardData {
    title: &'static str,
    value: String,
    detail: String,
    accent: Color32,
}

pub struct CamifyApp {
    ctx: egui::Context,
    desktop_dir: std::path::PathBuf,
    tx: Sender<Event>,
    rx: Receiver<Event>,

    // Transporte.
    transport: Transport,
    wifi_host: String,
    wifi_probed_host: Option<String>,

    // Dispositivos.
    devices: Vec<Device>,
    selected_serial: Option<String>,
    known_serial: Option<String>,
    devices_error: Option<String>,
    refreshing_devices: bool,

    // Controle AOA persistente (probe + link aberto).
    control: Option<Child>,
    control_ready: bool,
    control_serial: Option<String>,
    probe_default_camera: Option<String>,
    probe_modes: Vec<(String, Vec<String>)>,

    // Configuração.
    v4l2: String,
    camera: String,
    mode: String,
    decoder: String,
    daemon_path: String,
    viewer_path: String,

    // Daemon.
    child: Option<Child>,
    state: RunState,
    stop_deadline: Option<Instant>,
    pending_start: Option<DaemonConfig>,
    viewer: Option<Child>,
    last_error: Option<String>,
    last_config: Option<DaemonConfig>,

    // Reset do v4l2loopback via pkexec.
    resetting: bool,
    auto_reset_used: bool,
    pending_restart: Option<DaemonConfig>,

    // Status.
    stats: Stats,
    stats_at: Option<Instant>,
    handshake: Handshake,
    cameras: Vec<Camera>,
    modes: Vec<String>,

    // Log.
    log: Vec<LogLine>,
    auto_scroll: bool,
}

impl CamifyApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = BG;
        visuals.extreme_bg_color = Color32::from_rgb(11, 13, 16);
        visuals.faint_bg_color = Color32::from_rgb(24, 27, 32);
        ctx.set_visuals(visuals);
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 6.0);
        });

        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            ctx,
            desktop_dir: process::desktop_dir(),
            tx,
            rx,
            transport: Transport::Usb,
            wifi_host: String::new(),
            wifi_probed_host: None,
            devices: Vec::new(),
            selected_serial: None,
            known_serial: None,
            devices_error: None,
            refreshing_devices: false,
            control: None,
            control_ready: false,
            control_serial: None,
            probe_default_camera: None,
            probe_modes: Vec::new(),
            v4l2: "/dev/video10".to_string(),
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            daemon_path: process::default_daemon_path(),
            viewer_path: "../scripts/view.sh".to_string(),
            child: None,
            state: RunState::Stopped,
            stop_deadline: None,
            pending_start: None,
            viewer: None,
            last_error: None,
            last_config: None,
            resetting: false,
            auto_reset_used: false,
            pending_restart: None,
            stats: Stats::default(),
            stats_at: None,
            handshake: Handshake::default(),
            cameras: Vec::new(),
            modes: Vec::new(),
            log: Vec::new(),
            auto_scroll: true,
        };

        app.push_log(
            "[gui] Camify Desktop pronto. Escolha o dispositivo e clique em Iniciar.",
            LogKind::Info,
        );
        app.push_log(
            format!("[gui] pasta desktop: {}", app.desktop_dir.display()),
            LogKind::Info,
        );
        app.refresh_devices();
        app
    }

    fn refresh_devices(&mut self) {
        if self.refreshing_devices || self.resetting || self.transport != Transport::Usb {
            return;
        }
        self.refreshing_devices = true;
        self.devices_error = None;
        self.push_log("[gui] consultando dispositivos USB (AOA)…", LogKind::Info);
        // Sem daemon ativo, libera um aparelho que possa ter ficado em AOA
        // após um probe interrompido. Com stream ativo, não mexe no USB.
        let reset_aoa = self.child.is_none();
        process::refresh_devices(
            self.daemon_path.trim().to_string(),
            reset_aoa,
            self.tx.clone(),
            self.ctx.clone(),
        );
    }

    fn current_config(&self) -> DaemonConfig {
        let usb = self.transport == Transport::Usb;
        let serial = if usb {
            self.selected_serial
                .as_ref()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        let host = if usb {
            None
        } else {
            Some(self.wifi_host.trim().to_string()).filter(|value| !value.is_empty())
        };

        DaemonConfig {
            binary: self.daemon_path.trim().to_string(),
            serial,
            host,
            v4l2: self.v4l2.trim().to_string(),
            camera: Some(self.camera.trim().to_string()).filter(|value| !value.is_empty()),
            mode: Some(self.mode.trim().to_string()).filter(|value| !value.is_empty()),
            decoder: self.decoder.clone(),
            // No Wi-Fi a sessão conecta direto; não há controle AOA para anexar.
            attach: usb,
        }
    }

    /// Serial que o daemon usaria agora: o selecionado, se pronto, ou o
    /// primeiro aparelho pronto (comportamento "Automático").
    fn effective_serial(&self) -> Option<String> {
        let ready = self.devices.iter().filter(|device| device.ready());
        if let Some(serial) = self.selected_serial.as_ref() {
            if ready.clone().any(|device| &device.serial == serial) {
                return Some(serial.clone());
            }
        }
        ready.map(|device| device.serial.clone()).next()
    }

    /// Registra o aparelho efetivo atual e, se mudou, invalida o estado
    /// específico do aparelho anterior (modos/handshake/modo escolhido).
    fn note_effective_device(&mut self) {
        if self.transport != Transport::Usb {
            return;
        }
        let Some(current) = self.effective_serial() else {
            // Lista vazia: mantém o último serial conhecido para não tratar
            // um sumiço momentâneo do USB como troca de aparelho.
            return;
        };
        let previous = self.known_serial.replace(current.clone());
        if previous.as_deref() == Some(current.as_str()) {
            return;
        }
        self.on_device_changed(previous, current);
    }

    /// Chamado quando o aparelho efetivo muda (troca física ou seleção
    /// manual). Modos, handshake e o modo escolhido são específicos do
    /// aparelho: descarta tudo e consulta as capacidades do novo aparelho
    /// sem iniciar o stream (ou reinicia o daemon, se já estiver rodando).
    fn on_device_changed(&mut self, previous: Option<String>, current: String) {
        if self.transport != Transport::Usb {
            return;
        }
        if self.resetting {
            // O reset vai reiniciar o daemon: aponta o reinício para o
            // aparelho atual em vez do antigo.
            if let Some(config) = self.pending_restart.as_mut() {
                config.serial = Some(current);
                config.mode = None;
            }
            return;
        }

        if self.control.is_some() || self.child.is_some() {
            self.push_log(
                "[gui] dispositivo mudou com controle/stream ativo; clique em Desconectar.",
                LogKind::Warn,
            );
            return;
        }

        self.probe_default_camera = None;
        self.probe_modes.clear();

        let had_session = !self.modes.is_empty()
            || !self.cameras.is_empty()
            || !self.handshake.mode.is_empty()
            || self.child.is_some()
            || !self.camera.trim().is_empty()
            || !self.mode.trim().is_empty();
        if had_session {
            let name = previous
                .as_deref()
                .unwrap_or("nenhum aparelho")
                .to_string();
            self.push_log(
                format!(
                    "[gui] dispositivo efetivo mudou: {name} → {current}; descartando modos do aparelho anterior."
                ),
                LogKind::Warn,
            );

            self.modes.clear();
            self.cameras.clear();
            self.handshake.clear();
            self.stats = Stats::default();
            self.stats_at = None;
            self.last_error = None;
            if !self.camera.trim().is_empty() {
                self.push_log(
                    "[gui] câmera selecionada limpa (o id é específico do aparelho).",
                    LogKind::Info,
                );
                self.camera.clear();
            }
            if !self.mode.trim().is_empty() {
                self.push_log(
                    "[gui] modo selecionado limpo (o token é específico do aparelho).",
                    LogKind::Info,
                );
                self.mode.clear();
            }

            if self.child.is_some()
                && self.stop_deadline.is_none()
                && self.state != RunState::Stopping
            {
                let config = self.current_config();
                self.push_log(
                    "[gui] reiniciando o camifyd para carregar os modos do novo aparelho…",
                    LogKind::Info,
                );
                self.restart_with_config(config);
            }
        }

        self.ensure_control();
    }

    /// Modos da câmera selecionada segundo o último probe. Com o seletor em
    /// "Automático", usa a câmera padrão informada pelo app.
    fn modes_for_selection(&self) -> Vec<String> {
        let id = if self.camera.trim().is_empty() {
            self.probe_default_camera.clone()
        } else {
            Some(self.camera.trim().to_string())
        };
        id.and_then(|id| {
            self.probe_modes
                .iter()
                .find(|(camera, _)| camera == &id)
                .map(|(_, modes)| modes.clone())
        })
        .unwrap_or_default()
    }

    /// Sobe o controle AOA persistente do aparelho efetivo.
    fn ensure_control(&mut self) {
        if self.transport != Transport::Usb
            || self.control.is_some()
            || self.child.is_some()
            || self.resetting
        {
            return;
        }
        if self.daemon_path.trim().is_empty() {
            return;
        }
        let serial = self
            .effective_serial()
            .or_else(|| self.selected_serial.clone());
        let Some(serial) = serial else {
            self.push_log(
                "[gui] nenhum aparelho USB para conectar (use Atualizar).",
                LogKind::Warn,
            );
            return;
        };

        self.cameras.clear();
        self.modes.clear();
        self.probe_modes.clear();
        self.probe_default_camera = None;
        self.control_ready = false;
        self.control_serial = Some(serial.clone());
        self.state = RunState::Starting;
        self.last_error = None;
        self.push_log(
            format!("[gui] conectando ao {serial} (controle AOA persistente)…"),
            LogKind::Info,
        );

        match process::spawn_control(
            self.daemon_path.trim(),
            Some(&serial),
            &self.desktop_dir,
            self.tx.clone(),
            self.ctx.clone(),
        ) {
            Ok(child) => {
                let pid = child.id();
                self.control = Some(child);
                self.push_log(
                    format!("[gui] controle iniciado (pid {pid}); aguardando o probe…"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                self.state = RunState::Stopped;
                self.control_serial = None;
                self.last_error = Some(format!("falha ao iniciar o controle: {err}"));
                self.push_log(format!("[gui] falha ao iniciar o controle: {err}"), LogKind::Error);
            }
        }
    }

    /// Encerra a sessão (se houver) e o controle; o controle reseta o USB.
    fn disconnect_control(&mut self) {
        if self.resetting {
            return;
        }
        if self.transport == Transport::Wifi {
            self.disconnect_wifi();
            return;
        }
        if let Some(mut session) = self.child.take() {
            let pid = session.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Desconectar: parando sessão (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut session, 6);
        }
        self.child = None;
        self.stop_deadline = None;
        self.pending_start = None;

        if let Some(mut control) = self.control.take() {
            let pid = control.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Desconectar: encerrando controle (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut control, 10);
        }
        self.control_ready = false;
        self.control_serial = None;
        self.state = RunState::Stopped;
        self.cameras.clear();
        self.modes.clear();
        self.probe_modes.clear();
        self.probe_default_camera = None;
        self.handshake.clear();
        self.stats = Stats::default();
        self.stats_at = None;
        self.refresh_devices();
    }

    /// Estado ocioso coerente com o transporte atual.
    fn idle_state(&self) -> RunState {
        match self.transport {
            Transport::Usb if self.control.is_some() => RunState::Ready,
            Transport::Wifi if self.control_ready => RunState::Ready,
            _ => RunState::Stopped,
        }
    }

    /// Descarta câmeras/modos/handshake do aparelho anterior.
    fn clear_capabilities(&mut self) {
        self.cameras.clear();
        self.modes.clear();
        self.probe_modes.clear();
        self.probe_default_camera = None;
        self.camera.clear();
        self.mode.clear();
        self.handshake.clear();
        self.stats = Stats::default();
        self.stats_at = None;
    }

    /// Encerra sessão/probe do Wi-Fi. Não mexe no USB.
    fn disconnect_wifi(&mut self) {
        if let Some(mut session) = self.child.take() {
            let pid = session.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Wi-Fi: parando sessão (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut session, 6);
        }
        self.child = None;
        self.stop_deadline = None;
        self.pending_start = None;

        if let Some(mut probe) = self.control.take() {
            let pid = probe.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Wi-Fi: encerrando probe (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut probe, 6);
        }
        self.control_ready = false;
        self.control_serial = None;
        self.wifi_probed_host = None;
        self.clear_capabilities();
        self.state = RunState::Stopped;
        self.push_log("[gui] Wi-Fi desconectado.", LogKind::Info);
    }

    /// Consulta as capacidades do app via Wi-Fi (`camifyd --probe --host`).
    fn connect_wifi(&mut self) {
        if self.transport != Transport::Wifi
            || self.control.is_some()
            || self.child.is_some()
            || self.resetting
        {
            return;
        }
        let host = self.wifi_host.trim().to_string();
        if host.is_empty() {
            self.last_error = Some("informe o IP do aparelho (Wi-Fi)".to_string());
            self.push_log("[gui] IP do aparelho vazio; digite o IP mostrado no celular.", LogKind::Error);
            return;
        }

        self.clear_capabilities();
        self.control_ready = false;
        self.control_serial = None;
        self.wifi_probed_host = None;
        self.state = RunState::Starting;
        self.last_error = None;
        self.push_log(
            format!("[gui] consultando capacidades em {host}:{WIFI_PORT} (Wi-Fi)…"),
            LogKind::Info,
        );

        match process::spawn_wifi_probe(
            self.daemon_path.trim(),
            &host,
            WIFI_PORT,
            &self.desktop_dir,
            self.tx.clone(),
            self.ctx.clone(),
        ) {
            Ok(child) => {
                let pid = child.id();
                self.control = Some(child);
                self.push_log(
                    format!("[gui] probe Wi-Fi iniciado (pid {pid}); aguardando o handshake…"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                self.state = RunState::Stopped;
                self.last_error = Some(format!("falha ao iniciar o probe Wi-Fi: {err}"));
                self.push_log(
                    format!("[gui] falha ao iniciar o probe Wi-Fi: {err}"),
                    LogKind::Error,
                );
            }
        }
    }

    /// Troca entre USB e Wi-Fi: limpa o estado específico do transporte.
    fn on_transport_changed(&mut self) {
        if self.control.is_some() || self.child.is_some() || self.resetting {
            return;
        }
        self.clear_capabilities();
        self.control_ready = false;
        self.control_serial = None;
        self.wifi_probed_host = None;
        self.last_error = None;
        self.state = RunState::Stopped;

        match self.transport {
            Transport::Usb => {
                self.known_serial = None;
                self.push_log(
                    "[gui] transporte USB (AOA) selecionado. Consultando aparelhos…",
                    LogKind::Info,
                );
                self.refresh_devices();
            }
            Transport::Wifi => {
                self.push_log(
                    "[gui] transporte Wi-Fi selecionado; digite o IP mostrado no app \
                     e clique em Conectar.",
                    LogKind::Info,
                );
            }
        }
    }

    /// O IP mudou: a consulta anterior não vale mais.
    fn on_wifi_host_changed(&mut self) {
        let host = self.wifi_host.trim().to_string();
        if self.wifi_probed_host.as_deref() == Some(host.as_str()) {
            return;
        }
        self.control_ready = false;
        self.control_serial = None;
        self.wifi_probed_host = None;
        self.clear_capabilities();
        if self.state == RunState::Ready {
            self.state = RunState::Stopped;
        }
    }

    /// Linha do `camifyd --control` (AOA) ou do `--probe --host` (Wi-Fi):
    /// capacidades e estado do link.
    fn on_control_line(&mut self, text: &str, stderr: bool) {
        if let Some(cameras) = parse_cameras_line(text) {
            if self.cameras != cameras {
                let names = cameras
                    .iter()
                    .map(|camera| format!("{} (id {})", camera.label, camera.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.push_log(
                    format!("[gui] controle: câmeras do aparelho: {names}"),
                    LogKind::Info,
                );
            }
            self.cameras = cameras;
        }
        if let Some((id, modes)) = parse_camera_modes_line(text) {
            if let Some(entry) = self.probe_modes.iter_mut().find(|(camera, _)| camera == &id) {
                entry.1 = modes;
            } else {
                self.probe_modes.push((id, modes));
            }
        }
        if let Some(modes) = parse_modes_line(text) {
            self.modes = modes;
        }
        if let Some(id) = parse_default_camera_line(text) {
            self.probe_default_camera = Some(id);
        }

        let trimmed = text.trim();
        if trimmed.contains("controle pronto") {
            self.control_ready = true;
            if self.state == RunState::Starting {
                self.state = RunState::Ready;
            }
            let selected = self.modes_for_selection();
            if !selected.is_empty() {
                self.modes = selected;
            }
            let mode_count = self
                .probe_modes
                .iter()
                .map(|(_, modes)| modes.len())
                .sum::<usize>();
            self.push_log(
                format!(
                    "[gui] controle AOA pronto: {} câmera(s), {} modo(s); câmera padrão {}.",
                    self.cameras.len(),
                    mode_count,
                    self.probe_default_camera.as_deref().unwrap_or("?")
                ),
                LogKind::Info,
            );
        } else if trimmed.starts_with('[')
            || stderr
            || trimmed.contains("falha")
            || trimmed.contains("erro")
        {
            self.push_log(text, classify_line(text, stderr));
        }
    }

    fn start_daemon(&mut self) {
        if self.child.is_some() || self.resetting {
            return;
        }
        if !self.control_ready {
            self.push_log(
                match self.transport {
                    Transport::Usb => {
                        "[gui] controle AOA ainda não está pronto; aguarde ou clique em Conectar."
                    }
                    Transport::Wifi => {
                        "[gui] Wi-Fi ainda não consultado; digite o IP e clique em Conectar."
                    }
                },
                LogKind::Warn,
            );
            return;
        }
        // Um novo Start do usuário rearma o reset automático do v4l2.
        self.auto_reset_used = false;
        let config = self.current_config();
        self.start_with_config(config);
    }

    /// Inicia o daemon com uma configuração já resolvida.
    ///
    /// Também é usado pelo reset do v4l2 para reiniciar com a mesma
    /// configuração que estava rodando. Não mexe no `auto_reset_used`.
    fn start_with_config(&mut self, config: DaemonConfig) {
        if self.child.is_some() || self.resetting {
            return;
        }

        if config.v4l2.is_empty() {
            self.last_error = Some("informe o caminho v4l2 (ex.: /dev/video10)".to_string());
            self.push_log("[gui] caminho v4l2 vazio", LogKind::Error);
            return;
        }

        if config.attach && !self.control_ready {
            self.push_log(
                "[gui] sessão sem controle AOA pronto; aguarde o controle.",
                LogKind::Warn,
            );
            return;
        }
        if config.host.is_none() && config.serial.is_none() {
            self.push_log(
                "[gui] nenhum dispositivo selecionado; o controle vai usar o primeiro aparelho USB",
                LogKind::Warn,
            );
        }

        self.push_log(
            format!("[gui] iniciando: {}", config.command_line()),
            LogKind::Info,
        );

        match process::spawn_daemon(
            &config,
            &self.desktop_dir,
            self.tx.clone(),
            self.ctx.clone(),
        ) {
            Ok(child) => {
                let pid = child.id();
                self.child = Some(child);
                self.last_config = Some(config);
                self.state = RunState::Starting;
                self.stop_deadline = None;
                self.last_error = None;
                self.stats = Stats::default();
                self.stats_at = None;
                self.handshake.clear();
                self.modes.clear();
                // Mantém a dropdown populada até o handshake da sessão chegar.
                self.modes = self.modes_for_selection();
                self.push_log(
                    format!("[gui] camifyd iniciado (pid {pid})"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                self.state = RunState::Stopped;
                self.last_error = Some(format!("falha ao iniciar o camifyd: {err}"));
                self.push_log(
                    format!(
                        "[gui] falha ao iniciar `{}`: {err}",
                        config.binary
                    ),
                    LogKind::Error,
                );
            }
        }
    }

    /// Para o daemon atual (se houver) e inicia outro com a configuração
    /// dada assim que o processo anterior terminar. Usado na troca de
    /// aparelho, sem envolver o reset do v4l2.
    fn restart_with_config(&mut self, config: DaemonConfig) {
        if self.child.is_none() {
            if !self.resetting {
                self.start_with_config(config);
            }
            return;
        }
        if self.stop_deadline.is_none() && self.state != RunState::Stopping {
            self.stop_daemon();
        }
        self.pending_start = Some(config);
    }

    /// Para o daemon/viewer e recarrega o módulo v4l2loopback via pkexec.
    ///
    /// `automatic == true` só é aceito uma vez por Start e exige um daemon
    /// da própria GUI em execução.
    fn begin_reset(&mut self, automatic: bool) {
        if self.resetting {
            return;
        }
        if automatic && (self.auto_reset_used || self.child.is_none()) {
            return;
        }

        let was_running = self.child.is_some()
            && self.stop_deadline.is_none()
            && self.state != RunState::Stopping;
        let config = if was_running {
            Some(
                self.last_config
                    .clone()
                    .unwrap_or_else(|| self.current_config()),
            )
        } else {
            None
        };

        let v4l2 = config
            .as_ref()
            .map(|config| config.v4l2.clone())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.v4l2.trim().to_string());
        let video_nr = video_nr_from_path(&v4l2);

        if automatic {
            self.push_log(
                "[gui] VIDIOC_S_FMT falhou; reset automático do v4l2 (uma vez por Start).",
                LogKind::Warn,
            );
        } else {
            self.push_log("[gui] reset manual do v4l2 solicitado.", LogKind::Info);
        }

        // Qualquer reset consome a tentativa automática desta execução.
        self.auto_reset_used = true;
        self.pending_start = None;
        self.pending_restart = config;
        self.stop_deadline = None;
        self.resetting = true;
        self.state = RunState::Resetting;
        self.last_error = None;
        self.stats = Stats::default();
        self.stats_at = None;
        self.handshake.clear();
        self.modes.clear();
        self.modes = self.modes_for_selection();

        let daemon = self.child.take();
        let viewer = self.viewer.take();

        if let Some(child) = daemon.as_ref() {
            let pid = child.id();
            let sent = process::send_sigterm(pid);
            self.push_log(
                format!(
                    "[gui] reset v4l2: SIGTERM no camifyd (pid {pid}){}",
                    if sent { "" } else { " falhou" }
                ),
                if sent { LogKind::Info } else { LogKind::Warn },
            );
        }
        if let Some(child) = viewer.as_ref() {
            let pid = child.id();
            let sent = process::send_sigterm(pid);
            self.push_log(
                format!(
                    "[gui] reset v4l2: SIGTERM no viewer (pid {pid}){}",
                    if sent { "" } else { " falhou" }
                ),
                if sent { LogKind::Info } else { LogKind::Warn },
            );
        }
        if daemon.is_none() && viewer.is_none() {
            self.push_log(
                "[gui] reset v4l2 sem daemon/viewer ativos; liberando o dispositivo.",
                LogKind::Info,
            );
        }

        self.push_log(
            format!("[gui] reset v4l2: video_nr={video_nr}; aguardando o pkexec…"),
            LogKind::Info,
        );

        process::reset_v4l2_async(video_nr, daemon, viewer, self.tx.clone(), self.ctx.clone());
    }

    fn maybe_auto_reset(&mut self, text: &str) {
        if self.resetting
            || self.auto_reset_used
            || self.child.is_none()
            || self.stop_deadline.is_some()
            || self.state == RunState::Stopping
        {
            return;
        }
        if is_s_fmt_error(text) {
            self.begin_reset(true);
        }
    }

    fn stop_daemon(&mut self) {
        if self.resetting || self.stop_deadline.is_some() {
            return;
        }
        // Um Stop explícito cancela qualquer reinício pendente (troca de
        // aparelho); o restart_with_config define o dele depois.
        self.pending_start = None;
        let Some(child) = self.child.as_ref() else {
            self.state = RunState::Stopped;
            return;
        };

        let pid = child.id();
        let sent = process::send_sigterm(pid);
        self.state = RunState::Stopping;
        self.stop_deadline = Some(Instant::now() + Duration::from_secs(5));
        if sent {
            self.push_log(
                format!("[gui] SIGTERM enviado ao camifyd (pid {pid})"),
                LogKind::Info,
            );
        } else {
            self.push_log(
                format!("[gui] falha ao enviar SIGTERM (pid {pid}); tentando encerrar"),
                LogKind::Warn,
            );
        }
    }

    fn open_viewer(&mut self) {
        if self.resetting {
            return;
        }
        if self.viewer.is_some() {
            self.push_log(
                "[gui] o viewer já está aberto; feche-o antes de abrir outro.",
                LogKind::Warn,
            );
            return;
        }
        self.push_log(
            format!("[gui] abrindo viewer: {}", self.viewer_path.trim()),
            LogKind::Info,
        );
        match process::spawn_viewer(
            &self.viewer_path,
            &self.desktop_dir,
            self.tx.clone(),
            self.ctx.clone(),
        ) {
            Ok(child) => {
                self.push_log(
                    format!("[gui] viewer iniciado (pid {})", child.id()),
                    LogKind::Info,
                );
                self.viewer = Some(child);
            }
            Err(err) => {
                self.push_log(format!("[gui] {err}"), LogKind::Error);
            }
        }
    }

    fn push_log(&mut self, text: impl Into<String>, kind: LogKind) {
        if self.log.len() >= LOG_LIMIT {
            self.log.remove(0);
        }
        self.log.push(LogLine {
            text: text.into(),
            kind,
        });
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::DaemonLine { text, stderr } => {
                    let kind = classify_line(&text, stderr);
                    self.push_log(text.clone(), kind);
                    self.on_daemon_line(&text);
                }
                Event::ViewerLine { text, stderr } => {
                    let kind = classify_line(&text, stderr);
                    self.push_log(format!("[viewer] {text}"), kind);
                }
                Event::Devices(result) => {
                    self.refreshing_devices = false;
                    match result {
                        Ok(devices) => {
                            let count = devices.len();
                            let changed = self.devices != devices;
                            // Lista vazia = aparelho momentaneamente em AOA;
                            // preserva o serial selecionado. Só troca se um
                            // aparelho realmente sumiu da lista não vazia.
                            if !devices.is_empty()
                                && self
                                    .selected_serial
                                    .as_ref()
                                    .map(|serial| !devices.iter().any(|d| &d.serial == serial))
                                    .unwrap_or(true)
                            {
                                self.selected_serial = devices
                                    .iter()
                                    .find(|device| device.ready())
                                    .map(|device| device.serial.clone());
                            }
                            self.devices = devices;
                            self.devices_error = None;
                            if changed {
                                if count == 0 {
                                    // Durante o AOA o aparelho sai do USB
                                    // normal; não trate como erro.
                                    if self.child.is_none() {
                                        self.push_log(
                                            "[gui] usb: nenhum aparelho AOA. Verifique o cabo e a permissão do /dev/bus/usb.",
                                            LogKind::Warn,
                                        );
                                    }
                                } else {
                                    let names = self
                                        .devices
                                        .iter()
                                        .map(|device| device.label())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    self.push_log(
                                        format!("[gui] usb: {count} dispositivo(s): {names}"),
                                        LogKind::Info,
                                    );
                                }
                            }
                            self.note_effective_device();
                        }
                        Err(err) => {
                            // Só loga quando o erro muda (o poll periódico
                            // não deve encher o log).
                            if self.devices_error.as_deref() != Some(err.as_str()) {
                                self.push_log(format!("[gui] {err}"), LogKind::Error);
                            }
                            self.devices_error = Some(err);
                        }
                    }
                }
                Event::ControlLine { text, stderr } => {
                    self.on_control_line(&text, stderr);
                }
                Event::ResetLine { text, stderr } => {
                    let kind = classify_line(&text, stderr);
                    self.push_log(text, kind);
                }
                Event::ResetFinished { success, exit_code } => {
                    self.resetting = false;
                    if success {
                        self.push_log("[gui] reset do v4l2 concluído.", LogKind::Info);
                        if let Some(config) = self.pending_restart.take() {
                            self.push_log(
                                "[gui] reiniciando o camifyd com a configuração anterior…",
                                LogKind::Info,
                            );
                            self.state = RunState::Stopped;
                            self.start_with_config(config);
                        } else {
                            self.state = self.idle_state();
                        }
                    } else {
                        self.pending_restart = None;
                        self.state = self.idle_state();
                        let detail = match exit_code {
                            Some(126) => {
                                "autorização negada/cancelada (126)".to_string()
                            }
                            Some(127) => "falha ao executar o pkexec (127)".to_string(),
                            Some(code) => format!("código {code}"),
                            None => "processo encerrado por sinal".to_string(),
                        };
                        self.last_error =
                            Some(format!("reset do v4l2 falhou ({detail}); veja o log"));
                        self.push_log(
                            format!(
                                "[gui] reset do v4l2 falhou ({detail}); o camifyd NÃO será reiniciado automaticamente."
                            ),
                            LogKind::Error,
                        );
                    }
                }
            }
        }
    }

    fn on_daemon_line(&mut self, text: &str) {
        let trimmed = text.trim();

        if let Some(stats) = parse_stats(text) {
            self.stats = stats;
            self.stats_at = Some(Instant::now());
            if matches!(self.state, RunState::Starting | RunState::Reconnecting) {
                self.state = RunState::Connected;
            }
        }

        if let Some(cameras) = parse_cameras_line(text) {
            if self.cameras != cameras {
                let names = cameras
                    .iter()
                    .map(|camera| format!("{} (id {})", camera.label, camera.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.push_log(
                    format!("[gui] câmeras do aparelho: {names}"),
                    LogKind::Info,
                );
            }
            self.cameras = cameras;
        }

        if let Some(modes) = parse_modes_line(text) {
            self.modes = modes;
        }

        update_handshake(text, &mut self.handshake);

        // Só a sessão viva muda o estado; linhas atrasadas de uma sessão
        // já encerrada não podem reverter a GUI para "reconectando".
        let live = self.child.is_some();
        if trimmed.starts_with("[reconexão]")
            && live
            && self.state != RunState::Stopping
            && !self.resetting
        {
            self.state = RunState::Reconnecting;
        } else if trimmed.contains("sessão iniciada")
            && live
            && self.state != RunState::Stopping
            && !self.resetting
        {
            self.state = RunState::Connected;
        } else if trimmed.starts_with("[sessão]")
            && trimmed.contains("encerrada")
            && live
            && self.state != RunState::Stopping
            && !self.resetting
        {
            // O daemon segue vivo e vai imprimir [reconexão] em seguida.
            self.state = RunState::Reconnecting;
        }

        self.maybe_auto_reset(trimmed);
    }

    fn poll_processes(&mut self) {
        let mut finished: Option<(u32, Option<i32>, bool)> = None;
        let mut force = false;
        let stopping = self.state == RunState::Stopping;

        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    finished = Some((child.id(), status.code(), status.success()));
                }
                Ok(None) => {
                    if let Some(deadline) = self.stop_deadline {
                        if Instant::now() >= deadline {
                            force = true;
                        }
                    }
                }
                Err(_) => {}
            }
        }

        if force {
            if let Some(mut child) = self.child.take() {
                let pid = child.id();
                let _ = child.kill();
                let _ = child.wait();
                self.stop_deadline = None;
                self.state = self.idle_state();
                self.push_log(
                    format!(
                        "[gui] camifyd (pid {pid}) não respondeu ao SIGTERM; SIGKILL após 5 s"
                    ),
                    LogKind::Warn,
                );
            } else {
                self.stop_deadline = None;
                self.state = self.idle_state();
            }
        } else if let Some((pid, code, success)) = finished {
            self.child.take();
            self.stop_deadline = None;
            self.state = self.idle_state();
            let code = code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "sinal".to_string());
            let kind = if stopping || success {
                LogKind::Info
            } else {
                LogKind::Error
            };
            self.push_log(
                format!("[gui] camifyd (pid {pid}) encerrado (código {code})"),
                kind,
            );
            if !success && !stopping {
                self.last_error = Some(format!(
                    "o camifyd encerrou (código {code}); veja o log"
                ));
            }
            // Com o controle persistente, o USB continua em AOA; sem ele,
            // libera um AOA residual e relista o aparelho. No Wi-Fi não há
            // USB envolvido.
            if self.control.is_none() && self.transport == Transport::Usb {
                self.refresh_devices();
            }
        }

        let mut control_done: Option<(u32, Option<i32>, bool)> = None;
        if let Some(control) = self.control.as_mut() {
            if let Ok(Some(status)) = control.try_wait() {
                control_done = Some((control.id(), status.code(), status.success()));
            }
        }
        if let Some((pid, code, success)) = control_done {
            self.control.take();
            self.control_ready = false;
            self.control_serial = None;
            if let Some(mut session) = self.child.take() {
                let _ = process::send_sigterm(session.id());
                shutdown_child(&mut session, 3);
            }
            self.stop_deadline = None;
            let code = code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "sinal".to_string());

            if self.transport == Transport::Wifi {
                // O probe Wi-Fi é um processo único: o sucesso é o próprio
                // exit code 0 depois de imprimir o handshake de capacidades.
                if success {
                    self.control_ready = true;
                    self.wifi_probed_host = Some(self.wifi_host.trim().to_string());
                    self.state = RunState::Ready;
                    self.last_error = None;
                    self.modes = self.modes_for_selection();
                    let mode_count = self
                        .probe_modes
                        .iter()
                        .map(|(_, modes)| modes.len())
                        .sum::<usize>();
                    self.push_log(
                        format!(
                            "[gui] Wi-Fi pronto: {} câmera(s), {} modo(s); câmera padrão {}.",
                            self.cameras.len(),
                            mode_count,
                            self.probe_default_camera.as_deref().unwrap_or("?")
                        ),
                        LogKind::Info,
                    );
                } else {
                    self.state = RunState::Stopped;
                    self.last_error = Some(format!(
                        "probe Wi-Fi falhou (código {code}); veja o log"
                    ));
                    self.push_log(
                        format!(
                            "[gui] probe Wi-Fi (pid {pid}) falhou (código {code}). \
                             Confira o IP e se o app está aberto na mesma rede."
                        ),
                        LogKind::Error,
                    );
                }
            } else {
                self.state = RunState::Stopped;
                self.push_log(
                    format!("[gui] controle AOA (pid {pid}) encerrado (código {code})"),
                    if success { LogKind::Info } else { LogKind::Error },
                );
                self.refresh_devices();
            }
        }

        let mut viewer_done = None;
        if let Some(viewer) = self.viewer.as_mut() {
            if let Ok(Some(status)) = viewer.try_wait() {
                viewer_done = Some(status);
            }
        }
        if let Some(status) = viewer_done {
            self.viewer = None;
            let kind = if status.success() {
                LogKind::Info
            } else {
                LogKind::Warn
            };
            self.push_log(format!("[gui] viewer encerrado ({status})"), kind);
        }

        // Reinício pendente (troca de aparelho) só começa depois que o
        // processo anterior saiu de fato.
        if self.child.is_none() && !self.resetting {
            if let Some(config) = self.pending_start.take() {
                self.start_with_config(config);
            }
        }
    }

    /// Encerramento ordenado do daemon: SIGTERM, espera até 2 s, SIGKILL.
    fn shutdown_daemon_blocking(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let pid = child.id();
        let _ = process::send_sigterm(pid);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    let _ = child.kill();
                    return;
                }
            }
        }
    }

    /// Encerra a sessão e o controle AOA (o controle reseta o USB ao sair).
    fn shutdown_all(&mut self) {
        self.shutdown_daemon_blocking();
        if let Some(mut control) = self.control.take() {
            let pid = control.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut control, 10);
        }
        self.control_ready = false;
        self.control_serial = None;
    }

    fn header_ui(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Camify Desktop")
                    .size(25.0)
                    .strong()
                    .color(Color32::from_rgb(235, 238, 242)),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new("webcam Android via USB (AOA) ou Wi-Fi")
                    .size(12.0)
                    .color(MUTED),
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, color) = (self.state.label(), self.state.color());
                egui::Frame::none()
                    .fill(Color32::from_rgb(32, 36, 44))
                    .stroke(egui::Stroke::new(1.0_f32, color.linear_multiply(0.55)))
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::symmetric(11.0, 4.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(format!("• {label}")).color(color).strong());
                    });

                if let Some(child) = self.child.as_ref() {
                    ui.label(
                        RichText::new(format!("pid {}", child.id()))
                            .monospace()
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
        });
    }

    fn config_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Configuração").size(17.0).strong());
        ui.add_space(4.0);

        ui.label(RichText::new("Conexão").size(12.0).color(MUTED));
        let connection_locked =
            self.control.is_some() || self.child.is_some() || self.resetting;
        let mut transport_changed = false;
        ui.add_enabled_ui(!connection_locked, |ui| {
            egui::ComboBox::from_id_salt("transport_combo")
                .width(ui.available_width())
                .selected_text(self.transport.label())
                .show_ui(ui, |ui| {
                    for transport in [Transport::Usb, Transport::Wifi] {
                        if ui
                            .selectable_label(self.transport == transport, transport.label())
                            .clicked()
                        {
                            if self.transport != transport {
                                self.transport = transport;
                                transport_changed = true;
                            }
                            ui.close_menu();
                        }
                    }
                });
        });
        if connection_locked {
            ui.label(
                RichText::new("transporte bloqueado durante a conexão/sessão; use Desconectar")
                    .size(10.5)
                    .color(MUTED),
            );
        }

        let mut refresh = false;
        let mut connect_now = false;
        let mut disconnect_now = false;
        let mut host_changed = false;
        let control_connecting = self.control.is_some() && !self.control_ready;

        match self.transport {
            Transport::Usb => {
                ui.add_space(4.0);
                ui.label(RichText::new("Dispositivo USB").size(12.0).color(MUTED));
                let selected_text = match self.selected_serial.as_ref() {
                    Some(serial) => self
                        .devices
                        .iter()
                        .find(|device| &device.serial == serial)
                        .map(Device::label)
                        .unwrap_or_else(|| serial.clone()),
                    None => "Automático (primeiro dispositivo)".to_string(),
                };
                let choices = std::iter::once((
                    None,
                    "Automático (primeiro dispositivo)".to_string(),
                ))
                .chain(
                    self.devices
                        .iter()
                        .map(|device| (Some(device.serial.clone()), device.label())),
                )
                .collect::<Vec<_>>();

                ui.add_enabled_ui(!connection_locked, |ui| {
                    egui::ComboBox::from_id_salt("device_combo")
                        .width(ui.available_width())
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            for (serial, label) in &choices {
                                let selected =
                                    self.selected_serial.as_ref() == serial.as_ref();
                                if ui.selectable_label(selected, label).clicked() {
                                    self.selected_serial = serial.clone();
                                    ui.close_menu();
                                }
                            }
                        });
                });
                // Seleção manual de outro aparelho: invalida os modos do anterior.
                self.note_effective_device();

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!connection_locked, egui::Button::new("Atualizar"))
                        .clicked()
                    {
                        refresh = true;
                    }
                    if self.control.is_some() {
                        let button = ui.add_enabled(
                            !self.resetting,
                            egui::Button::new("Desconectar"),
                        );
                        let button = button.on_hover_text(
                            "Encerra a sessão e o controle AOA; o USB volta ao modo normal.",
                        );
                        if button.clicked() {
                            disconnect_now = true;
                        }
                    } else {
                        let button =
                            ui.add_enabled(!connection_locked, egui::Button::new("Conectar"));
                        let button = button.on_hover_text(
                            "Abre o controle AOA (probe) e mantém o USB em acessório.",
                        );
                        if button.clicked() {
                            connect_now = true;
                        }
                    }
                    if control_connecting {
                        ui.spinner();
                        ui.label(RichText::new("conectando AOA…").size(11.0).color(MUTED));
                    } else if self.refreshing_devices {
                        ui.spinner();
                        ui.label(RichText::new("consultando USB…").size(11.0).color(MUTED));
                    } else if self.devices.is_empty() && !connection_locked {
                        ui.label(
                            RichText::new("nenhum dispositivo listado")
                                .size(11.0)
                                .color(MUTED),
                        );
                    }
                });
                if let Some(err) = &self.devices_error {
                    ui.label(RichText::new(err).size(11.0).color(RED));
                }
            }

            Transport::Wifi => {
                ui.add_space(4.0);
                ui.label(RichText::new("IP do aparelho (Wi-Fi)").size(12.0).color(MUTED));
                ui.add_enabled_ui(!connection_locked, |ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.wifi_host)
                            .desired_width(f32::INFINITY)
                            .hint_text("192.168.0.42"),
                    );
                    if response.changed() {
                        host_changed = true;
                    }
                });
                ui.label(
                    RichText::new(format!(
                        "TCP na porta {WIFI_PORT}; o IP aparece na tela do app."
                    ))
                    .size(10.5)
                    .color(MUTED),
                );

                ui.horizontal(|ui| {
                    let label = if self.control_ready {
                        "Reconectar"
                    } else {
                        "Conectar"
                    };
                    let button = ui.add_enabled(!connection_locked, egui::Button::new(label));
                    let button = button.on_hover_text(
                        "Consulta câmeras e modos no app pela rede Wi-Fi.",
                    );
                    if button.clicked() {
                        connect_now = true;
                    }
                    if self.control.is_some() || self.child.is_some() {
                        if ui
                            .add_enabled(!self.resetting, egui::Button::new("Desconectar"))
                            .clicked()
                        {
                            disconnect_now = true;
                        }
                    }
                    if self.control.is_some() {
                        ui.spinner();
                        ui.label(
                            RichText::new("consultando Wi-Fi…").size(11.0).color(MUTED),
                        );
                    }
                });
                if self.control_ready {
                    ui.label(
                        RichText::new(format!(
                            "pronto: {} câmera(s), {} modo(s) em {}",
                            self.cameras.len(),
                            self.probe_modes
                                .iter()
                                .map(|(_, modes)| modes.len())
                                .sum::<usize>(),
                            self.wifi_probed_host.as_deref().unwrap_or("?")
                        ))
                        .size(10.5)
                        .color(GREEN),
                    );
                } else if self.control.is_none() && !connection_locked {
                    ui.label(
                        RichText::new(
                            "O app precisa estar aberto, na mesma rede, com o Wi-Fi ligado.",
                        )
                        .size(10.5)
                        .color(MUTED),
                    );
                }
            }
        }

        if transport_changed {
            self.on_transport_changed();
        }
        if host_changed {
            self.on_wifi_host_changed();
        }
        if refresh {
            self.refresh_devices();
        }
        if connect_now {
            match self.transport {
                Transport::Usb => self.ensure_control(),
                Transport::Wifi => self.connect_wifi(),
            }
        }
        if disconnect_now {
            self.disconnect_control();
        }

        ui.add_space(6.0);
        ui.label(RichText::new("Caminho v4l2").size(12.0).color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut self.v4l2)
                .desired_width(f32::INFINITY)
                .hint_text("/dev/video10"),
        );

        ui.label(RichText::new("Câmera").size(12.0).color(MUTED));
        let selected_camera = if self.camera.trim().is_empty() {
            "Automático (frontal/padrão)".to_string()
        } else {
            self.cameras
                .iter()
                .find(|camera| camera.id == self.camera)
                .map(|camera| camera.label.clone())
                .unwrap_or_else(|| self.camera.clone())
        };
        let cameras = self.cameras.clone();
        let mut camera_changed = false;
        egui::ComboBox::from_id_salt("camera_combo")
            .width(ui.available_width())
            .selected_text(selected_camera)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        self.camera.trim().is_empty(),
                        "Automático (frontal/padrão)",
                    )
                    .clicked()
                {
                    if !self.camera.trim().is_empty() {
                        self.camera.clear();
                        camera_changed = true;
                    }
                    ui.close_menu();
                }
                for camera in &cameras {
                    if ui
                        .selectable_label(self.camera == camera.id, &camera.label)
                        .clicked()
                    {
                        if self.camera != camera.id {
                            self.camera = camera.id.clone();
                            camera_changed = true;
                        }
                        ui.close_menu();
                    }
                }
            });
        if control_connecting {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("conectando ao controle AOA e lendo capacidades…")
                        .size(11.0)
                        .color(MUTED),
                );
            });
        } else if cameras.is_empty()
            && self.control.is_none()
            && !(self.transport == Transport::Wifi && self.control_ready)
        {
            ui.label(
                RichText::new(match self.transport {
                    Transport::Usb => "Clique em Conectar para abrir o controle AOA.",
                    Transport::Wifi => {
                        "Digite o IP e clique em Conectar para consultar o app."
                    }
                })
                .size(11.0)
                .color(MUTED),
            );
        }

        if camera_changed {
            let label = if self.camera.trim().is_empty() {
                "Automático".to_string()
            } else {
                self.cameras
                    .iter()
                    .find(|camera| camera.id == self.camera)
                    .map(|camera| camera.label.clone())
                    .unwrap_or_else(|| self.camera.clone())
            };
            // Os modos são específicos da câmera ativa; o probe já os tem
            // todos, então a dropdown é atualizada sem reiniciar nada.
            self.mode.clear();
            self.modes.clear();
            self.handshake.clear();
            self.stats = Stats::default();
            self.stats_at = None;
            self.modes = self.modes_for_selection();
            if self.child.is_some()
                && self.stop_deadline.is_none()
                && !self.resetting
                && self.state != RunState::Stopping
            {
                self.push_log(
                    format!("[gui] câmera alterada para {label}; reiniciando o streaming…"),
                    LogKind::Info,
                );
                let config = self.current_config();
                self.restart_with_config(config);
            } else {
                self.push_log(
                    format!(
                        "[gui] câmera selecionada: {label} ({} modo(s)).",
                        self.modes.len()
                    ),
                    LogKind::Info,
                );
            }
        }

        ui.label(RichText::new("Modo").size(12.0).color(MUTED));
        let modes = self.modes.clone();
        let selected_mode = if self.mode.trim().is_empty() {
            "Automático (sem --mode)".to_string()
        } else {
            self.mode.clone()
        };
        let mut mode_changed = false;
        if modes.is_empty() {
            ui.label(
                RichText::new(
                    "Clique em Conectar para carregar os modos do aparelho; \
                     eles vêm do probe (AOA ou Wi-Fi).",
                )
                .size(11.0)
                .color(MUTED),
            );
        } else {
            egui::ComboBox::from_id_salt("mode_combo")
                .width(ui.available_width())
                .selected_text(selected_mode)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.mode.trim().is_empty(), "Automático (sem --mode)")
                        .clicked()
                    {
                        if !self.mode.trim().is_empty() {
                            self.mode.clear();
                            mode_changed = true;
                        }
                        ui.close_menu();
                    }
                    for mode in &modes {
                        if ui
                            .selectable_label(self.mode == *mode, mode)
                            .clicked()
                        {
                            if self.mode != *mode {
                                self.mode = mode.clone();
                                mode_changed = true;
                            }
                            ui.close_menu();
                        }
                    }
                });
        }

        if !modes.is_empty() {
            ui.label(
                RichText::new("Com o daemon rodando, trocar o modo reinicia o streaming automaticamente.")
                    .size(10.5)
                    .color(MUTED),
            );
        }

        ui.add_space(4.0);
        ui.label(RichText::new("Decodificador").size(12.0).color(MUTED));
        let mut decoder_changed = false;
        let selected_decoder = if self.decoder == "nvdec" {
            "NVDEC (GPU Nvidia)"
        } else {
            "CPU (software)"
        };
        egui::ComboBox::from_id_salt("decoder_combo")
            .width(ui.available_width())
            .selected_text(selected_decoder)
            .show_ui(ui, |ui| {
                for (value, label) in [
                    ("cpu", "CPU (software)"),
                    ("nvdec", "NVDEC (GPU Nvidia)"),
                ] {
                    if ui
                        .selectable_label(self.decoder == value, label)
                        .clicked()
                    {
                        if self.decoder != value {
                            self.decoder = value.to_string();
                            decoder_changed = true;
                        }
                        ui.close_menu();
                    }
                }
            });
        ui.label(
            RichText::new(
                "NVDEC usa os decoders *_cuvid do ffmpeg; o frame volta em NV12 \
                 para o v4l2. Vale só para H.264/HEVC/MPEG-4.",
            )
            .size(10.5)
            .color(MUTED),
        );

        if mode_changed {
            let label = if self.mode.trim().is_empty() {
                "Automático".to_string()
            } else {
                self.mode.clone()
            };
            if self.child.is_some()
                && self.stop_deadline.is_none()
                && !self.resetting
                && self.state != RunState::Stopping
            {
                self.push_log(
                    format!("[gui] modo alterado para {label}; reiniciando o streaming…"),
                    LogKind::Info,
                );
                let config = self.current_config();
                self.restart_with_config(config);
            } else {
                self.push_log(
                    format!("[gui] modo selecionado: {label}."),
                    LogKind::Info,
                );
            }
        }

        if decoder_changed {
            let label = if self.decoder == "nvdec" {
                "NVDEC (Nvidia)"
            } else {
                "CPU"
            };
            if self.child.is_some()
                && self.stop_deadline.is_none()
                && !self.resetting
                && self.state != RunState::Stopping
            {
                self.push_log(
                    format!(
                        "[gui] decodificador alterado para {label}; reiniciando o streaming…"
                    ),
                    LogKind::Info,
                );
                let config = self.current_config();
                self.restart_with_config(config);
            } else {
                self.push_log(
                    format!("[gui] decodificador selecionado: {label}."),
                    LogKind::Info,
                );
            }
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(RichText::new("Executáveis").size(14.0).strong());
        ui.label(RichText::new("Binário do daemon").size(12.0).color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut self.daemon_path)
                .desired_width(f32::INFINITY)
                .hint_text("camifyd"),
        );
        ui.label(RichText::new("Viewer").size(12.0).color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut self.viewer_path)
                .desired_width(f32::INFINITY)
                .hint_text("../scripts/view.sh"),
        );
        ui.label(
            RichText::new("Caminhos relativos usam a pasta desktop/.")
                .size(10.5)
                .color(MUTED),
        );

        ui.add_space(10.0);
        let can_start = self.child.is_none() && self.control_ready && !self.resetting;
        let can_stop =
            self.child.is_some() && self.stop_deadline.is_none() && !self.resetting;
        let can_reset = !self.resetting;

        let mut start = false;
        let mut stop = false;
        let mut reset = false;
        ui.horizontal(|ui| {
            let button = egui::Button::new(RichText::new("▶ Iniciar").strong())
                .fill(Color32::from_rgb(38, 92, 62))
                .min_size(egui::vec2(104.0, 34.0));
            if ui.add_enabled(can_start, button).clicked() {
                start = true;
            }
            let button = egui::Button::new(RichText::new("■ Parar").strong())
                .fill(Color32::from_rgb(104, 43, 43))
                .min_size(egui::vec2(90.0, 34.0));
            if ui.add_enabled(can_stop, button).clicked() {
                stop = true;
            }
            let button = egui::Button::new(RichText::new("Reset v4l2").strong())
                .fill(Color32::from_rgb(88, 68, 30))
                .min_size(egui::vec2(108.0, 34.0));
            let response = ui.add_enabled(can_reset, button);
            let response = response.on_hover_text(
                "Recarrega o módulo v4l2loopback via pkexec.\n\
                 Pode pedir autorização no desktop.\n\
                 Se o daemon estiver rodando, ele é reiniciado após o reset.",
            );
            if response.clicked() {
                reset = true;
            }
        });
        if self.resetting {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("Resetando v4l2… pkexec pode pedir autorização")
                        .size(11.5)
                        .color(ORANGE),
                );
            });
        }
        let viewer = egui::Button::new(RichText::new("Abrir viewer").strong())
            .min_size(egui::vec2(ui.available_width(), 30.0));
        if ui.add_enabled(!self.resetting, viewer).clicked() {
            self.open_viewer();
        }

        if let Some(err) = &self.last_error {
            ui.add_space(4.0);
            ui.label(RichText::new(err).size(11.5).color(RED));
        }

        if start {
            self.start_daemon();
        }
        if stop {
            self.stop_daemon();
        }
        if reset {
            self.begin_reset(false);
        }
    }

    fn status_ui(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Status ao vivo").size(17.0).strong());
            ui.add_space(4.0);
            if let Some(at) = self.stats_at {
                let age = at.elapsed().as_secs_f32();
                ui.label(
                    RichText::new(format!("última amostra há {age:.0} s"))
                        .size(11.0)
                        .color(MUTED),
                );
            } else {
                ui.label(
                    RichText::new("aguardando [stats]…")
                        .size(11.0)
                        .color(MUTED),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, color) = match self.state {
                    RunState::Ready => (
                        if self.transport == Transport::Wifi {
                            "• pronto (Wi-Fi)"
                        } else {
                            "• pronto (AOA)"
                        },
                        GREEN,
                    ),
                    RunState::Connected => ("• conectado", GREEN),
                    RunState::Reconnecting => ("• reconectando", ORANGE),
                    RunState::Starting => ("• iniciando", YELLOW),
                    RunState::Stopping => ("• parando", YELLOW),
                    RunState::Resetting => ("• resetando v4l2", ORANGE),
                    RunState::Stopped => ("• parado", MUTED),
                };
                ui.label(RichText::new(text).size(12.0).color(color));
            });
        });

        ui.add_space(2.0);
        let rx = self
            .stats
            .rx
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let decoded = self
            .stats
            .decoded
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let stale = self
            .stats
            .stale
            .map(|value| format!("{value} ms"))
            .unwrap_or_else(|| "--".to_string());
        let rtt = self
            .stats
            .rtt_ms
            .map(|value| format!("{value:.1} ms"))
            .unwrap_or_else(|| "--".to_string());
        ui.label(
            RichText::new(format!(
                "rx {rx}  •  decodificados {decoded}  •  idade {stale}  •  rtt {rtt}"
            ))
            .size(11.0)
            .color(MUTED),
        );

        ui.add_space(8.0);

        let fps = self
            .stats
            .fps
            .map(|value| format!("{value:.1} fps"))
            .unwrap_or_else(|| "--".to_string());
        let mbps = self
            .stats
            .mbps
            .map(|value| format!("{value:.2} Mbps"))
            .unwrap_or_else(|| "--".to_string());
        let drops_value = self.stats.drops.unwrap_or(0);
        let drops = self
            .stats
            .drops
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let p50 = self
            .stats
            .p50_ms
            .map(|value| format!("{value:.1} ms"))
            .unwrap_or_else(|| "--".to_string());
        let p95 = self
            .stats
            .p95_ms
            .map(|value| format!("{value:.1} ms"))
            .unwrap_or_else(|| "--".to_string());
        let decode = self
            .stats
            .decode_ms
            .map(|value| format!("{value:.2} ms"))
            .unwrap_or_else(|| "--".to_string());

        let mode = if self.handshake.mode.is_empty() {
            "--".to_string()
        } else {
            self.handshake.mode.clone()
        };
        let codec = if self.handshake.codec.is_empty() {
            "codec desconhecido".to_string()
        } else {
            self.handshake.codec.clone()
        };
        let resolution = if self.handshake.resolution.is_empty() {
            "--".to_string()
        } else {
            self.handshake.resolution.clone()
        };
        let sink = if self.handshake.sink.is_empty() {
            self.v4l2.clone()
        } else {
            self.handshake.sink.clone()
        };
        let sink_format = self
            .handshake
            .sink_format
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        let (link_value, link_detail) = match self.handshake.link.split_once("->") {
            Some((left, right)) => (left.trim().to_string(), right.trim().to_string()),
            None if self.handshake.link.is_empty() => ("--".to_string(), String::new()),
            None => (self.handshake.link.clone(), String::new()),
        };
        let camera = if self.handshake.camera.is_empty() {
            "--".to_string()
        } else {
            self.handshake.camera.clone()
        };

        let cards = vec![
            CardData {
                title: "FPS",
                value: fps,
                detail: format!("rx {rx}"),
                accent: if self.stats.fps.unwrap_or(0.0) > 1.0 {
                    GREEN
                } else {
                    MUTED
                },
            },
            CardData {
                title: "BITRATE",
                value: mbps,
                detail: "throughput do vídeo".to_string(),
                accent: ACCENT,
            },
            CardData {
                title: "QUEDAS",
                value: drops,
                detail: "frames descartados".to_string(),
                accent: if drops_value > 0 { RED } else { GREEN },
            },
            CardData {
                title: "LATÊNCIA P50",
                value: p50,
                detail: "sensor -> host".to_string(),
                accent: GREEN,
            },
            CardData {
                title: "LATÊNCIA P95",
                value: p95,
                detail: format!("rtt {rtt}"),
                accent: if self.stats.p95_ms.unwrap_or(0.0) > 150.0 {
                    ORANGE
                } else {
                    ACCENT
                },
            },
            CardData {
                title: "DECODE",
                value: decode,
                detail: "CPU do ffmpeg / frame".to_string(),
                accent: ACCENT,
            },
            CardData {
                title: "MODO",
                value: mode,
                detail: codec,
                accent: ACCENT,
            },
            CardData {
                title: "RESOLUÇÃO",
                value: resolution,
                detail: "origem no celular".to_string(),
                accent: ACCENT,
            },
            CardData {
                title: "SINK",
                value: sink,
                detail: if sink_format.is_empty() {
                    "v4l2loopback".to_string()
                } else {
                    sink_format
                },
                accent: ACCENT,
            },
            CardData {
                title: "LINK",
                value: link_value,
                detail: link_detail,
                accent: ACCENT,
            },
            CardData {
                title: "CÂMERA",
                value: camera,
                detail: "câmera ativa".to_string(),
                accent: ACCENT,
            },
            CardData {
                title: "RECEBIDOS",
                value: rx,
                detail: format!("decodificados {decoded}"),
                accent: ACCENT,
            },
        ];

        for row in cards.chunks(3) {
            ui.add_space(2.0);
            ui.columns(3, |columns| {
                for (column, card) in columns.iter_mut().zip(row) {
                    card_widget(column, card);
                }
            });
        }
    }

    fn log_ui(&mut self, ui: &mut egui::Ui) {
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Log").size(17.0).strong());
            ui.label(
                RichText::new(format!("{} / {LOG_LIMIT} linhas", self.log.len()))
                    .size(11.0)
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Limpar").clicked() {
                    clear = true;
                }
                ui.checkbox(&mut self.auto_scroll, "Auto-scroll");
            });
        });
        if clear {
            self.log.clear();
        }
        ui.separator();

        egui::ScrollArea::both()
            .id_salt("log_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(self.auto_scroll)
            .show(ui, |ui| {
                for line in &self.log {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&line.text)
                                .monospace()
                                .size(11.5)
                                .color(line.kind.color()),
                        )
                        .selectable(true)
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });
    }
}

impl eframe::App for CamifyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Mantém a UI viva para drenar o canal e atualizar a idade do stats.
        ctx.request_repaint_after(Duration::from_millis(100));

        self.drain_events();
        self.poll_processes();

        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::none()
                    .fill(HEADER_BG)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| self.header_ui(ui));

        // O painel de configuração ocupa toda a altura restante; o log fica
        // só na coluna da direita, para que os botões não fiquem escondidos.
        egui::SidePanel::left("config")
            .resizable(false)
            .exact_width(360.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(20, 23, 29))
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.config_ui(ui));
            });

        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(220.0)
            .min_height(120.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(14, 16, 20))
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0)),
            )
            .show(ctx, |ui| self.log_ui(ui));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.status_ui(ui));
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown_all();
    }
}

impl Drop for CamifyApp {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn shutdown_child(child: &mut Child, timeout_secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                return;
            }
        }
    }
}

fn is_s_fmt_error(text: &str) -> bool {
    text.contains("VIDIOC_S_FMT")
        && (text.contains("Invalid argument") || text.contains("S_FMT falhou"))
}

fn classify_line(text: &str, stderr: bool) -> LogKind {    let trimmed = text.trim_start();
    if trimmed.starts_with("[reconexão]") {
        LogKind::Warn
    } else if trimmed.starts_with("[stats]") {
        LogKind::Info
    } else if stderr
        || trimmed.contains("erro")
        || trimmed.contains("falha")
        || trimmed.contains("Falha")
        || trimmed.contains("panic")
    {
        LogKind::Error
    } else if trimmed.starts_with("[reset]") {
        LogKind::Warn
    } else if trimmed.starts_with("[gui]") || trimmed.starts_with("[link]") {
        LogKind::Info
    } else {
        LogKind::Normal
    }
}

fn card_widget(ui: &mut egui::Ui, card: &CardData) {
    egui::Frame::none()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::same(9.0))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.set_min_height(56.0);
            ui.set_width(ui.available_width());
            ui.label(RichText::new(card.title).size(10.0).strong().color(MUTED));
            ui.add_space(2.0);
            let size = if card.value.chars().count() > 18 {
                16.0
            } else {
                22.0
            };
            ui.label(
                RichText::new(ellipsize(&card.value, 32))
                    .size(size)
                    .strong()
                    .color(card.accent),
            );
            if !card.detail.is_empty() {
                ui.add_space(1.0);
                ui.label(
                    RichText::new(ellipsize(&card.detail, 38))
                        .size(10.5)
                        .color(MUTED),
                );
            }
        });
}

fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut output: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    output.push('…');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_for_test() -> CamifyApp {
        let (tx, rx) = mpsc::channel();
        CamifyApp {
            ctx: egui::Context::default(),
            desktop_dir: std::env::temp_dir(),
            tx,
            rx,
            transport: Transport::Usb,
            wifi_host: String::new(),
            wifi_probed_host: None,
            devices: Vec::new(),
            selected_serial: None,
            known_serial: None,
            devices_error: None,
            refreshing_devices: false,
            control: None,
            control_ready: false,
            control_serial: None,
            probe_default_camera: None,
            probe_modes: Vec::new(),
            v4l2: "/dev/video10".to_string(),
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            daemon_path: String::new(),
            viewer_path: "view.sh".to_string(),
            child: None,
            state: RunState::Stopped,
            stop_deadline: None,
            pending_start: None,
            viewer: None,
            last_error: None,
            last_config: None,
            resetting: false,
            auto_reset_used: false,
            pending_restart: None,
            stats: Stats::default(),
            stats_at: None,
            handshake: Handshake::default(),
            cameras: Vec::new(),
            modes: Vec::new(),
            log: Vec::new(),
            auto_scroll: true,
        }
    }

    fn device(serial: &str) -> Device {
        Device {
            serial: serial.to_string(),
            model: serial.to_string(),
            state: "device".to_string(),
        }
    }

    #[test]
    fn troca_de_aparelho_descarta_modos_e_modo() {
        let mut app = app_for_test();
        app.devices = vec![device("A")];
        app.selected_serial = Some("A".to_string());
        app.note_effective_device();
        assert_eq!(app.known_serial.as_deref(), Some("A"));

        app.modes = vec!["1920x1080@30:8000:h264#hw".to_string()];
        app.mode = "1920x1080@30:8000:h264#hw".to_string();
        app.handshake.mode = "1920x1080@30:8000:h264".to_string();

        app.devices = vec![device("B")];
        app.selected_serial = Some("B".to_string());
        app.note_effective_device();

        assert_eq!(app.known_serial.as_deref(), Some("B"));
        assert!(app.modes.is_empty());
        assert!(app.mode.is_empty());
        assert!(app.handshake.mode.is_empty());
        assert!(app
            .log
            .iter()
            .any(|line| line.text.contains("dispositivo efetivo mudou")));
    }

    #[test]
    fn lista_vazia_nao_descarta_modos() {
        let mut app = app_for_test();
        app.devices = vec![device("A")];
        app.selected_serial = Some("A".to_string());
        app.note_effective_device();
        app.modes = vec!["m".to_string()];

        // USB momentaneamente sem aparelho: não é troca de dispositivo.
        app.devices.clear();
        app.selected_serial = None;
        app.note_effective_device();

        assert_eq!(app.known_serial.as_deref(), Some("A"));
        assert_eq!(app.modes, vec!["m".to_string()]);
        assert!(app
            .log
            .iter()
            .all(|line| !line.text.contains("dispositivo efetivo mudou")));
    }

    #[test]
    fn modos_do_probe_por_camera() {
        let mut app = app_for_test();
        app.cameras = vec![
            Camera {
                id: "0".to_string(),
                label: "Traseira".to_string(),
            },
            Camera {
                id: "1".to_string(),
                label: "Frontal".to_string(),
            },
        ];
        app.probe_default_camera = Some("1".to_string());
        app.probe_modes = vec![
            ("0".to_string(), vec!["1920x1080@30:h264".to_string()]),
            (
                "1".to_string(),
                vec![
                    "1280x720@30:h264".to_string(),
                    "640x480@30:raw".to_string(),
                ],
            ),
        ];

        // "Automático" usa a câmera padrão informada pelo probe.
        assert_eq!(
            app.modes_for_selection(),
            vec!["1280x720@30:h264", "640x480@30:raw"]
        );
        app.camera = "0".to_string();
        assert_eq!(
            app.modes_for_selection(),
            vec!["1920x1080@30:h264"]
        );
    }

    #[test]
    fn controle_popula_dropdowns() {
        let mut app = app_for_test();
        app.devices = vec![device("A")];
        app.selected_serial = Some("A".to_string());
        app.known_serial = Some("A".to_string());

        app.on_control_line(" câmeras     : 0:Traseira (0),1:Frontal (1)", false);
        app.on_control_line(" câmera      : 1:Frontal (1) (front)", false);
        app.on_control_line(
            " modos       : 1280x720@30:4000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))",
            false,
        );
        app.on_control_line(" modos 0     : 1920x1080@30:8000:h264#qcom-hw (1 válido(s))", false);
        app.on_control_line(
            " modos 1     : 1280x720@30:4000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))",
            false,
        );
        app.on_control_line("[aoa] controle pronto; sessões em 127.0.0.1:5000", false);

        assert!(app.control_ready);
        assert_eq!(app.cameras.len(), 2);
        assert_eq!(
            app.modes,
            vec!["1280x720@30:h264", "640x480@30:raw"]
        );

        // Trocar de câmera só troca a lista; não inicia a sessão.
        app.camera = "0".to_string();
        assert_eq!(app.modes_for_selection(), vec!["1920x1080@30:h264"]);
        assert!(app.child.is_none());
    }

    #[test]
    fn config_wifi_usa_host_sem_serial_nem_attach() {
        let mut app = app_for_test();
        app.transport = Transport::Wifi;
        app.wifi_host = " 192.168.0.42 ".to_string();
        app.selected_serial = Some("ABC".to_string());
        app.camera = "1".to_string();
        app.mode = "1280x720@30:h264".to_string();

        let config = app.current_config();
        assert_eq!(config.host.as_deref(), Some("192.168.0.42"));
        assert!(config.serial.is_none());
        assert!(!config.attach);
        assert_eq!(config.camera.as_deref(), Some("1"));
        assert_eq!(config.mode.as_deref(), Some("1280x720@30:h264"));

        // Voltar para USB volta a usar o serial e o attach do controle AOA.
        app.transport = Transport::Usb;
        let config = app.current_config();
        assert!(config.host.is_none());
        assert_eq!(config.serial.as_deref(), Some("ABC"));
        assert!(config.attach);
    }

    #[test]
    fn trocar_ip_invalida_capacidades() {
        let mut app = app_for_test();
        app.transport = Transport::Wifi;
        app.wifi_host = "192.168.0.42".to_string();
        app.wifi_probed_host = Some("192.168.0.42".to_string());
        app.control_ready = true;
        app.state = RunState::Ready;
        app.cameras = vec![Camera {
            id: "1".to_string(),
            label: "Frontal".to_string(),
        }];
        app.modes = vec!["1280x720@30:h264".to_string()];

        app.wifi_host = "192.168.0.43".to_string();
        app.on_wifi_host_changed();

        assert!(!app.control_ready);
        assert!(app.wifi_probed_host.is_none());
        assert!(app.cameras.is_empty());
        assert!(app.modes.is_empty());
        assert_eq!(app.state, RunState::Stopped);
    }

    #[test]
    fn detecta_erro_s_fmt() {
        assert!(is_s_fmt_error(
            "[sessão] VIDIOC_S_FMT falhou em /dev/video10: Invalid argument (errno 22)"
        ));
        assert!(is_s_fmt_error(
            "VIDIOC_S_FMT falhou em /dev/video10: Invalid argument"
        ));
        assert!(!is_s_fmt_error("VIDIOC_S_FMT ok em /dev/video10"));
        assert!(!is_s_fmt_error("Invalid argument em outro ioctl"));
    }
}
