//! Parsing manual dos argumentos de linha de comando (sem clap etc.).

use crate::ffmpeg::Decoder;

/// Porta TCP local da ponte AOA (`camifyd` escuta; a sessão conecta).
pub const DEFAULT_PORT: u16 = 5000;

/// Dispositivo v4l2loopback padrão.
pub const DEFAULT_V4L2: &str = "/dev/video10";

/// Texto de ajuda exibido por `--help`.
pub const USAGE: &str = "\
camifyd — daemon desktop do Camify

Recebe H.264, HEVC, MPEG-4 ou NV12 raw do app Android pelo AOA (USB bulk
direto) ou por TCP no Wi-Fi, decodifica o vídeo comprimido com ffmpeg quando
necessário e publica NV12 em um dispositivo v4l2loopback (câmera virtual).

USO:
    camifyd [OPÇÕES]

OPÇÕES:
    --port <PORTA>     Porta TCP (ponte AOA local / app no Wi-Fi; padrão: 5000)
    --v4l2 <DISPOSITIVO>
                       Sink v4l2loopback (padrão: /dev/video10)
    --device <SERIAL>  Serial USB do aparelho (ex.: R58M123ABC)
    --host <IP>        Wi-Fi: IP do aparelho (TCP direto na porta 5000)
    --list-usb         Lista aparelhos USB que suportam AOA
    --reset-usb        Reseta um aparelho preso em AOA (volta ao USB normal)
    --probe            Consulta câmeras e modos sem iniciar o stream
    --control          Mantém o AOA aberto e serve sessões locais (GUI)
    --attach           Sessão num --control ativo (envia start e transmite)
    --dry-run          Processa e descarta os frames (não abre o v4l2)
    --decode-always    Decodifica mesmo sem consumidor no /dev/videoN
    --decoder <MODO>   Decodificador de vídeo: cpu (padrão) ou nvdec (Nvidia)
    --camera <ID>      Escolhe a câmera pelo id do Camera2 (ex.: 0, 1)
    --mode <ID>        Inicia no modo específico (ex.:
                       640x480@30:raw ou 1920x1080@30:h264)
    -h, --help         Mostra esta ajuda

EXEMPLOS:
    camifyd
    camifyd --v4l2 /dev/video10 --device R58M123ABC
    camifyd --mode 640x480@30:raw --dry-run
    camifyd --decoder nvdec --mode 1920x1080@30:h264
    camifyd --probe --device R58M123ABC
    camifyd --host 192.168.0.42
    camifyd --probe --host 192.168.0.42
    camifyd --list-usb

O módulo v4l2loopback não é carregado automaticamente. Se o dispositivo
não existir, rode:
    ./scripts/v4l2loopback.sh

