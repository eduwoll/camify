//! Probe de capacidades: consulta câmeras e modos sem stream.
//!
//! No AOA o `aoa::probe` troca o USB para acessório com o marcador `probe`,
//! lê o handshake de capacidades e reseta a porta. No Wi-Fi o `wifi::probe`
//! conecta direto no app e pede o mesmo handshake. Aqui ficam o ponto de
//! entrada e a impressão no formato que a GUI entende.

use crate::args::Args;
use crate::handshake::{Handshake, StreamMode};

/// Executa o probe (AOA ou Wi-Fi, conforme `--host`) e imprime câmeras/modos.
pub fn run(args: &Args) -> Result<(), String> {
    if args.host.is_some() {
        crate::wifi::probe(args)
    } else {
        crate::aoa::probe(args)
    }
}

/// Imprime um bloco `chave : valor` que o `parse.rs` da GUI reconhece.
///
/// `modos` (sem id) é a câmera padrão; `modos <id>` cobre as demais.
pub(crate) fn print_capabilities(handshake: &Handshake) {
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
    fn rotulo_da_camera() {
        let cameras = "0:Traseira (0),1:Frontal (1)";
        assert_eq!(camera_label(cameras, "0"), Some("Traseira (0)"));
        assert_eq!(camera_label(cameras, "1"), Some("Frontal (1)"));
        assert_eq!(camera_label(cameras, "2"), None);
    }
}
