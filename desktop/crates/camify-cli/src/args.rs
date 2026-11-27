//! Parsing manual dos argumentos de linha de comando (sem clap etc.).

/// Porta TCP local padrão do `adb forward`.
pub const DEFAULT_PORT: u16 = 5000;

/// Dispositivo v4l2loopback padrão.
pub const DEFAULT_V4L2: &str = "/dev/video10";

/// Texto de ajuda exibido por `--help`.
pub const USAGE: &str = "\
camifyd — daemon desktop do Camify

Recebe H.264, HEVC, MPEG-4 ou NV12 raw do app Android via `adb forward`,
decodifica o vídeo comprimido com ffmpeg quando necessário e publica NV12
em um dispositivo v4l2loopback (câmera virtual).

USO:
    camifyd [OPÇÕES]

OPÇÕES:
    --port <PORTA>     Porta TCP local e remota (padrão: 5000)
    --v4l2 <DISPOSITIVO>
                       Sink v4l2loopback (padrão: /dev/video10)
    --device <SERIAL>  Serial do aparelho para `adb -s <SERIAL>`
    --probe            Consulta câmeras e modos sem iniciar o stream
    --transport <MODO> adb (padrão) ou aoa (USB bulk direto)
    --dry-run          Processa e descarta os frames (não abre o v4l2)
    --launch           Inicia o app Camify no celular com autostart
    --camera <ID>      Escolhe a câmera pelo id do Camera2 (ex.: 0, 1)
    --mode <ID>        Reinicia o app num modo específico (ex.:
                       640x480@30:raw ou 1920x1080@30:h264)
    -h, --help         Mostra esta ajuda

EXEMPLOS:
    camifyd
    camifyd --v4l2 /dev/video10 --device R58M123ABC
    camifyd --launch --dry-run
    camifyd --mode 640x480@30:raw --dry-run
    camifyd --probe --device R58M123ABC
    camifyd --transport aoa --dry-run

O módulo v4l2loopback não é carregado automaticamente. Se o dispositivo
não existir, rode:
    ./scripts/v4l2loopback.sh

";
/// Transporte do vídeo entre o aparelho e o daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// TCP sobre `adb forward` (padrão).
    Adb,
    /// USB bulk direto no modo Android Open Accessory.
    Aoa,
}

impl Transport {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "adb" => Some(Self::Adb),
            "aoa" => Some(Self::Aoa),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Adb => "ADB",
            Self::Aoa => "AOA",
        }
    }
}

/// Argumentos efetivos do daemon.
#[derive(Debug, Clone)]
pub struct Args {
    pub port: u16,
    pub v4l2: String,
    pub dry_run: bool,
    pub launch: bool,
    pub probe: bool,
    pub transport: Transport,
    pub camera: Option<String>,
    pub mode: Option<String>,
    pub device: Option<String>,
}

/// Resultado do parsing: executar ou apenas mostrar a ajuda.
#[derive(Debug)]
pub enum ParseOutcome {
    Run(Args),
    Help,
}

/// Faz o parsing de `raw` (sem o nome do executável).
pub fn parse(raw: Vec<String>) -> Result<ParseOutcome, String> {
    let mut args = Args {
        port: DEFAULT_PORT,
        v4l2: DEFAULT_V4L2.to_string(),
        dry_run: false,
        launch: false,
        probe: false,
        transport: Transport::Adb,
        camera: None,
        mode: None,
        device: None,
    };

    let mut i = 0usize;
    while i < raw.len() {
        let arg = raw[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--dry-run" => args.dry_run = true,
            "--launch" => args.launch = true,
            "--probe" => args.probe = true,
            "--transport" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--transport exige adb ou aoa".to_string())?;
                args.transport = Transport::parse(value)
                    .ok_or_else(|| format!("transporte inválido: {value:?} (use adb ou aoa)"))?;
            }
            "--camera" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--camera exige um id (ex.: 0, 1)".to_string())?;
                args.camera = Some(parse_camera(value)?);
            }
            "--mode" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--mode exige um identificador (ex.: 640x480@30:raw)".to_string())?;
                if value.trim().is_empty() {
                    return Err("--mode não pode ser vazio".to_string());
                }
                args.mode = Some(value.clone());
            }
            "--port" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--port exige um valor".to_string())?;
                args.port = parse_port(value)?;
            }
            "--v4l2" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--v4l2 exige um caminho".to_string())?;
                args.v4l2 = parse_v4l2(value)?;
            }
            "--device" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--device exige um serial".to_string())?;
                args.device = Some(parse_device(value)?);
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--port=") {
                    args.port = parse_port(value)?;
                } else if let Some(value) = arg.strip_prefix("--v4l2=") {
                    args.v4l2 = parse_v4l2(value)?;
                } else if let Some(value) = arg.strip_prefix("--device=") {
                    args.device = Some(parse_device(value)?);
                } else if let Some(value) = arg.strip_prefix("--camera=") {
                    args.camera = Some(parse_camera(value)?);
                } else if let Some(value) = arg.strip_prefix("--transport=") {
                    args.transport = Transport::parse(value).ok_or_else(|| {
                        format!("transporte inválido: {value:?} (use adb ou aoa)")
                    })?;
                } else if arg.starts_with('-') {
                    return Err(format!("opção desconhecida: {arg}"));
                } else {
                    return Err(format!("argumento inesperado: {arg}"));
                }
            }
        }
        i += 1;
    }

    Ok(ParseOutcome::Run(args))
}

