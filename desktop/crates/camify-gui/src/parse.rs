//! Parsing do texto do daemon e do `--list-usb` — sem crates externas.
//!
//! O `camifyd` imprime um handshake legível e, a cada 2 s, uma linha
//! `[stats]`. Aqui extraímos os campos que a GUI mostra, sempre de forma
//! tolerante: linhas inesperadas são simplesmente ignoradas.

use std::collections::HashSet;

/// Um aparelho listado por `camifyd --list-usb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub model: String,
    pub state: String,
}

impl Device {
    /// Texto mostrado no ComboBox.
    pub fn label(&self) -> String {
        let model = if self.model.is_empty() {
            self.serial.clone()
        } else {
            format!("{} — {}", self.model, self.serial)
        };
        if self.state == "device" || self.state.is_empty() {
            model
        } else {
            format!("{model} [{}]", self.state)
        }
    }

    /// Só aparelhos prontos para uso.
    pub fn ready(&self) -> bool {
        self.state == "device"
    }
}

/// Faz o parsing da saída de `camifyd --list-usb`.
///
/// Cada linha é `SERIAL\tMODELO\tVID:PID`; o estado é sempre "device" (o
/// aparelho só aparece se respondeu ao AOA).
pub fn parse_usb_devices(text: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        // O daemon emite um banner e logs; só linhas tabuladas são aparelhos.
        if fields.len() < 2 {
            continue;
        }
        let serial = fields[0].trim();
        if serial.is_empty() {
            continue;
        }
        let model = fields[1].trim();
        devices.push(Device {
            serial: serial.to_string(),
            model: if model.is_empty() {
                serial.to_string()
            } else {
                model.to_string()
            },
            state: "device".to_string(),
        });
    }
    devices
}

/// Câmera anunciada pelo app no handshake (`cameras=id:rótulo,...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    pub id: String,
    pub label: String,
}

/// Faz o parsing da linha `câmeras : 0:Traseira (0), 1:Frontal (1)`.
///
/// Aceita itens só com o id (rótulo vazio usa o próprio id).
pub fn parse_cameras_line(line: &str) -> Option<Vec<Camera>> {
    let text = line.trim();
    let rest = text.strip_prefix("câmeras")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix(':')?;

    let mut cameras = Vec::new();
    for token in rest.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let (id, label) = match token.split_once(':') {
            Some((id, label)) => (id.trim(), label.trim()),
            None => (token, token),
        };
        if id.is_empty() {
            continue;
        }
        cameras.push(Camera {
            id: id.to_string(),
            label: if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
        });
    }

    if cameras.is_empty() {
        None
    } else {
        Some(cameras)
    }
}

/// Última amostra de `[stats]`. Campos ausentes ficam em `None`.
#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub fps: Option<f64>,
    pub mbps: Option<f64>,
    pub rx: Option<u64>,
    pub decoded: Option<u64>,
    pub drops: Option<u64>,
    pub stale: Option<u64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub decode_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
}

/// Extrai o primeiro token numérico que aparece depois de `key`.
fn number_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let index = text.find(key)?;
    text[index + key.len()..].split_whitespace().next()
}

fn parse_f64(text: &str) -> Option<f64> {
    let clean = text.trim_end_matches("ms").trim();
    clean.parse().ok()
}

fn parse_u64(text: &str) -> Option<u64> {
    text.trim_end_matches("ms").trim().parse().ok()
}

