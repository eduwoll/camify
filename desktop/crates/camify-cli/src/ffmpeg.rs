//! Spawn do ffmpeg usado como decodificador de vídeo (H.264/HEVC/MPEG-4) ou
//! escalador de NV12 raw.
//!
//! O caminho de baixa latência continua: `low_delay`, um thread de decode e
//! saída rawvideo NV12 em stdout. Quando a resolução do celular difere do
//! sink fixo (1920x1080), adicionamos `-vf scale`; em todos os casos o filtro
//! final normaliza a faixa de cores para o sink (ver [`RANGE_TO_FULL`]).

use std::process::{Child, Command, Stdio};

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
    Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            format!(
                "não foi possível iniciar o ffmpeg: {e}. Verifique se ele está \
                 instalado e no PATH."
            )
        })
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
pub fn spawn_decode(input_format: &str, scale: Option<(u32, u32)>) -> Result<Child, String> {
    let input_format = input_format.trim().to_ascii_lowercase();
    let demuxer = demuxer_for(&input_format).ok_or_else(|| {
        format!(
            "formato de entrada ffmpeg não suportado: {input_format:?} \
             (use h264, hevc ou mpeg4)"
        )
    })?;

    let mut args: Vec<String> = FFMPEG_DECODE_ARGS.iter().map(|s| s.to_string()).collect();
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
    if let Some(pos) = args.iter().position(|arg| arg == "-an") {
        args.splice(pos..pos, ["-vf".to_string(), decode_filter(scale)]);
    }
    spawn_with(&args)
}

/// Filtro de vídeo do decode: resize/letterbox (quando necessário) e, sempre,
/// conversão de faixa limitada para completa.
fn decode_filter(scale: Option<(u32, u32)>) -> String {
    match scale {
        Some((width, height)) => format!(
            "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,{RANGE_TO_FULL}"
        ),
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
        assert!(spawn_decode("vp9", None).is_err());
        assert!(spawn_decode("", None).is_err());
    }

    #[test]
    fn decode_sempre_converte_para_faixa_completa() {
        assert!(decode_filter(None).starts_with("lutyuv="));
        assert!(decode_filter(None).contains("(val-16)*255/219"));

        let com_resize = decode_filter(Some((1920, 1080)));
        assert!(com_resize.starts_with(
            "scale=1920:1080:force_original_aspect_ratio=decrease"
        ));
        assert!(com_resize.contains(",lutyuv=y='clip((val-16)*255/219"));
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
