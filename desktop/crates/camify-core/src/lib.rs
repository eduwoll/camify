//! Núcleo do protocolo Camify v1.
//!
//! Este crate concentra tudo que não depende de rede, processos ou dispositivos:
//!
//! * o header binário de 32 bytes (`FrameHeader`), little-endian;
//! * a conversão de access units H.264/HEVC/MPEG-4 de AVCC para Annex B;
//! * a estimativa de offset de relógio host/dispositivo via PING/PONG;
//! * métricas simples de latência (percentis) e de taxa (fps/kbps).
//!
//! A especificação fica em `protocol/PROTOCOL.md`. O crate não usa nenhuma
//! dependência externa.

/// Tamanho fixo do header binário, em bytes.
pub const HEADER_SIZE: usize = 32;

/// Magic do protocolo: `CAMI`.
pub const MAGIC: [u8; 4] = *b"CAMI";

/// Versão atual do protocolo.
pub const VERSION: u8 = 1;

/// Bit 0 do campo `flags`: o access unit é um keyframe (IDR).
pub const FLAG_KEYFRAME: u8 = 0x01;

/// Capacidade do ring buffer de latência (amostras recentes).
pub const LATENCY_CAPACITY: usize = 256;

/// Tipo de frame transportado no protocolo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    /// Comando/status em UTF-8 (ambas as direções).
    Text = 1,
    /// Access unit H.264/HEVC/MPEG-4 (device -> host).
    Video = 2,
    /// CSD de H.264/HEVC/MPEG-4 (SPS/PPS/VPS/VOL) (device -> host).
    CodecConfig = 3,
    /// Ping do host (payload: `host_ts_us`, 8 bytes LE).
    Ping = 4,
    /// Resposta do dispositivo (payload: `host_ts_us`, `device_ts_us`).
    Pong = 5,
}

impl FrameType {
    /// Converte o byte do header para o enum, rejeitando valores desconhecidos.
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Text),
            2 => Some(Self::Video),
            3 => Some(Self::CodecConfig),
            4 => Some(Self::Ping),
            5 => Some(Self::Pong),
            _ => None,
        }
    }

    /// Valor numérico usado no header.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Nome curto para logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "TEXT",
            Self::Video => "VIDEO",
            Self::CodecConfig => "CODEC_CONFIG",
            Self::Ping => "PING",
            Self::Pong => "PONG",
        }
    }
}

/// Formato do payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameFormat {
    /// Sem formato definido (TEXT, PING, PONG).
    None = 0,
    /// H.264 (Annex B ou AVCC).
    H264 = 1,
    /// Raw NV12 compacto.
    Nv12 = 2,
    /// HEVC/H.265 (Annex B ou AVCC).
    Hevc = 3,
    /// MPEG-4 Part 2 (ES com start code, ou AVCC-like).
    Mpeg4 = 4,
}

impl FrameFormat {
    /// Converte o byte do header para o enum, rejeitando valores desconhecidos.
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::H264),
            2 => Some(Self::Nv12),
            3 => Some(Self::Hevc),
            4 => Some(Self::Mpeg4),
            _ => None,
        }
    }

    /// Valor numérico usado no header.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Nome curto para logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "n/a",
            Self::H264 => "H.264",
            Self::Nv12 => "NV12",
            Self::Hevc => "HEVC",
            Self::Mpeg4 => "MPEG-4",
        }
    }

    /// Indica se o payload é vídeo comprimido (decodificado pelo ffmpeg).
    pub fn is_compressed(self) -> bool {
        matches!(self, Self::H264 | Self::Hevc | Self::Mpeg4)
    }

    /// Indica se o payload é NV12 sem compressão.
    pub fn is_raw(self) -> bool {
        self == Self::Nv12
    }
}