/// Faz o parsing de uma linha `[stats] ...` do daemon.
///
/// A linha tem o formato:
/// `[stats] 29.9 fps | 25.40 Mbps | rx 123 | decodificados 123 | quedas 0 |
///  idade 0 | lat p50 50.1 ms p95 70.0 ms | decode 3.2 ms | rtt 12.0 ms`
pub fn parse_stats(line: &str) -> Option<Stats> {
    let body = line.trim_start().strip_prefix("[stats]")?;

    let fps = body.split_whitespace().next().and_then(parse_f64);
    let mbps = line
        .find("Mbps")
        .and_then(|index| line[..index].split_whitespace().last())
        .and_then(parse_f64);

    Some(Stats {
        fps,
        mbps,
        rx: number_after(line, "rx ").and_then(parse_u64),
        decoded: number_after(line, "decodificados ")
            .or_else(|| number_after(line, "saída "))
            .and_then(parse_u64),
        drops: number_after(line, "quedas ").and_then(parse_u64),
        stale: number_after(line, "idade ").and_then(parse_u64),
        p50_ms: number_after(line, "p50").and_then(parse_f64),
        p95_ms: number_after(line, "p95").and_then(parse_f64),
        decode_ms: number_after(line, "decode").and_then(parse_f64),
        rtt_ms: number_after(line, "rtt").and_then(parse_f64),
    })
}

/// Dados do handshake exibidos nos cartões.
#[derive(Debug, Default, Clone)]
pub struct Handshake {
    pub camera: String,
    pub resolution: String,
    pub mode: String,
    pub codec: String,
    pub sink: String,
    pub sink_format: String,
    pub link: String,
}

impl Handshake {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Devolve o valor de uma linha `chave : valor` do handshake.
fn field_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    // Evita casar "modo" com "modos" e "sink" com "sink formato".
    if !rest.starts_with(char::is_whitespace) && !rest.starts_with(':') {
        return None;
    }
    let rest = rest.trim_start().strip_prefix(':')?;
    Some(rest.trim())
}

/// Atualiza o handshake a partir de uma linha do daemon.
pub fn update_handshake(line: &str, handshake: &mut Handshake) {
    let text = line.trim();

    if let Some(rest) = text.strip_prefix("[link]") {
        handshake.link = rest.trim().to_string();
        return;
    }

    if let Some(value) = field_after(text, "câmera") {
        handshake.camera = value.to_string();
        return;
    }
    if let Some(value) = field_after(text, "resolução") {
        handshake.resolution = value.to_string();
        return;
    }
    if let Some(value) = field_after(text, "sink formato") {
        handshake.sink_format = value.to_string();
        return;
    }
    if let Some(value) = field_after(text, "sink") {
        handshake.sink = value.to_string();
        return;
    }
    if let Some(value) = field_after(text, "modo") {
        // "1920x1080@30:8000:h264#qcom-hw   codec: h264 (efetivo: H.264)"
        let raw_mode = value.split_whitespace().next().unwrap_or(value);
        handshake.mode =
            convert_mode_token(raw_mode).unwrap_or_else(|| raw_mode.to_string());

        let effective = value
            .find("(efetivo:")
            .map(|index| value[index + "(efetivo:".len()..].trim_end_matches(')').trim())
            .filter(|value| !value.is_empty());
        let declared = value
            .find("codec:")
            .and_then(|index| value[index + "codec:".len()..].split_whitespace().next());
        if let Some(codec) = effective.or(declared) {
            handshake.codec = codec.to_string();
        }
    }
}

/// Converte um token do handshake `WxH@FPS:BITRATE:CODEC[#encoder]`
/// no formato aceito por `--mode`: `WxH@FPS:CODEC`.
pub fn convert_mode_token(token: &str) -> Option<String> {
    let token = token.trim();
    let (size, rest) = token.split_once(':')?;
    let (dimensions, fps) = size.split_once('@')?;
    let (width, height) = dimensions.split_once('x')?;
    width.parse::<u32>().ok()?;
    height.parse::<u32>().ok()?;
    if fps.parse::<f64>().ok()? <= 0.0 {
        return None;
    }

    let codec = match rest.split_once(':') {
        Some((bitrate, codec)) => {
            bitrate.parse::<u32>().ok()?;
            codec
        }
        // Handshake antigo sem bitrate/codec: assume H.264.
        None => {
            rest.parse::<u32>().ok()?;
            "h264"
        }
    };
    let codec = codec.split('#').next().unwrap_or(codec).trim();
    if codec.is_empty() {
        return None;
    }
    Some(format!("{size}:{}", codec.to_ascii_lowercase()))
}

