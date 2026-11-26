//! Ciclo de vida de uma sessão: adb -> handshake -> ffmpeg -> sink.
//!
//! Cada sessão cria as threads de leitura do socket, escrita no socket (PING e
//! comandos), saída do ffmpeg (sink v4l2) e estatísticas. Qualquer falha levanta
//! a flag `stop`; o `run` então faz o teardown ordenado (mata o ffmpeg, derruba
//! o socket e junta as threads) e devolve o motivo. O loop externo em `main`
//! reconecta após 2 s.

use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::process::{ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use camify_core::{
    is_annexb, is_keyframe, to_annexb, ClockOffset, FrameFormat, FrameHeader, FrameType,
    LatencyStats, RateCounter, HEADER_SIZE,
};

use crate::args::Args;
use crate::handshake::{self, Handshake};
use crate::sink::Sink;
use crate::util::{lock, sleep_interruptible, unix_us};
use crate::{adb, ffmpeg, procstat, signals};

/// Limite de sanidade para um payload de frame (proteção contra lixo no socket).
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
/// Limite de sanidade para o CSD (SPS/PPS).
const MAX_CSD: usize = 4 * 1024 * 1024;
/// Timeout para receber o handshake depois de conectar.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Tentativas de conexão ao socket encaminhado pelo adb.
const CONNECT_ATTEMPTS: usize = 10;
/// Intervalo entre tentativas de conexão.
const CONNECT_DELAY: Duration = Duration::from_millis(500);
/// Período de amostragem das taxas (a impressão é a cada 2 ticks).
const STATS_PERIOD: Duration = Duration::from_secs(1);
/// Intervalo de PING/PONG.
const PING_PERIOD: Duration = Duration::from_secs(2);

/// Como a sessão terminou.
#[derive(Debug)]
pub enum SessionEnd {
    /// SIGINT/SIGTERM: o daemon deve encerrar.
    Shutdown,
    /// Falha ou desconexão: o chamador pode tentar de novo.
    Failed(String),
}

/// Executa uma sessão completa (com reconexão interna do adb/socket).
pub fn run(args: &Args) -> SessionEnd {
    if signals::requested() {
        return SessionEnd::Shutdown;
    }

    let prepared = match prepare(args) {
        Ok(prepared) => prepared,
        Err(message) => {
            return if signals::requested() {
                SessionEnd::Shutdown
            } else {
                SessionEnd::Failed(message)
            }
        }
    };
    let (stream, reader, handshake) = prepared;
    run_stream(args, stream, reader, handshake)
}

type Prepared = (TcpStream, BufReader<TcpStream>, Handshake);

/// Verifica o adb, cria o forward, opcionalmente inicia o app e lê o handshake.
fn prepare(args: &Args) -> Result<Prepared, String> {
    let state = adb::state(&args.device)?;
    match args.device.as_deref() {
        Some(serial) => println!("[adb] estado: {state} (serial {serial})"),
        None => println!("[adb] estado: {state}"),
    }

    adb::forward(&args.device, args.port)?;
    println!(
        "[adb] forward tcp:{} -> tcp:{}",
        args.port, args.port
    );

    if args.launch {
        adb::launch(&args.device)?;
        println!("[adb] app iniciado com autostart=true");
    }

    let stream = connect_with_retry(args.port)?;

    stream
        .set_nodelay(true)
        .map_err(|e| format!("não foi possível ativar TCP_NODELAY: {e}"))?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| format!("não foi possível configurar timeout de leitura: {e}"))?;

    let reader_stream = stream
        .try_clone()
        .map_err(|e| format!("não foi possível clonar o socket para leitura: {e}"))?;
    let mut reader = BufReader::new(reader_stream);

    let handshake = match handshake::read(&mut reader) {
        Ok(handshake) => handshake,
        Err(err) => {
            let message = match err.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut => format!(
                    "tempo esgotado ({} s) aguardando o handshake. O app Camify \
                     está aberto e o streaming foi iniciado?",
                    HANDSHAKE_TIMEOUT.as_secs()
                ),
                _ => format!("falha no handshake: {err}"),
            };
            return Err(message);
        }
    };

    stream
        .set_read_timeout(None)
        .map_err(|e| format!("não foi possível remover o timeout de leitura: {e}"))?;

    Ok((stream, reader, handshake))
}