/// Header fixo de 32 bytes, little-endian (ver `protocol/PROTOCOL.md`).
///
/// Layout:
/// ```text
/// 0..4   magic "CAMI"
/// 4      versão
/// 5      tipo
/// 6      formato
/// 7      flags (bit 0 = keyframe)
/// 8..12  frame_id (u32)
/// 12..20 pts_us (u64)
/// 20..22 width (u16)
/// 22..24 height (u16)
/// 24..28 payload_size (u32)
/// 28..32 reservado
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub type_: FrameType,
    pub format: FrameFormat,
    pub flags: u8,
    pub frame_id: u32,
    pub pts_us: u64,
    pub width: u16,
    pub height: u16,
    pub payload_size: u32,
}

impl FrameHeader {
    /// Lê um header a partir de exatamente 32 bytes.
    ///
    /// Retorna `None` se o magic ou a versão não conferem, ou se o tipo/
    /// formato são desconhecidos (proteção contra dessincronização do stream).
    pub fn parse(buf: &[u8; HEADER_SIZE]) -> Option<Self> {
        if buf[0..4] != MAGIC {
            return None;
        }
        if buf[4] != VERSION {
            return None;
        }
        let type_ = FrameType::from_u8(buf[5])?;
        let format = FrameFormat::from_u8(buf[6])?;
        Some(Self {
            type_,
            format,
            flags: buf[7],
            frame_id: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            pts_us: u64::from_le_bytes([
                buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
            ]),
            width: u16::from_le_bytes([buf[20], buf[21]]),
            height: u16::from_le_bytes([buf[22], buf[23]]),
            payload_size: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        })
    }

    /// Serializa o header para os 32 bytes de rede.
    pub fn write(&self) -> [u8; HEADER_SIZE] {
        let mut out = [0u8; HEADER_SIZE];
        out[0..4].copy_from_slice(&MAGIC);
        out[4] = VERSION;
        out[5] = self.type_.as_u8();
        out[6] = self.format.as_u8();
        out[7] = self.flags;
        out[8..12].copy_from_slice(&self.frame_id.to_le_bytes());
        out[12..20].copy_from_slice(&self.pts_us.to_le_bytes());
        out[20..22].copy_from_slice(&self.width.to_le_bytes());
        out[22..24].copy_from_slice(&self.height.to_le_bytes());
        out[24..28].copy_from_slice(&self.payload_size.to_le_bytes());
        // 28..32 permanece zero (reservado).
        out
    }
}

/// Retorna `true` se o bit de keyframe está ligado em `flags`.
pub fn is_keyframe(flags: u8) -> bool {
    flags & FLAG_KEYFRAME != 0
}

/// Retorna `true` se os dados já estão em Annex B (começam com start code).
pub fn is_annexb(data: &[u8]) -> bool {
    data.starts_with(&[0x00, 0x00, 0x00, 0x01]) || data.starts_with(&[0x00, 0x00, 0x01])
}

/// Normaliza H.264/HEVC/MPEG-4 para Annex B, aceitando AVCC ou Annex B na
/// entrada.
///
/// Alguns encoders (Qualcomm/Samsung) emitem Annex B direto do MediaCodec,
/// outros emitem AVCC. O daemon aceita os dois para não depender do aparelho.
/// Fluxos que já começam com start code (HEVC e MPEG-4 ES, por exemplo)
/// passam direto.
pub fn to_annexb(data: &[u8], out: &mut Vec<u8>) -> bool {
    if data.is_empty() {
        return true;
    }
    if is_annexb(data) {
        out.extend_from_slice(data);
        true
    } else {
        avcc_to_annexb(data, out)
    }
}

/// Converte uma sequência de NALs em AVCC para Annex B, anexando em `out`.
///
/// Cada NAL em AVCC é precedido por um tamanho de 4 bytes big-endian. A saída
/// usa o start code de 4 bytes `00 00 00 01`. Em caso de dados inválidos
/// (prefixo incompleto, NAL vazio ou tamanho além do buffer), retorna `false`
/// e deixa `out` exatamente como estava.
pub fn avcc_to_annexb(data: &[u8], out: &mut Vec<u8>) -> bool {
    let original_len = out.len();
    let mut pos = 0usize;

    while pos < data.len() {
        // Precisa de 4 bytes de tamanho + pelo menos 1 byte de NAL.
        if data.len() - pos < 4 {
            out.truncate(original_len);
            return false;
        }

        let nal_len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
            as usize;
        let nal_start = pos + 4;

        if nal_len == 0 || nal_len > data.len().saturating_sub(nal_start) {
            out.truncate(original_len);
            return false;
        }

        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&data[nal_start..nal_start + nal_len]);
        pos = nal_start + nal_len;
    }

    true
}

