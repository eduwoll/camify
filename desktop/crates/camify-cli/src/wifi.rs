//! Transporte Wi-Fi: TCP direto entre o daemon e o app Android.
//!
//! No modo Wi-Fi o app abre um `ServerSocket` na porta do protocolo (5000)
//! e espera uma conexão. Cada conexão é autônoma:
//!
//! - `probe\n`: o app responde com o handshake de capacidades e fecha;
//! - `start camera=… mode=…\n`: o app inicia a captura e envia o handshake da
//!   sessão seguido dos frames binários pela mesma conexão.
//!
//! Não há ponte local nem AOA: o `session.rs` usa o socket diretamente.

use std::io::{BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::args::Args;
use crate::handshake;

/// Tentativa de conexão TCP com o aparelho.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Tempo máximo para o app devolver o handshake de capacidades.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Abre uma conexão TCP com o aparelho (`host:port`).
pub fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("host Wi-Fi vazio".to_string());
    }

    let target = format!("{host}:{port}");
    let addrs = target
        .to_socket_addrs()
        .map_err(|err| format!("não foi possível resolver {target}: {err}"))?;

    let mut last_error = String::from("nenhum endereço resolvido");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream
                    .set_nodelay(true)
                    .map_err(|err| format!("não foi possível ativar TCP_NODELAY: {err}"))?;
                println!("[wifi] conectado em {addr}");
                return Ok(stream);
            }
            Err(err) => last_error = format!("{addr}: {err}"),
        }
    }

    Err(format!(
        "não foi possível conectar em {target} (Wi-Fi): {last_error}. \
         Confira o IP mostrado no app e se o celular está na mesma rede."
    ))
}

/// Conecta e envia o comando `start` da sessão Wi-Fi.
pub fn connect_and_start(args: &Args) -> Result<TcpStream, String> {
    let host = args
        .host
        .as_deref()
        .ok_or_else(|| "sessão Wi-Fi sem --host".to_string())?;
    let mut stream = connect(host, args.port)?;

    let camera = args.camera.as_deref().unwrap_or("");
    let mode = args.mode.as_deref().unwrap_or("");
    let start = format!("start camera={camera} mode={mode}\n");
    stream
        .write_all(start.as_bytes())
        .map_err(|err| format!("não foi possível enviar o comando start: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("não foi possível enviar o comando start: {err}"))?;

    Ok(stream)
}

/// Probe de capacidades pelo Wi-Fi: sem câmera/stream.
pub fn probe(args: &Args) -> Result<(), String> {
    let host = args
        .host
        .as_deref()
        .ok_or_else(|| "probe Wi-Fi sem --host".to_string())?;
    let mut stream = connect(host, args.port)?;
    stream
        .set_read_timeout(Some(PROBE_TIMEOUT))
        .map_err(|err| format!("não foi possível configurar o timeout do probe: {err}"))?;

    stream
        .write_all(b"probe\n")
        .map_err(|err| format!("não foi possível enviar o probe: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("não foi possível enviar o probe: {err}"))?;

    let mut reader = BufReader::new(stream);
    let handshake = handshake::read(&mut reader)
        .map_err(|err| format!("falha no handshake do probe Wi-Fi: {err}"))?;
    if handshake.field("probe") != Some("1") {
        return Err("handshake recebido não é de probe (o APK está atualizado?)".to_string());
    }

    println!("[wifi] capacidades de {host}:{}", args.port);
    crate::probe::print_capabilities(&handshake);
    Ok(())
}