/// Conecta em 127.0.0.1:port com 10 tentativas de 500 ms.
fn connect_with_retry(port: u16) -> Result<TcpStream, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut last_error = String::from("sem tentativas");

    for attempt in 1..=CONNECT_ATTEMPTS {
        if signals::requested() {
            return Err("encerrado por sinal".to_string());
        }

        match TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            Ok(stream) => {
                println!("[socket] conectado em {addr} (tentativa {attempt})");
                return Ok(stream);
            }
            Err(err) => {
                last_error = err.to_string();
                eprintln!("[socket] tentativa {attempt}/{CONNECT_ATTEMPTS} falhou: {err}");
            }
        }

        if attempt < CONNECT_ATTEMPTS
            && !sleep_interruptible(CONNECT_DELAY, None)
        {
            return Err("encerrado por sinal".to_string());
        }
    }

    Err(format!(
        "não foi possível conectar em {addr} após {CONNECT_ATTEMPTS} \
         tentativas: {last_error}"
    ))
}

/// Roda a sessão já conectada e faz o teardown antes de retornar.
fn run_stream(
    args: &Args,
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    handshake: Handshake,
) -> SessionEnd {
    let width = handshake.u32_field("width").unwrap_or(0);
    let height = handshake.u32_field("height").unwrap_or(0);

    if width == 0 || height == 0 {
        return SessionEnd::Failed(
            "handshake sem width/height válidos (esperado inteiros > 0)".to_string(),
        );
    }
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return SessionEnd::Failed(format!(
            "resolução {width}x{height} não cabe nos campos u16 do header"
        ));
    }
    if width % 2 != 0 || height % 2 != 0 {
        return SessionEnd::Failed(format!(
            "resolução {width}x{height} é ímpar; NV12 exige largura/altura pares"
        ));
    }

    let frame_size = match (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .map(|value| value / 2)
    {
        Some(size) if size > 0 => size,
        _ => return SessionEnd::Failed("tamanho de frame NV12 inválido".to_string()),
    };

    print_session_header(args, &handshake, frame_size);

    let sink = match Sink::open(&args.v4l2, width, height, args.dry_run) {
        Ok(sink) => sink,
        Err(message) => return SessionEnd::Failed(message),
    };

    let mut child = match ffmpeg::spawn() {
        Ok(child) => child,
        Err(message) => return SessionEnd::Failed(message),
    };

    let stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            ffmpeg::kill(&mut child);
            return SessionEnd::Failed("ffmpeg não expôs stdin".to_string());
        }
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            ffmpeg::kill(&mut child);
            return SessionEnd::Failed("ffmpeg não expôs stdout".to_string());
        }
    };

    let writer_stream = match stream.try_clone() {
        Ok(socket) => socket,
        Err(err) => {
            ffmpeg::kill(&mut child);
            return SessionEnd::Failed(format!("não foi possível clonar o socket: {err}"));
        }
    };
    let shutdown_stream = match stream.try_clone() {
        Ok(socket) => socket,
        Err(err) => {
            ffmpeg::kill(&mut child);
            return SessionEnd::Failed(format!("não foi possível clonar o socket: {err}"));
        }
    };
    // O socket original não é mais necessário; os clones acima bastam.
    drop(stream);

    let stop = Arc::new(AtomicBool::new(false));
    let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let metrics = Arc::new(Metrics::new());
    let ffmpeg_pid = child.id();

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let mut threads = ThreadPool::new();
    let mut spawned = true;

    if spawned {
        let stop_thread = stop.clone();
        let error_thread = error.clone();
        spawned = threads.spawn("socket-writer", move || {
            writer_loop(writer_stream, rx, stop_thread, error_thread)
        });
    }
    if spawned {
        let tx_thread = tx.clone();
        let metrics_thread = metrics.clone();
        let stop_thread = stop.clone();
        let error_thread = error.clone();
        spawned = threads.spawn("socket-reader", move || {
            reader_loop(
                reader,
                stdin,
                tx_thread,
                metrics_thread,
                stop_thread,
                error_thread,
            )
        });
    }
    if spawned {
        let tx_thread = tx.clone();
        let stop_thread = stop.clone();
        spawned = threads.spawn("ping", move || ping_loop(tx_thread, stop_thread));
    }
    if spawned {
        let metrics_thread = metrics.clone();
        let stop_thread = stop.clone();
        let error_thread = error.clone();
        spawned = threads.spawn("ffmpeg-out", move || {
            output_loop(
                stdout,
                sink,
                frame_size,
                ffmpeg_pid,
                metrics_thread,
                stop_thread,
                error_thread,
            )
        });
    }
    if spawned {
        let metrics_thread = metrics.clone();
        let stop_thread = stop.clone();
        spawned = threads.spawn("stats", move || {
            stats_loop(metrics_thread, stop_thread)
        });
    }

    // Depois deste ponto apenas as threads leitora e de ping seguram Senders;
    // quando elas terminarem, a thread escritora sai do `recv`.
    drop(tx);

    if !spawned {
        fail(&stop, &error, "falha ao criar thread interna".to_string());
    }

    // Espera até alguma falha, EOF ou sinal.
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if signals::requested() {
            break;
        }
        if threads.any_finished() {
            fail(
                &stop,
                &error,
                "uma thread interna terminou sem sinalizar o encerramento".to_string(),
            );
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    // Teardown ordenado: para as threads, derruba o socket e mata o ffmpeg
    // (isso desbloqueia leituras/escritas pendentes nos pipes).
    stop.store(true, Ordering::SeqCst);
    let _ = shutdown_stream.shutdown(Shutdown::Both);
    ffmpeg::kill(&mut child);
    threads.join_all();

    let received = metrics.video_frames.load(Ordering::Relaxed);
    let decoded = metrics.output_frames.load(Ordering::Relaxed);
    let drops = metrics.drops.load(Ordering::Relaxed);
    let bytes = metrics.video_bytes.load(Ordering::Relaxed);
    println!(
        "[sessão] encerrada — {decoded} frames decodificados, {received} \
         recebidos, {drops} quedas, {bytes} bytes de vídeo"
    );

    if signals::requested() {
        SessionEnd::Shutdown
    } else {
        let message = lock(&error)
            .take()
            .unwrap_or_else(|| "sessão encerrada (motivo desconhecido)".to_string());
        SessionEnd::Failed(message)
    }
}

