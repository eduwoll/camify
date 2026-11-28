//! Fontes de vídeo persistentes e setup automático do `v4l2loopback`.
//!
//! Cada fonte guarda um aparelho já conectado (USB/AOA ou Wi-Fi), o nome
//! escolhido pelo usuário e as configurações da sessão. O caminho v4l2 é
//! sempre automático: a fonte recebe um `video_nr` estável e o módulo é
//! recarregado com o rótulo `Camify (nome)` antes de iniciar a transmissão.
//!
//! A persistência é um arquivo texto próprio (sem crates externas) em
//! `$XDG_CONFIG_HOME/camify/gui.conf` (ou `~/.config/camify/gui.conf`).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Primeiro `video_nr` usado pelas fontes (o script antigo usava 10).
pub const FIRST_VIDEO_NR: u32 = 10;
/// O `v4l2loopback` carrega por padrão uma tabela de 8 dispositivos.
pub const MAX_SOURCES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Wifi,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB (AOA)",
            Self::Wifi => "Wi-Fi (TCP)",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "usb" | "aoa" => Some(Self::Usb),
            "wifi" | "wi-fi" | "tcp" => Some(Self::Wifi),
            _ => None,
        }
    }
}

/// Um aparelho já conectado que pode virar fonte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub id: u64,
    pub name: String,
    pub transport: Transport,
    /// Serial do aparelho no USB (AOA).
    pub serial: Option<String>,
    /// IP/nome do aparelho no Wi-Fi.
    pub host: String,
    pub camera: String,
    pub mode: String,
    pub decoder: String,
    /// Número do `/dev/videoN`, atribuído automaticamente.
    pub video_nr: u32,
}

impl Source {
    /// Rótulo da câmera virtual no sistema (`card_label` do v4l2loopback).
    ///
    /// Use apenas para o nome exposto ao kernel/OBS/Chrome/Zoom; dentro da GUI
    /// mostre [`Source::display_name`].
    pub fn label(&self) -> String {
        let name = self.name.trim();
        if name.is_empty() {
            "Camify".to_string()
        } else {
            format!("Camify ({name})")
        }
    }

    /// Nome da fonte mostrado dentro da GUI (sem o prefixo `Camify`).
    pub fn display_name(&self) -> String {
        let name = self.name.trim();
        if name.is_empty() {
            "Camify".to_string()
        } else {
            name.to_string()
        }
    }

    pub fn v4l2_path(&self) -> String {
        format!("/dev/video{}", self.video_nr)
    }

    /// Porta local da ponte AOA desta fonte (uma por `/dev/videoN`).
    ///
    /// `video_nr` 10 → 5000, 11 → 5001, etc.; cada `camifyd --control`
    /// escuta na sua porta e o `--attach` correspondente conecta nela.
    pub fn bridge_port(&self) -> u16 {
        let index = self.video_nr.saturating_sub(FIRST_VIDEO_NR);
        5000 + index as u16
    }

    /// Descrição curta da conexão mostrada na lista.
    pub fn connection(&self) -> String {
        match self.transport {
            Transport::Usb => {
                let serial = self
                    .serial
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("automático");
                format!("USB — {serial}")
            }
            Transport::Wifi => {
                let host = self.host.trim();
                if host.is_empty() {
                    "Wi-Fi — IP não definido".to_string()
                } else {
                    format!("Wi-Fi — {host}")
                }
            }
        }
    }
}

/// Aparelho USB lembrado entre execuções.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownUsb {
    pub serial: String,
    pub model: String,
}

/// Aparelho Wi-Fi lembrado entre execuções.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownWifi {
    pub host: String,
    pub model: String,
}

/// Conteúdo persistido da GUI.
#[derive(Debug, Default, Clone)]
pub struct SourceStore {
    pub sources: Vec<Source>,
    pub known_usb: Vec<KnownUsb>,
    pub known_wifi: Vec<KnownWifi>,
    next_id: u64,
}