/// Quantidade de amostras de PING/PONG consideradas na janela do clock.
///
/// Com PING a cada 2 s, a janela cobre ~60 s: acompanha o drift entre o
/// `CLOCK_BOOTTIME` do celular e o relógio monotônico do host sem perder a
/// filtragem de jitter (a amostra de menor RTT da janela é a menos atrasada).
const CLOCK_WINDOW: usize = 30;

/// Estimativa do offset entre o relógio do dispositivo (monotônico desde o
/// boot) e o relógio do host (monotônico em µs).
///
/// A cada PONG recebido calculamos o RTT e uma estimativa de offset. Mantemos
/// as últimas [`CLOCK_WINDOW`] amostras e usamos a de menor RTT: é a que sofreu
/// menos jitter/assimetria. Ao contrário de congelar o mínimo histórico, a
/// janela acompanha o drift dos dois relógios em sessões longas.
#[derive(Debug, Clone)]
pub struct ClockOffset {
    offset_us: i64,
    best_rtt_us: Option<u64>,
    accepted_samples: u64,
    /// (rtt_us, offset_us) das amostras recentes, da mais antiga para a mais nova.
    window: std::collections::VecDeque<(u64, i64)>,
}

impl Default for ClockOffset {
    fn default() -> Self {
        Self {
            offset_us: 0,
            best_rtt_us: None,
            accepted_samples: 0,
            window: std::collections::VecDeque::with_capacity(CLOCK_WINDOW),
        }
    }
}

impl ClockOffset {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registra uma amostra de PING/PONG.
    ///
    /// `host_send_us` é o instante do envio do PING no relógio do host,
    /// `host_recv_us` o instante do recebimento do PONG e `device_us` o
    /// timestamp devolvido pelo dispositivo. Toda amostra válida entra na
    /// janela; o offset efetivo é o da amostra com menor RTT da janela.
    pub fn update(&mut self, host_send_us: u64, host_recv_us: u64, device_us: u64) {
        if host_recv_us < host_send_us {
            // Relógio voltou ou dados corrompidos: amostra inutilizável.
            return;
        }
        let rtt_us = host_recv_us - host_send_us;

        // offset = host_recv - (device + rtt/2)
        let offset =
            host_recv_us as i128 - (device_us as i128 + (rtt_us as i128 / 2));
        let Ok(offset_i64) = i64::try_from(offset) else {
            return;
        };

        if self.window.len() >= CLOCK_WINDOW {
            self.window.pop_front();
        }
        self.window.push_back((rtt_us, offset_i64));
        self.accepted_samples = self.accepted_samples.saturating_add(1);

        // Em empate de RTT, a amostra mais nova vence (window em ordem).
        let mut best: Option<(u64, i64)> = None;
        for &(rtt, offset) in &self.window {
            if best.map_or(true, |(best_rtt, _)| rtt <= best_rtt) {
                best = Some((rtt, offset));
            }
        }
        if let Some((rtt, offset)) = best {
            self.best_rtt_us = Some(rtt);
            self.offset_us = offset;
        }
    }