/// Imprime um resumo legível do handshake.
fn print_session_header(args: &Args, handshake: &Handshake, frame_size: usize) {
    let show = |key: &str| handshake.field(key).unwrap_or("?");
    let fps = match handshake.f64_field("fps") {
        Some(value) => format!("{value}"),
        None => "?".to_string(),
    };
    let border = "─".repeat(72);

    println!("\n{border}");
    println!(" Camify — sessão iniciada");
    println!("{border}");
    println!(
        " protocolo   : {} ({} campos)",
        handshake.protocol,
        handshake.field_count()
    );
    println!(
        " dispositivo : {} (Android {}, sdk {})",
        show("device"),
        show("android"),
        show("sdk")
    );
    println!(" câmera      : {} ({})", show("camera"), show("facing"));
    println!(
        " resolução   : {}x{} @ {} fps",
        show("width"),
        show("height"),
        fps
    );
    println!(
        " modo        : {}   codec: {}",
        show("mode"),
        show("codec")
    );
    println!(" modos       : {}", show("modes"));
    println!(" bitrate     : {}", show("bitrate"));
    println!(
        " adb         : {}",
        args.device.as_deref().unwrap_or("(dispositivo único)")
    );
    println!(" socket      : 127.0.0.1:{}", args.port);
    println!(
        " sink        : {}{}",
        args.v4l2,
        if args.dry_run {
            " (dry-run, descartando)"
        } else {
            ""
        }
    );
    println!(" frame       : {frame_size} bytes NV12");
    println!("{border}\n");
}

