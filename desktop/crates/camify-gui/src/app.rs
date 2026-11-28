//! Dashboard nativo do daemon `camifyd`.
//!
//! A UI nunca bloqueia: a descoberta USB/daemon roda em thread e as saídas
//! do daemon/viewer chegam por um `mpsc`. O `update` só drena o canal e
//! desenha o estado.

use std::collections::HashMap;
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText};

use crate::parse::{
    parse_camera_modes_line, parse_cameras_line, parse_default_camera_line,
    parse_device_name_line, parse_modes_line, parse_stats, update_handshake, Camera, Device,
    Handshake, Stats,
};
use crate::process::{self, DaemonConfig, Event};
use crate::sources::{self, Source, SourceStore, Transport};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RunState {
    #[default]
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
            Self::Resetting => "Recriando fontes…",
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

/// Estado de execução de uma fonte (controle AOA/probe + sessão + preview).
///
/// Cada fonte salva tem o seu runtime independente, então duas fontes podem
/// transmitir ao mesmo tempo para `/dev/videoN` diferentes.
#[derive(Default)]
struct SourceRuntime {
    control: Option<Child>,
    control_ready: bool,
    control_serial: Option<String>,
    control_port: u16,
    probed_host: String,
    probe_default_camera: Option<String>,
    probe_modes: Vec<(String, Vec<String>)>,

    child: Option<Child>,
    state: RunState,
    stop_deadline: Option<Instant>,
    pending_start: Option<DaemonConfig>,
    /// Botão "Conectar e iniciar": sobe a sessão assim que o controle/probe
    /// da fonte ficar pronto.
    start_after_connect: bool,
    last_config: Option<DaemonConfig>,

    stats: Stats,
    stats_at: Option<Instant>,
    handshake: Handshake,
    cameras: Vec<Camera>,
    modes: Vec<String>,
    /// O daemon pausou o decode porque ninguém lê o `/dev/videoN`.
    decode_idle: bool,

    preview: Option<Child>,
    preview_retry_at: Option<Instant>,

    /// Viewer (ffplay) aberto para esta fonte.
    viewer: Option<Child>,

    /// Invalida linhas atrasadas de processos antigos desta fonte.
    generation: u64,
}

impl SourceRuntime {
    fn new(port: u16) -> Self {
        Self {
            control_port: port,
            ..Default::default()
        }
    }

    fn clear_probe(&mut self) {
        self.cameras.clear();
        self.modes.clear();
        self.probe_modes.clear();
        self.probe_default_camera = None;
        self.handshake.clear();
        self.stats = Stats::default();
        self.stats_at = None;
    }

    fn idle_state(&self, transport: Transport) -> RunState {
        match transport {
            Transport::Usb if self.control.is_some() => RunState::Ready,
            Transport::Wifi if self.control_ready => RunState::Ready,
            _ => RunState::Stopped,
        }
    }
}

pub struct CamifyApp {
    ctx: egui::Context,
    desktop_dir: std::path::PathBuf,
    tx: Sender<Event>,
    rx: Receiver<Event>,

    // Fontes persistentes (uma câmera virtual "Camify (nome)" por fonte).
    store: SourceStore,
    store_path: std::path::PathBuf,
    draft: Option<Source>,
    selected_id: Option<u64>,
    source_name: String,
    delete_confirm: Option<u64>,
    save_status: Option<(String, Instant)>,

    // Runtime independente de cada fonte que já foi conectada/iniciada.
    runtimes: HashMap<u64, SourceRuntime>,

    // Preview da listagem de fontes (ffmpeg lê o /dev/videoN ativo).
    preview_enabled: bool,
    preview_textures: HashMap<u64, egui::TextureHandle>,

    // Transporte.
    transport: Transport,
    wifi_host: String,

    // Dispositivos.
    devices: Vec<Device>,
    selected_serial: Option<String>,
    devices_error: Option<String>,
    refreshing_devices: bool,

    // Configuração de trabalho da fonte aberta.
    camera: String,
    mode: String,
    decoder: String,
    daemon_path: String,
    viewer_path: String,

    last_error: Option<String>,

    // Reset do v4l2loopback via pkexec (global: recria todos os /dev/videoN).
    resetting: bool,
    auto_reset_used: bool,
    pending_restarts: Vec<(u64, DaemonConfig)>,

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
        let store_path = sources::config_path();
        let store = sources::load(&store_path);
        let source_count = store.sources.len();
        let mut app = Self {
            ctx,
            desktop_dir: process::desktop_dir(),
            tx,
            rx,
            store,
            store_path,
            draft: None,
            selected_id: None,
            source_name: String::new(),
            delete_confirm: None,
            save_status: None,
            runtimes: HashMap::new(),
            preview_enabled: false,
            preview_textures: HashMap::new(),
            transport: Transport::Usb,
            wifi_host: String::new(),
            devices: Vec::new(),
            selected_serial: None,
            devices_error: None,
            refreshing_devices: false,
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            daemon_path: process::default_daemon_path(),
            viewer_path: "../scripts/view.sh".to_string(),
            last_error: None,
            resetting: false,
            auto_reset_used: false,
            pending_restarts: Vec::new(),
            log: Vec::new(),
            auto_scroll: true,
        };

        app.push_log(
            "[gui] Camify Desktop pronto. Escolha uma fonte ou adicione um aparelho.",
            LogKind::Info,
        );
        app.push_log(
            format!(
                "[gui] {} fonte(s) salva(s) em {}",
                source_count,
                app.store_path.display()
            ),
            LogKind::Info,
        );
        app.push_log(
            format!("[gui] pasta desktop: {}", app.desktop_dir.display()),
            LogKind::Info,
        );
        app.refresh_devices();
        app
    }

    /// Fonte aberta na tela atual (rascunho novo ou fonte salva).
    fn active_source(&self) -> Option<&Source> {
        self.draft
            .as_ref()
            .or_else(|| self.selected_id.and_then(|id| self.store.source(id)))
    }

    /// A janela de edição/adición de fonte deve existir?
    fn editor_open(&self) -> bool {
        self.selected_id.is_some() || self.draft.is_some()
    }

    fn runtime(&self, id: u64) -> Option<&SourceRuntime> {
        self.runtimes.get(&id)
    }

    fn runtime_mut(&mut self, id: u64) -> Option<&mut SourceRuntime> {
        self.runtimes.get_mut(&id)
    }

    fn selected_runtime(&self) -> Option<&SourceRuntime> {
        self.selected_id.and_then(|id| self.runtimes.get(&id))
    }

    fn selected_runtime_mut(&mut self) -> Option<&mut SourceRuntime> {
        self.selected_id.and_then(|id| self.runtimes.get_mut(&id))
    }

    /// Runtime da fonte, criando um vazio com a porta AOA correta.
    fn ensure_runtime(&mut self, id: u64) -> &mut SourceRuntime {
        let port = self
            .store
            .source(id)
            .map(Source::bridge_port)
            .unwrap_or(5000);
        self.runtimes
            .entry(id)
            .or_insert_with(|| SourceRuntime::new(port))
    }

    fn selected_state(&self) -> RunState {
        self.selected_runtime()
            .map(|runtime| runtime.state)
            .unwrap_or(RunState::Stopped)
    }

    /// Fonte ativa = tem controle AOA/probe aberto ou sessão rodando.
    fn source_active(&self, id: u64) -> bool {
        self.runtime(id)
            .map(|runtime| runtime.control.is_some() || runtime.child.is_some())
            .unwrap_or(false)
    }

    /// Nome da fonte ativa como aparece na GUI (sem o prefixo `Camify`).
    fn active_name(&self) -> String {
        self.active_source()
            .map(Source::display_name)
            .unwrap_or_else(|| "Nova fonte".to_string())
    }

    fn active_v4l2_path(&self) -> String {
        self.active_source()
            .map(Source::v4l2_path)
            .unwrap_or_else(|| "/dev/video10".to_string())
    }

    /// Copia a fonte aberta para os campos de trabalho da tela.
    ///
    /// Não mexe em câmeras/modos/handshake: quem troca de fonte encerra a
    /// sessão antes; quem reabre a fonte ativa preserva as capacidades do probe.
    fn load_working_fields(&mut self, source: &Source) {
        self.source_name = source.name.clone();
        self.transport = source.transport;
        self.wifi_host = source.host.clone();
        self.selected_serial = source.serial.clone();
        self.camera = source.camera.clone();
        self.mode = source.mode.clone();
        self.decoder = source.decoder.clone();
        self.delete_confirm = None;
        self.save_status = None;
        self.last_error = None;
    }

    /// Copia os campos de trabalho para o rascunho ou para a fonte salva.
    fn sync_working_fields(&mut self) {
        let name = self.source_name.trim().to_string();
        let transport = self.transport;
        let host = self.wifi_host.trim().to_string();
        let serial = self
            .selected_serial
            .as_ref()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let camera = self.camera.trim().to_string();
        let mode = self.mode.trim().to_string();
        let decoder = self.decoder.clone();

        let target = if let Some(draft) = self.draft.as_mut() {
            Some(draft)
        } else {
            self.selected_id.and_then(|id| self.store.source_mut(id))
        };
        if let Some(source) = target {
            source.name = name;
            source.transport = transport;
            source.host = host;
            source.serial = serial;
            source.camera = camera;
            source.mode = mode;
            source.decoder = decoder;
        }
    }

    /// Copia câmera/modo/decodificador para a fonte salva (persistência
    /// automática dessas opções, sem validar nome/conexão).
    fn sync_stream_fields(&mut self) {
        let camera = self.camera.trim().to_string();
        let mode = self.mode.trim().to_string();
        let decoder = self.decoder.clone();
        let target = if let Some(draft) = self.draft.as_mut() {
            Some(draft)
        } else {
            self.selected_id.and_then(|id| self.store.source_mut(id))
        };
        if let Some(source) = target {
            source.camera = camera;
            source.mode = mode;
            source.decoder = decoder;
        }
    }

    fn persist_store(&mut self) {
        match sources::save(&self.store_path, &self.store) {
            Ok(()) => {}
            Err(err) => {
                let message = format!("não foi possível salvar as fontes: {err}");
                self.last_error = Some(message.clone());
                self.push_log(format!("[gui] {message}"), LogKind::Error);
            }
        }
    }

    /// Valida nome/conexão e persiste a fonte aberta.
    ///
    /// `explicit == true` mostra o resultado no log e nos avisos; o salvamento
    /// automático (ao iniciar ou editar) é silencioso.
    fn save_current_source(&mut self, explicit: bool) -> bool {
        let editing = self.selected_id.filter(|_| self.draft.is_none());
        let name = match sources::validate_name(&self.source_name, &self.store, editing) {
            Ok(name) => name,
            Err(err) => {
                self.show_save_error(err);
                return false;
            }
        };

        let transport = self.transport;
        let serial = self
            .selected_serial
            .as_ref()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let host = self.wifi_host.trim().to_string();
        match transport {
            Transport::Usb if serial.is_none() => {
                self.show_save_error(
                    "selecione um aparelho USB (ou use Atualizar para listar)".to_string(),
                );
                return false;
            }
            Transport::Wifi if host.is_empty() => {
                self.show_save_error("informe o IP do aparelho no Wi-Fi".to_string());
                return false;
            }
            _ => {}
        }

        let previous_label = self.active_name();
        self.sync_working_fields();
        if self.draft.is_some() {
            if self.store.sources.len() >= sources::MAX_SOURCES {
                self.show_save_error(format!(
                    "limite de {} fontes atingido",
                    sources::MAX_SOURCES
                ));
                return false;
            }
            let Some(mut draft) = self.draft.take() else {
                return false;
            };
            draft.id = self.store.allocate_id();
            draft.name = name.clone();
            let id = draft.id;
            let video_nr = draft.video_nr;
            self.store.sources.push(draft);
            self.selected_id = Some(id);
            self.push_log(
                format!(
                    "[gui] fonte criada: {name} em /dev/video{video_nr} ({})",
                    transport.label()
                ),
                LogKind::Info,
            );
        } else if let Some(id) = self.selected_id {
            let Some(source) = self.store.source_mut(id) else {
                self.show_save_error("a fonte aberta não existe mais".to_string());
                return false;
            };
            source.name = name.clone();
            source.transport = transport;
            source.host = host;
            source.serial = serial;
            source.camera = self.camera.trim().to_string();
            source.mode = self.mode.trim().to_string();
            source.decoder = self.decoder.clone();
        } else {
            return false;
        }

        self.persist_store();
        let label = self.active_name();
        let active = self
            .selected_runtime()
            .map(|runtime| runtime.child.is_some() || runtime.control.is_some())
            .unwrap_or(false);
        if label != previous_label && active {
            self.push_log(
                format!(
                    "[gui] a fonte agora se chama {label}; o rótulo do v4l2 é \
                     atualizado ao reiniciar a fonte."
                ),
                LogKind::Warn,
            );
        }
        if explicit {
            self.save_status = Some((format!("{label} salva"), Instant::now()));
            self.last_error = None;
            self.push_log(format!("[gui] {label} salva."), LogKind::Info);
        }
        true
    }

    fn show_save_error(&mut self, message: String) {
        self.last_error = Some(message.clone());
        self.save_status = None;
        self.push_log(format!("[gui] {message}"), LogKind::Warn);
    }

    /// Liga/desliga o preview da listagem (um ffmpeg por sessão ativa).
    fn toggle_preview(&mut self) {
        self.preview_enabled = !self.preview_enabled;
        if self.preview_enabled {
            for runtime in self.runtimes.values_mut() {
                runtime.preview_retry_at = None;
            }
            self.push_log("[gui] preview da listagem ativado.", LogKind::Info);
        } else {
            self.stop_all_previews();
            self.push_log("[gui] preview da listagem desativado.", LogKind::Info);
        }
    }

    fn stop_preview(&mut self, id: u64) {
        if let Some(runtime) = self.runtimes.get_mut(&id) {
            if let Some(mut child) = runtime.preview.take() {
                let pid = child.id();
                let _ = process::send_sigterm(pid);
                shutdown_child(&mut child, 2);
            }
        }
    }

    fn stop_all_previews(&mut self) {
        let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
        for id in ids {
            self.stop_preview(id);
        }
    }

    /// Garante o ffmpeg do preview de cada fonte conectada. Cada fonte tem o
    /// seu processo; parar/trocar uma não afeta as outras.
    fn ensure_previews(&mut self) {
        let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
        for id in ids {
            let (has_child, connected, has_preview, retry) = {
                let Some(runtime) = self.runtimes.get(&id) else {
                    continue;
                };
                (
                    runtime.child.is_some(),
                    runtime.state == RunState::Connected,
                    runtime.preview.is_some(),
                    runtime
                        .preview_retry_at
                        .map(|at| Instant::now() < at)
                        .unwrap_or(false),
                )
            };
            let want = self.preview_enabled && has_child && connected;

            if !want {
                if has_preview {
                    self.stop_preview(id);
                }
                continue;
            }
            if has_preview || retry {
                continue;
            }
            let Some(source) = self.store.source(id).cloned() else {
                continue;
            };
            let device = source.v4l2_path();
            match process::spawn_preview(&device, id, self.tx.clone(), self.ctx.clone()) {
                Ok(child) => {
                    if let Some(runtime) = self.runtimes.get_mut(&id) {
                        runtime.preview = Some(child);
                        runtime.preview_retry_at = None;
                    }
                    self.push_log(
                        format!("[gui] preview: {} ({device})", source.display_name()),
                        LogKind::Info,
                    );
                }
                Err(err) => {
                    if let Some(runtime) = self.runtimes.get_mut(&id) {
                        runtime.preview_retry_at =
                            Some(Instant::now() + Duration::from_secs(3));
                    }
                    self.push_log(
                        format!(
                            "[gui] falha ao abrir o preview de {}: {err}",
                            source.display_name()
                        ),
                        LogKind::Warn,
                    );
                }
            }
        }
    }

    /// Abre a tela atual (config/status/log) para uma fonte salva.
    fn open_source(&mut self, id: u64) {
        if self.resetting {
            self.push_log(
                "[gui] aguarde o reset do v4l2 terminar para trocar de fonte.",
                LogKind::Warn,
            );
            return;
        }
        let Some(source) = self.store.source(id).cloned() else {
            return;
        };
        self.selected_id = Some(id);
        self.draft = None;
        self.load_working_fields(&source);
        self.push_log(
            format!(
                "[gui] fonte aberta: {} — {} — {}",
                source.display_name(),
                source.connection(),
                source.v4l2_path()
            ),
            LogKind::Info,
        );

        match self.transport {
            Transport::Usb => {
                if let Some(serial) = self.selected_serial.as_ref() {
                    if !self.devices.is_empty()
                        && !self.devices.iter().any(|device| &device.serial == serial)
                    {
                        self.push_log(
                            format!(
                                "[gui] o aparelho {serial} da fonte não está conectado; \
                                 conecte o cabo e clique em Atualizar."
                            ),
                            LogKind::Warn,
                        );
                    }
                }
                // Relista os aparelhos para preencher o seletor; não abre o
                // controle AOA. A conexão é sempre explícita (Conectar).
                self.refresh_devices();
            }
            Transport::Wifi => {
                self.push_log(
                    "[gui] confira o IP e clique em Conectar para consultar o app (Wi-Fi).",
                    LogKind::Info,
                );
            }
        }
    }

    /// Abre a tela atual em modo de criação de fonte.
    fn new_source(&mut self) {
        if self.resetting {
            self.push_log(
                "[gui] aguarde o reset do v4l2 terminar para adicionar uma fonte.",
                LogKind::Warn,
            );
            return;
        }
        self.selected_id = None;
        self.draft = None;

        let selected_ready = self.selected_serial.as_ref().filter(|serial| {
            self.devices
                .iter()
                .any(|device| device.ready() && &device.serial == *serial)
        });
        let serial = selected_ready
            .cloned()
            .or_else(|| {
                self.devices
                    .iter()
                    .find(|device| device.ready())
                    .map(|device| device.serial.clone())
            })
            .or_else(|| self.store.known_usb.first().map(|entry| entry.serial.clone()));
        let host = self
            .store
            .known_wifi
            .first()
            .map(|entry| entry.host.clone())
            .unwrap_or_default();
        let transport = if serial.is_some() {
            Transport::Usb
        } else if !host.is_empty() {
            Transport::Wifi
        } else {
            Transport::Usb
        };

        let draft = Source {
            id: 0,
            name: String::new(),
            transport,
            serial: if transport == Transport::Usb { serial } else { None },
            host: if transport == Transport::Wifi { host } else { String::new() },
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            video_nr: self.store.allocate_video_nr(),
        };
        self.load_working_fields(&draft);
        self.draft = Some(draft);
        self.push_log(
            "[gui] nova fonte: defina o nome e a conexão; o caminho v4l2 é automático.",
            LogKind::Info,
        );
    }

    /// Encerra processos de uma fonte e descarta o runtime.
    fn stop_source_runtime(&mut self, id: u64) {
        self.stop_preview(id);
        let Some(runtime) = self.runtimes.remove(&id) else {
            return;
        };
        if let Some(mut child) = runtime.child {
            let pid = child.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut child, 3);
        }
        if let Some(mut control) = runtime.control {
            let pid = control.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut control, 10);
        }
        if let Some(mut viewer) = runtime.viewer {
            let pid = viewer.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut viewer, 3);
        }
    }

    /// Volta para a lista de fontes.
    ///
    /// Os streams continuam rodando em segundo plano; um controle AOA aberto
    /// sem transmissão é encerrado para devolver o aparelho ao MTP.
    fn back_to_sources(&mut self) {
        if self.draft.is_some() {
            self.push_log("[gui] rascunho de fonte descartado.", LogKind::Info);
            self.draft = None;
        }
        self.delete_confirm = None;
        self.save_status = None;
        let has_child = self
            .selected_runtime()
            .map(|runtime| runtime.child.is_some())
            .unwrap_or(false);
        let has_control = self
            .selected_runtime()
            .map(|runtime| runtime.control.is_some())
            .unwrap_or(false);
        if !has_child && has_control {
            self.disconnect_control();
        }
        self.selected_id = None;
    }

    /// Remove uma fonte (encerrando os processos dela).
    fn delete_source(&mut self, id: u64) {
        if self.resetting {
            return;
        }
        let Some(source) = self.store.source(id).cloned() else {
            return;
        };
        self.stop_source_runtime(id);
        self.store.sources.retain(|entry| entry.id != id);
        self.preview_textures.remove(&id);
        self.persist_store();
        if self.selected_id == Some(id) {
            self.selected_id = None;
            self.draft = None;
        }
        self.delete_confirm = None;
        self.push_log(
            format!(
                "[gui] fonte removida: {} ({}); o /dev/video{} fica livre para outra fonte.",
                source.display_name(),
                source.connection(),
                source.video_nr
            ),
            LogKind::Info,
        );
    }

    fn refresh_devices(&mut self) {
        if self.refreshing_devices || self.resetting || self.transport != Transport::Usb {
            return;
        }
        self.refreshing_devices = true;
        self.devices_error = None;
        self.push_log("[gui] consultando dispositivos USB (AOA)…", LogKind::Info);
        // Nenhum controle/sessão AOA ativo? Só então libera um aparelho que
        // possa ter ficado em AOA após um probe interrompido.
        let reset_aoa = !self
            .runtimes
            .values()
            .any(|runtime| runtime.control.is_some() || runtime.child.is_some());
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
        let port = if usb {
            self.selected_id
                .and_then(|id| self.store.source(id))
                .map(Source::bridge_port)
                .unwrap_or(5000)
        } else {
            WIFI_PORT
        };

        DaemonConfig {
            binary: self.daemon_path.trim().to_string(),
            serial,
            host,
            port,
            // O caminho v4l2 é sempre automático: vem da fonte aberta.
            v4l2: self.active_v4l2_path(),
            camera: Some(self.camera.trim().to_string()).filter(|value| !value.is_empty()),
            mode: Some(self.mode.trim().to_string()).filter(|value| !value.is_empty()),
            decoder: self.decoder.clone(),
            // No Wi-Fi a sessão conecta direto; não há controle AOA para anexar.
            attach: usb,
        }
    }

    /// Configuração persistida de uma fonte, independente da fonte aberta na
    /// GUI (usada pelo "Conectar e iniciar" do cartão da lista).
    fn config_for_source(&self, id: u64) -> Option<DaemonConfig> {
        let source = self.store.source(id)?;
        let usb = source.transport == Transport::Usb;
        let serial = if usb {
            source
                .serial
                .as_ref()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        let host = if usb {
            None
        } else {
            Some(source.host.trim().to_string()).filter(|value| !value.is_empty())
        };
        Some(DaemonConfig {
            binary: self.daemon_path.trim().to_string(),
            serial,
            host,
            port: if usb { source.bridge_port() } else { WIFI_PORT },
            v4l2: source.v4l2_path(),
            camera: Some(source.camera.trim().to_string()).filter(|value| !value.is_empty()),
            mode: Some(source.mode.trim().to_string()).filter(|value| !value.is_empty()),
            decoder: source.decoder.clone(),
            attach: usb,
        })
    }

    /// Modos da câmera selecionada segundo o último probe da fonte aberta.
    fn modes_for_selection(&self) -> Vec<String> {
        let Some(runtime) = self.selected_runtime() else {
            return Vec::new();
        };
        let id = if self.camera.trim().is_empty() {
            runtime.probe_default_camera.clone()
        } else {
            Some(self.camera.trim().to_string())
        };
        id.and_then(|id| {
            runtime
                .probe_modes
                .iter()
                .find(|(camera, _)| camera == &id)
                .map(|(_, modes)| modes.clone())
        })
        .unwrap_or_default()
    }

    /// Modos de uma fonte específica (para reinícios em segundo plano).
    fn modes_for_source(&self, id: u64, camera: &str) -> Vec<String> {
        let Some(runtime) = self.runtime(id) else {
            return Vec::new();
        };
        let camera = if camera.trim().is_empty() {
            runtime.probe_default_camera.clone()
        } else {
            Some(camera.trim().to_string())
        };
        camera
            .and_then(|camera| {
                runtime
                    .probe_modes
                    .iter()
                    .find(|(entry, _)| entry == &camera)
                    .map(|(_, modes)| modes.clone())
            })
            .unwrap_or_default()
    }

    /// Sobe o controle AOA persistente da fonte aberta.
    fn ensure_control(&mut self) {
        let Some(id) = self.selected_id else {
            self.push_log(
                "[gui] salve a fonte antes de conectar ao controle AOA.",
                LogKind::Warn,
            );
            return;
        };
        if self.transport != Transport::Usb || self.resetting {
            return;
        }
        if self.daemon_path.trim().is_empty() {
            return;
        }
        if self
            .runtime(id)
            .map(|runtime| runtime.control.is_some() || runtime.child.is_some())
            .unwrap_or(false)
        {
            return;
        }
        let serial = self
            .selected_serial
            .as_ref()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let Some(serial) = serial else {
            self.push_log(
                "[gui] selecione um aparelho USB antes de conectar.",
                LogKind::Warn,
            );
            return;
        };

        let port = self.store.source(id).map(Source::bridge_port).unwrap_or(5000);
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let binary = self.daemon_path.trim().to_string();
        let cwd = self.desktop_dir.clone();

        let runtime = self.ensure_runtime(id);
        runtime.clear_probe();
        runtime.control_ready = false;
        runtime.control_serial = Some(serial.clone());
        runtime.control_port = port;
        runtime.state = RunState::Starting;
        runtime.generation = runtime.generation.wrapping_add(1);
        let generation = runtime.generation;

        self.last_error = None;
        self.push_log(
            format!("[gui] conectando ao {serial} (controle AOA na porta {port})…"),
            LogKind::Info,
        );

        match process::spawn_control(
            &binary,
            Some(&serial),
            port,
            id,
            generation,
            &cwd,
            tx,
            ctx,
        ) {
            Ok(child) => {
                let pid = child.id();
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.control = Some(child);
                }
                self.push_log(
                    format!("[gui] controle iniciado (pid {pid}); aguardando o probe…"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.state = RunState::Stopped;
                    runtime.control_serial = None;
                    runtime.start_after_connect = false;
                }
                self.last_error = Some(format!("falha ao iniciar o controle: {err}"));
                self.push_log(format!("[gui] falha ao iniciar o controle: {err}"), LogKind::Error);
            }
        }
    }

    /// Encerra a sessão e o controle da fonte aberta.
    fn disconnect_control(&mut self) {
        if self.resetting {
            return;
        }
        let Some(id) = self.selected_id else {
            return;
        };
        if self.transport == Transport::Wifi {
            self.disconnect_wifi();
            return;
        }

        self.stop_preview(id);
        let (session, control) = match self.runtime_mut(id) {
            Some(runtime) => {
                runtime.stop_deadline = None;
                runtime.pending_start = None;
                runtime.start_after_connect = false;
                runtime.control_ready = false;
                runtime.control_serial = None;
                runtime.state = RunState::Stopped;
                runtime.clear_probe();
                (runtime.child.take(), runtime.control.take())
            }
            None => return,
        };

        if let Some(mut session) = session {
            let pid = session.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Desconectar: parando sessão (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut session, 6);
        }
        if let Some(mut control) = control {
            let pid = control.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Desconectar: encerrando controle (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut control, 10);
        }
        self.refresh_devices();
    }

    /// Encerra sessão/probe do Wi-Fi da fonte aberta. Não mexe no USB.
    fn disconnect_wifi(&mut self) {
        let Some(id) = self.selected_id else {
            return;
        };
        self.stop_preview(id);
        let (session, probe) = match self.runtime_mut(id) {
            Some(runtime) => {
                runtime.stop_deadline = None;
                runtime.pending_start = None;
                runtime.start_after_connect = false;
                runtime.control_ready = false;
                runtime.control_serial = None;
                runtime.state = RunState::Stopped;
                runtime.clear_probe();
                (runtime.child.take(), runtime.control.take())
            }
            None => return,
        };

        if let Some(mut session) = session {
            let pid = session.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Wi-Fi: parando sessão (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut session, 6);
        }
        if let Some(mut probe) = probe {
            let pid = probe.id();
            let _ = process::send_sigterm(pid);
            self.push_log(
                format!("[gui] Wi-Fi: encerrando probe (pid {pid})"),
                LogKind::Info,
            );
            shutdown_child(&mut probe, 6);
        }
        self.push_log("[gui] Wi-Fi desconectado.", LogKind::Info);
    }

    /// Consulta as capacidades do app via Wi-Fi (`camifyd --probe --host`).
    fn connect_wifi(&mut self) {
        let Some(id) = self.selected_id else {
            self.push_log(
                "[gui] salve a fonte antes de consultar o app pelo Wi-Fi.",
                LogKind::Warn,
            );
            return;
        };
        if self.transport != Transport::Wifi || self.resetting {
            return;
        }
        if self
            .runtime(id)
            .map(|runtime| runtime.control.is_some() || runtime.child.is_some())
            .unwrap_or(false)
        {
            return;
        }
        let host = self.wifi_host.trim().to_string();
        if host.is_empty() {
            self.last_error = Some("informe o IP do aparelho (Wi-Fi)".to_string());
            self.push_log("[gui] IP do aparelho vazio; digite o IP mostrado no celular.", LogKind::Error);
            return;
        }
        if self.daemon_path.trim().is_empty() {
            self.last_error = Some("caminho do camifyd vazio".to_string());
            self.push_log("[gui] caminho do camifyd vazio; preencha em Executáveis.", LogKind::Error);
            return;
        }

        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let binary = self.daemon_path.trim().to_string();
        let cwd = self.desktop_dir.clone();

        let runtime = self.ensure_runtime(id);
        runtime.clear_probe();
        runtime.control_ready = false;
        runtime.control_serial = None;
        runtime.probed_host = host.clone();
        runtime.state = RunState::Starting;
        runtime.generation = runtime.generation.wrapping_add(1);
        let generation = runtime.generation;

        self.last_error = None;
        self.push_log(
            format!("[gui] consultando capacidades em {host}:{WIFI_PORT} (Wi-Fi)…"),
            LogKind::Info,
        );

        match process::spawn_wifi_probe(
            &binary,
            &host,
            WIFI_PORT,
            id,
            generation,
            &cwd,
            tx,
            ctx,
        ) {
            Ok(child) => {
                let pid = child.id();
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.control = Some(child);
                }
                self.push_log(
                    format!("[gui] probe Wi-Fi iniciado (pid {pid}); aguardando o handshake…"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.state = RunState::Stopped;
                    runtime.start_after_connect = false;
                }
                self.last_error = Some(format!("falha ao iniciar o probe Wi-Fi: {err}"));
                self.push_log(
                    format!("[gui] falha ao iniciar o probe Wi-Fi: {err}"),
                    LogKind::Error,
                );
            }
        }
    }

    /// Troca entre USB e Wi-Fi na fonte aberta.
    fn on_transport_changed(&mut self) {
        let Some(id) = self.selected_id else {
            return;
        };
        let locked = self.resetting
            || self
                .runtime(id)
                .map(|runtime| runtime.control.is_some() || runtime.child.is_some())
                .unwrap_or(false);
        if locked {
            return;
        }
        if let Some(runtime) = self.runtime_mut(id) {
            runtime.control_ready = false;
            runtime.control_serial = None;
            runtime.probed_host.clear();
            runtime.state = RunState::Stopped;
            runtime.clear_probe();
        }
        self.camera.clear();
        self.mode.clear();
        self.last_error = None;

        match self.transport {
            Transport::Usb => {
                self.push_log(
                    "[gui] transporte USB (AOA) selecionado. Consultando aparelhos…",
                    LogKind::Info,
                );
                self.refresh_devices();
            }
            Transport::Wifi => {
                if self.wifi_host.trim().is_empty() {
                    if let Some(entry) = self.store.known_wifi.first() {
                        self.wifi_host = entry.host.clone();
                    }
                }
                self.push_log(
                    "[gui] transporte Wi-Fi selecionado; confira o IP mostrado no app \
                     e clique em Conectar.",
                    LogKind::Info,
                );
            }
        }
    }

    /// O IP mudou: a consulta anterior da fonte aberta não vale mais.
    fn on_wifi_host_changed(&mut self) {
        let Some(id) = self.selected_id else {
            return;
        };
        let host = self.wifi_host.trim().to_string();
        if self
            .runtime(id)
            .map(|runtime| runtime.probed_host == host)
            .unwrap_or(false)
        {
            return;
        }
        if let Some(runtime) = self.runtime_mut(id) {
            runtime.control_ready = false;
            runtime.control_serial = None;
            runtime.probed_host.clear();
            runtime.clear_probe();
            if runtime.state == RunState::Ready {
                runtime.state = RunState::Stopped;
            }
        }
    }

    /// Linha do `camifyd --control` (AOA) ou do `--probe --host` (Wi-Fi):
    /// capacidades e estado do link de uma fonte.
    fn on_control_line(&mut self, source: u64, generation: u64, text: &str, stderr: bool) {
        let label = self
            .store
            .source(source)
            .map(Source::display_name)
            .unwrap_or_else(|| format!("fonte {source}"));
        let is_wifi = self
            .store
            .source(source)
            .map(|entry| entry.transport == Transport::Wifi)
            .unwrap_or(false);

        if is_wifi {
            if let Some(model) = parse_device_name_line(text) {
                let host = self
                    .store
                    .source(source)
                    .map(|entry| entry.host.clone())
                    .unwrap_or_default();
                if self.store.remember_wifi(&host, &model) {
                    self.persist_store();
                }
            }
        }

        let mut cameras_changed = false;
        let mut ready = false;
        {
            let Some(runtime) = self.runtimes.get_mut(&source) else {
                return;
            };
            if runtime.generation != generation {
                return;
            }
            if let Some(cameras) = parse_cameras_line(text) {
                cameras_changed = runtime.cameras != cameras;
                runtime.cameras = cameras;
            }
            if let Some((camera, modes)) = parse_camera_modes_line(text) {
                if let Some(entry) = runtime
                    .probe_modes
                    .iter_mut()
                    .find(|(entry, _)| entry == &camera)
                {
                    entry.1 = modes;
                } else {
                    runtime.probe_modes.push((camera, modes));
                }
            }
            if let Some(modes) = parse_modes_line(text) {
                runtime.modes = modes;
            }
            if let Some(camera) = parse_default_camera_line(text) {
                runtime.probe_default_camera = Some(camera);
            }
            if text.trim().contains("controle pronto") {
                ready = true;
                runtime.control_ready = true;
                if runtime.state == RunState::Starting {
                    runtime.state = RunState::Ready;
                }
            }
        }

        if cameras_changed {
            let names = self
                .runtime(source)
                .map(|runtime| {
                    runtime
                        .cameras
                        .iter()
                        .map(|camera| format!("{} (id {})", camera.label, camera.id))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            self.push_log(
                format!("[gui] {label}: câmeras do aparelho: {names}"),
                LogKind::Info,
            );
        }

        if ready {
            let camera = if self.selected_id == Some(source) {
                self.camera.trim().to_string()
            } else {
                self.store
                    .source(source)
                    .map(|entry| entry.camera.clone())
                    .unwrap_or_default()
            };
            let modes = self.modes_for_source(source, &camera);
            let (camera_count, mode_count, default_camera) = self
                .runtime(source)
                .map(|runtime| {
                    let mode_count = runtime
                        .probe_modes
                        .iter()
                        .map(|(_, modes)| modes.len())
                        .sum::<usize>();
                    (
                        runtime.cameras.len(),
                        mode_count,
                        runtime.probe_default_camera.clone().unwrap_or_default(),
                    )
                })
                .unwrap_or((0, 0, String::new()));
            if let Some(runtime) = self.runtime_mut(source) {
                if !modes.is_empty() {
                    runtime.modes = modes;
                }
            }
            self.push_log(
                format!(
                    "[gui] {label}: controle AOA pronto: {camera_count} câmera(s), \
                     {mode_count} modo(s); câmera padrão {default_camera}."
                ),
                LogKind::Info,
            );
            if !is_wifi {
                self.maybe_auto_start(source);
            }
        } else if text.trim().starts_with('[')
            || stderr
            || text.contains("falha")
            || text.contains("erro")
        {
            self.push_log(
                format!("[{label}] {text}"),
                classify_line(text, stderr),
            );
        }
    }

    fn start_daemon(&mut self) {
        if self.resetting {
            return;
        }
        if self.active_source().is_none() {
            self.push_log("[gui] abra ou crie uma fonte antes de iniciar.", LogKind::Warn);
            return;
        }
        // Iniciar também persiste as configurações atuais da fonte.
        if !self.save_current_source(false) {
            return;
        }
        let Some(id) = self.selected_id else {
            return;
        };
        self.start_source(id);
    }

    /// Inicia a sessão de uma fonte já conectada (controle AOA/probe Wi-Fi
    /// pronto), usando as configurações persistidas dessa fonte.
    fn start_source(&mut self, id: u64) {
        if self.resetting {
            return;
        }
        if self
            .runtime(id)
            .map(|runtime| runtime.child.is_some())
            .unwrap_or(false)
        {
            return;
        }
        let Some(config) = self.config_for_source(id) else {
            return;
        };
        let Some(source) = self.store.source(id).cloned() else {
            return;
        };
        if !self
            .runtime(id)
            .map(|runtime| runtime.control_ready)
            .unwrap_or(false)
        {
            self.push_log(
                match source.transport {
                    Transport::Usb => {
                        "[gui] clique em Conectar para abrir o controle AOA \
                         antes de iniciar."
                    }
                    Transport::Wifi => {
                        "[gui] Wi-Fi ainda não consultado; confira o IP e clique em Conectar."
                    }
                },
                LogKind::Warn,
            );
            return;
        }
        // Um novo Start do usuário rearma o reset automático do v4l2.
        self.auto_reset_used = false;

        // O caminho v4l2 é sempre automático: antes de abrir a sessão,
        // garante que o módulo tem um /dev/videoN com o rótulo de cada fonte.
        if !sources::module_ready(&self.store.sources) {
            self.push_log(
                format!(
                    "[gui] preparando {} ({} fonte(s)); um pkexec pode pedir autorização…",
                    source.display_name(),
                    self.store.sources.len()
                ),
                LogKind::Info,
            );
            self.begin_reset(Some((id, config)), false);
            return;
        }

        self.start_config_for(id, config);
    }

    /// Botão da listagem: abre a fonte, conecta se preciso e inicia a sessão
    /// assim que o controle/probe ficar pronto.
    fn connect_and_start(&mut self, id: u64) {
        if self.resetting {
            self.push_log(
                "[gui] aguarde o reset do v4l2 terminar para iniciar a fonte.",
                LogKind::Warn,
            );
            return;
        }
        let Some(source) = self.store.source(id).cloned() else {
            return;
        };
        self.selected_id = Some(id);
        self.draft = None;
        self.load_working_fields(&source);

        if self
            .runtime(id)
            .map(|runtime| runtime.child.is_some())
            .unwrap_or(false)
        {
            self.push_log(
                format!("[gui] {}: já está transmitindo.", source.display_name()),
                LogKind::Info,
            );
            return;
        }
        if self
            .runtime(id)
            .map(|runtime| runtime.control_ready)
            .unwrap_or(false)
        {
            self.push_log(
                format!("[gui] {}: iniciando transmissão…", source.display_name()),
                LogKind::Info,
            );
            self.start_source(id);
            return;
        }
        if self.daemon_path.trim().is_empty() {
            self.last_error = Some("caminho do camifyd vazio".to_string());
            self.push_log(
                "[gui] caminho do camifyd vazio; preencha em Executáveis.",
                LogKind::Error,
            );
            return;
        }
        match source.transport {
            Transport::Usb
                if self
                    .selected_serial
                    .as_ref()
                    .map(|value| value.trim().is_empty())
                    .unwrap_or(true) =>
            {
                self.push_log(
                    "[gui] selecione um aparelho USB antes de conectar.",
                    LogKind::Warn,
                );
                return;
            }
            Transport::Wifi if self.wifi_host.trim().is_empty() => {
                self.last_error = Some("informe o IP do aparelho (Wi-Fi)".to_string());
                self.push_log(
                    "[gui] IP do aparelho vazio; digite o IP mostrado no celular.",
                    LogKind::Error,
                );
                return;
            }
            _ => {}
        }

        let connecting = self
            .runtime(id)
            .map(|runtime| runtime.control.is_some())
            .unwrap_or(false);
        if let Some(runtime) = self.runtime_mut(id) {
            runtime.start_after_connect = true;
        }
        if connecting {
            self.push_log(
                format!(
                    "[gui] {}: já conectando; a transmissão começa quando o aparelho \
                     estiver pronto.",
                    source.display_name()
                ),
                LogKind::Info,
            );
            return;
        }

        self.push_log(
            format!(
                "[gui] {}: conectando para iniciar a transmissão…",
                source.display_name()
            ),
            LogKind::Info,
        );
        match source.transport {
            Transport::Usb => self.ensure_control(),
            Transport::Wifi => self.connect_wifi(),
        }
    }

    /// Inicia a sessão de uma fonte quando o controle/probe dela fica pronto,
    /// se o usuário usou "Conectar e iniciar" na listagem.
    fn maybe_auto_start(&mut self, id: u64) {
        if self.resetting {
            return;
        }
        let ready = self
            .runtime(id)
            .map(|runtime| runtime.control_ready)
            .unwrap_or(false);
        if !ready {
            return;
        }
        let pending = self
            .runtime_mut(id)
            .map(|runtime| std::mem::take(&mut runtime.start_after_connect))
            .unwrap_or(false);
        if pending {
            self.start_source(id);
        }
    }

    /// Inicia a sessão de uma fonte específica, sem depender da fonte aberta.
    fn start_config_for(&mut self, id: u64, config: DaemonConfig) {
        if self.resetting {
            return;
        }
        if self
            .runtime(id)
            .map(|runtime| runtime.child.is_some())
            .unwrap_or(false)
        {
            return;
        }
        if config.v4l2.is_empty() {
            self.last_error =
                Some("o caminho v4l2 automático da fonte ficou vazio".to_string());
            self.push_log("[gui] caminho v4l2 automático vazio", LogKind::Error);
            return;
        }
        if config.attach
            && !self
                .runtime(id)
                .map(|runtime| runtime.control_ready)
                .unwrap_or(false)
        {
            self.push_log(
                "[gui] sessão sem controle AOA pronto; aguarde o controle.",
                LogKind::Warn,
            );
            return;
        }

        let label = self
            .store
            .source(id)
            .map(Source::display_name)
            .unwrap_or_else(|| format!("fonte {id}"));
        let stored_camera = self
            .store
            .source(id)
            .map(|source| source.camera.clone())
            .unwrap_or_default();
        let modes = self.modes_for_source(id, &stored_camera);

        self.push_log(
            format!("[gui] {label}: iniciando: {}", config.command_line()),
            LogKind::Info,
        );

        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let cwd = self.desktop_dir.clone();
        let runtime = self.ensure_runtime(id);
        runtime.generation = runtime.generation.wrapping_add(1);
        let generation = runtime.generation;

        match process::spawn_daemon(&config, id, generation, &cwd, tx, ctx) {
            Ok(child) => {
                let pid = child.id();
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.child = Some(child);
                    runtime.last_config = Some(config);
                    runtime.state = RunState::Starting;
                    runtime.stop_deadline = None;
                    runtime.pending_start = None;
                    runtime.stats = Stats::default();
                    runtime.stats_at = None;
                    runtime.handshake.clear();
                    runtime.decode_idle = false;
                    if !modes.is_empty() {
                        runtime.modes = modes;
                    }
                }
                self.last_error = None;
                self.push_log(
                    format!("[gui] {label}: camifyd iniciado (pid {pid})"),
                    LogKind::Info,
                );
            }
            Err(err) => {
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.state = RunState::Stopped;
                }
                self.last_error = Some(format!("falha ao iniciar o camifyd: {err}"));
                self.push_log(
                    format!("[gui] {label}: falha ao iniciar `{}`: {err}", config.binary),
                    LogKind::Error,
                );
            }
        }
    }

    /// Para a sessão atual e inicia outra configuração quando ela sair.
    fn restart_with_config(&mut self, config: DaemonConfig) {
        let Some(id) = self.selected_id else {
            return;
        };
        let has_child = self
            .runtime(id)
            .map(|runtime| runtime.child.is_some())
            .unwrap_or(false);
        if !has_child {
            if !self.resetting {
                self.start_config_for(id, config);
            }
            return;
        }
        let can_stop = self
            .runtime(id)
            .map(|runtime| {
                runtime.stop_deadline.is_none() && runtime.state != RunState::Stopping
            })
            .unwrap_or(false);
        if can_stop {
            self.stop_daemon();
        }
        if let Some(runtime) = self.runtime_mut(id) {
            runtime.pending_start = Some(config);
        }
    }

    /// Para todas as sessões/viewers e recarrega o módulo v4l2loopback via
    /// pkexec, preservando as fontes que estavam rodando para reiniciá-las.
    fn begin_reset(&mut self, extra: Option<(u64, DaemonConfig)>, automatic: bool) {
        if self.resetting {
            return;
        }
        let any_child = self
            .runtimes
            .values()
            .any(|runtime| runtime.child.is_some());
        if automatic && (self.auto_reset_used || !any_child) {
            return;
        }

        let mut pending: Vec<(u64, DaemonConfig)> = Vec::new();
        let mut children: Vec<Child> = Vec::new();
        for (id, runtime) in self.runtimes.iter_mut() {
            runtime.stop_deadline = None;
            runtime.pending_start = None;
            runtime.state = RunState::Stopped;
            if let Some(child) = runtime.child.take() {
                if let Some(config) = runtime.last_config.clone() {
                    pending.push((*id, config));
                }
                children.push(child);
            }
        }
        self.stop_all_previews();

        if let Some((id, config)) = extra {
            if !pending.iter().any(|(pending_id, _)| *pending_id == id) {
                pending.push((id, config));
            }
        }

        if automatic {
            self.push_log(
                "[gui] VIDIOC_S_FMT falhou; reset automático do v4l2 (uma vez por Start).",
                LogKind::Warn,
            );
        } else if !pending.is_empty() {
            self.push_log(
                format!(
                    "[gui] reset do v4l2; {} sessão(ões) serão reiniciadas depois.",
                    pending.len()
                ),
                LogKind::Info,
            );
        } else {
            self.push_log("[gui] preparando as câmeras virtuais (v4l2)…", LogKind::Info);
        }

        // Qualquer reset consome a tentativa automática desta execução.
        self.auto_reset_used = true;
        self.pending_restarts = pending;
        self.resetting = true;
        self.last_error = None;

        let mut viewers: Vec<Child> = Vec::new();
        for runtime in self.runtimes.values_mut() {
            if let Some(viewer) = runtime.viewer.take() {
                viewers.push(viewer);
            }
        }

        for child in &children {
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
        for child in &viewers {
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
        if children.is_empty() && viewers.is_empty() {
            self.push_log(
                "[gui] reset v4l2 sem daemon/viewer ativos; liberando o dispositivo.",
                LogKind::Info,
            );
        }

        let devices = self
            .store
            .sources
            .iter()
            .map(|source| format!("{}={}", source.display_name(), source.v4l2_path()))
            .collect::<Vec<_>>()
            .join(", ");
        self.push_log(
            format!(
                "[gui] reset v4l2: {}; aguardando o pkexec…",
                if devices.is_empty() {
                    "Camify=/dev/video10 (sem fontes)".to_string()
                } else {
                    devices
                }
            ),
            LogKind::Info,
        );

        let script = sources::v4l2_module_script(&self.store.sources);
        process::reset_v4l2_async(script, children, viewers, self.tx.clone(), self.ctx.clone());
    }

    fn maybe_auto_reset(&mut self, source: u64, text: &str) {
        if self.resetting || self.auto_reset_used {
            return;
        }
        let running = self
            .runtime(source)
            .map(|runtime| {
                runtime.child.is_some()
                    && runtime.stop_deadline.is_none()
                    && runtime.state != RunState::Stopping
            })
            .unwrap_or(false);
        if running && is_s_fmt_error(text) {
            self.begin_reset(None, true);
        }
    }

    fn stop_daemon(&mut self) {
        let Some(id) = self.selected_id else {
            return;
        };
        if self.resetting {
            return;
        }
        let pid = {
            let Some(runtime) = self.runtime_mut(id) else {
                return;
            };
            if runtime.stop_deadline.is_some() {
                return;
            }
            // Um Stop explícito cancela qualquer reinício pendente.
            runtime.pending_start = None;
            runtime.start_after_connect = false;
            let Some(child) = runtime.child.as_ref() else {
                runtime.state = RunState::Stopped;
                return;
            };
            let pid = child.id();
            runtime.state = RunState::Stopping;
            runtime.stop_deadline = Some(Instant::now() + Duration::from_secs(5));
            pid
        };

        let sent = process::send_sigterm(pid);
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
        self.stop_preview(id);
    }

    fn open_viewer(&mut self) {
        if self.resetting {
            return;
        }
        let Some(id) = self.selected_id else {
            self.push_log(
                "[gui] salve a fonte antes de abrir o viewer.",
                LogKind::Warn,
            );
            return;
        };
        if self
            .runtime(id)
            .and_then(|runtime| runtime.viewer.as_ref())
            .is_some()
        {
            self.push_log(
                "[gui] o viewer desta fonte já está aberto; feche-o antes de abrir outro.",
                LogKind::Warn,
            );
            return;
        }
        let Some(source) = self.store.source(id).cloned() else {
            return;
        };
        let device = source.v4l2_path();
        self.push_log(
            format!(
                "[gui] {}: abrindo viewer em {device}: {}",
                source.display_name(),
                self.viewer_path.trim()
            ),
            LogKind::Info,
        );
        match process::spawn_viewer(
            &self.viewer_path,
            &device,
            &source.display_name(),
            &self.desktop_dir,
            self.tx.clone(),
            self.ctx.clone(),
        ) {
            Ok(child) => {
                let pid = child.id();
                self.ensure_runtime(id).viewer = Some(child);
                self.push_log(
                    format!(
                        "[gui] {}: viewer iniciado (pid {pid}, {device})",
                        source.display_name()
                    ),
                    LogKind::Info,
                );
            }
            Err(err) => {
                self.push_log(
                    format!("[gui] {}: {err}", source.display_name()),
                    LogKind::Error,
                );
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
                Event::DaemonLine {
                    source,
                    generation,
                    text,
                    stderr,
                } => {
                    let current = self
                        .runtime(source)
                        .map(|runtime| runtime.generation)
                        .unwrap_or(0);
                    if current != generation {
                        continue;
                    }
                    let label = self
                        .store
                        .source(source)
                        .map(Source::display_name)
                        .unwrap_or_else(|| format!("fonte {source}"));
                    let kind = classify_line(&text, stderr);
                    self.push_log(format!("[{label}] {text}"), kind);
                    self.on_daemon_line(source, &text);
                }
                Event::ViewerLine { text, stderr } => {
                    let kind = classify_line(&text, stderr);
                    self.push_log(format!("[viewer] {text}"), kind);
                }
                Event::PreviewFrame(frame) => {
                    if self.store.source(frame.source_id).is_none() {
                        continue;
                    }
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width, frame.height],
                        &frame.rgba,
                    );
                    if let Some(texture) = self.preview_textures.get_mut(&frame.source_id) {
                        texture.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        let texture = self.ctx.load_texture(
                            format!("preview-{}", frame.source_id),
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.preview_textures.insert(frame.source_id, texture);
                    }
                }
                Event::Devices(result) => {
                    self.refreshing_devices = false;
                    match result {
                        Ok(devices) => {
                            let count = devices.len();
                            let changed = self.devices != devices;
                            // Lista vazia = aparelho momentaneamente em AOA;
                            // preserva o serial selecionado. Uma fonte salva
                            // mantém o serial lembrado mesmo desconectado.
                            if self.selected_serial.is_none() && !devices.is_empty() {
                                self.selected_serial = devices
                                    .iter()
                                    .find(|device| device.ready())
                                    .map(|device| device.serial.clone());
                            }
                            self.devices = devices;
                            let mut learned = false;
                            for device in &self.devices {
                                if self.store.remember_usb(&device.serial, &device.model) {
                                    learned = true;
                                }
                            }
                            if learned {
                                self.persist_store();
                            }
                            self.devices_error = None;
                            if changed {
                                if count == 0 {
                                    // Durante o AOA o aparelho sai do USB
                                    // normal; não trate como erro.
                                    let any_active = self.runtimes.values().any(|runtime| {
                                        runtime.child.is_some() || runtime.control.is_some()
                                    });
                                    if !any_active {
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
                Event::ControlLine {
                    source,
                    generation,
                    text,
                    stderr,
                } => {
                    let current = self
                        .runtime(source)
                        .map(|runtime| runtime.generation)
                        .unwrap_or(0);
                    if current != generation {
                        continue;
                    }
                    self.on_control_line(source, generation, &text, stderr);
                }
                Event::ResetLine { text, stderr } => {
                    let kind = classify_line(&text, stderr);
                    self.push_log(text, kind);
                }
                Event::ResetFinished { success, exit_code } => {
                    self.resetting = false;
                    if success {
                        self.push_log("[gui] reset do v4l2 concluído.", LogKind::Info);
                        let pending = std::mem::take(&mut self.pending_restarts);
                        for (id, config) in pending {
                            let label = self
                                .store
                                .source(id)
                                .map(Source::display_name)
                                .unwrap_or_else(|| format!("fonte {id}"));
                            self.push_log(
                                format!("[gui] reiniciando {label} com a configuração anterior…"),
                                LogKind::Info,
                            );
                            self.start_config_for(id, config);
                        }
                        let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
                        for id in ids {
                            self.maybe_auto_start(id);
                        }
                    } else {
                        self.pending_restarts.clear();
                        for runtime in self.runtimes.values_mut() {
                            runtime.state = RunState::Stopped;
                        }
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
                                "[gui] reset do v4l2 falhou ({detail}); as sessões NÃO serão reiniciadas automaticamente."
                            ),
                            LogKind::Error,
                        );
                    }
                }
            }
        }
    }

    fn on_daemon_line(&mut self, source: u64, text: &str) {
        let trimmed = text.trim();
        let label = self
            .store
            .source(source)
            .map(Source::display_name)
            .unwrap_or_else(|| format!("fonte {source}"));
        if trimmed.starts_with("[idle]")
            && (trimmed.contains("sem consumidor")
                || trimmed.contains("nenhum consumidor")
                || trimmed.contains("consumidor detectado"))
        {
            let pausado =
                trimmed.contains("sem consumidor") || trimmed.contains("nenhum consumidor");
            if let Some(runtime) = self.runtimes.get_mut(&source) {
                runtime.decode_idle = pausado;
            }
        }
        let mut cameras_changed = false;

        {
            let Some(runtime) = self.runtimes.get_mut(&source) else {
                return;
            };
            if let Some(stats) = parse_stats(text) {
                runtime.stats = stats;
                runtime.stats_at = Some(Instant::now());
                if matches!(runtime.state, RunState::Starting | RunState::Reconnecting) {
                    runtime.state = RunState::Connected;
                }
            }

            if let Some(cameras) = parse_cameras_line(text) {
                cameras_changed = runtime.cameras != cameras;
                runtime.cameras = cameras;
            }
            if let Some(modes) = parse_modes_line(text) {
                runtime.modes = modes;
            }
            update_handshake(text, &mut runtime.handshake);

            // Só a sessão viva muda o estado; linhas atrasadas de uma sessão
            // já encerrada não podem reverter a GUI para "reconectando".
            let live = runtime.child.is_some();
            if trimmed.starts_with("[reconexão]")
                && live
                && runtime.state != RunState::Stopping
            {
                runtime.state = RunState::Reconnecting;
            } else if trimmed.contains("sessão iniciada")
                && live
                && runtime.state != RunState::Stopping
            {
                runtime.state = RunState::Connected;
            } else if trimmed.starts_with("[sessão]")
                && trimmed.contains("encerrada")
                && live
                && runtime.state != RunState::Stopping
            {
                // O daemon segue vivo e vai imprimir [reconexão] em seguida.
                runtime.state = RunState::Reconnecting;
            }
        }

        if cameras_changed {
            let names = self
                .runtime(source)
                .map(|runtime| {
                    runtime
                        .cameras
                        .iter()
                        .map(|camera| format!("{} (id {})", camera.label, camera.id))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            self.push_log(
                format!("[gui] {label}: câmeras do aparelho: {names}"),
                LogKind::Info,
            );
        }

        self.maybe_auto_reset(source, trimmed);
    }

    fn poll_processes(&mut self) {
        let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
        for id in ids {
            self.poll_runtime(id);
        }

        // Reinícios pendentes (troca de aparelho/modo) só começam depois que
        // o processo anterior de cada fonte saiu de fato.
        if !self.resetting {
            let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
            for id in ids {
                let config = self
                    .runtimes
                    .get_mut(&id)
                    .and_then(|runtime| {
                        if runtime.child.is_none() {
                            runtime.pending_start.take()
                        } else {
                            None
                        }
                    });
                if let Some(config) = config {
                    self.start_config_for(id, config);
                }
            }
        }
    }

    fn poll_runtime(&mut self, id: u64) {
        let label = self
            .store
            .source(id)
            .map(Source::display_name)
            .unwrap_or_else(|| format!("fonte {id}"));
        let transport = self
            .store
            .source(id)
            .map(|source| source.transport)
            .unwrap_or(Transport::Usb);

        let mut child_done: Option<(u32, Option<i32>, bool)> = None;
        let mut force = false;
        let mut control_done: Option<(u32, Option<i32>, bool)> = None;
        let mut preview_done = false;
        let mut viewer_done: Option<std::process::ExitStatus> = None;
        let stopping;
        {
            let Some(runtime) = self.runtimes.get_mut(&id) else {
                return;
            };
            stopping = runtime.state == RunState::Stopping;
            if let Some(child) = runtime.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        child_done = Some((child.id(), status.code(), status.success()));
                    }
                    Ok(None) => {
                        if let Some(deadline) = runtime.stop_deadline {
                            if Instant::now() >= deadline {
                                force = true;
                            }
                        }
                    }
                    Err(_) => {}
                }
            }
            if let Some(control) = runtime.control.as_mut() {
                if let Ok(Some(status)) = control.try_wait() {
                    control_done = Some((control.id(), status.code(), status.success()));
                }
            }
            if let Some(preview) = runtime.preview.as_mut() {
                if let Ok(Some(_)) = preview.try_wait() {
                    preview_done = true;
                }
            }
            if let Some(viewer) = runtime.viewer.as_mut() {
                if let Ok(Some(status)) = viewer.try_wait() {
                    viewer_done = Some(status);
                }
            }
        }

        if force {
            if let Some(runtime) = self.runtime_mut(id) {
                if let Some(mut child) = runtime.child.take() {
                    let pid = child.id();
                    let _ = child.kill();
                    let _ = child.wait();
                    runtime.stop_deadline = None;
                    runtime.state = runtime.idle_state(transport);
                    self.push_log(
                        format!(
                            "[gui] {label}: camifyd (pid {pid}) não respondeu ao SIGTERM; SIGKILL após 5 s"
                        ),
                        LogKind::Warn,
                    );
                } else {
                    runtime.stop_deadline = None;
                    runtime.state = runtime.idle_state(transport);
                }
            }
        } else if let Some((pid, code, success)) = child_done {
            let control_alive;
            if let Some(runtime) = self.runtime_mut(id) {
                runtime.child.take();
                runtime.stop_deadline = None;
                runtime.state = runtime.idle_state(transport);
                runtime.decode_idle = false;
                control_alive = runtime.control.is_some();
            } else {
                return;
            }
            let code = code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "sinal".to_string());
            let kind = if stopping || success {
                LogKind::Info
            } else {
                LogKind::Error
            };
            self.push_log(
                format!("[gui] {label}: camifyd (pid {pid}) encerrado (código {code})"),
                kind,
            );
            if !success && !stopping && self.selected_id == Some(id) {
                self.last_error = Some(format!(
                    "o camifyd encerrou (código {code}); veja o log"
                ));
            }
            if !control_alive && transport == Transport::Usb {
                self.refresh_devices();
            }
        }

        if let Some((pid, code, success)) = control_done {
            let session;
            if let Some(runtime) = self.runtime_mut(id) {
                runtime.control.take();
                runtime.control_ready = false;
                runtime.control_serial = None;
                runtime.stop_deadline = None;
                runtime.state = RunState::Stopped;
                runtime.decode_idle = false;
                session = runtime.child.take();
            } else {
                return;
            }
            if let Some(mut session) = session {
                let _ = process::send_sigterm(session.id());
                shutdown_child(&mut session, 3);
            }
            let code = code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "sinal".to_string());

            if transport == Transport::Wifi {
                // O probe Wi-Fi é um processo único: o sucesso é o próprio
                // exit code 0 depois de imprimir o handshake de capacidades.
                if success {
                    let (camera_count, mode_count, default_camera, modes) = {
                        let Some(runtime) = self.runtime(id) else {
                            return;
                        };
                        let camera = self
                            .store
                            .source(id)
                            .map(|source| source.camera.clone())
                            .unwrap_or_default();
                        let modes = self.modes_for_source(id, &camera);
                        (
                            runtime.cameras.len(),
                            runtime
                                .probe_modes
                                .iter()
                                .map(|(_, modes)| modes.len())
                                .sum::<usize>(),
                            runtime.probe_default_camera.clone().unwrap_or_default(),
                            modes,
                        )
                    };
                    if let Some(runtime) = self.runtime_mut(id) {
                        runtime.control_ready = true;
                        runtime.state = RunState::Ready;
                        if !modes.is_empty() {
                            runtime.modes = modes;
                        }
                    }
                    if self.selected_id == Some(id) {
                        self.last_error = None;
                    }
                    self.push_log(
                        format!(
                            "[gui] {label}: Wi-Fi pronto: {camera_count} câmera(s), \
                             {mode_count} modo(s); câmera padrão {default_camera}."
                        ),
                        LogKind::Info,
                    );
                } else {
                    if let Some(runtime) = self.runtime_mut(id) {
                        runtime.state = RunState::Stopped;
                        runtime.start_after_connect = false;
                    }
                    if self.selected_id == Some(id) {
                        self.last_error = Some(format!(
                            "probe Wi-Fi falhou (código {code}); veja o log"
                        ));
                    }
                    self.push_log(
                        format!(
                            "[gui] {label}: probe Wi-Fi (pid {pid}) falhou (código {code}). \
                             Confira o IP e se o app está aberto na mesma rede."
                        ),
                        LogKind::Error,
                    );
                }
            } else {
                if let Some(runtime) = self.runtime_mut(id) {
                    runtime.start_after_connect = false;
                }
                self.push_log(
                    format!(
                        "[gui] {label}: controle AOA (pid {pid}) encerrado (código {code})"
                    ),
                    if success { LogKind::Info } else { LogKind::Error },
                );
                self.refresh_devices();
            }
            self.maybe_auto_start(id);
        }

        if preview_done {
            if let Some(runtime) = self.runtime_mut(id) {
                runtime.preview = None;
                runtime.preview_retry_at = Some(Instant::now() + Duration::from_secs(2));
            }
        }

        if let Some(status) = viewer_done {
            if let Some(runtime) = self.runtime_mut(id) {
                runtime.viewer = None;
            }
            let kind = if status.success() {
                LogKind::Info
            } else {
                LogKind::Warn
            };
            self.push_log(format!("[gui] {label}: viewer encerrado ({status})"), kind);
        }
    }

    /// Encerramento ordenado de uma fonte: SIGTERM, espera até 5 s, SIGKILL.
    fn shutdown_runtime_blocking(&mut self, id: u64) {
        let (child, control, viewer) = match self.runtimes.get_mut(&id) {
            Some(runtime) => (
                runtime.child.take(),
                runtime.control.take(),
                runtime.viewer.take(),
            ),
            None => return,
        };
        if let Some(mut child) = child {
            let pid = child.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut child, 5);
        }
        if let Some(mut control) = control {
            let pid = control.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut control, 10);
        }
        if let Some(mut viewer) = viewer {
            let pid = viewer.id();
            let _ = process::send_sigterm(pid);
            shutdown_child(&mut viewer, 3);
        }
    }

    /// Encerra todas as sessões/controles AOA e previews.
    fn shutdown_all(&mut self) {
        self.stop_all_previews();
        let ids = self.runtimes.keys().copied().collect::<Vec<_>>();
        for id in ids {
            self.shutdown_runtime_blocking(id);
        }
        self.runtimes.clear();
        if !self.store.sources.is_empty() {
            if let Err(err) = sources::save(&self.store_path, &self.store) {
                self.push_log(
                    format!("[gui] não foi possível salvar as fontes ao sair: {err}"),
                    LogKind::Warn,
                );
            }
        }
    }

    /// Resumo do estado para a janela principal (várias fontes).
    fn overall_status(&self) -> (String, Color32) {
        if self.resetting {
            return ("Recriando fontes…".to_string(), ORANGE);
        }
        let running = self
            .runtimes
            .values()
            .filter(|runtime| runtime.child.is_some())
            .count();
        if running > 0 {
            return (format!("{running} em transmissão"), GREEN);
        }
        let busy = self
            .runtimes
            .values()
            .filter(|runtime| {
                matches!(
                    runtime.state,
                    RunState::Starting | RunState::Reconnecting | RunState::Stopping
                )
            })
            .count();
        if busy > 0 {
            return ("conectando…".to_string(), YELLOW);
        }
        let connected = self
            .runtimes
            .values()
            .filter(|runtime| runtime.control.is_some() || runtime.control_ready)
            .count();
        if connected > 0 {
            return (format!("{connected} conectada(s)"), GREEN);
        }
        ("Parado".to_string(), MUTED)
    }

    fn header_ui(&mut self, ui: &mut egui::Ui, editor: bool) {
        ui.horizontal(|ui| {
            if editor {
                let title = if self.draft.is_some() {
                    "Nova fonte".to_string()
                } else {
                    self.active_name()
                };
                ui.label(
                    RichText::new(title)
                        .size(22.0)
                        .strong()
                        .color(Color32::from_rgb(235, 238, 242)),
                );
                ui.label(
                    RichText::new(format!(
                        "{} • {}",
                        self.active_v4l2_path(),
                        self.transport.label()
                    ))
                    .size(11.5)
                    .color(MUTED),
                );
            } else {
                ui.label(
                    RichText::new("Camify Desktop")
                        .size(25.0)
                        .strong()
                        .color(Color32::from_rgb(235, 238, 242)),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new("câmeras virtuais por aparelho — USB (AOA) ou Wi-Fi")
                        .size(12.0)
                        .color(MUTED),
                );
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, color) = if editor {
                    let state = if self.resetting {
                        RunState::Resetting
                    } else {
                        self.selected_state()
                    };
                    (state.label().to_string(), state.color())
                } else {
                    self.overall_status()
                };
                egui::Frame::none()
                    .fill(Color32::from_rgb(32, 36, 44))
                    .stroke(egui::Stroke::new(1.0_f32, color.linear_multiply(0.55)))
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::symmetric(11.0, 4.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(format!("• {label}")).color(color).strong());
                    });

                if editor {
                    if let Some(pid) = self
                        .selected_runtime()
                        .and_then(|runtime| runtime.child.as_ref())
                        .map(|child| child.id())
                    {
                        ui.label(
                            RichText::new(format!("pid {pid}"))
                                .monospace()
                                .size(12.0)
                                .color(MUTED),
                        );
                    }
                }

                if editor
                    && ui
                        .button(RichText::new("Fechar").size(13.0))
                        .on_hover_text(
                            "Fecha esta janela; o stream continua na lista se estiver ativo.",
                        )
                        .clicked()
                {
                    self.back_to_sources();
                }
            });
        });
    }

    fn config_ui(&mut self, ui: &mut egui::Ui) {
        let is_draft = self.draft.is_some();
        if is_draft {
            egui::Frame::none()
                .fill(Color32::from_rgb(30, 38, 32))
                .stroke(egui::Stroke::new(1.0_f32, GREEN.linear_multiply(0.5)))
                .rounding(egui::Rounding::same(8.0))
                .inner_margin(egui::Margin::same(9.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Nova fonte")
                            .strong()
                            .color(GREEN),
                    );
                    ui.label(
                        RichText::new(
                            "Escolha o nome e a conexão; ao salvar, a câmera virtual \
                             \"Camify (nome)\" é criada automaticamente.",
                        )
                        .size(11.0)
                        .color(MUTED),
                    );
                });
            ui.add_space(4.0);
        }

        ui.label(RichText::new("Fonte").size(17.0).strong());
        ui.add_space(2.0);
        ui.label(RichText::new("Nome").size(12.0).color(MUTED));
        let name_edit = ui.add(
            egui::TextEdit::singleline(&mut self.source_name)
                .desired_width(f32::INFINITY)
                .hint_text("ex.: Sala"),
        );
        if name_edit.changed() {
            self.save_status = None;
        }
        let preview_name = self.source_name.trim();
        let preview_label = if preview_name.is_empty() {
            "Camify".to_string()
        } else {
            preview_name.to_string()
        };
        let video_nr = self
            .active_source()
            .map(|source| source.video_nr)
            .unwrap_or(sources::FIRST_VIDEO_NR);
        ui.label(
            RichText::new(format!(
                "câmera virtual: {preview_label} — /dev/video{video_nr} (automático)"
            ))
            .size(10.5)
            .color(ACCENT),
        );

        let mut save_now = false;
        let mut delete_now = false;
        let mut cancel_delete = false;
        ui.horizontal(|ui| {
            let button = egui::Button::new(RichText::new("Salvar fonte").strong())
                .fill(Color32::from_rgb(38, 92, 62))
                .min_size(egui::vec2(112.0, 28.0));
            if ui
                .add(button)
                .on_hover_text(
                    "Lembra o nome, a conexão e a câmera/modo/decodificador atuais.",
                )
                .clicked()
            {
                save_now = true;
            }
            if is_draft {
                if ui
                    .button("Voltar")
                    .on_hover_text("Descarta esta nova fonte.")
                    .clicked()
                {
                    cancel_delete = true;
                }
            } else if self.delete_confirm == self.selected_id {
                let button = egui::Button::new(RichText::new("Confirmar remoção").strong())
                    .fill(Color32::from_rgb(104, 43, 43))
                    .min_size(egui::vec2(150.0, 28.0));
                if ui.add(button).clicked() {
                    delete_now = true;
                }
                if ui.button("Cancelar").clicked() {
                    cancel_delete = true;
                }
            } else {
                let button = egui::Button::new("Remover")
                    .fill(Color32::from_rgb(72, 40, 40))
                    .min_size(egui::vec2(80.0, 28.0));
                if ui
                    .add(button)
                    .on_hover_text("Remove a fonte e encerra a sessão, se estiver ativa.")
                    .clicked()
                {
                    self.delete_confirm = self.selected_id;
                }
            }
            if let Some((message, at)) = self.save_status.as_ref() {
                if at.elapsed() < Duration::from_secs(6) {
                    ui.label(RichText::new(message).size(11.0).color(GREEN));
                }
            }
        });
        if save_now {
            self.save_current_source(true);
        }
        if delete_now {
            if let Some(id) = self.selected_id {
                self.delete_source(id);
                return;
            }
        }
        if cancel_delete {
            if is_draft {
                self.back_to_sources();
                return;
            }
            self.delete_confirm = None;
        }

        ui.add_space(6.0);
        ui.label(RichText::new("Conexão").size(17.0).strong());
        ui.add_space(2.0);
        let (has_control, has_child, control_ready, probed_host, camera_count, probe_mode_count) =
            self.selected_runtime()
                .map(|runtime| {
                    (
                        runtime.control.is_some(),
                        runtime.child.is_some(),
                        runtime.control_ready,
                        runtime.probed_host.clone(),
                        runtime.cameras.len(),
                        runtime
                            .probe_modes
                            .iter()
                            .map(|(_, modes)| modes.len())
                            .sum::<usize>(),
                    )
                })
                .unwrap_or((false, false, false, String::new(), 0, 0));
        let connection_locked = has_control || has_child || self.resetting;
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
                RichText::new("conexão bloqueada durante a sessão; use Desconectar para editar")
                    .size(10.5)
                    .color(MUTED),
            );
        } else if is_draft {
            ui.label(
                RichText::new("salve a fonte antes de conectar e carregar câmeras/modos")
                    .size(10.5)
                    .color(MUTED),
            );
        }

        let mut refresh = false;
        let mut connect_now = false;
        let mut disconnect_now = false;
        let mut host_changed = false;
        let control_connecting = has_control && !control_ready;

        match self.transport {
            Transport::Usb => {
                ui.add_space(4.0);
                ui.label(RichText::new("Dispositivo USB").size(12.0).color(MUTED));
                let mut choices = vec![(
                    None,
                    "Automático (primeiro dispositivo)".to_string(),
                )];
                for device in &self.devices {
                    choices.push((Some(device.serial.clone()), device.label()));
                }
                for known in &self.store.known_usb {
                    if self
                        .devices
                        .iter()
                        .any(|device| device.serial == known.serial)
                    {
                        continue;
                    }
                    let label = if known.model.trim().is_empty() {
                        format!("{} — desconectado", known.serial)
                    } else {
                        format!("{} — {} (desconectado)", known.model, known.serial)
                    };
                    choices.push((Some(known.serial.clone()), label));
                }
                let selected_text = match self.selected_serial.as_ref() {
                    Some(serial) => choices
                        .iter()
                        .find(|(value, _)| value.as_ref() == Some(serial))
                        .map(|(_, label)| label.clone())
                        .unwrap_or_else(|| serial.clone()),
                    None => "Automático (primeiro dispositivo)".to_string(),
                };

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
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!connection_locked, egui::Button::new("Atualizar"))
                        .clicked()
                    {
                        refresh = true;
                    }
                    if has_control {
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
                        let button = ui.add_enabled(
                            !connection_locked && !is_draft,
                            egui::Button::new("Conectar"),
                        );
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

                if !self.store.known_wifi.is_empty() {
                    let known = self.store.known_wifi.clone();
                    ui.add_enabled_ui(!connection_locked, |ui| {
                        egui::ComboBox::from_id_salt("wifi_known_combo")
                            .width(ui.available_width())
                            .selected_text(if self.wifi_host.trim().is_empty() {
                                "Aparelhos já conectados…".to_string()
                            } else {
                                self.wifi_host.trim().to_string()
                            })
                            .show_ui(ui, |ui| {
                                for entry in &known {
                                    let label = if entry.model.trim().is_empty() {
                                        entry.host.clone()
                                    } else {
                                        format!("{} — {}", entry.model, entry.host)
                                    };
                                    if ui
                                        .selectable_label(
                                            self.wifi_host.trim() == entry.host,
                                            label,
                                        )
                                        .clicked()
                                    {
                                        if self.wifi_host.trim() != entry.host {
                                            self.wifi_host = entry.host.clone();
                                            host_changed = true;
                                        }
                                        ui.close_menu();
                                    }
                                }
                            });
                    });
                }

                ui.horizontal(|ui| {
                    let label = if control_ready {
                        "Reconectar"
                    } else {
                        "Conectar"
                    };
                    let button =
                        ui.add_enabled(!connection_locked && !is_draft, egui::Button::new(label));
                    let button = button.on_hover_text(
                        "Consulta câmeras e modos no app pela rede Wi-Fi.",
                    );
                    if button.clicked() {
                        connect_now = true;
                    }
                    if has_control || has_child {
                        if ui
                            .add_enabled(!self.resetting, egui::Button::new("Desconectar"))
                            .clicked()
                        {
                            disconnect_now = true;
                        }
                    }
                    if has_control {
                        ui.spinner();
                        ui.label(
                            RichText::new("consultando Wi-Fi…").size(11.0).color(MUTED),
                        );
                    }
                });
                if control_ready {
                    ui.label(
                        RichText::new(format!(
                            "pronto: {camera_count} câmera(s), {probe_mode_count} modo(s) em {probed_host}"
                        ))
                        .size(10.5)
                        .color(GREEN),
                    );
                } else if !has_control && !connection_locked {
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
        ui.label(RichText::new("Câmera").size(12.0).color(MUTED));
        let cameras = self
            .selected_runtime()
            .map(|runtime| runtime.cameras.clone())
            .unwrap_or_default();
        let selected_camera = if self.camera.trim().is_empty() {
            "Automático (frontal/padrão)".to_string()
        } else {
            cameras
                .iter()
                .find(|camera| camera.id == self.camera)
                .map(|camera| camera.label.clone())
                .unwrap_or_else(|| self.camera.clone())
        };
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
            && !has_control
            && !(self.transport == Transport::Wifi && control_ready)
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
                cameras
                    .iter()
                    .find(|camera| camera.id == self.camera)
                    .map(|camera| camera.label.clone())
                    .unwrap_or_else(|| self.camera.clone())
            };
            // Os modos são específicos da câmera ativa; o probe já os tem
            // todos, então a dropdown é atualizada sem reiniciar nada.
            self.mode.clear();
            let modes = self.modes_for_selection();
            let running = self
                .selected_runtime()
                .map(|runtime| {
                    runtime.child.is_some()
                        && runtime.stop_deadline.is_none()
                        && runtime.state != RunState::Stopping
                })
                .unwrap_or(false);
            if let Some(runtime) = self.selected_runtime_mut() {
                runtime.modes = modes.clone();
                runtime.handshake.clear();
                runtime.stats = Stats::default();
                runtime.stats_at = None;
            }
            if running && !self.resetting {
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
                        modes.len()
                    ),
                    LogKind::Info,
                );
            }
        }

        ui.label(RichText::new("Modo").size(12.0).color(MUTED));
        let modes = self
            .selected_runtime()
            .map(|runtime| runtime.modes.clone())
            .unwrap_or_default();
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

        let running = self
            .selected_runtime()
            .map(|runtime| {
                runtime.child.is_some()
                    && runtime.stop_deadline.is_none()
                    && runtime.state != RunState::Stopping
            })
            .unwrap_or(false);

        if mode_changed {
            let label = if self.mode.trim().is_empty() {
                "Automático".to_string()
            } else {
                self.mode.clone()
            };
            if running && !self.resetting {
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
            if running && !self.resetting {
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
        let stop_pending = self
            .selected_runtime()
            .map(|runtime| runtime.stop_deadline.is_some())
            .unwrap_or(false);
        let can_start = !has_child && control_ready && !self.resetting;
        let can_stop = has_child && !stop_pending && !self.resetting;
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
            let button = egui::Button::new(RichText::new("Recriar fontes").strong())
                .fill(Color32::from_rgb(88, 68, 30))
                .min_size(egui::vec2(118.0, 34.0));
            let response = ui.add_enabled(can_reset, button);
            let response = response.on_hover_text(
                "Recarrega o módulo v4l2loopback via pkexec com um /dev/videoN\n\
                 para cada fonte salva (rótulo \"Camify (nome)\").\n\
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
                    RichText::new("Recriando as câmeras v4l2… pkexec pode pedir autorização")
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
            self.begin_reset(None, false);
        }

        // Camera/modo/decodificador fazem parte das configurações da fonte:
        // persiste sem exigir um novo clique em Salvar.
        if camera_changed || mode_changed || decoder_changed {
            self.sync_stream_fields();
            if self.draft.is_none() {
                self.persist_store();
            }
        }
    }

    fn sources_ui(&mut self, ui: &mut egui::Ui) {
        let mut add = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Fontes de vídeo").size(21.0).strong());
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "{} salva(s) • aparelho lembrado: {} USB, {} Wi-Fi",
                    self.store.sources.len(),
                    self.store.known_usb.len(),
                    self.store.known_wifi.len()
                ))
                .size(11.0)
                .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let button = egui::Button::new(RichText::new("+ Adicionar aparelho").strong())
                    .fill(Color32::from_rgb(38, 92, 62))
                    .min_size(egui::vec2(170.0, 32.0));
                if ui
                    .add(button)
                    .on_hover_text(
                        "Lembra um aparelho já conectado e cria a câmera virtual \
                         \"Camify (nome)\" com as configurações atuais.",
                    )
                    .clicked()
                {
                    add = true;
                }
                let label = if self.preview_enabled {
                    "Ocultar previews"
                } else {
                    "Mostrar previews"
                };
                if ui
                    .add(egui::Button::new(label).min_size(egui::vec2(142.0, 32.0)))
                    .on_hover_text(
                        "Mostra um thumbnail ao vivo da fonte que está transmitindo \
                         (e a última imagem das demais).",
                    )
                    .clicked()
                {
                    self.toggle_preview();
                }
            });
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new(
                "Cada fonte tem “Conectar e iniciar”: abre a fonte, conecta ao aparelho \
                 e começa a transmitir assim que ele fica pronto. “Abrir” mostra a \
                 configuração/status em uma nova janela. Para OBS/Chrome/Zoom cada fonte \
                 aparece como \"Camify (nome)\"; o /dev/videoN é automático.",
            )
            .size(11.0)
            .color(MUTED),
        );
        ui.add_space(10.0);
        if add {
            self.new_source();
            return;
        }

        if self.store.sources.is_empty() {
            egui::Frame::none()
                .fill(CARD_BG)
                .stroke(egui::Stroke::new(1.0_f32, BORDER))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(egui::Margin::same(18.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Nenhuma fonte ainda")
                            .size(16.0)
                            .strong()
                            .color(Color32::from_rgb(220, 226, 234)),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(
                            "Conecte um aparelho por USB (AOA) ou informe o IP no Wi-Fi \
                             e clique em Adicionar aparelho. Ele fica lembrado para as \
                             próximas execuções.",
                        )
                        .size(12.0)
                        .color(MUTED),
                    );
                });
            return;
        }

        let mut open = None;
        let mut connect_start = None;
        let mut remove = None;
        let mut confirm = None;
        let mut cancel = false;
        for source in self.store.sources.clone() {
            let active = self.source_active(source.id);
            let streaming = self
                .runtime(source.id)
                .map(|runtime| runtime.child.is_some())
                .unwrap_or(false);
            let decode_idle = self
                .runtime(source.id)
                .map(|runtime| runtime.decode_idle)
                .unwrap_or(false);
            egui::Frame::none()
                .fill(CARD_BG)
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    if active { GREEN.linear_multiply(0.7) } else { BORDER },
                ))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(egui::Margin::symmetric(14.0, 11.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if self.preview_enabled {
                            let texture = self.preview_textures.get(&source.id);
                            preview_widget(ui, texture, streaming);
                            ui.add_space(4.0);
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(source.display_name())
                                        .size(16.5)
                                        .strong()
                                        .color(Color32::from_rgb(232, 236, 242)),
                                );
                                if active {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(30, 48, 37))
                                        .stroke(egui::Stroke::new(
                                            1.0_f32,
                                            GREEN.linear_multiply(0.5),
                                        ))
                                        .rounding(egui::Rounding::same(9.0))
                                        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("• ativa")
                                                    .size(10.5)
                                                    .color(GREEN)
                                                    .strong(),
                                            );
                                        });
                                }
                                if streaming && decode_idle {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(52, 44, 28))
                                        .stroke(egui::Stroke::new(
                                            1.0_f32,
                                            ORANGE.linear_multiply(0.5),
                                        ))
                                        .rounding(egui::Rounding::same(9.0))
                                        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("• aguardando câmera")
                                                    .size(10.5)
                                                    .color(ORANGE)
                                                    .strong(),
                                            );
                                        });
                                }
                                if let Some((message, at)) = self.save_status.as_ref() {
                                    if at.elapsed() < Duration::from_secs(6)
                                        && message.contains(&source.name)
                                    {
                                        ui.label(
                                            RichText::new(message).size(10.5).color(GREEN),
                                        );
                                    }
                                }
                            });
                            ui.label(
                                RichText::new(format!(
                                    "{} • {}  —  {}",
                                    source.connection(),
                                    source.v4l2_path(),
                                    if source.mode.trim().is_empty() {
                                        "modo automático"
                                    } else {
                                        source.mode.as_str()
                                    }
                                ))
                                .size(11.0)
                                .color(MUTED),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let connect_label = if streaming {
                                "Transmitindo"
                            } else {
                                "Conectar e iniciar"
                            };
                            let connect = ui
                                .add_enabled(
                                    !self.resetting && !streaming,
                                    egui::Button::new(RichText::new(connect_label).strong())
                                        .fill(Color32::from_rgb(38, 92, 62))
                                        .min_size(egui::vec2(146.0, 30.0)),
                                )
                                .on_hover_text(
                                    "Abre a fonte, conecta ao aparelho (USB/AOA ou Wi-Fi) \
                                     e inicia a transmissão assim que ele estiver pronto.",
                                );
                            if connect.clicked() {
                                connect_start = Some(source.id);
                            }
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Abrir").strong())
                                        .fill(Color32::from_rgb(45, 62, 88))
                                        .min_size(egui::vec2(74.0, 30.0)),
                                )
                                .clicked()
                            {
                                open = Some(source.id);
                            }
                            if self.delete_confirm == Some(source.id) {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Confirmar remoção").strong(),
                                        )
                                        .fill(Color32::from_rgb(104, 43, 43))
                                        .min_size(egui::vec2(150.0, 30.0)),
                                    )
                                    .clicked()
                                {
                                    remove = Some(source.id);
                                }
                                if ui.button("Cancelar").clicked() {
                                    cancel = true;
                                }
                            } else if ui
                                .add(
                                    egui::Button::new("Remover")
                                        .fill(Color32::from_rgb(72, 40, 40))
                                        .min_size(egui::vec2(78.0, 30.0)),
                                )
                                .clicked()
                            {
                                confirm = Some(source.id);
                            }
                        });
                    });
                });
            ui.add_space(6.0);
        }

        if let Some(id) = open {
            self.open_source(id);
        }
        if let Some(id) = connect_start {
            self.connect_and_start(id);
        }
        if let Some(id) = remove {
            self.delete_source(id);
        }
        if let Some(id) = confirm {
            self.delete_confirm = Some(id);
        }
        if cancel {
            self.delete_confirm = None;
        }
    }

    fn status_ui(&self, ui: &mut egui::Ui) {
        let (stats, stats_at, handshake, state, decode_idle) = self
            .selected_runtime()
            .map(|runtime| {
                (
                    runtime.stats.clone(),
                    runtime.stats_at,
                    runtime.handshake.clone(),
                    runtime.state,
                    runtime.decode_idle,
                )
            })
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Status ao vivo").size(17.0).strong());
            ui.add_space(4.0);
            if let Some(at) = stats_at {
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
                let (text, color) = match state {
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
                    RunState::Resetting => ("• recriando fontes", ORANGE),
                    RunState::Stopped => ("• parado", MUTED),
                };
                ui.label(RichText::new(text).size(12.0).color(color));
                if decode_idle {
                    ui.label(
                        RichText::new("• aguardando câmera")
                            .size(12.0)
                            .color(ORANGE),
                    );
                }
            });
        });

        ui.add_space(2.0);
        let rx = stats
            .rx
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let decoded = stats
            .decoded
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let stale = stats
            .stale
            .map(|value| format!("{value} ms"))
            .unwrap_or_else(|| "--".to_string());
        let rtt = stats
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

        let fps = stats
            .fps
            .map(|value| format!("{value:.1} fps"))
            .unwrap_or_else(|| "--".to_string());
        let mbps = stats
            .mbps
            .map(|value| format!("{value:.2} Mbps"))
            .unwrap_or_else(|| "--".to_string());
        let drops_value = stats.drops.unwrap_or(0);
        let drops = stats
            .drops
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_string());
        let p50 = stats
            .p50_ms
            .map(|value| format!("{value:.1} ms"))
            .unwrap_or_else(|| "--".to_string());
        let p95 = stats
            .p95_ms
            .map(|value| format!("{value:.1} ms"))
            .unwrap_or_else(|| "--".to_string());
        let decode = stats
            .decode_ms
            .map(|value| format!("{value:.2} ms"))
            .unwrap_or_else(|| "--".to_string());

        let mode = if handshake.mode.is_empty() {
            "--".to_string()
        } else {
            handshake.mode.clone()
        };
        let codec = if handshake.codec.is_empty() {
            "codec desconhecido".to_string()
        } else {
            handshake.codec.clone()
        };
        let resolution = if handshake.resolution.is_empty() {
            "--".to_string()
        } else {
            handshake.resolution.clone()
        };
        let sink = if handshake.sink.is_empty() {
            self.active_v4l2_path()
        } else {
            handshake.sink.clone()
        };
        let sink_format = handshake
            .sink_format
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        let (link_value, link_detail) = match handshake.link.split_once("->") {
            Some((left, right)) => (left.trim().to_string(), right.trim().to_string()),
            None if handshake.link.is_empty() => ("--".to_string(), String::new()),
            None => (handshake.link.clone(), String::new()),
        };
        let camera = if handshake.camera.is_empty() {
            "--".to_string()
        } else {
            handshake.camera.clone()
        };

        let cards = vec![
            CardData {
                title: "FPS",
                value: fps,
                detail: format!("rx {rx}"),
                accent: if stats.fps.unwrap_or(0.0) > 1.0 {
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
                accent: if stats.p95_ms.unwrap_or(0.0) > 150.0 {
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

    fn log_ui(&mut self, ui: &mut egui::Ui, salt: &'static str) {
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
            .id_salt(salt)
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
    /// Janela nativa separada com a configuração/status/log da fonte.
    ///
    /// Usa `show_viewport_immediate` (um OS window de verdade) e painéis com
    /// IDs próprios para não colidir com os da janela principal.
    fn editor_ui(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header_editor")
            .frame(
                egui::Frame::none()
                    .fill(HEADER_BG)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| self.header_ui(ui, true));

        egui::SidePanel::left("config_editor")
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

        egui::TopBottomPanel::bottom("log_editor")
            .resizable(true)
            .default_height(220.0)
            .min_height(100.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(14, 16, 20))
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0)),
            )
            .show(ctx, |ui| self.log_ui(ui, "log_scroll_editor"));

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
}

impl eframe::App for CamifyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Mantém a UI viva para drenar o canal e atualizar a idade do stats.
        ctx.request_repaint_after(Duration::from_millis(100));

        self.drain_events();
        self.poll_processes();
        self.ensure_previews();

        // Janela principal: lista de fontes (sempre visível).
        egui::TopBottomPanel::top("header_main")
            .frame(
                egui::Frame::none()
                    .fill(HEADER_BG)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| self.header_ui(ui, false));

        egui::TopBottomPanel::bottom("log_main")
            .resizable(true)
            .default_height(170.0)
            .min_height(100.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(14, 16, 20))
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0)),
            )
            .show(ctx, |ui| self.log_ui(ui, "log_scroll_main"));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.sources_ui(ui));
            });

        // Janela separada de adicionar/editar fonte.
        if self.editor_open() {
            let title = if self.draft.is_some() {
                "Camify — Nova fonte".to_string()
            } else {
                self.active_name()
            };
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([1000.0, 700.0])
                .with_min_inner_size([820.0, 580.0])
                .with_resizable(true);

            let mut close_requested = false;
            let app = &mut *self;
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("camify-editor"),
                builder,
                |ctx, class| {
                    if class == egui::ViewportClass::Embedded {
                        // Backend sem múltiplas janelas: cai num modal.
                        egui::Window::new("Fonte")
                            .collapsible(false)
                            .resizable(true)
                            .default_size([660.0, 620.0])
                            .show(ctx, |ui| {
                                egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| app.config_ui(ui));
                            });
                        return;
                    }
                    if ctx.input(|input| input.viewport().close_requested()) {
                        close_requested = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    }
                    app.editor_ui(ctx);
                },
            );
            if close_requested {
                self.back_to_sources();
            }
        }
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

