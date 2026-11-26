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

/// Codec efetivo do stream, derivado do handshake.
///
/// O protocolo usa `codec=avc|hevc|mpeg4|raw`; os itens de `mode`/`modes`
/// usam `h264|hevc|mpeg4|raw`. Ambos são aceitos e normalizados para este
/// enum. `avc` e `h264` são equivalentes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodec {
    /// H.264 (Annex B ou AVCC), decodificado pelo ffmpeg.
    H264,
    /// HEVC/H.265 (Annex B ou AVCC), decodificado pelo ffmpeg.
    Hevc,
    /// MPEG-4 Part 2 (ES com start code), decodificado pelo ffmpeg.
    Mpeg4,
    /// NV12 compacto, escrito direto no sink.
    Raw,
}

impl StreamCodec {
    /// Interpreta um valor de codec do handshake.
    ///
    /// Aceita `avc`/`h264` (equivalentes, por compatibilidade), `hevc`,
    /// `mpeg4` e `raw`. Valores desconhecidos retornam `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "avc" | "h264" => Some(Self::H264),
            "hevc" | "h265" => Some(Self::Hevc),
            "mpeg4" | "mp4v" => Some(Self::Mpeg4),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }

    /// Nome curto para logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Mpeg4 => "MPEG-4",
            Self::Raw => "NV12 raw",
        }
    }

    /// Indica se o codec é vídeo comprimido (passa pelo ffmpeg).
    pub fn is_compressed(self) -> bool {
        matches!(self, Self::H264 | Self::Hevc | Self::Mpeg4)
    }

    /// Indica se o codec é NV12 raw (escrita direta ou apenas scale).
    pub fn is_raw(self) -> bool {
        self == Self::Raw
    }
}

/// Um modo suportado, no formato `WxH@FPS:BITRATE[:CODEC]`.
///
/// O terceiro campo (`CODEC`) pode vir com sufixo `#encoder` (ex.:
/// `h264#qcom-hw`); o parser ignora o sufixo. O campo é opcional por
/// retrocompatibilidade: quando ausente, assume-se H.264, que era o único
/// caminho do M1.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamMode {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bitrate: u32,
    pub codec: StreamCodec,
}

impl StreamMode {
    /// Faz o parsing de um item `WxH@FPS:BITRATE[:CODEC]`.
    ///
    /// Retorna `None` para qualquer item malformado, sem entrar em pânico.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let (size, rest) = value.split_once(':')?;
        let (dimensions, fps) = size.split_once('@')?;
        let (width, height) = dimensions.split_once('x')?;

        let width: u32 = width.trim().parse().ok()?;
        let height: u32 = height.trim().parse().ok()?;
        let fps: f64 = fps.trim().parse().ok()?;
        if !fps.is_finite() || fps <= 0.0 {
            return None;
        }

        let (bitrate, codec) = match rest.split_once(':') {
            Some((bitrate, codec)) => {
                // O app pode anexar `#encoder` ao token do codec no `mode`;
                // o host só precisa da parte antes do `#`.
                let codec = codec.split('#').next().unwrap_or(codec);
                (bitrate.trim().parse().ok()?, StreamCodec::parse(codec)?)
            }
            // Handshakes antigos: sem o campo de codec, assumem H.264.
            None => (rest.trim().parse().ok()?, StreamCodec::H264),
        };