/// Métricas compartilhadas entre as threads.
struct Metrics {
    started: Instant,
    video_frames: AtomicU64,
    video_bytes: AtomicU64,
    drops: AtomicU64,
    output_frames: AtomicU64,
    /// CPU (utime+stime) do ffmpeg acumulada por frame decodificado, em µs.
    decode_us: AtomicU64,
    decode_frames: AtomicU64,
    clock_ready: AtomicBool,
    rtt_us: AtomicU64,
    latency: Mutex<LatencyStats>,
    rate: Mutex<RateCounter>,
}

impl Metrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            video_frames: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            output_frames: AtomicU64::new(0),
            decode_us: AtomicU64::new(0),
            decode_frames: AtomicU64::new(0),
            clock_ready: AtomicBool::new(false),
            rtt_us: AtomicU64::new(0),
            latency: Mutex::new(LatencyStats::new()),
            rate: Mutex::new(RateCounter::new()),
        }
    }

    /// Tempo monotônico da sessão em µs (base para o RateCounter).
    fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros().min(u64::MAX as u128) as u64
    }
}

/// Sinaliza falha uma única vez, preservando o primeiro motivo.
fn fail(stop: &AtomicBool, error: &Mutex<Option<String>>, message: String) {
    if stop.swap(true, Ordering::SeqCst) {
        return;
    }
    *lock(error) = Some(message);
}

/// Thread escritora dedicada: único ponto que escreve no socket.
fn writer_loop(
    mut stream: TcpStream,
    rx: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) {
    while !stop.load(Ordering::Relaxed) {
        let packet = match rx.recv() {
            Ok(packet) => packet,
            Err(_) => return, // todos os Senders foram descartados
        };
        if let Err(err) = stream.write_all(&packet) {
            fail(
                &stop,
                &error,
                format!("falha ao escrever no socket: {err}"),
            );
            return;
        }
    }
    let _ = stream.flush();
}

