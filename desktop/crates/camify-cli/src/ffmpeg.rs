//! Spawn do ffmpeg usado como decodificador de vídeo (H.264/HEVC/MPEG-4) ou
//! escalador de NV12 raw.
//!
//! O caminho de baixa latência continua: `low_delay`, um thread de decode e
//! saída rawvideo NV12 em stdout. Quando a resolução do celular difere do
//! sink fixo (1920x1080), adicionamos `-vf scale`; em todos os casos o filtro
//! final normaliza a faixa de cores para o sink (ver [`RANGE_TO_FULL`]).
//!
//! Em [`Decoder::Nvdec`] o decode usa os decoders `<codec>_cuvid` do ffmpeg
//! (NVDEC). O frame volta para a memória do sistema em NV12, porque o sink
//! v4l2loopback e o filtro de faixa rodam em CPU.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};

/// Decodificador de vídeo comprimido.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Decoder {
    /// libavcodec em CPU (comportamento padrão).
    #[default]
    Cpu,
    /// NVDEC (Nvidia) via decoder `<codec>_cuvid`.
    Nvdec,
}

impl Decoder {
    /// Interpreta `cpu`/`software` ou `nvdec`/`cuda`/`nvidia`/`gpu`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "cpu" | "sw" | "software" => Ok(Self::Cpu),
            "nvdec" | "cuda" | "nvidia" | "gpu" => Ok(Self::Nvdec),
            other => Err(format!(
                "decodificador inválido: {other:?} (use cpu ou nvdec)"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Nvdec => "NVDEC (Nvidia)",
        }
    }

    pub fn is_nvdec(self) -> bool {
        matches!(self, Self::Nvdec)
    }
}

/// O sink é NV12 anunciado como faixa completa (`V4L2_COLORSPACE_SRGB`), igual
/// ao raw do Camera2. Os encoders do Android, porém, costumam emitir faixa
/// limitada (VUI `tv`, 16–235/16–240); sem esta conversão o H.264/HEVC/MPEG-4
/// chega "lavado" ao sink e o raw parece mais saturado.
///
/// Usamos `lutyuv` em vez de `scale`/`colorspace`: a conversão de faixa via
/// swscale custa ~11 ms de CPU por frame em 1080p (e a de matriz BT.709→601,
/// ~70 ms), contra ~4 ms do LUT. A matriz BT.709 do H.264 permanece como está
/// (diferença média ~1/255 em RGB no BT.601 do sink); o problema visível era a
/// faixa limitada. Se o encoder emitir full range, o LUT satura os extremos.
const RANGE_TO_FULL: &str = "lutyuv=y='clip((val-16)*255/219,0,255)':u='clip((val-128)*255/224+128,0,255)':v='clip((val-128)*255/224+128,0,255)'";

/// Argumentos base do decoder, sem o `-f <codec>` de entrada.
const FFMPEG_DECODE_ARGS: &[&str] = &[
    "-hide_banner",
    "-loglevel",
    "error",
    // `-fflags nobuffer` foi removido: com H.264 ele descarta quase todos os
    // frames. O baixo atraso vem de low_delay + um único thread de decode.
    "-flags",
    "low_delay",
    "-probesize",
    "32k",
    "-analyzeduration",
    "0",
    "-threads",
    "1",
    "-i",
    "pipe:0",
    "-an",
    // Sem isso o muxer rawvideo faz CFR e, com MPEG-4, para após 3 frames.
    "-fps_mode",
    "passthrough",
    "-pix_fmt",
    "nv12",
    "-f",
    "rawvideo",
    "pipe:1",
];

/// Inicia o ffmpeg com stdin/stdout conectados a pipes.
fn spawn_with(args: &[String]) -> Result<Child, String> {
    let mut child = Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "não foi possível iniciar o ffmpeg: {e}. Verifique se ele está \
                 instalado e no PATH."
            )
        })?;

    // O cuvid entrega DTS fora de ordem (o frame ainda sai na ordem certa) e
    // o muxer rawvideo imprime um aviso por frame. Filtra só esse aviso para
    // não inundar o log da GUI/sessão; os demais erros continuam visíveis.
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("ffmpeg-stderr".to_string())
            .spawn(move || filter_stderr(stderr));
    }
    Ok(child)
}

fn filter_stderr<R: Read>(stream: R) {
    let mut suppressed = 0u64;
    for line in BufReader::new(stream).lines() {
        match line {
            Ok(text) if text.contains("non monotonically increasing dts") => {
                suppressed += 1;
            }
            Ok(text) => eprintln!("{text}"),
            Err(_) => break,
        }
    }
    if suppressed > 0 {
        eprintln!(
            "[ffmpeg] {suppressed} aviso(s) de DTS fora de ordem suprimido(s) (NVDEC)"
        );
    }
}