        Some(Self {
            width,
            height,
            fps,
            bitrate,
            codec,
        })
    }
}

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

    /// Codec declarado explicitamente em `codec=`, se reconhecido.
    ///
    /// `None` cobre tanto a ausência do campo quanto um valor desconhecido;
    /// nesse caso o chamador pode usar [`Self::codec_hint`] ou o formato do
    /// primeiro frame como fallback.
    pub fn declared_codec(&self) -> Option<StreamCodec> {
        self.field("codec").and_then(StreamCodec::parse)
    }

    /// Modo ativo em `mode=`, se presente e válido.
    pub fn mode(&self) -> Option<StreamMode> {
        self.field("mode").and_then(StreamMode::parse)
    }

    /// Lista de modos de `modes=`, ignorando itens malformados.
    pub fn modes(&self) -> Vec<StreamMode> {
        self.field("modes")
            .map(|value| value.split(',').filter_map(StreamMode::parse).collect())
            .unwrap_or_default()
    }

    /// Pista de codec sem precisar ler frames.
    ///
    /// Prefere `codec`; se ausente, usa o codec do `mode` ativo; por fim,
    /// o primeiro item de `modes`. `None` significa que o handshake não traz
    /// nenhuma informação de codec e a sessão deve olhar o primeiro frame.
    pub fn codec_hint(&self) -> Option<StreamCodec> {
        self.declared_codec()
            .or_else(|| self.mode().map(|mode| mode.codec))
            .or_else(|| {
                self.field("modes")
                    .and_then(|value| value.split(',').find_map(StreamMode::parse))
                    .map(|mode| mode.codec)
            })
    }

    /// Codec ativo, com fallback final para H.264 (comportamento do M1).
    pub fn active_codec(&self) -> StreamCodec {
        self.codec_hint().unwrap_or(StreamCodec::H264)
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

    #[test]
    fn handshake_novo_com_codec_e_modos() {
        let data = b"CAMIFY 1\n\
                     width=1920\nheight=1080\nfps=30\nbitrate=8000000\n\
                     codec=avc\n\
                     mode=1920x1080@30:8000000:h264\n\
                     modes=1920x1080@30:8000000:h264,960x540@30:23328000:raw\n\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");

        assert_eq!(handshake.declared_codec(), Some(StreamCodec::H264));
        assert_eq!(handshake.active_codec(), StreamCodec::H264);

        let mode = handshake.mode().expect("mode válido");
        assert_eq!(mode.width, 1920);
        assert_eq!(mode.height, 1080);
        assert_eq!(mode.fps, 30.0);
        assert_eq!(mode.bitrate, 8_000_000);
        assert_eq!(mode.codec, StreamCodec::H264);

        let modes = handshake.modes();
        assert_eq!(modes.len(), 2);
        assert_eq!(modes[0].codec, StreamCodec::H264);
        assert_eq!(modes[1].width, 960);
        assert_eq!(modes[1].height, 540);
        assert_eq!(modes[1].bitrate, 23_328_000);
        assert_eq!(modes[1].codec, StreamCodec::Raw);
    }

    #[test]
    fn handshake_antigo_sem_codec_assume_h264() {
        let data = b"CAMIFY 1\n\
                     width=1920\nheight=1080\nfps=30\nbitrate=8000000\n\
                     mode=1920x1080@30:8000000\n\
                     modes=1920x1080@30:8000000,1280x720@30:4000000\n\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");

        assert_eq!(handshake.declared_codec(), None);
        assert_eq!(handshake.codec_hint(), Some(StreamCodec::H264));
        assert_eq!(handshake.active_codec(), StreamCodec::H264);

        let modes = handshake.modes();
        assert_eq!(modes.len(), 2);
        assert!(modes.iter().all(|mode| mode.codec == StreamCodec::H264));
    }

    #[test]
    fn handshake_raw_com_modo_raw() {
        let data = b"CAMIFY 1\n\
                     width=640\nheight=480\nfps=30\nbitrate=13824000\n\
                     codec=raw\n\
                     mode=640x480@30:13824000:raw\n\
                     modes=640x480@30:13824000:raw,960x540@30:23328000:raw\n\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");

        assert_eq!(handshake.declared_codec(), Some(StreamCodec::Raw));
        assert_eq!(handshake.active_codec(), StreamCodec::Raw);
        assert_eq!(handshake.mode().map(|mode| mode.codec), Some(StreamCodec::Raw));
        assert!(handshake
            .modes()
            .iter()
            .all(|mode| mode.codec == StreamCodec::Raw));
    }

    #[test]
    fn handshake_hevc_e_mpeg4() {
        let hevc = b"CAMIFY 1\n\
                     width=1920\nheight=1080\nfps=30\nbitrate=5000000\n\
                     codec=hevc\n\
                     mode=1920x1080@30:5000000:hevc#qcom-hw\n\
                     modes=1920x1080@30:5000000:hevc,1920x1080@30:12000000:mpeg4\n\n";
        let handshake = read(&mut Cursor::new(hevc)).expect("handshake válido");

        assert_eq!(handshake.declared_codec(), Some(StreamCodec::Hevc));
        assert_eq!(handshake.active_codec(), StreamCodec::Hevc);
        let mode = handshake.mode().expect("mode válido");
        assert_eq!(mode.codec, StreamCodec::Hevc);
        assert_eq!(mode.bitrate, 5_000_000);
        // O sufixo #qcom-hw não deve contaminar o token.
        assert_eq!(mode.width, 1920);
        assert!(mode.codec.is_compressed());

        let modes = handshake.modes();
        assert_eq!(modes.len(), 2);
        assert_eq!(modes[0].codec, StreamCodec::Hevc);
        assert_eq!(modes[1].codec, StreamCodec::Mpeg4);
        assert!(modes.iter().all(|mode| mode.codec.is_compressed()));

        let mpeg4 = b"CAMIFY 1\n\
                      width=1280\nheight=720\nfps=30\nbitrate=12000000\n\
                      codec=mpeg4\n\
                      mode=1280x720@30:12000000:mpeg4\n\
                      modes=1280x720@30:12000000:mpeg4\n\n";
        let handshake = read(&mut Cursor::new(mpeg4)).expect("handshake válido");
        assert_eq!(handshake.declared_codec(), Some(StreamCodec::Mpeg4));
        assert_eq!(handshake.active_codec(), StreamCodec::Mpeg4);
        assert_eq!(
            handshake.mode().map(|mode| mode.codec),
            Some(StreamCodec::Mpeg4)
        );
    }

    #[test]
    fn codec_ausente_sem_modo_fica_sem_pista() {
        let data = b"CAMIFY 1\nwidth=640\nheight=480\n\n";
        let handshake = read(&mut Cursor::new(data)).expect("handshake válido");

        // Sem `codec`, `mode` ou `modes`, a sessão decide pelo 1º frame.
        assert_eq!(handshake.declared_codec(), None);
        assert_eq!(handshake.codec_hint(), None);
        assert_eq!(handshake.active_codec(), StreamCodec::H264);
    }

    #[test]
    fn parse_de_modos_aceita_aliases_e_rejeita_invalidos() {
        assert_eq!(StreamCodec::parse("avc"), Some(StreamCodec::H264));
        assert_eq!(StreamCodec::parse("H264"), Some(StreamCodec::H264));
        assert_eq!(StreamCodec::parse("hevc"), Some(StreamCodec::Hevc));
        assert_eq!(StreamCodec::parse("HEVC"), Some(StreamCodec::Hevc));
        assert_eq!(StreamCodec::parse("h265"), Some(StreamCodec::Hevc));
        assert_eq!(StreamCodec::parse("mpeg4"), Some(StreamCodec::Mpeg4));
        assert_eq!(StreamCodec::parse("MP4V"), Some(StreamCodec::Mpeg4));
        assert_eq!(StreamCodec::parse("RAW"), Some(StreamCodec::Raw));
        assert_eq!(StreamCodec::parse("vp9"), None);
        assert_eq!(StreamCodec::parse(""), None);

        assert_eq!(StreamCodec::Hevc.name(), "HEVC");
        assert_eq!(StreamCodec::Mpeg4.name(), "MPEG-4");
        assert!(StreamCodec::H264.is_compressed());
        assert!(StreamCodec::Hevc.is_compressed());
        assert!(StreamCodec::Mpeg4.is_compressed());
        assert!(StreamCodec::Raw.is_raw());
        assert!(!StreamCodec::Raw.is_compressed());
        assert!(!StreamCodec::Hevc.is_raw());

        let mode = StreamMode::parse("960x540@30:23328000:raw").expect("modo raw");
        assert_eq!(mode.codec, StreamCodec::Raw);
        assert_eq!(mode.fps, 30.0);

        let mode = StreamMode::parse("1920x1080@30:5000000:hevc#qcom-hw").expect("modo hevc");
        assert_eq!(mode.codec, StreamCodec::Hevc);
        let mode = StreamMode::parse("1920x1080@30:12000000:mpeg4#sw").expect("modo mpeg4");
        assert_eq!(mode.codec, StreamCodec::Mpeg4);

        assert!(StreamMode::parse("960x540@30").is_none());
        assert!(StreamMode::parse("960x540@0:1000:raw").is_none());
        assert!(StreamMode::parse("960x540@30:1000:vp9").is_none());
        assert!(StreamMode::parse("960x540:1000:h264").is_none());
        assert!(StreamMode::parse("960X540@30:1000").is_none());
    }
}