/// Thread leitora: decodifica o framing, guarda CSD e alimenta o ffmpeg.
fn reader_loop(
    mut reader: BufReader<TcpStream>,
    mut ffmpeg_in: ChildStdin,
    tx: Sender<Vec<u8>>,
    metrics: Arc<Metrics>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) {
    let mut clock = ClockOffset::new();
    let mut csd: Option<Vec<u8>> = None;
    // Só alimentamos o ffmpeg a partir de um keyframe com CSD disponível.
    // Sem isso, conectar no meio de um GOP faz o decoder travar.
    let mut awaiting_keyframe = true;
    let mut last_frame_id: Option<u32> = None;
    let mut payload: Vec<u8> = Vec::new();
    let mut annex: Vec<u8> = Vec::with_capacity(64 * 1024);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let raw_header = match read_header(&mut reader) {
            Ok(Some(header)) => header,
            Ok(None) => {
                fail(
                    &stop,
                    &error,
                    "o dispositivo encerrou a conexão".to_string(),
                );
                break;
            }
            Err(err) => {
                fail(
                    &stop,
                    &error,
                    format!("falha ao ler o header do socket: {err}"),
                );
                break;
            }
        };

        let header = match FrameHeader::parse(&raw_header) {
            Some(header) => header,
            None => {
                fail(
                    &stop,
                    &error,
                    "header inválido (magic/versão/tipo/formato); stream dessincronizado"
                        .to_string(),
                );
                break;
            }
        };

        let payload_size = header.payload_size as usize;
        if payload_size > MAX_PAYLOAD {
            fail(
                &stop,
                &error,
                format!("payload de {payload_size} bytes excede o limite de {MAX_PAYLOAD}"),
            );
            break;
        }

        payload.resize(payload_size, 0);
        if let Err(err) = reader.read_exact(&mut payload) {
            fail(
                &stop,
                &error,
                format!("falha ao ler o payload do socket: {err}"),
            );
            break;
        }

        match header.type_ {
            FrameType::Text => {
                let text = String::from_utf8_lossy(&payload);
                println!("[texto do dispositivo] {}", text.trim());
            }

            FrameType::CodecConfig => {
                if payload.len() > MAX_CSD {
                    eprintln!(
                        "[csd] ignorado: {} bytes excede o limite de {}",
                        payload.len(),
                        MAX_CSD
                    );
                    continue;
                }

                let origem = if is_annexb(&payload) { "Annex B" } else { "AVCC" };
                let mut converted = Vec::with_capacity(payload.len() + 8);
                if to_annexb(&payload, &mut converted) && !converted.is_empty() {
                    println!(
                        "[csd] CODEC_CONFIG: {} bytes {} -> {} bytes Annex B",
                        payload.len(),
                        origem,
                        converted.len()
                    );
                    csd = Some(converted);
                    awaiting_keyframe = true;
                } else {
                    eprintln!(
                        "[csd] CODEC_CONFIG inválido ({} bytes); pedindo keyframe",
                        payload.len()
                    );
                    send_text(&tx, "request_keyframe");
                }
            }

            FrameType::Video => {
                if header.format != FrameFormat::H264 {
                    fail(
                        &stop,
                        &error,
                        format!(
                            "formato de vídeo não suportado nesta versão: {}",
                            header.format.name()
                        ),
                    );
                    break;
                }

                annex.clear();
                if !to_annexb(&payload, &mut annex) {
                    metrics.drops.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "[vídeo] access unit H.264 inválido ({} bytes, nem AVCC nem Annex B); \
                         pedindo keyframe",
                        payload.len()
                    );
                    send_text(&tx, "request_keyframe");
                    continue;
                }

                let keyframe = is_keyframe(header.flags);
                if awaiting_keyframe && !keyframe {
                    // Descarta P-frames até o próximo IDR; não conta como queda.
                    continue;
                }
                if keyframe {
                    match csd.as_deref() {
                        Some(config) => {
                            if let Err(err) = ffmpeg_in.write_all(config) {
                                fail(
                                    &stop,
                                    &error,
                                    format!("falha ao enviar CSD para o ffmpeg: {err}"),
                                );
                                break;
                            }
                        }
                        None => {
                            eprintln!(
                                "[vídeo] keyframe recebido antes do CODEC_CONFIG; \
                                 pedindo keyframe"
                            );
                            send_text(&tx, "request_keyframe");
                            continue;
                        }
                    }
                    awaiting_keyframe = false;
                }

                if let Err(err) = ffmpeg_in.write_all(&annex) {
                    fail(
                        &stop,
                        &error,
                        format!("falha ao enviar vídeo para o ffmpeg: {err}"),
                    );
                    break;
                }

                // Detecta perdas pelo salto de frame_id (fila do device etc.).
                if let Some(previous) = last_frame_id {
                    let delta = header.frame_id.wrapping_sub(previous);
                    if delta > 1 && delta < 1_000_000 {
                        metrics
                            .drops
                            .fetch_add((delta - 1) as u64, Ordering::Relaxed);
                    }
                }
                last_frame_id = Some(header.frame_id);

                metrics.video_frames.fetch_add(1, Ordering::Relaxed);
                metrics
                    .video_bytes
                    .fetch_add(payload.len() as u64, Ordering::Relaxed);
                lock(&metrics.rate).record(payload.len(), metrics.now_us());

                // Latência de chegada: host_now - (pts + offset).
                if clock.has_sample() {
                    let host_pts = clock.to_host(header.pts_us);
                    let latency_us = unix_us() as i128 - host_pts as i128;
                    if (-5_000..=5_000_000).contains(&latency_us) {
                        lock(&metrics.latency).push(latency_us as f64 / 1000.0);
                    }
                }
            }

            FrameType::Pong => {
                if payload.len() != 16 {
                    eprintln!(
                        "[protocolo] PONG com {} bytes (esperado 16), ignorado",
                        payload.len()
                    );
                    continue;
                }

                let mut host_bytes = [0u8; 8];
                host_bytes.copy_from_slice(&payload[0..8]);
                let mut device_bytes = [0u8; 8];
                device_bytes.copy_from_slice(&payload[8..16]);

                let host_send_us = u64::from_le_bytes(host_bytes);
                let device_us = u64::from_le_bytes(device_bytes);
                let host_recv_us = unix_us();

                if host_recv_us >= host_send_us {
                    let rtt = host_recv_us - host_send_us;
                    // RTT absurdo indica relógio errado ou pacote velho.
                    if rtt <= 10_000_000 {
                        clock.update(host_send_us, host_recv_us, device_us);
                        if let Some(best) = clock.best_rtt_us() {
                            metrics.rtt_us.store(best, Ordering::Relaxed);
                            metrics.clock_ready.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }

            FrameType::Ping => {
                println!(
                    "[protocolo] PING inesperado do dispositivo ({} bytes), ignorado",
                    payload.len()
                );
            }
        }
    }
}

/// Lê exatamente 32 bytes; `Ok(None)` significa EOF limpo antes do header.
fn read_header<R: Read>(reader: &mut R) -> std::io::Result<Option<[u8; HEADER_SIZE]>> {
    let mut header = [0u8; HEADER_SIZE];
    let mut first = [0u8; 1];

    loop {
        match reader.read(&mut first) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    header[0] = first[0];
    reader.read_exact(&mut header[1..])?;
    Ok(Some(header))
}

/// Envia um comando TEXT ao dispositivo pelo canal da thread escritora.
fn send_text(tx: &Sender<Vec<u8>>, text: &str) {
    let bytes = text.as_bytes();
    let header = FrameHeader {
        type_: FrameType::Text,
        format: FrameFormat::None,
        flags: 0,
        frame_id: 0,
        pts_us: 0,
        width: 0,
        height: 0,
        payload_size: bytes.len() as u32,
    };
    let mut packet = Vec::with_capacity(HEADER_SIZE + bytes.len());
    packet.extend_from_slice(&header.write());
    packet.extend_from_slice(bytes);
    // Se o canal caiu, a sessão já está terminando; não há o que fazer aqui.
    let _ = tx.send(packet);
}

/// Thread de PING: envia um timestamp do host a cada 2 s.
fn ping_loop(tx: Sender<Vec<u8>>, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }

        let host_us = unix_us();
        let header = FrameHeader {
            type_: FrameType::Ping,
            format: FrameFormat::None,
            flags: 0,
            frame_id: 0,
            pts_us: 0,
            width: 0,
            height: 0,
            payload_size: 8,
        };
        let mut packet = Vec::with_capacity(HEADER_SIZE + 8);
        packet.extend_from_slice(&header.write());
        packet.extend_from_slice(&host_us.to_le_bytes());

        if tx.send(packet).is_err() {
            return;
        }
        if !sleep_interruptible(PING_PERIOD, Some(&stop)) {
            return;
        }
    }
}

