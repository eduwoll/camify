//! Leitura e interpretação do handshake texto do protocolo Camify.
//!
//! O dispositivo envia linhas UTF-8 `chave=valor` terminadas em `\n`, fechadas
//! por uma linha vazia. A primeira linha é `CAMIFY 1`.

use std::collections::HashMap;
use std::io::{self, BufRead};

/// Tamanho máximo aceito para uma linha do handshake.
const MAX_LINE: usize = 8192;
/// Quantidade máxima de linhas antes da linha vazia.
const MAX_LINES: usize = 128;

/// Handshake já validado. Os campos desconhecidos são preservados.
#[derive(Debug, Clone)]
pub struct Handshake {
    /// Primeira linha, por exemplo `CAMIFY 1`.
    pub protocol: String,
    fields: HashMap<String, String>,
}

impl Handshake {
    /// Valor de um campo (chaves são normalizadas para minúsculas).
    pub fn field(&self, key: &str) -> Option<&str> {
        self.fields.get(&key.to_ascii_lowercase()).map(String::as_str)
    }

    /// Campo numérico `u32`, se presente e válido.
    pub fn u32_field(&self, key: &str) -> Option<u32> {
        self.field(key).and_then(|value| value.parse().ok())
    }

    /// Campo numérico `f64`, se presente e válido.
    pub fn f64_field(&self, key: &str) -> Option<f64> {
        self.field(key).and_then(|value| value.parse().ok())
    }

    /// Quantidade de campos recebidos (sem contar a linha de protocolo).
    pub fn field_count(&self) -> usize {
        self.fields.len()
    }
}

/// Lê uma linha limitada a `MAX_LINE` bytes, sem o `\n` (e sem `\r`).
///
/// Retorna `None` em EOF limpo antes de qualquer byte.
fn read_line_limited<R: BufRead>(reader: &mut R) -> io::Result<Option<String>> {
    let mut buf = Vec::new();

    loop {
        let mut byte = [0u8; 1];
        let read = reader.read(&mut byte)?;
        if read == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "linha do handshake truncada (EOF sem \\n)",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
        if buf.len() > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("linha do handshake excede {MAX_LINE} bytes"),
            ));
        }
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }

    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "handshake não é UTF-8 válido"))
}

/// Lê o handshake até a linha vazia.
pub fn read<R: BufRead>(reader: &mut R) -> io::Result<Handshake> {
    let first = read_line_limited(reader)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "conexão encerrada antes do handshake",
        )
    })?;

    let mut parts = first.split_whitespace();
    let magic = parts.next().unwrap_or("");
    let version = parts.next();
    if magic != "CAMIFY" || version != Some("1") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("handshake inválido: esperado \"CAMIFY 1\", recebido {first:?}"),
        ));
    }

    let mut fields = HashMap::new();
    let mut terminated = false;

    for _ in 0..MAX_LINES {
        let line = match read_line_limited(reader)? {
            Some(line) => line,
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "conexão encerrada antes da linha vazia do handshake",
                ))
            }
        };

        if line.is_empty() {
            terminated = true;
            break;
        }

        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            if !key.is_empty() {
                fields.insert(key, value.trim().to_string());
            }
        }
    }

    if !terminated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("handshake excede {MAX_LINES} linhas sem a linha vazia final"),
        ));
    }

    Ok(Handshake {
        protocol: first,
        fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn le_campos_do_handshake() {
        let data = b"CAMIFY 1\ndevice=SM-G781B\nwidth=1920\nheight=1080\nfps=30\nmode=1920x1080@30:8000000\n\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");
        assert_eq!(handshake.protocol, "CAMIFY 1");
        assert_eq!(handshake.field("device"), Some("SM-G781B"));
        assert_eq!(handshake.u32_field("width"), Some(1920));
        assert_eq!(handshake.u32_field("height"), Some(1080));
        assert_eq!(handshake.f64_field("fps"), Some(30.0));
        assert_eq!(
            handshake.field("mode"),
            Some("1920x1080@30:8000000")
        );
        assert_eq!(handshake.field_count(), 5);
    }

    #[test]
    fn aceita_crlf_e_chaves_maiusculas() {
        let data = b"CAMIFY 1\r\nWIDTH=640\r\nHeight=480\r\n\r\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");
        assert_eq!(handshake.u32_field("width"), Some(640));
        assert_eq!(handshake.u32_field("height"), Some(480));
    }

    #[test]
    fn rejeita_protocolo_errado() {
        let data = b"CAMIFY 2\nwidth=1\n\n";
        assert!(read(&mut Cursor::new(data)).is_err());

        let data = b"OUTRA COISA 1\n\n";
        assert!(read(&mut Cursor::new(data)).is_err());
    }

    #[test]
    fn rejeita_sem_linha_vazia() {
        let data = b"CAMIFY 1\nwidth=1920\nheight=1080\n";
        assert!(read(&mut Cursor::new(data)).is_err());
    }
}