/// Normaliza uma lista de tokens `WxH@FPS:BITRATE:CODEC[:#encoder]` e
/// remove duplicatas. Ignora tokens malformados e o sufixo
/// ` (N válido(s))`.
fn modes_from_tokens(rest: &str) -> Vec<String> {
    let rest = rest.trim();
    // Remove o sufixo " (3 válido(s))" que o daemon acrescenta.
    let rest = match rest.rfind(" (") {
        Some(index) if rest[index..].contains("válido") => rest[..index].trim_end(),
        _ => rest,
    };

    let mut seen = HashSet::new();
    let mut modes = Vec::new();
    for token in rest.split(',') {
        if let Some(mode) = convert_mode_token(token) {
            if seen.insert(mode.clone()) {
                modes.push(mode);
            }
        }
    }
    modes
}

/// Faz o parsing da linha `modos : ... (N válido(s))` (câmera padrão) e
/// devolve os modos já normalizados e sem duplicatas.
pub fn parse_modes_line(line: &str) -> Option<Vec<String>> {
    let text = line.trim();
    let rest = text.strip_prefix("modos")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix(':')?;

    let modes = modes_from_tokens(rest);
    if modes.is_empty() {
        None
    } else {
        Some(modes)
    }
}

/// Faz o parsing de `modos <id> : ...`, usado pelo probe para listar os
/// modos de cada câmera (o handshake da sessão só traz a câmera ativa).
pub fn parse_camera_modes_line(line: &str) -> Option<(String, Vec<String>)> {
    let text = line.trim();
    let rest = text.strip_prefix("modos")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let (id, rest) = rest.split_once(':')?;
    let id = id.trim();
    if id.is_empty()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return None;
    }

    let modes = modes_from_tokens(rest);
    if modes.is_empty() {
        None
    } else {
        Some((id.to_string(), modes))
    }
}