/// Thread de saída: lê NV12 do ffmpeg e escreve no sink.
fn output_loop(
    mut stdout: ChildStdout,
    mut sink: Sink,
    frame_size: usize,
    ffmpeg_pid: u32,
    metrics: Arc<Metrics>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) {
    let mut frame = vec![0u8; frame_size];
    let mut last_cpu_us = procstat::cpu_us(ffmpeg_pid);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        match stdout.read_exact(&mut frame) {
            Ok(()) => {
                // Tempo de decode: CPU do ffmpeg (utime+stime) gasta até este
                // frame sair do decoder, descontando a amostra anterior.
                if let Some(cpu_now) = procstat::cpu_us(ffmpeg_pid) {
                    if let Some(previous) = last_cpu_us {
                        metrics
                            .decode_us
                            .fetch_add(cpu_now.saturating_sub(previous), Ordering::Relaxed);
                        metrics.decode_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    last_cpu_us = Some(cpu_now);
                }

                if let Err(err) = sink.write_frame(&frame) {
                    fail(
                        &stop,
                        &error,
                        format!("falha ao escrever no sink v4l2: {err}"),
                    );
                    break;
                }
                metrics.output_frames.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                if !stop.load(Ordering::Relaxed) {
                    let message = if err.kind() == ErrorKind::UnexpectedEof {
                        "o ffmpeg encerrou a saída de vídeo (stream inválido?)".to_string()
                    } else {
                        format!("falha ao ler a saída do ffmpeg: {err}")
                    };
                    fail(&stop, &error, message);
                }
                break;
            }
        }
    }
}