fn preview_widget(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    streaming: bool,
) {
    let size = egui::vec2(160.0, 90.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, Color32::from_rgb(9, 11, 14));

    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    match texture {
        Some(texture) => {
            painter.image(texture.id(), rect, uv, Color32::WHITE);
            if !streaming {
                painter.rect_filled(rect, 6.0, Color32::from_black_alpha(130));
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "parado",
                    egui::FontId::proportional(11.0),
                    Color32::from_rgb(190, 196, 205),
                );
            }
        }
        None => {
            let label = if streaming {
                "aguardando vídeo…"
            } else {
                "sem transmissão"
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(11.0),
                MUTED,
            );
        }
    }
    painter.rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, BORDER));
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
        let mut app = CamifyApp {
            ctx: egui::Context::default(),
            desktop_dir: std::env::temp_dir(),
            tx,
            rx,
            store: SourceStore::default(),
            store_path: std::env::temp_dir().join("camify-gui-test.conf"),
            draft: None,
            selected_id: None,
            source_name: String::new(),
            delete_confirm: None,
            save_status: None,
            runtimes: HashMap::new(),
            preview_enabled: false,
            preview_textures: HashMap::new(),
            transport: Transport::Usb,
            wifi_host: String::new(),
            devices: Vec::new(),
            selected_serial: None,
            devices_error: None,
            refreshing_devices: false,
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            daemon_path: String::new(),
            viewer_path: "view.sh".to_string(),
            last_error: None,
            resetting: false,
            auto_reset_used: false,
            pending_restarts: Vec::new(),
            log: Vec::new(),
            auto_scroll: true,
        };
        // Evita que o Drop do teste tente salvar em um arquivo compartilhado.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        app.store_path = std::env::temp_dir().join(format!(
            "camify-gui-test-{}-{seq}.conf",
            std::process::id()
        ));
        app
    }

    fn device(serial: &str) -> Device {
        Device {
            serial: serial.to_string(),
            model: serial.to_string(),
            state: "device".to_string(),
        }
    }

    fn add_source(
        app: &mut CamifyApp,
        name: &str,
        serial: Option<&str>,
        host: &str,
        video_nr: u32,
    ) -> u64 {
        let id = app.store.allocate_id();
        app.store.sources.push(Source {
            id,
            name: name.to_string(),
            transport: if serial.is_some() {
                Transport::Usb
            } else {
                Transport::Wifi
            },
            serial: serial.map(str::to_string),
            host: host.to_string(),
            camera: String::new(),
            mode: String::new(),
            decoder: "cpu".to_string(),
            video_nr,
        });
        id
    }

    #[test]
    fn runtimes_sao_independentes() {
        let mut app = app_for_test();
        let a = add_source(&mut app, "A", Some("A"), "", 10);
        let b = add_source(&mut app, "B", None, "192.168.0.42", 11);

        app.selected_id = Some(a);
        app.ensure_runtime(a).state = RunState::Connected;
        app.ensure_runtime(b).state = RunState::Ready;

        assert_eq!(app.selected_state(), RunState::Connected);
        app.selected_id = Some(b);
        assert_eq!(app.selected_state(), RunState::Ready);
        // Estado da fonte A não é afetado ao trocar a fonte aberta.
        assert_eq!(app.runtime(a).unwrap().state, RunState::Connected);
    }

    #[test]
    fn modos_do_probe_por_camera() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "A", Some("A"), "", 10);
        app.selected_id = Some(id);
        let runtime = app.ensure_runtime(id);
        runtime.cameras = vec![
            Camera {
                id: "0".to_string(),
                label: "Traseira".to_string(),
            },
            Camera {
                id: "1".to_string(),
                label: "Frontal".to_string(),
            },
        ];
        runtime.probe_default_camera = Some("1".to_string());
        runtime.probe_modes = vec![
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
        let id = add_source(&mut app, "A", Some("A"), "", 10);
        app.selected_id = Some(id);
        app.ensure_runtime(id);
        let generation = app.runtime(id).unwrap().generation;

        app.on_control_line(
            id,
            generation,
            " câmeras     : 0:Traseira (0),1:Frontal (1)",
            false,
        );
        app.on_control_line(
            id,
            generation,
            " câmera      : 1:Frontal (1) (front)",
            false,
        );
        app.on_control_line(
            id,
            generation,
            " modos       : 1280x720@30:4000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))",
            false,
        );
        app.on_control_line(
            id,
            generation,
            " modos 0     : 1920x1080@30:8000:h264#qcom-hw (1 válido(s))",
            false,
        );
        app.on_control_line(
            id,
            generation,
            " modos 1     : 1280x720@30:4000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))",
            false,
        );
        app.on_control_line(
            id,
            generation,
            "[aoa] controle pronto; sessões em 127.0.0.1:5000",
            false,
        );

        let runtime = app.runtime(id).unwrap();
        assert!(runtime.control_ready);
        assert_eq!(runtime.cameras.len(), 2);
        assert_eq!(
            runtime.modes,
            vec!["1280x720@30:h264", "640x480@30:raw"]
        );

        // Trocar de câmera só troca a lista; não inicia a sessão.
        app.camera = "0".to_string();
        assert_eq!(app.modes_for_selection(), vec!["1920x1080@30:h264"]);
        assert!(app.runtime(id).unwrap().child.is_none());
    }

    #[test]
    fn conectar_e_iniciar_marca_intencao_e_abre_a_fonte() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "Sala", Some("A"), "", 10);
        app.daemon_path = "/caminho/inexistente/camifyd".to_string();

        app.connect_and_start(id);

        assert_eq!(app.selected_id, Some(id));
        assert!(app
            .log
            .iter()
            .any(|line| line.text.contains("conectando para iniciar a transmissão")));
        // A falha ao subir o controle cancela a intenção de auto-início.
        let runtime = app.runtime(id).unwrap();
        assert!(runtime.control.is_none());
        assert!(!runtime.start_after_connect);
    }

    #[test]
    fn conectar_e_iniciar_espera_conexao_em_andamento() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "Sala", Some("A"), "", 10);
        app.daemon_path = "camifyd".to_string();
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 5")
            .spawn()
            .unwrap();
        app.ensure_runtime(id).control = Some(child);

        app.connect_and_start(id);

        assert_eq!(app.selected_id, Some(id));
        assert!(app.runtime(id).unwrap().start_after_connect);
        assert!(app.runtime(id).unwrap().control.is_some());
        assert!(app
            .log
            .iter()
            .any(|line| line.text.contains("já conectando")));

        if let Some(mut child) = app.ensure_runtime(id).control.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[test]
    fn config_da_fonte_nao_depende_da_fonte_aberta() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "Wi-Fi", None, "192.168.0.42", 12);
        {
            let source = app.store.source_mut(id).unwrap();
            source.camera = "1".to_string();
            source.mode = "1280x720@30:h264".to_string();
            source.decoder = "nvdec".to_string();
        }

        let config = app.config_for_source(id).unwrap();
        assert_eq!(config.host.as_deref(), Some("192.168.0.42"));
        assert!(config.serial.is_none());
        assert!(!config.attach);
        assert_eq!(config.port, 5000);
        assert_eq!(config.v4l2, "/dev/video12");
        assert_eq!(config.camera.as_deref(), Some("1"));
        assert_eq!(config.mode.as_deref(), Some("1280x720@30:h264"));
        assert_eq!(config.decoder, "nvdec");
    }

    #[test]
    fn maybe_auto_start_so_consome_a_intencao_quando_pronto() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "Sala", Some("A"), "", 10);
        app.ensure_runtime(id).start_after_connect = true;

        app.maybe_auto_start(id);
        assert!(app.runtime(id).unwrap().start_after_connect);

        app.ensure_runtime(id).control_ready = true;
        // Remove a fonte para o start abortar antes do pkexec/daemon.
        app.store.sources.clear();
        app.maybe_auto_start(id);
        assert!(!app.runtime(id).unwrap().start_after_connect);
    }

    #[test]
    fn idle_do_daemon_marca_status() {
        let mut app = app_for_test();
        let id = add_source(&mut app, "Sala", Some("A"), "", 10);
        app.ensure_runtime(id);

        app.on_daemon_line(
            id,
            "[idle] sem consumidor em /dev/video10; decode pausado até a câmera ser aberta",
        );
        assert!(app.runtime(id).unwrap().decode_idle);

        app.on_daemon_line(
            id,
            "[idle] consumidor detectado em /dev/video10; retomando o decode",
        );
        assert!(!app.runtime(id).unwrap().decode_idle);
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
        assert_eq!(config.port, 5000);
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
        let id = add_source(&mut app, "Wi-Fi", None, "192.168.0.42", 11);
        app.selected_id = Some(id);
        app.transport = Transport::Wifi;
        app.wifi_host = "192.168.0.42".to_string();
        {
            let runtime = app.ensure_runtime(id);
            runtime.probed_host = "192.168.0.42".to_string();
            runtime.control_ready = true;
            runtime.state = RunState::Ready;
            runtime.cameras = vec![Camera {
                id: "1".to_string(),
                label: "Frontal".to_string(),
            }];
            runtime.modes = vec!["1280x720@30:h264".to_string()];
        }

        app.wifi_host = "192.168.0.43".to_string();
        app.on_wifi_host_changed();

        let runtime = app.runtime(id).unwrap();
        assert!(!runtime.control_ready);
        assert!(runtime.probed_host.is_empty());
        assert!(runtime.cameras.is_empty());
        assert!(runtime.modes.is_empty());
        assert_eq!(runtime.state, RunState::Stopped);
    }

    #[test]
    fn viewer_por_fonte() {
        use std::os::unix::fs::PermissionsExt;

        let mut app = app_for_test();
        let a = add_source(&mut app, "A", Some("A"), "", 10);
        let b = add_source(&mut app, "B", Some("B"), "", 11);

        let script = std::env::temp_dir().join(format!(
            "camify-viewer-{}-{}.sh",
            std::process::id(),
            a
        ));
        std::fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        app.viewer_path = script.display().to_string();

        app.selected_id = Some(a);
        app.open_viewer();
        assert!(app.runtime(a).unwrap().viewer.is_some());

        // Abrir o viewer de outra fonte não é bloqueado pelo primeiro.
        app.selected_id = Some(b);
        app.open_viewer();
        assert!(app.runtime(b).unwrap().viewer.is_some());

        // A mesma fonte não abre dois viewers.
        app.selected_id = Some(a);
        app.open_viewer();
        assert!(app
            .log
            .iter()
            .any(|line| line.text.contains("viewer desta fonte já está aberto")));
        assert!(app.runtime(a).unwrap().viewer.is_some());
        assert!(app.runtime(b).unwrap().viewer.is_some());

        app.stop_source_runtime(a);
        app.stop_source_runtime(b);
        let _ = std::fs::remove_file(script);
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

    #[test]
    fn criar_fonte_lembra_conexao_e_configuracoes() {
        let mut app = app_for_test();
        app.devices = vec![device("A")];
        app.selected_serial = Some("A".to_string());
        app.new_source();
        assert!(app.draft.is_some());
        assert!(app.editor_open());

        app.source_name = " Sala ".to_string();
        app.camera = "1".to_string();
        app.mode = "1280x720@30:h264".to_string();
        app.decoder = "nvdec".to_string();
        assert!(app.save_current_source(true));

        assert!(app.draft.is_none());
        assert_eq!(app.store.sources.len(), 1);
        let source = &app.store.sources[0];
        assert_eq!(source.name, "Sala");
        assert_eq!(source.label(), "Camify (Sala)");
        assert_eq!(source.display_name(), "Sala");
        assert_eq!(source.serial.as_deref(), Some("A"));
        assert_eq!(source.transport, Transport::Usb);
        assert_eq!(source.camera, "1");
        assert_eq!(source.mode, "1280x720@30:h264");
        assert_eq!(source.decoder, "nvdec");
        assert_eq!(source.video_nr, sources::FIRST_VIDEO_NR);
        assert_eq!(app.selected_id, Some(source.id));

        // Persistiu no disco e recarrega com os mesmos campos.
        let loaded = sources::load(&app.store_path);
        assert_eq!(loaded.sources.len(), 1);
        assert_eq!(loaded.sources[0].label(), "Camify (Sala)");
        assert_eq!(loaded.sources[0].decoder, "nvdec");
    }

    #[test]
    fn cada_fonte_recebe_um_video_nr_automatico() {
        let mut app = app_for_test();
        app.devices = vec![device("A"), device("B")];

        app.selected_serial = Some("A".to_string());
        app.new_source();
        app.source_name = "Sala".to_string();
        assert!(app.save_current_source(true));

        app.back_to_sources();
        app.selected_serial = Some("B".to_string());
        app.new_source();
        app.source_name = "Quarto".to_string();
        assert!(app.save_current_source(true));

        assert_eq!(app.store.sources.len(), 2);
        let first = &app.store.sources[0];
        let second = &app.store.sources[1];
        assert_eq!(first.video_nr, 10);
        assert_eq!(second.video_nr, 11);
        assert_eq!(second.serial.as_deref(), Some("B"));
        assert_eq!(
            second.v4l2_path(),
            format!("/dev/video{}", second.video_nr)
        );
    }

    #[test]
    fn nome_repetido_nao_cria_fonte() {
        let mut app = app_for_test();
        app.devices = vec![device("A"), device("B")];
        app.selected_serial = Some("A".to_string());
        app.new_source();
        app.source_name = "Sala".to_string();
        assert!(app.save_current_source(true));

        app.back_to_sources();
        app.selected_serial = Some("B".to_string());
        app.new_source();
        app.source_name = "sala".to_string();
        assert!(!app.save_current_source(true));
        assert_eq!(app.store.sources.len(), 1);
        assert!(app.draft.is_some());
    }

    #[test]
    fn abrir_fonte_carrega_os_campos_salvos() {
        let mut app = app_for_test();
        let source = Source {
            id: app.store.allocate_id(),
            name: "Quarto".to_string(),
            transport: Transport::Wifi,
            serial: None,
            host: "192.168.0.42".to_string(),
            camera: "1".to_string(),
            mode: "640x480@30:raw".to_string(),
            decoder: "nvdec".to_string(),
            video_nr: 12,
        };
        let id = source.id;
        app.store.sources.push(source);

        app.open_source(id);

        assert!(app.editor_open());
        assert_eq!(app.selected_id, Some(id));
        assert_eq!(app.source_name, "Quarto");
        assert_eq!(app.transport, Transport::Wifi);
        assert_eq!(app.wifi_host, "192.168.0.42");
        assert_eq!(app.camera, "1");
        assert_eq!(app.mode, "640x480@30:raw");
        assert_eq!(app.decoder, "nvdec");
        assert_eq!(app.active_v4l2_path(), "/dev/video12");
    }
}