    /// Converte um timestamp do dispositivo para o relógio do host (µs).
    pub fn to_host(&self, device_us: u64) -> i64 {
        let value = device_us as i128 + self.offset_us as i128;
        value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    /// Indica se já existe uma estimativa válida (pelo menos um PONG aceito).
    pub fn has_sample(&self) -> bool {
        self.best_rtt_us.is_some()
    }

    /// Menor RTT da janela atual, em µs.
    pub fn best_rtt_us(&self) -> Option<u64> {
        self.best_rtt_us
    }

    /// Offset atual, em µs (host - device).
    pub fn offset_us(&self) -> i64 {
        self.offset_us
    }

    /// Quantidade de amostras válidas recebidas (não só as de menor RTT).
    pub fn accepted_samples(&self) -> u64 {
        self.accepted_samples
    }
}

/// Ring buffer de latências em milissegundos (capacidade fixa de 256).
#[derive(Debug, Clone)]
pub struct LatencyStats {
    buf: [f64; LATENCY_CAPACITY],
    next: usize,
    len: usize,
}

impl Default for LatencyStats {
    fn default() -> Self {
        Self {
            buf: [0.0; LATENCY_CAPACITY],
            next: 0,
            len: 0,
        }
    }
}

impl LatencyStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adiciona uma amostra (ms). Valores não finitos são descartados.
    pub fn push(&mut self, ms: f64) {
        if !ms.is_finite() {
            return;
        }
        self.buf[self.next] = ms;
        self.next = (self.next + 1) % LATENCY_CAPACITY;
        if self.len < LATENCY_CAPACITY {
            self.len += 1;
        }
    }

    /// Quantidade de amostras atualmente no buffer.
    pub fn count(&self) -> usize {
        self.len
    }

    /// Mediana (percentil 50) em ms, ou `None` se vazio.
    pub fn p50(&self) -> Option<f64> {
        self.percentile(50.0)
    }

    /// Percentil 95 em ms, ou `None` se vazio.
    pub fn p95(&self) -> Option<f64> {
        self.percentile(95.0)
    }

    /// Limpa todas as amostras.
    pub fn reset(&mut self) {
        self.next = 0;
        self.len = 0;
    }

    /// Percentil por rank mais próximo (nearest-rank).
    fn percentile(&self, p: f64) -> Option<f64> {
        if self.len == 0 {
            return None;
        }
        let mut values: Vec<f64> = self.buf[..self.len].to_vec();
        values.sort_by(f64::total_cmp);

        let rank = ((p / 100.0) * self.len as f64).ceil().max(1.0) as usize;
        let index = rank.saturating_sub(1).min(self.len - 1);
        Some(values[index])
    }
}

/// Contador de taxa com janela de 1 segundo.
///
/// O produtor chama [`RateCounter::record`] a cada frame; o consumidor chama
/// [`RateCounter::sample`] periodicamente (a cada 1 s). A cada janela completa
/// de pelo menos 1 s, `fps` e `kbps` são recalculados e os contadores zerados.
#[derive(Debug, Clone, Default)]
pub struct RateCounter {
    started: bool,
    window_start_us: u64,
    frames: u64,
    bytes: u64,
    fps: f64,
    kbps: f64,
}