/// Demuxer de entrada do ffmpeg para o formato pedido.
///
/// O demuxer de MPEG-4 Part 2 em fluxo elementar no ffmpeg se chama `m4v`;
/// aceitamos `mpeg4` como apelido para manter a nomenclatura do protocolo.
fn demuxer_for(input_format: &str) -> Option<&'static str> {
    match input_format.to_ascii_lowercase().as_str() {
        "h264" => Some("h264"),
        "hevc" => Some("hevc"),
        "mpeg4" | "m4v" => Some("m4v"),
        _ => None,
    }
}

/// Decodifica `input_format` (`h264`, `hevc` ou `mpeg4`) para NV12 e,
/// opcionalmente, escala para `scale`.
pub fn spawn_decode(
    input_format: &str,
    scale: Option<(u32, u32)>,
    decoder: Decoder,
    fps: u32,
) -> Result<Child, String> {
    let args = decode_args(input_format, scale, decoder, fps)?;
    spawn_with(&args)
}

/// Monta os argumentos do ffmpeg de decode (separado para testes).
fn decode_args(
    input_format: &str,
    scale: Option<(u32, u32)>,
    decoder: Decoder,
    fps: u32,
) -> Result<Vec<String>, String> {
    let input_format = input_format.trim().to_ascii_lowercase();
    let demuxer = demuxer_for(&input_format).ok_or_else(|| {
        format!(
            "formato de entrada ffmpeg não suportado: {input_format:?} \
             (use h264, hevc ou mpeg4)"
        )
    })?;

    let mut args: Vec<String> = FFMPEG_DECODE_ARGS.iter().map(|s| s.to_string()).collect();

    // Em fps alto o decode em CPU precisa de mais threads para acompanhar a
    // chegada dos frames. O NVDEC já usa a GPU e fica em 1 thread.
    let threads = if decoder.is_nvdec() {
        "1"
    } else if fps > 120 {
        "4"
    } else if fps > 60 {
        "2"
    } else {
        "1"
    };
    if let Some(pos) = args.iter().position(|arg| arg == "-threads") {
        if pos + 1 < args.len() {
            args[pos + 1] = threads.to_string();
        }
    }
    // O demuxer m4v em pipe vivo não lida bem com probesize/analyzeduration
    // agressivos (a sessão para após 2 frames). Para MPEG-4, deixe o ffmpeg
    // probar naturalmente.
    if demuxer == "m4v" {
        let mut i = 0;
        while i + 1 < args.len() {
            if args[i] == "-probesize" || args[i] == "-analyzeduration" {
                args.drain(i..i + 2);
            } else {
                i += 1;
            }
        }
    }
    // Insere `-f <demuxer>` imediatamente antes do `-i pipe:0`.
    if let Some(pos) = args.iter().position(|arg| arg == "-i") {
        args.splice(pos..pos, ["-f".to_string(), demuxer.to_string()]);
    }
    if decoder.is_nvdec() {
        let cuvid = cuvid_decoder(demuxer).ok_or_else(|| {
            format!("NVDEC não tem decoder para {input_format:?}")
        })?;
        if let Some(pos) = args.iter().position(|arg| arg == "-i") {
            args.splice(pos..pos, ["-c:v".to_string(), cuvid.to_string()]);
        }
    }
    if let Some(pos) = args.iter().position(|arg| arg == "-an") {
        args.splice(pos..pos, ["-vf".to_string(), decode_filter(scale, fps)]);
    }
    Ok(args)
}

/// Decoder NVDEC (`cuvid`) correspondente ao demuxer de entrada.
fn cuvid_decoder(demuxer: &str) -> Option<&'static str> {
    match demuxer {
        "h264" => Some("h264_cuvid"),
        "hevc" => Some("hevc_cuvid"),
        "m4v" => Some("mpeg4_cuvid"),
        _ => None,
    }
}

/// Filtro de vídeo do decode: resize/letterbox (quando necessário) e, sempre,
/// conversão de faixa limitada para completa.
///
/// Em fps acima de 60 o upscale usa bilinear rápido: o custo do `scale` entra
/// no caminho crítico e a diferença visual é pequena para webcam.
fn decode_filter(scale: Option<(u32, u32)>, fps: u32) -> String {
    match scale {
        Some((width, height)) => {
            let flags = if fps > 60 { ":flags=fast_bilinear" } else { "" };
            format!(
                "scale={width}:{height}:force_original_aspect_ratio=decrease{flags},pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,{RANGE_TO_FULL}"
            )
        }
        None => RANGE_TO_FULL.to_string(),
    }
}

