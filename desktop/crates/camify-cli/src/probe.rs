//! Probe de capacidades: consulta câmeras e modos sem iniciar o stream.
//!
//! O host escuta em `127.0.0.1:<porta>` e expõe a porta ao aparelho com
//! `adb reverse`. O app recebe o extra `probePort`, conecta como cliente e
//! envia um handshake marcado com `probe=1`; nada de câmera/encoder é aberto.
//! Ao terminar (ou falhar), o reverse é removido.

use std::io::{BufReader, ErrorKind};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::args::Args;
use crate::handshake::{self, Handshake, StreamMode};
use crate::{adb, signals, util};

/// Tempo máximo para o app conectar depois do `am start`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Espera entre tentativas de accept (mantém Ctrl+C responsivo).
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// Timeout para ler o handshake do app.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Porta do probe: ao lado da porta do stream, para não conflitar com o
/// `ServerSocket` do app quando ele já está transmitindo. Portas baixas
/// (< 1024) exigem privilégio no host, então caem na 5001.
pub fn probe_port(port: u16) -> u16 {
    match port.checked_add(1) {
        Some(next) if next >= 1024 => next,
        _ => 5001,
    }
}

/// Executa o probe e imprime as capacidades no formato que a GUI entende.
pub fn run(args: &Args) -> Result<(), String> {
    let state = adb::state(&args.device)?;
    match args.device.as_deref() {
        Some(serial) => println!("[probe] adb: estado {state} (serial {serial})"),
        None => println!("[probe] adb: estado {state}"),
    }

    let port = probe_port(args.port);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("não foi possível escutar em 127.0.0.1:{port}: {e}"))?;
    println!("[probe] aguardando o app em 127.0.0.1:{port} (adb reverse)");

    adb::reverse(&args.device, port)?;
    let result = collect(args, &listener, port);
    if let Err(err) = adb::remove_reverse(&args.device, port) {
        eprintln!("[probe] aviso: falha ao remover `adb reverse`: {err}");
    }
    result
}

fn collect(args: &Args, listener: &TcpListener, port: u16) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("não foi possível configurar o listener do probe: {e}"))?;

    adb::launch_probe(&args.device, port)?;

    let stream = accept(listener)?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|e| format!("não foi possível configurar o timeout do probe: {e}"))?;

    let mut reader = BufReader::new(stream);
    let handshake = handshake::read(&mut reader)
        .map_err(|e| format!("falha no handshake do probe: {e}"))?;

    if handshake.field("probe") != Some("1") {
        return Err(
            "handshake recebido não é de probe (campo `probe=1` ausente); \
             o APK instalado está atualizado?"
                .to_string(),
        );
    }

    print_capabilities(&handshake);
    Ok(())
}

fn accept(listener: &TcpListener) -> Result<TcpStream, String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, addr)) => {
                println!("[probe] app conectado de {addr}");
                return Ok(stream);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if signals::requested() {
                    return Err("encerrado por sinal".to_string());
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "tempo esgotado ({} s) aguardando o probe do app. \
                         O app Camify está instalado e atualizado?",
                        CONNECT_TIMEOUT.as_secs()
                    ));
                }
                util::sleep_interruptible(ACCEPT_POLL, None);
            }
            Err(err) => return Err(format!("falha ao aceitar a conexão do probe: {err}")),
        }
    }
}

/// Imprime um bloco `chave : valor` que o `parse.rs` da GUI reconhece.
///
/// `modos` (sem id) é a câmera padrão; `modos <id>` cobre as demais.
fn print_capabilities(handshake: &Handshake) {
    let show = |key: &str| handshake.field(key).unwrap_or("?");
    let cameras = show("cameras");
    let default_id = show("camera");
    let border = "─".repeat(60);

    println!("\n{border}");
    println!(" Camify — capacidades do aparelho (probe, sem stream)");
    println!("{border}");
    println!(
        " dispositivo : {} (Android {}, sdk {})",
        show("device"),
        show("android"),
        show("sdk")
    );
    println!(" câmeras     : {cameras}");
    if default_id != "?" {
        let label = camera_label(cameras, default_id).unwrap_or(default_id);
        println!(" câmera      : {default_id}:{label} ({})", show("facing"));
    }

    print_modes("modos", handshake.field("modes").unwrap_or(""));
    for token in cameras.split(',') {
        let id = token.split(':').next().map(str::trim).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        if let Some(modes) = handshake.field(&format!("modes.{id}")) {
            print_modes(&format!("modos {id}"), modes);
        }
    }
    println!("{border}\n");
}

/// Rótulo da câmera a partir de `cameras=ID:RÓTULO,...`.
fn camera_label<'a>(cameras: &'a str, id: &str) -> Option<&'a str> {
    cameras.split(',').find_map(|token| {
        let (token_id, label) = token.trim().split_once(':')?;
        (token_id.trim() == id && !label.trim().is_empty()).then_some(label.trim())
    })
}

fn print_modes(key: &str, modes: &str) {
    let count = modes
        .split(',')
        .filter(|token| StreamMode::parse(token).is_some())
        .count();
    println!(" {key} : {modes} ({count} válido(s))");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porta_do_probe_fica_ao_lado_da_porta_do_stream() {
        assert_eq!(probe_port(5000), 5001);
        assert_eq!(probe_port(65534), 65535);
        assert_eq!(probe_port(65535), 5001);
        assert_eq!(probe_port(80), 5001);
    }

    #[test]
    fn rotulo_da_camera() {
        let cameras = "0:Traseira (0),1:Frontal (1)";
        assert_eq!(camera_label(cameras, "0"), Some("Traseira (0)"));
        assert_eq!(camera_label(cameras, "1"), Some("Frontal (1)"));
        assert_eq!(camera_label(cameras, "2"), None);
    }
}