";
/// Argumentos efetivos do daemon.
#[derive(Debug, Clone)]
pub struct Args {
    pub port: u16,
    pub v4l2: String,
    pub dry_run: bool,
    /// Decodifica sempre, mesmo sem nenhum processo lendo o `/dev/videoN`.
    pub decode_always: bool,
    pub probe: bool,
    pub list_usb: bool,
    pub reset_usb: bool,
    pub control: bool,
    pub attach: bool,
    pub camera: Option<String>,
    pub mode: Option<String>,
    pub device: Option<String>,
    /// IP/nome do aparelho no modo Wi-Fi (TCP direto, sem AOA).
    pub host: Option<String>,
    pub decoder: Decoder,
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
        decode_always: false,
        probe: false,
        list_usb: false,
        reset_usb: false,
        control: false,
        attach: false,
        camera: None,
        mode: None,
        device: None,
        host: None,
        decoder: Decoder::Cpu,
    };

    let mut i = 0usize;
    while i < raw.len() {
        let arg = raw[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--dry-run" => args.dry_run = true,
            "--decode-always" => args.decode_always = true,
            "--probe" => args.probe = true,
            "--list-usb" => args.list_usb = true,
            "--reset-usb" => args.reset_usb = true,
            "--control" => args.control = true,
            "--attach" => args.attach = true,
            "--decoder" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--decoder exige cpu ou nvdec".to_string())?;
                args.decoder = Decoder::parse(value)?;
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
            "--host" => {
                i += 1;
                let value = raw
                    .get(i)
                    .ok_or_else(|| "--host exige um IP (ex.: 192.168.0.42)".to_string())?;
                args.host = Some(parse_host(value)?);
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--port=") {
                    args.port = parse_port(value)?;
                } else if let Some(value) = arg.strip_prefix("--v4l2=") {
                    args.v4l2 = parse_v4l2(value)?;
                } else if let Some(value) = arg.strip_prefix("--device=") {
                    args.device = Some(parse_device(value)?);
                } else if let Some(value) = arg.strip_prefix("--host=") {
                    args.host = Some(parse_host(value)?);
                } else if let Some(value) = arg.strip_prefix("--camera=") {
                    args.camera = Some(parse_camera(value)?);
                } else if let Some(value) = arg.strip_prefix("--decoder=") {
                    args.decoder = Decoder::parse(value)?;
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

fn parse_host(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("--host exige um IP ou nome não vazio".to_string());
    }
    if value.chars().any(char::is_whitespace) {
        return Err(format!("--host inválido: {value:?}"));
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
        assert!(!args.decode_always);
        assert!(!args.probe);
        assert!(!args.list_usb);
        assert!(!args.reset_usb);
        assert!(!args.control);
        assert!(!args.attach);
        assert!(args.camera.is_none());
        assert!(args.mode.is_none());
        assert!(args.device.is_none());
        assert!(args.host.is_none());
        assert_eq!(args.decoder, Decoder::Cpu);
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
            "--host=192.168.0.42",
            "--camera=1",
            "--dry-run",
            "--decode-always",
            "--probe",
            "--list-usb",
            "--reset-usb",
            "--control",
            "--attach",
            "--decoder=nvdec",
        ]);
        assert_eq!(args.port, 6000);
        assert_eq!(args.v4l2, "/dev/video11");
        assert_eq!(args.device.as_deref(), Some("ABC"));
        assert_eq!(args.host.as_deref(), Some("192.168.0.42"));
        assert_eq!(args.camera.as_deref(), Some("1"));
        assert!(args.dry_run);
        assert!(args.decode_always);
        assert!(args.probe);
        assert!(args.list_usb);
        assert!(args.reset_usb);
        assert!(args.control);
        assert!(args.attach);
        assert_eq!(args.decoder, Decoder::Nvdec);
    }

    #[test]
    fn probe_sem_stream() {
        let args = parse_ok(&["--probe", "--device", "ABC"]);
        assert!(args.probe);
        assert_eq!(args.device.as_deref(), Some("ABC"));
        assert!(!args.dry_run);
    }

    #[test]
    fn host_wifi_aceita_ip() {
        let args = parse_ok(&["--host", "192.168.0.42", "--probe"]);
        assert_eq!(args.host.as_deref(), Some("192.168.0.42"));
        assert!(args.probe);
        assert!(!args.control);
        assert!(!args.attach);
    }

    #[test]
    fn rejeita_invalidos() {
        assert!(parse(vec!["--port".into()]).is_err());
        assert!(parse(vec!["--port".into(), "0".into()]).is_err());
        assert!(parse(vec!["--port".into(), "abc".into()]).is_err());
        assert!(parse(vec!["--v4l2".into(), "".into()]).is_err());
        assert!(parse(vec!["--camera".into()]).is_err());
        assert!(parse(vec!["--decoder".into()]).is_err());
        assert!(parse(vec!["--decoder".into(), "vaapi".into()]).is_err());
        assert!(parse(vec!["--camera".into(), "  ".into()]).is_err());
        assert!(parse(vec!["--host".into()]).is_err());
        assert!(parse(vec!["--host".into(), "  ".into()]).is_err());
        assert!(parse(vec!["--host".into(), "a b".into()]).is_err());
        assert!(parse(vec!["--launch".into()]).is_err());
        assert!(parse(vec!["--transport=aoa".into()]).is_err());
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