impl RateCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registra um frame de `bytes` bytes no instante monotônico `now_us`.
    pub fn record(&mut self, bytes: usize, now_us: u64) {
        if !self.started {
            self.started = true;
            self.window_start_us = now_us;
        } else if now_us < self.window_start_us {
            // O relógio monotônico não deveria voltar; se acontecer, reinicia.
            self.window_start_us = now_us;
            self.frames = 0;
            self.bytes = 0;
        }
        self.frames = self.frames.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes as u64);
    }

    /// Atualiza as taxas se a janela tiver pelo menos 1 s e devolve
    /// `(fps, kbps)` correntes (ou os últimos valores conhecidos).
    pub fn sample(&mut self, now_us: u64) -> (f64, f64) {
        if !self.started {
            return (0.0, 0.0);
        }
        let elapsed_us = now_us.saturating_sub(self.window_start_us);
        if elapsed_us >= 1_000_000 {
            let seconds = elapsed_us as f64 / 1_000_000.0;
            self.fps = self.frames as f64 / seconds;
            // kbps = bits por segundo / 1000
            self.kbps = (self.bytes as f64 * 8.0 / seconds) / 1000.0;
            self.window_start_us = now_us;
            self.frames = 0;
            self.bytes = 0;
        }
        (self.fps, self.kbps)
    }

    /// Último fps calculado.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Última taxa calculada, em kbps.
    pub fn kbps(&self) -> f64 {
        self.kbps
    }

    /// Zera o contador e as taxas.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let original = FrameHeader {
            type_: FrameType::Video,
            format: FrameFormat::H264,
            flags: FLAG_KEYFRAME,
            frame_id: 0xDEAD_BEEF,
            pts_us: 0x0102_0304_0506_0708,
            width: 1920,
            height: 1080,
            payload_size: 123_456,
        };
        let bytes = original.write();
        assert_eq!(bytes.len(), HEADER_SIZE);
        assert_eq!(&bytes[0..4], b"CAMI");
        assert_eq!(bytes[4], 1);

        let parsed = FrameHeader::parse(&bytes).expect("header válido");
        assert_eq!(parsed, original);
    }

    #[test]
    fn header_rejeita_magic_versao_e_tipo_invalidos() {
        let header = FrameHeader {
            type_: FrameType::Ping,
            format: FrameFormat::None,
            flags: 0,
            frame_id: 7,
            pts_us: 42,
            width: 0,
            height: 0,
            payload_size: 8,
        };

        let mut bytes = header.write();
        bytes[0] = b'X';
        assert!(FrameHeader::parse(&bytes).is_none());

        let mut bytes = header.write();
        bytes[4] = 2;
        assert!(FrameHeader::parse(&bytes).is_none());

        let mut bytes = header.write();
        bytes[5] = 99;
        assert!(FrameHeader::parse(&bytes).is_none());

        let mut bytes = header.write();
        bytes[6] = 99;
        assert!(FrameHeader::parse(&bytes).is_none());
    }

    #[test]
    fn formatos_numericos_e_nomes() {
        assert_eq!(FrameFormat::None.as_u8(), 0);
        assert_eq!(FrameFormat::H264.as_u8(), 1);
        assert_eq!(FrameFormat::Nv12.as_u8(), 2);
        assert_eq!(FrameFormat::Hevc.as_u8(), 3);
        assert_eq!(FrameFormat::Mpeg4.as_u8(), 4);

        assert_eq!(FrameFormat::from_u8(0), Some(FrameFormat::None));
        assert_eq!(FrameFormat::from_u8(1), Some(FrameFormat::H264));
        assert_eq!(FrameFormat::from_u8(2), Some(FrameFormat::Nv12));
        assert_eq!(FrameFormat::from_u8(3), Some(FrameFormat::Hevc));
        assert_eq!(FrameFormat::from_u8(4), Some(FrameFormat::Mpeg4));
        assert_eq!(FrameFormat::from_u8(5), None);
        assert_eq!(FrameFormat::from_u8(255), None);

        assert_eq!(FrameFormat::Hevc.name(), "HEVC");
        assert_eq!(FrameFormat::Mpeg4.name(), "MPEG-4");
        assert!(FrameFormat::H264.is_compressed());
        assert!(FrameFormat::Hevc.is_compressed());
        assert!(FrameFormat::Mpeg4.is_compressed());
        assert!(FrameFormat::Nv12.is_raw());
        assert!(!FrameFormat::Nv12.is_compressed());
    }

    #[test]
    fn header_aceita_hevc_e_mpeg4() {
        for format in [FrameFormat::Hevc, FrameFormat::Mpeg4] {
            let original = FrameHeader {
                type_: FrameType::Video,
                format,
                flags: FLAG_KEYFRAME,
                frame_id: 42,
                pts_us: 1_000_000,
                width: 1280,
                height: 720,
                payload_size: 4096,
            };
            let parsed = FrameHeader::parse(&original.write()).expect("header válido");
            assert_eq!(parsed.format, format);
            assert_eq!(parsed, original);
        }
    }

    #[test]
    fn keyframe_flag() {
        assert!(is_keyframe(0x01));
        assert!(is_keyframe(0xFF));
        assert!(!is_keyframe(0x00));
        assert!(!is_keyframe(0xFE));
    }

    #[test]
    fn avcc_para_annexb_multiplos_nals() {
        // Dois NALs: [0x67, 0x42] e [0x68], prefixados por tamanho BE.
        let avcc = [
            0, 0, 0, 2, 0x67, 0x42, // SPS fictício
            0, 0, 0, 1, 0x68, // PPS fictício
        ];
        let mut out = vec![0xAA]; // preserva conteúdo anterior
        assert!(avcc_to_annexb(&avcc, &mut out));
        assert_eq!(
            out,
            vec![
                0xAA, 0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68
            ]
        );
    }

    #[test]
    fn avcc_para_annexb_rejeita_invalidos() {
        let mut out = vec![0x55];
        let original = out.clone();

        // Prefixo de tamanho incompleto.
        assert!(!avcc_to_annexb(&[0, 0, 0], &mut out));
        assert_eq!(out, original);

        // NAL vazio.
        assert!(!avcc_to_annexb(&[0, 0, 0, 0], &mut out));
        assert_eq!(out, original);

        // NAL maior que o buffer.
        assert!(!avcc_to_annexb(&[0, 0, 0, 5, 0x65], &mut out));
        assert_eq!(out, original);

        // Vazio é uma sequência válida de zero NALs.
        assert!(avcc_to_annexb(&[], &mut out));
        assert_eq!(out, original);
    }

    #[test]
    fn to_annexb_aceita_annexb_e_avcc() {
        let annexb = [0u8, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68];
        let mut out = Vec::new();
        assert!(is_annexb(&annexb));
        assert!(to_annexb(&annexb, &mut out));
        assert_eq!(out, annexb);

        let avcc = [0u8, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 1, 0x68];
        let mut out2 = Vec::new();
        assert!(!is_annexb(&avcc));
        assert!(to_annexb(&avcc, &mut out2));
        assert_eq!(out2, [0u8, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68]);
    }

    #[test]
    fn to_annexb_serve_para_hevc_e_mpeg4() {
        // HEVC em Annex B (start code de 4 bytes) passa direto.
        let hevc_annexb = [0u8, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01];
        let mut out = Vec::new();
        assert!(is_annexb(&hevc_annexb));
        assert!(to_annexb(&hevc_annexb, &mut out));
        assert_eq!(out, hevc_annexb);

        // HEVC em AVCC: dois NALs prefixados por tamanho BE.
        let hevc_avcc = [
            0u8, 0, 0, 2, 0x40, 0x01, // VPS fictício
            0u8, 0, 0, 1, 0x42, // SPS fictício
        ];
        let mut out = Vec::new();
        assert!(to_annexb(&hevc_avcc, &mut out));
        assert_eq!(out, [0u8, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42]);

        // MPEG-4 ES usa start code de 3 bytes (00 00 01 B0 = visual_object_sequence).
        let mpeg4_es = [0u8, 0, 1, 0xB0, 0x01, 0x00, 0, 1, 0xB5, 0x8F];
        let mut out = Vec::new();
        assert!(is_annexb(&mpeg4_es));
        assert!(to_annexb(&mpeg4_es, &mut out));
        assert_eq!(out, mpeg4_es);

        // Se vier com prefixo de tamanho (AVCC-like), normaliza para Annex B.
        let mpeg4_avcc = [0u8, 0, 0, 4, 0x00, 0x00, 0x01, 0xB0];
        let mut out = Vec::new();
        assert!(to_annexb(&mpeg4_avcc, &mut out));
        assert_eq!(out, [0u8, 0, 0, 1, 0x00, 0x00, 0x01, 0xB0]);
    }

    #[test]
    fn clock_offset_usa_menor_rtt_da_janela() {
        let mut clock = ClockOffset::new();
        assert!(!clock.has_sample());
        assert_eq!(clock.to_host(1234), 1234);

        clock.update(1_000, 1_100, 5_000);
        assert!(clock.has_sample());
        assert_eq!(clock.best_rtt_us(), Some(100));
        // offset = 1100 - (5000 + 50) = -3950
        assert_eq!(clock.offset_us(), -3950);
        assert_eq!(clock.to_host(6_000), 2_050);

        // RTT pior entra na janela, mas não ganha do melhor.
        clock.update(2_000, 2_300, 9_000);
        assert_eq!(clock.best_rtt_us(), Some(100));
        assert_eq!(clock.offset_us(), -3950);

        // RTT melhor: passa a ser o offset efetivo.
        clock.update(5_000, 5_020, 10_500);
        assert_eq!(clock.best_rtt_us(), Some(20));
        // offset = 5020 - (10500 + 10) = -5490
        assert_eq!(clock.offset_us(), -5490);
        assert_eq!(clock.to_host(6_000), 510);

        // Amostra inválida (recv < send) não altera nada.
        clock.update(10_000, 9_000, 1);
        assert_eq!(clock.best_rtt_us(), Some(20));
        assert_eq!(clock.accepted_samples(), 3);
    }

    #[test]
    fn clock_offset_acompanha_drift_na_janela() {
        let mut clock = ClockOffset::new();

        // 30 amostras com offset -1000 (host_recv = device - 950).
        for i in 0..30u64 {
            let device = 10_000 + i * 2_000;
            let host_recv = device - 950;
            clock.update(host_recv - 100, host_recv, device);
        }
        assert_eq!(clock.offset_us(), -1_000);
        assert_eq!(clock.best_rtt_us(), Some(100));

        // 30 amostras com offset -2000 (drift de 1 ms). A janela descarta as
        // antigas e o offset acompanha o drift.
        for i in 0..30u64 {
            let device = 100_000 + i * 2_000;
            let host_recv = device - 1_950;
            clock.update(host_recv - 100, host_recv, device);
        }
        assert_eq!(clock.offset_us(), -2_000);
        assert_eq!(clock.accepted_samples(), 60);
    }

    #[test]
    fn percentis_por_rank_mais_proximo() {
        let mut stats = LatencyStats::new();
        assert_eq!(stats.count(), 0);
        assert_eq!(stats.p50(), None);
        assert_eq!(stats.p95(), None);

        for value in 1..=100 {
            stats.push(value as f64);
        }
        assert_eq!(stats.count(), 100);
        assert_eq!(stats.p50(), Some(50.0));
        assert_eq!(stats.p95(), Some(95.0));
    }

    #[test]
    fn percentis_ring_buffer_respeita_capacidade() {
        let mut stats = LatencyStats::new();
        for value in 1..=300 {
            stats.push(value as f64);
        }
        assert_eq!(stats.count(), LATENCY_CAPACITY);

        // As 256 amostras mais recentes são 45..=300.
        assert_eq!(stats.p50(), Some(172.0));
        assert_eq!(stats.p95(), Some(288.0));

        stats.reset();
        assert_eq!(stats.count(), 0);
        assert_eq!(stats.p50(), None);
    }

    #[test]
    fn rate_counter_janela_de_um_segundo() {
        let mut rate = RateCounter::new();
        assert_eq!(rate.sample(0), (0.0, 0.0));

        for i in 0..30u64 {
            rate.record(100_000, i * 33_333);
        }
        // ~1 s desde a primeira amostra.
        let (fps, kbps) = rate.sample(1_000_000);
        assert!((fps - 30.0).abs() < 1e-9, "fps={fps}");
        assert!((kbps - 24_000.0).abs() < 1e-9, "kbps={kbps}");

        // Nova janela: um único frame em 1 s.
        rate.record(50_000, 1_000_000);
        let (fps, kbps) = rate.sample(2_000_000);
        assert!((fps - 1.0).abs() < 1e-9, "fps={fps}");
        assert!((kbps - 400.0).abs() < 1e-9, "kbps={kbps}");

        rate.reset();
        assert_eq!(rate.fps(), 0.0);
        assert_eq!(rate.kbps(), 0.0);
    }
}