/// Thread de estatísticas (amostra a cada 1 s, imprime a cada 2 s).
fn stats_loop(metrics: Arc<Metrics>, stop: Arc<AtomicBool>) {
    let mut ticks: u64 = 0;

    loop {
        if !sleep_interruptible(STATS_PERIOD, Some(&stop)) {
            return;
        }
        let now = metrics.now_us();
        let (fps, kbps) = {
            let mut rate = lock(&metrics.rate);
            rate.sample(now)
        };

        // RateCounter é amostrado a cada 1 s; a impressão fica a cada 2 s.
        if ticks % 2 == 1 {
            print_stats(&metrics, fps, kbps);
        }
        ticks = ticks.wrapping_add(1);
    }
}

fn print_stats(metrics: &Metrics, fps: f64, kbps: f64) {
    let received = metrics.video_frames.load(Ordering::Relaxed);
    let decoded = metrics.output_frames.load(Ordering::Relaxed);
    let drops = metrics.drops.load(Ordering::Relaxed);

    let (p50, p95) = {
        let latency = lock(&metrics.latency);
        (latency.p50(), latency.p95())
    };

    let decode_frames = metrics.decode_frames.swap(0, Ordering::Relaxed);
    let decode_us = metrics.decode_us.swap(0, Ordering::Relaxed);
    let decode = if decode_frames > 0 {
        format!(
            "{:5.2} ms",
            (decode_us as f64 / decode_frames as f64) / 1000.0
        )
    } else {
        "  -- ms".to_string()
    };

    let rtt = if metrics.clock_ready.load(Ordering::Relaxed) {
        Some(metrics.rtt_us.load(Ordering::Relaxed) as f64 / 1000.0)
    } else {
        None
    };

    println!(
        "[stats] {:5.1} fps | {:7.2} Mbps | rx {received} | decodificados \
         {decoded} | quedas {drops} | lat p50 {} p95 {} | decode {decode} | \
         rtt {}",
        fps,
        kbps / 1000.0,
        format_ms(p50),
        format_ms(p95),
        format_ms(rtt)
    );
}

fn format_ms(value: Option<f64>) -> String {
    match value {
        Some(ms) => format!("{ms:6.1} ms"),
        None => "     -- ms".to_string(),
    }
}

/// Pequeno pool que guarda as threads e as junta em ordem reversa.
struct ThreadPool {
    handles: Vec<(&'static str, JoinHandle<()>)>,
}

impl ThreadPool {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
        }
    }

    fn spawn<F>(&mut self, name: &'static str, body: F) -> bool
    where
        F: FnOnce() + Send + 'static,
    {
        match thread::Builder::new().name(name.to_string()).spawn(body) {
            Ok(handle) => {
                self.handles.push((name, handle));
                true
            }
            Err(err) => {
                eprintln!("erro: não foi possível criar a thread {name}: {err}");
                false
            }
        }
    }

    fn any_finished(&self) -> bool {
        self.handles.iter().any(|(_, handle)| handle.is_finished())
    }

    /// Junta em ordem reversa (estatísticas -> saída -> ping -> leitora ->
    /// escritora), garantindo que os Senders sejam descartados antes de
    /// esperar a thread escritora sair do `recv`.
    fn join_all(&mut self) {
        while let Some((name, handle)) = self.handles.pop() {
            if handle.join().is_err() {
                eprintln!("aviso: a thread {name} terminou com pânico");
            }
        }
    }
}