/// Faz o parsing de `câmera : <id>[:rótulo]` (probe). Não confunde com a
/// linha `câmeras : ...`.
fn parse_default_camera_line(line: &str) -> Option<String> {
    let text = line.trim();
    let rest = text.strip_prefix("câmera")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix(':')?.trim();
    let id = rest.split(':').next()?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Capacidades devolvidas pelo `camifyd --probe` (sem stream).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProbeData {
    pub cameras: Vec<Camera>,
    /// Câmera padrão usada quando o seletor está em "Automático".
    pub default_camera: Option<String>,
    /// Modos da câmera padrão.
    pub modes: Vec<String>,
    /// Modos por id de câmera.
    pub modes_by_camera: Vec<(String, Vec<String>)>,
}

/// Interpreta o bloco texto impresso por `camifyd --probe`.
pub fn parse_probe_text(text: &str) -> ProbeData {
    let mut data = ProbeData::default();

    for line in text.lines() {
        if let Some(cameras) = parse_cameras_line(line) {
            data.cameras = cameras;
            continue;
        }
        if let Some((id, modes)) = parse_camera_modes_line(line) {
            if !data.modes_by_camera.iter().any(|(known, _)| known == &id) {
                data.modes_by_camera.push((id, modes));
            }
            continue;
        }
        if let Some(modes) = parse_modes_line(line) {
            data.modes = modes;
            continue;
        }
        if let Some(id) = parse_default_camera_line(line) {
            data.default_camera = Some(id);
        }
    }

    if data.default_camera.is_none() {
        data.default_camera = data
            .modes_by_camera
            .first()
            .map(|(id, _)| id.clone());
    }

    data
}

/// Extrai o número de `/dev/videoN` (default 10).
///
/// Usado no comando de reset do v4l2loopback. Caminhos sem dígitos no final
/// caem no valor padrão.
pub fn video_nr_from_path(path: &str) -> u32 {
    let digits: String = path
        .trim()
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits.parse().unwrap_or(10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_nr() {
        assert_eq!(video_nr_from_path("/dev/video10"), 10);
        assert_eq!(video_nr_from_path("/dev/video0"), 0);
        assert_eq!(video_nr_from_path("/dev/video42"), 42);
        assert_eq!(video_nr_from_path("/dev/video"), 10);
        assert_eq!(video_nr_from_path(""), 10);
    }

    #[test]
    fn usb_devices() {
        let text = "Camify daemon 0.1.0 — Ctrl+C para encerrar\n\
                    R58M123ABC\tSAMSUNG_Android\t04e8:6860\n\
                    emulator-5554\tserial-2\t18d1:4ee7\n";
        let devices = parse_usb_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].serial, "R58M123ABC");
        assert_eq!(devices[0].model, "SAMSUNG_Android");
        assert_eq!(devices[0].label(), "SAMSUNG_Android — R58M123ABC");
        assert!(devices[0].ready());
        assert!(parse_usb_devices("").is_empty());
        assert!(parse_usb_devices("Camify daemon 0.1.0 — Ctrl+C\n").is_empty());
    }

    #[test]
    fn stats_line() {
        let line = "[stats]  29.9 fps |   25.40 Mbps | rx 1234 | decodificados 1230 | \
                    quedas 3 | idade 0 | lat p50   50.1 ms p95   70.2 ms | decode    3.20 ms | rtt   12.5 ms";
        let stats = parse_stats(line).expect("stats");
        assert_eq!(stats.fps, Some(29.9));
        assert_eq!(stats.mbps, Some(25.40));
        assert_eq!(stats.rx, Some(1234));
        assert_eq!(stats.decoded, Some(1230));
        assert_eq!(stats.drops, Some(3));
        assert_eq!(stats.p50_ms, Some(50.1));
        assert_eq!(stats.p95_ms, Some(70.2));
        assert_eq!(stats.decode_ms, Some(3.20));
        assert_eq!(stats.rtt_ms, Some(12.5));
    }

    #[test]
    fn stats_raw_sem_decode() {
        let line = "[stats]  30.0 fps |   41.50 Mbps | rx 900 | saída 900 | \
                    quedas 0 | idade 0 | lat p50    1.0 ms p95    2.0 ms | rtt      -- ms";
        let stats = parse_stats(line).expect("stats");
        assert_eq!(stats.decoded, Some(900));
        assert!(stats.decode_ms.is_none());
        assert!(stats.rtt_ms.is_none());
    }

    #[test]
    fn handshake_fields() {
        let mut handshake = Handshake::default();
        update_handshake(" câmera      : Galaxy S20 FE (back)", &mut handshake);
        update_handshake(" resolução   : 1920x1080 @ 30 fps", &mut handshake);
        update_handshake(
            " modo        : 1920x1080@30:8000:h264#qcom-hw   codec: h264 (efetivo: H.264)",
            &mut handshake,
        );
        update_handshake(" sink        : /dev/video10", &mut handshake);
        update_handshake(
            " sink formato: 1920x1080 (3110400 bytes, fixo)",
            &mut handshake,
        );
        update_handshake(
            "[link] USB 480 Mbps -> ~40 MB/s estimados",
            &mut handshake,
        );

        assert_eq!(handshake.camera, "Galaxy S20 FE (back)");
        assert_eq!(handshake.resolution, "1920x1080 @ 30 fps");
        assert_eq!(handshake.mode, "1920x1080@30:h264");
        assert_eq!(handshake.codec, "H.264");
        assert_eq!(handshake.sink, "/dev/video10");
        assert!(handshake.sink_format.starts_with("1920x1080"));
        assert!(handshake.link.contains("USB 480"));
    }

    #[test]
    fn cameras_do_handshake() {
        // Exatamente o que o camifyd imprime após o handshake do S20 FE.
        let line = " câmeras     : 0:Traseira (0),1:Frontal (1),2:Traseira (2),3:Frontal (3)";
        let cameras = parse_cameras_line(line).expect("câmeras");
        assert_eq!(cameras.len(), 4);
        assert_eq!(cameras[0].id, "0");
        assert_eq!(cameras[0].label, "Traseira (0)");
        assert_eq!(cameras[1].id, "1");
        assert_eq!(cameras[1].label, "Frontal (1)");
        assert_eq!(cameras[2].id, "2");
        assert_eq!(cameras[2].label, "Traseira (2)");
        assert_eq!(cameras[3].id, "3");
        assert_eq!(cameras[3].label, "Frontal (3)");

        // Itens sem rótulo usam o próprio id.
        let cameras = parse_cameras_line(" câmeras : 0, 1:Frontal").expect("câmeras");
        assert_eq!(cameras[0].label, "0");
        assert_eq!(cameras[1].label, "Frontal");

        assert!(parse_cameras_line(" câmera : 1 (front)").is_none());
        assert!(parse_cameras_line(" câmeras : ").is_none());
    }

    #[test]
    fn modos_normalizados() {
        let line = " modos       : 640x480@30:2000:raw#x,1920x1080@30:8000:h264#qcom-hw,\
                    1920x1080@30:8000:h264#aosp-sw,1920x1080@60:16000:hevc (4 válido(s))";
        let modes = parse_modes_line(line).expect("modes");
        assert_eq!(
            modes,
            vec![
                "640x480@30:raw",
                "1920x1080@30:h264",
                "1920x1080@60:hevc"
            ]
        );
    }

    #[test]
    fn modos_por_camera_do_probe() {
        let line = " modos 0     : 1920x1080@30:8000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))";
        let (id, modes) = parse_camera_modes_line(line).expect("modos por câmera");
        assert_eq!(id, "0");
        assert_eq!(modes, vec!["1920x1080@30:h264", "640x480@30:raw"]);

        // A linha da câmera padrão não tem id.
        assert!(parse_camera_modes_line(" modos : 640x480@30:2000:raw").is_none());
        assert!(parse_camera_modes_line(" modos 0:  ").is_none());
        assert!(parse_camera_modes_line(" modos 0 : lixo").is_none());
    }

    #[test]
    fn bloco_do_probe() {
        let text = "\
 Camify — capacidades do aparelho (probe, sem stream)
 dispositivo : SM_G986B (Android 13, sdk 33)
 câmeras     : 0:Traseira (0),1:Frontal (1)
 câmera      : 1:Frontal (1) (front)
 modos       : 1280x720@30:4000:h264#qcom-hw,640x480@30:2000:raw#x (2 válido(s))
 modos 0     : 1920x1080@30:8000:h264#qcom-hw (1 válido(s))
 modos 1     : 1280x720@30:4000:h264#qcom-hw (1 válido(s))
";
        let data = parse_probe_text(text);
        assert_eq!(data.cameras.len(), 2);
        assert_eq!(data.cameras[0].label, "Traseira (0)");
        assert_eq!(data.default_camera.as_deref(), Some("1"));
        assert_eq!(
            data.modes,
            vec!["1280x720@30:h264", "640x480@30:raw"]
        );
        assert_eq!(
            data.modes_by_camera,
            vec![
                (
                    "0".to_string(),
                    vec!["1920x1080@30:h264".to_string()]
                ),
                (
                    "1".to_string(),
                    vec!["1280x720@30:h264".to_string()]
                ),
            ]
        );
    }

    #[test]
    fn probe_sem_camera_explicita_usa_a_primeira() {
        let text = "\
 câmeras     : 0:Traseira (0)
 modos 0     : 640x480@30:2000:raw
";
        let data = parse_probe_text(text);
        assert_eq!(data.default_camera.as_deref(), Some("0"));
        assert!(data.modes.is_empty());
    }
}