impl SourceStore {
    pub fn allocate_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        id
    }

    /// Menor `video_nr` livre a partir de `/dev/video10`.
    pub fn allocate_video_nr(&self) -> u32 {
        let used: BTreeSet<u32> = self.sources.iter().map(|source| source.video_nr).collect();
        (FIRST_VIDEO_NR..FIRST_VIDEO_NR + MAX_SOURCES as u32)
            .find(|nr| !used.contains(nr))
            .unwrap_or(FIRST_VIDEO_NR)
    }

    pub fn source(&self, id: u64) -> Option<&Source> {
        self.sources.iter().find(|source| source.id == id)
    }

    pub fn source_mut(&mut self, id: u64) -> Option<&mut Source> {
        self.sources.iter_mut().find(|source| source.id == id)
    }

    /// Nome já usado por outra fonte (ignora maiúsculas/minúsculas).
    pub fn name_taken(&self, name: &str, except: Option<u64>) -> bool {
        let name = name.trim();
        self.sources
            .iter()
            .filter(|source| Some(source.id) != except)
            .any(|source| source.name.eq_ignore_ascii_case(name))
    }

    pub fn remember_usb(&mut self, serial: &str, model: &str) -> bool {
        let serial = serial.trim();
        if serial.is_empty() {
            return false;
        }
        if let Some(entry) = self
            .known_usb
            .iter_mut()
            .find(|entry| entry.serial == serial)
        {
            let model = model.trim();
            if !model.is_empty() && entry.model != model {
                entry.model = model.to_string();
                return true;
            }
            return false;
        }
        self.known_usb.push(KnownUsb {
            serial: serial.to_string(),
            model: model.trim().to_string(),
        });
        true
    }

    pub fn remember_wifi(&mut self, host: &str, model: &str) -> bool {
        let host = host.trim();
        if host.is_empty() {
            return false;
        }
        if let Some(entry) = self
            .known_wifi
            .iter_mut()
            .find(|entry| entry.host == host)
        {
            let model = model.trim();
            if !model.is_empty() && entry.model != model {
                entry.model = model.to_string();
                return true;
            }
            return false;
        }
        self.known_wifi.push(KnownWifi {
            host: host.to_string(),
            model: model.trim().to_string(),
        });
        true
    }
}

/// Valida e normaliza o nome da fonte.
///
/// A vírgula não pode entrar no rótulo do módulo (o `v4l2loopback` separa
/// os rótulos por vírgula); o resto é aceito, inclusive acentos e espaços.
pub fn validate_name(name: &str, store: &SourceStore, except: Option<u64>) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("dê um nome para a fonte".to_string());
    }
    if name.chars().count() > 48 {
        return Err("o nome da fonte deve ter no máximo 48 caracteres".to_string());
    }
    if name.contains(',') {
        return Err("o nome não pode conter vírgula (separador do rótulo v4l2)".to_string());
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || ch == '\n' || ch == '\r')
    {
        return Err("o nome da fonte não pode ter caracteres de controle".to_string());
    }
    if store.name_taken(name, except) {
        return Err(format!("já existe uma fonte chamada “{name}”"));
    }
    Ok(name.to_string())
}

/// Caminho do arquivo de configuração da GUI.
pub fn config_path() -> PathBuf {
    if let Ok(value) = std::env::var("XDG_CONFIG_HOME") {
        let value = value.trim();
        if !value.is_empty() {
            return PathBuf::from(value).join("camify/gui.conf");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".config/camify/gui.conf");
        }
    }
    PathBuf::from(".camify-gui.conf")
}

/// Carrega o arquivo; ausência ou conteúdo inválido vira um store vazio.
pub fn load(path: &Path) -> SourceStore {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(_) => SourceStore::default(),
    }
}

/// Grava o store criando a pasta se necessário.
pub fn save(path: &Path, store: &SourceStore) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, serialize(store))
}