/// Escala NV12 raw para o formato fixo do sink, sem decode.
pub fn spawn_raw_scale(
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    fps: u32,
) -> Result<Child, String> {
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "nv12".into(),
        "-video_size".into(),
        format!("{src_width}x{src_height}"),
        "-framerate".into(),
        fps.to_string(),
        "-i".into(),
        "pipe:0".into(),
        "-vf".into(),
        format!("scale={dst_width}:{dst_height}:force_original_aspect_ratio=decrease,pad={dst_width}:{dst_height}:(ow-iw)/2:(oh-ih)/2"),
        "-pix_fmt".into(),
        "nv12".into(),
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
    ];
    spawn_with(&args)
}

/// Encerra à força o processo do ffmpeg, se ainda estiver vivo.
pub fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejeita_formato_de_entrada_desconhecido() {
        assert!(decode_args("vp9", None, Decoder::Cpu, 30).is_err());
        assert!(decode_args("", None, Decoder::Cpu, 30).is_err());
    }

    #[test]
    fn decodificador_por_nome() {
        assert_eq!(Decoder::parse("cpu").unwrap(), Decoder::Cpu);
        assert_eq!(Decoder::parse(" NVDEC ").unwrap(), Decoder::Nvdec);
        assert_eq!(Decoder::parse("cuda").unwrap(), Decoder::Nvdec);
        assert!(Decoder::parse("vaapi").is_err());
    }

    #[test]
    fn nvdec_escolhe_o_cuvid_do_codec() {
        for (format, cuvid) in [
            ("h264", "h264_cuvid"),
            ("hevc", "hevc_cuvid"),
            ("mpeg4", "mpeg4_cuvid"),
        ] {
            let args = decode_args(format, None, Decoder::Nvdec, 30).expect("args");
            let pos = args.iter().position(|arg| arg == "-c:v").expect("-c:v");
            assert_eq!(args[pos + 1], cuvid);
            let input = args.iter().position(|arg| arg == "-i").expect("-i");
            assert!(pos < input, "o decoder precisa vir antes do -i");
        }
    }

    #[test]
    fn cpu_nao_usa_cuvid() {
        let args = decode_args("h264", Some((1920, 1080)), Decoder::Cpu, 30).expect("args");
        assert!(!args.iter().any(|arg| arg == "-c:v"));
        assert!(!args.iter().any(|arg| arg.ends_with("_cuvid")));
        assert!(args.iter().any(|arg| arg == "-vf"));
    }

    #[test]
    fn decode_sempre_converte_para_faixa_completa() {
        assert!(decode_filter(None, 30).starts_with("lutyuv="));
        assert!(decode_filter(None, 30).contains("(val-16)*255/219"));

        let com_resize = decode_filter(Some((1920, 1080)), 30);
        assert!(com_resize.starts_with(
            "scale=1920:1080:force_original_aspect_ratio=decrease"
        ));
        assert!(com_resize.contains(",lutyuv=y='clip((val-16)*255/219"));
    }

    #[test]
    fn fps_alto_usa_mais_threads_e_scale_rapido() {
        let args = decode_args("h264", Some((1920, 1080)), Decoder::Cpu, 120).expect("args");
        let pos = args.iter().position(|arg| arg == "-threads").expect("-threads");
        assert_eq!(args[pos + 1], "2");
        assert!(args.iter().any(|arg| arg.contains("flags=fast_bilinear")));

        // Em 30 fps continua 1 thread e scale padrão.
        let args = decode_args("h264", Some((1920, 1080)), Decoder::Cpu, 30).expect("args");
        let pos = args.iter().position(|arg| arg == "-threads").expect("-threads");
        assert_eq!(args[pos + 1], "1");
        assert!(!args.iter().any(|arg| arg.contains("fast_bilinear")));

        // 240 fps usa 4 threads em CPU.
        let args = decode_args("h264", Some((1920, 1080)), Decoder::Cpu, 240).expect("args");
        let pos = args.iter().position(|arg| arg == "-threads").expect("-threads");
        assert_eq!(args[pos + 1], "4");
    }

    #[test]
    fn demuxer_de_mpeg4_usa_m4v() {
        assert_eq!(demuxer_for("h264"), Some("h264"));
        assert_eq!(demuxer_for("HEVC"), Some("hevc"));
        assert_eq!(demuxer_for("mpeg4"), Some("m4v"));
        assert_eq!(demuxer_for("m4v"), Some("m4v"));
        assert_eq!(demuxer_for("vp9"), None);
    }
}
