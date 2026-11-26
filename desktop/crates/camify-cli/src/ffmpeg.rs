//! Spawn do ffmpeg usado como decodificador H.264 ou escalador de NV12 raw.
//!
//! O caminho de baixa latência continua: `low_delay`, um thread de decode e
//! saída rawvideo NV12 em stdout. Quando a resolução do celular difere do
//! sink fixo (1920x1080), adicionamos apenas `-vf scale`.

use std::process::{Child, Command, Stdio};

/// Argumentos base do decoder H.264 (sem o programa em si).
pub const FFMPEG_ARGS: &[&str] = &[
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
    "-f",
    "h264",
    "-i",
    "pipe:0",
    "-an",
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

/// Decodifica H.264 para NV12 e, opcionalmente, escala para `scale`.
pub fn spawn_decode(scale: Option<(u32, u32)>) -> Result<Child, String> {
    let mut args: Vec<String> = FFMPEG_ARGS.iter().map(|s| s.to_string()).collect();
    if let Some((width, height)) = scale {
        if let Some(pos) = args.iter().position(|arg| arg == "-an") {
            args.splice(
                pos..pos,
                ["-vf".to_string(), format!("scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2")],
            );
        }
    }
    spawn_with(&args)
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