fn serialize(store: &SourceStore) -> String {
    let mut out = String::from("version=1\n");
    for source in &store.sources {
        out.push_str("source\n");
        out.push_str(&format!("id={}\n", source.id));
        out.push_str(&format!("name={}\n", source.name));
        out.push_str(&format!("transport={}\n", source.transport.key()));
        out.push_str(&format!(
            "serial={}\n",
            source.serial.as_deref().unwrap_or("")
        ));
        out.push_str(&format!("host={}\n", source.host));
        out.push_str(&format!("camera={}\n", source.camera));
        out.push_str(&format!("mode={}\n", source.mode));
        out.push_str(&format!("decoder={}\n", source.decoder));
        out.push_str(&format!("video_nr={}\n", source.video_nr));
    }
    for entry in &store.known_usb {
        out.push_str("known-usb\n");
        out.push_str(&format!("serial={}\n", entry.serial));
        out.push_str(&format!("model={}\n", entry.model));
    }
    for entry in &store.known_wifi {
        out.push_str("known-wifi\n");
        out.push_str(&format!("host={}\n", entry.host));
        out.push_str(&format!("model={}\n", entry.model));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Source,
    KnownUsb,
    KnownWifi,
}

fn parse(text: &str) -> SourceStore {
    let mut store = SourceStore::default();
    let mut block = Block::None;
    let mut source = Source {
        id: 0,
        name: String::new(),
        transport: Transport::Usb,
        serial: None,
        host: String::new(),
        camera: String::new(),
        mode: String::new(),
        decoder: "cpu".to_string(),
        video_nr: FIRST_VIDEO_NR,
    };
    let mut usb = KnownUsb {
        serial: String::new(),
        model: String::new(),
    };
    let mut wifi = KnownWifi {
        host: String::new(),
        model: String::new(),
    };

    let commit = |block: Block,
                      source: &mut Source,
                      usb: &mut KnownUsb,
                      wifi: &mut KnownWifi,
                      store: &mut SourceStore| {
        match block {
            Block::Source => {
                let name = source.name.trim();
                if !name.is_empty() {
                    source.name = name.to_string();
                    if source.id == 0 {
                        source.id = store.allocate_id();
                    }
                    if source.video_nr < FIRST_VIDEO_NR
                        || store
                            .sources
                            .iter()
                            .any(|entry| entry.video_nr == source.video_nr)
                    {
                        source.video_nr = store.allocate_video_nr();
                    }
                    source.serial = source
                        .serial
                        .take()
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty());
                    store.next_id = store.next_id.max(source.id + 1);
                    store.sources.push(source.clone());
                }
                *source = Source {
                    id: 0,
                    name: String::new(),
                    transport: Transport::Usb,
                    serial: None,
                    host: String::new(),
                    camera: String::new(),
                    mode: String::new(),
                    decoder: "cpu".to_string(),
                    video_nr: FIRST_VIDEO_NR,
                };
            }
            Block::KnownUsb => {
                if !usb.serial.trim().is_empty() {
                    store.known_usb.push(usb.clone());
                }
                *usb = KnownUsb {
                    serial: String::new(),
                    model: String::new(),
                };
            }
            Block::KnownWifi => {
                if !wifi.host.trim().is_empty() {
                    store.known_wifi.push(wifi.clone());
                }
                *wifi = KnownWifi {
                    host: String::new(),
                    model: String::new(),
                };
            }
            Block::None => {}
        }
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line {
            "source" => {
                commit(block, &mut source, &mut usb, &mut wifi, &mut store);
                block = Block::Source;
                continue;
            }
            "known-usb" => {
                commit(block, &mut source, &mut usb, &mut wifi, &mut store);
                block = Block::KnownUsb;
                continue;
            }
            "known-wifi" => {
                commit(block, &mut source, &mut usb, &mut wifi, &mut store);
                block = Block::KnownWifi;
                continue;
            }
            _ => {}
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.to_string();
        match block {
            Block::Source => match key.trim() {
                "id" => source.id = value.trim().parse().unwrap_or(0),
                "name" => source.name = value,
                "transport" => {
                    if let Some(transport) = Transport::parse(&value) {
                        source.transport = transport;
                    }
                }
                "serial" => {
                    source.serial = Some(value).filter(|value| !value.trim().is_empty());
                }
                "host" => source.host = value,
                "camera" => source.camera = value,
                "mode" => source.mode = value,
                "decoder" => {
                    if !value.trim().is_empty() {
                        source.decoder = value;
                    }
                }
                "video_nr" => {
                    source.video_nr = value.trim().parse().unwrap_or(FIRST_VIDEO_NR);
                }
                _ => {}
            },
            Block::KnownUsb => match key.trim() {
                "serial" => usb.serial = value,
                "model" => usb.model = value,
                _ => {}
            },
            Block::KnownWifi => match key.trim() {
                "host" => wifi.host = value,
                "model" => wifi.model = value,
                _ => {}
            },
            Block::None => {}
        }
    }
    commit(block, &mut source, &mut usb, &mut wifi, &mut store);
    store.next_id = store
        .sources
        .iter()
        .map(|source| source.id + 1)
        .max()
        .unwrap_or(store.next_id.max(1))
        .max(store.next_id);
    store
}

/// Rótulos atualmente carregados no kernel (`/sys/class/video4linux/videoN/name`).
pub fn loaded_labels() -> Vec<(u32, String)> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/video4linux") else {
        return result;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(number) = name.strip_prefix("video") else {
            continue;
        };
        let Ok(video_nr) = number.parse::<u32>() else {
            continue;
        };
        let label = fs::read_to_string(entry.path().join("name"))
            .map(|label| label.trim().to_string())
            .unwrap_or_default();
        result.push((video_nr, label));
    }
    result.sort_by_key(|(video_nr, _)| *video_nr);
    result
}

