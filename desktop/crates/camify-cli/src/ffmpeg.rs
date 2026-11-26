//! Spawn do ffmpeg usado como decodificador H.264 -> NV12.
//!
//! O comando é fixo de propósito: baixo atraso, um thread de decode e saída
//! rawvideo NV12 em stdout. O stderr é herdado para que erros apareçam no
//! terminal do daemon.

use std::process::{Child, Command, Stdio};

/// Argumentos do ffmpeg (sem o programa em si).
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
pub fn spawn() -> Result<Child, String> {
    Command::new("ffmpeg")
        .args(FFMPEG_ARGS)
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

/// Encerra à força o processo do ffmpeg, se ainda estiver vivo.
pub fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}