fn parse_port(value: &str) -> Result<u16, String> {
    let port: u16 = value
        .trim()
        .parse()
        .map_err(|_| format!("porta inválida: {value:?} (use 1..=65535)"))?;
    if port == 0 {
        return Err("porta inválida: 0".to_string());
    }
    Ok(port)
}

fn parse_v4l2(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("--v4l2 exige um caminho não vazio".to_string());
    }
    Ok(value.to_string())
}

fn parse_device(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("--device exige um serial não vazio".to_string());
    }
    Ok(value.to_string())
}

fn parse_camera(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("--camera exige um id não vazio".to_string());
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(items: &[&str]) -> Args {
        match parse(items.iter().map(|s| s.to_string()).collect()) {
            Ok(ParseOutcome::Run(args)) => args,
            other => panic!("esperava Run, veio {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let args = parse_ok(&[]);
        assert_eq!(args.port, 5000);
        assert_eq!(args.v4l2, "/dev/video10");
        assert!(!args.dry_run);
        assert!(!args.launch);
        assert!(!args.probe);
        assert_eq!(args.transport, Transport::Adb);
        assert!(args.camera.is_none());
        assert!(args.mode.is_none());
        assert!(args.device.is_none());
    }

    #[test]
    fn mode_aceita_id_com_codec() {
        let args = parse_ok(&["--mode", "640x480@30:raw"]);
        assert_eq!(args.mode.as_deref(), Some("640x480@30:raw"));
        assert!(parse(vec!["--mode".into()]).is_err());
        assert!(parse(vec!["--mode".into(), "  ".into()]).is_err());
    }

    #[test]
    fn valores_com_igual_e_espaco() {
        let args = parse_ok(&[
            "--port=6000",
            "--v4l2",
            "/dev/video11",
            "--device=ABC",
            "--camera=1",
            "--dry-run",
            "--launch",
            "--probe",
            "--transport=aoa",
        ]);
        assert_eq!(args.port, 6000);
        assert_eq!(args.v4l2, "/dev/video11");
        assert_eq!(args.device.as_deref(), Some("ABC"));
        assert_eq!(args.camera.as_deref(), Some("1"));
        assert!(args.dry_run);
        assert!(args.launch);
        assert!(args.probe);
        assert_eq!(args.transport, Transport::Aoa);
    }

    #[test]
    fn transporte_por_espaco_e_invalido() {
        let args = parse_ok(&["--transport", "AOA"]);
        assert_eq!(args.transport, Transport::Aoa);
        assert!(parse(vec!["--transport".into()]).is_err());
        assert!(parse(vec!["--transport".into(), "usb".into()]).is_err());
        assert!(parse(vec!["--transport=usb".into()]).is_err());
    }

    #[test]
    fn probe_sem_stream() {
        let args = parse_ok(&["--probe", "--device", "ABC"]);
        assert!(args.probe);
        assert_eq!(args.device.as_deref(), Some("ABC"));
        assert!(!args.launch);
        assert!(!args.dry_run);
    }

    #[test]
    fn rejeita_invalidos() {
        assert!(parse(vec!["--port".into()]).is_err());
        assert!(parse(vec!["--port".into(), "0".into()]).is_err());
        assert!(parse(vec!["--port".into(), "abc".into()]).is_err());
        assert!(parse(vec!["--v4l2".into(), "".into()]).is_err());
        assert!(parse(vec!["--camera".into()]).is_err());
        assert!(parse(vec!["--camera".into(), "  ".into()]).is_err());
        assert!(parse(vec!["--desconhecida".into()]).is_err());
        assert!(parse(vec!["sobrando".into()]).is_err());
    }

    #[test]
    fn ajuda() {
        assert!(matches!(
            parse(vec!["--help".into()]),
            Ok(ParseOutcome::Help)
        ));
    }
}