/// O módulo já tem todos os `/dev/videoN` com os rótulos das fontes?
pub fn module_ready(sources: &[Source]) -> bool {
    if sources.is_empty() {
        return false;
    }
    let labels = loaded_labels();
    sources.iter().all(|source| {
        labels
            .iter()
            .any(|(video_nr, label)| *video_nr == source.video_nr && *label == source.label())
    })
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Script passado a `pkexec sh -c` para recarregar o módulo com uma fonte
/// por aparelho salvo. Sem fontes, mantém o dispositivo padrão `Camify`.
pub fn v4l2_module_script(sources: &[Source]) -> String {
    let mut devices: Vec<&Source> = sources.iter().collect();
    devices.sort_by_key(|source| source.video_nr);
    devices.dedup_by_key(|source| source.video_nr);
    devices.truncate(MAX_SOURCES);

    if devices.is_empty() {
        return "modprobe -r v4l2loopback 2>/dev/null; \
                modprobe v4l2loopback video_nr=10 card_label=Camify \
                exclusive_caps=1 max_buffers=2"
            .to_string();
    }

    let video_nr = devices
        .iter()
        .map(|source| source.video_nr.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let labels = devices
        .iter()
        .map(|source| source.label())
        .collect::<Vec<_>>()
        .join(",");
    let caps = vec!["1"; devices.len()].join(",");

    format!(
        "modprobe -r v4l2loopback 2>/dev/null; \
         modprobe v4l2loopback {} {} {} max_buffers=2",
        sh_quote(&format!("video_nr={video_nr}")),
        sh_quote(&format!("card_label={labels}")),
        sh_quote(&format!("exclusive_caps={caps}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: u64, name: &str, video_nr: u32) -> Source {
        Source {
            id,
            name: name.to_string(),
            transport: Transport::Usb,
            serial: Some(format!("SERIAL{id}")),
            host: String::new(),
            camera: "1".to_string(),
            mode: "1280x720@30:h264".to_string(),
            decoder: "cpu".to_string(),
            video_nr,
        }
    }

    #[test]
    fn rotulo_e_caminho_automaticos() {
        let source = source(1, "Sala", 11);
        assert_eq!(source.label(), "Camify (Sala)");
        assert_eq!(source.display_name(), "Sala");
        assert_eq!(source.v4l2_path(), "/dev/video11");
        assert_eq!(source.bridge_port(), 5001);
        assert_eq!(source.connection(), "USB — SERIAL1");

        let mut wifi = source.clone();
        wifi.transport = Transport::Wifi;
        wifi.serial = None;
        wifi.host = "192.168.0.42".to_string();
        assert_eq!(wifi.connection(), "Wi-Fi — 192.168.0.42");

        let mut sem_nome = source.clone();
        sem_nome.name = "  ".to_string();
        assert_eq!(sem_nome.label(), "Camify");
        assert_eq!(sem_nome.display_name(), "Camify");
    }

    #[test]
    fn alocacao_de_video_e_id() {
        let mut store = SourceStore::default();
        assert_eq!(store.allocate_video_nr(), 10);
        let id1 = store.allocate_id();
        store.sources.push(source(id1, "A", 10));
        assert_eq!(store.allocate_video_nr(), 11);
        let id2 = store.allocate_id();
        store.sources.push(source(id2, "B", 12));
        assert_eq!(store.allocate_video_nr(), 11);
        assert_ne!(id1, id2);
    }

    #[test]
    fn nomes_validos_e_unicos() {
        let mut store = SourceStore::default();
        store.sources.push(source(1, "Sala", 10));
        assert!(validate_name("  Quarto  ", &store, None).is_ok());
        assert!(validate_name("sala", &store, None).is_err());
        assert!(validate_name("sala", &store, Some(1)).is_ok());
        assert!(validate_name("", &store, None).is_err());
        assert!(validate_name("a,b", &store, None).is_err());
        assert!(validate_name("a\nb", &store, None).is_err());
    }

    #[test]
    fn roundtrip_do_arquivo() {
        let mut store = SourceStore::default();
        let id = store.allocate_id();
        let mut wifi = source(id, "Quarto", 11);
        wifi.transport = Transport::Wifi;
        wifi.serial = None;
        wifi.host = "192.168.0.42".to_string();
        wifi.mode = "640x480@30:raw".to_string();
        wifi.decoder = "nvdec".to_string();
        store.sources.push(wifi);
        store.remember_usb("ABC", "SAMSUNG_Android");
        store.remember_wifi("192.168.0.42", "SM-A576B");

        let text = serialize(&store);
        let parsed = parse(&text);
        assert_eq!(parsed.sources.len(), 1);
        let parsed_source = &parsed.sources[0];
        assert_eq!(parsed_source.name, "Quarto");
        assert_eq!(parsed_source.transport, Transport::Wifi);
        assert_eq!(parsed_source.serial, None);
        assert_eq!(parsed_source.host, "192.168.0.42");
        assert_eq!(parsed_source.mode, "640x480@30:raw");
        assert_eq!(parsed_source.decoder, "nvdec");
        assert_eq!(parsed_source.video_nr, 11);
        assert_eq!(parsed.known_usb.len(), 1);
        assert_eq!(parsed.known_usb[0].model, "SAMSUNG_Android");
        assert_eq!(parsed.known_wifi.len(), 1);
        assert_eq!(parsed.known_wifi[0].host, "192.168.0.42");
        // Próximo id continua depois do maior existente.
        assert!(parsed.next_id > id);
    }

    #[test]
    fn arquivo_invalido_vira_store_vazio() {
        let store = parse("lixo\nsource\nname=\n");
        assert!(store.sources.is_empty());
        assert!(store.known_usb.is_empty());
    }

    #[test]
    fn video_nr_duplicado_no_arquivo_e_corrigido() {
        let text = "version=1\nsource\nid=1\nname=A\ntransport=usb\nserial=X\nvideo_nr=10\n\
                    source\nid=2\nname=B\ntransport=usb\nserial=Y\nvideo_nr=10\n";
        let store = parse(&text);
        assert_eq!(store.sources.len(), 2);
        assert_eq!(store.sources[0].video_nr, 10);
        assert_eq!(store.sources[1].video_nr, 11);
    }

    #[test]
    fn script_do_modulo_com_rotulos() {
        let sources = vec![source(1, "Sala", 10), source(2, "Quarto", 11)];
        let script = v4l2_module_script(&sources);
        assert!(script.contains("modprobe -r v4l2loopback"));
        assert!(script.contains("'video_nr=10,11'"));
        assert!(script.contains("'card_label=Camify (Sala),Camify (Quarto)'"));
        assert!(script.contains("'exclusive_caps=1,1'"));
        assert!(script.ends_with("max_buffers=2"));
    }

    #[test]
    fn script_do_modulo_sem_fontes() {
        let script = v4l2_module_script(&[]);
        assert!(script.contains("video_nr=10 card_label=Camify"));
    }

    #[test]
    fn script_escapa_aspas_simples() {
        let sources = vec![source(1, "Sala d'água", 10)];
        let script = v4l2_module_script(&sources);
        assert!(script.contains("Camify (Sala d'\\''água)"));
    }

    #[test]
    fn deteccao_do_modulo_nao_quebra_sem_sysfs() {
        // Não depende do kernel: sem fontes nunca está pronto.
        assert!(!module_ready(&[]));
    }
}
