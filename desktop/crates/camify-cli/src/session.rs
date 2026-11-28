//! Ciclo de vida de uma sessão: transporte (AOA ou Wi-Fi) -> handshake ->
//! (ffmpeg | raw) -> sink.
//!
//! Em H.264, HEVC e MPEG-4 o vídeo passa pelo ffmpeg; em NV12 raw o leitor
//! escreve direto no sink, sem processo de decode. Cada sessão cria as threads
//! de leitura do socket, escrita no socket (PING e comandos), saída do ffmpeg
//! (quando houver) e estatísticas. Qualquer falha levanta a flag `stop`; o
//! `run` então faz o teardown ordenado (mata o ffmpeg, derruba o socket e
//! junta as threads) e devolve o motivo. O loop externo em `main` reconecta
//! após 2 s.

use std::collections::VecDeque;
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::process::{Child, ChildStdin, ChildStdout};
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
use crate::consumer::ConsumerGate;
use crate::handshake::{self, Handshake, StreamCodec};
use crate::sink::Sink;
use crate::util::{lock, mono_us, sleep_interruptible};
use crate::{aoa, ffmpeg, procstat, signals};

/// Limite de sanidade para um payload de frame (proteção contra lixo no socket).
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

/// Formato fixo da câmera virtual. Trocar o modo do celular não muda o
/// `/dev/video10`, então Chrome/ffplay/Cheese não ficam presos a um formato.
const SINK_WIDTH: u32 = 1920;
const SINK_HEIGHT: u32 = 1080;

/// Frames raw que chegam mais velhos que isso são descartados no host.
/// Sem isso, o backlog de adb/TCP + ffmpeg faz a latência crescer sem parar.
const RAW_MAX_AGE_US: i128 = 1_000_000;

/// Acima desta idade, o host pede ao app uma pausa curta para drenar o
/// backlog de adb/TCP (frames são descartados, não acumulados).
const FLOW_PAUSE_AGE_US: i128 = 250_000;
const FLOW_PAUSE_INTERVAL_MS: u64 = 1_000;
const FLOW_PAUSE_MS: u32 = 500;
/// Limite de sanidade para o CSD (SPS/PPS).
const MAX_CSD: usize = 4 * 1024 * 1024;
/// Timeout para receber o handshake depois de conectar.
///
/// No AOA a confirmação do acessório/permissão no celular pode demorar.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Fatia de espera usada ao sondar o primeiro frame quando o handshake não
/// declara codec. Mantém Ctrl+C responsivo mesmo sem tráfego.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// Tentativas de conexão ao socket encaminhado pelo adb.
const CONNECT_ATTEMPTS: usize = 10;
/// Intervalo entre tentativas de conexão.
const CONNECT_DELAY: Duration = Duration::from_millis(500);
/// Período de amostragem das taxas (a impressão é a cada 2 ticks).
const STATS_PERIOD: Duration = Duration::from_secs(1);
/// Intervalo de PING/PONG.
const PING_PERIOD: Duration = Duration::from_secs(2);
/// Máximo de marcas de entrada aguardando a saída do ffmpeg. Se a saída parar
/// de acompanhar a entrada, as marcas antigas são descartadas.
const PIPE_MARK_CAP: usize = 240;
/// Banda conservadora assumida no Wi-Fi (100 Mbps) para o rate cap do raw e
/// para o aviso exibido no app. O Wi-Fi real varia com o roteador/distância.
const WIFI_LINK_BYTES: u64 = 12_500_000;

/// Como a sessão terminou.
#[derive(Debug)]
pub enum SessionEnd {
    /// SIGINT/SIGTERM ou aviso `stopped` do app: o daemon deve encerrar.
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
    let (stream, reader, handshake, bridge) = prepared;
    let end = run_stream(args, stream, reader, handshake);
    // Mantém a ponte AOA viva durante toda a sessão; ao sair, o reset da
    // porta devolve o aparelho ao modo USB normal.
    drop(bridge);
    end
}

type Prepared = (
    TcpStream,
    BufReader<TcpStream>,
    Handshake,
    Option<aoa::Bridge>,
);

/// Sobe a ponte AOA (switch USB), conecta num `--control` já ativo ou fala
/// direto com o app no Wi-Fi; em todos os casos lê o handshake da sessão.
fn prepare(args: &Args) -> Result<Prepared, String> {
    let wifi = args.host.is_some();
    let bridge = if wifi || args.attach {
        None
    } else {
        let bridge = aoa::Bridge::start(args)?;
        println!(
            "[aoa] ponte local pronta em 127.0.0.1:{} (vídeo pelo USB)",
            args.port
        );
        Some(bridge)
    };

    let mut stream = if wifi {
        crate::wifi::connect_and_start(args)?
    } else {
        connect_with_retry(args.port)?
    };

    stream
        .set_nodelay(true)
        .map_err(|e| format!("não foi possível ativar TCP_NODELAY: {e}"))?;

    if args.attach && !wifi {
        // O controle persistente está com o acessório aberto; este comando
        // manda o app iniciar a captura no mesmo fd.
        let camera = args.camera.as_deref().unwrap_or("");
        let mode = args.mode.as_deref().unwrap_or("");
        let start = format!("start camera={camera} mode={mode}\n");
        stream
            .write_all(start.as_bytes())
            .map_err(|e| format!("não foi possível enviar o comando start: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("não foi possível enviar o comando start: {e}"))?;
    }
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
            // A sessão `--attach`/Wi-Fi já mandou `start`; se o handshake não
            // veio, avisa o app para parar em vez de deixá-lo transmitindo
            // até o watchdog e dessincronizar a próxima sessão.
            if args.attach || wifi {
                let _ = stream.write_all(b"stop\n");
                let _ = stream.flush();
            }
            let message = match err.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut => format!(
                    "tempo esgotado ({} s) aguardando o handshake. O app Camify \
                     está aberto{}?",
                    HANDSHAKE_TIMEOUT.as_secs(),
                    if wifi {
                        " e o Wi-Fi está ativo na mesma rede"
                    } else {
                        " e o streaming foi iniciado"
                    }
                ),
                _ => format!("falha no handshake: {err}"),
            };
            return Err(message);
        }
    };

    stream
        .set_read_timeout(None)
        .map_err(|e| format!("não foi possível remover o timeout de leitura: {e}"))?;

    Ok((stream, reader, handshake, bridge))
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
    mut reader: BufReader<TcpStream>,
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

    let sink_frame_size = match nv12_frame_size(SINK_WIDTH, SINK_HEIGHT) {
        Ok(size) => size,
        Err(message) => return SessionEnd::Failed(message),
    };
    let fps = handshake.u32_field("fps").unwrap_or(30).clamp(1, 240);

    // O codec vem do handshake. Se ele não trouxer nenhuma pista (`codec`,
    // `mode` nem `modes`), olhamos o formato do primeiro frame. O frame
    // sondado é preservado e processado normalmente depois, sem perda.
    let (codec, pending) = if handshake.codec_hint().is_some() {
        (handshake.active_codec(), None)
    } else {
        match probe_codec(&mut reader) {
            Ok(probe) => (probe.codec, probe.pending),
            Err(message) => return SessionEnd::Failed(message),
        }
    };

    // O tamanho NV12 só é obrigatório no modo raw. Nos codecs comprimidos ele
    // serve apenas de informação no cabeçalho da sessão.
    let source_frame_size = match nv12_frame_size(width, height) {
        Ok(size) => Some(size),
        Err(message) if codec.is_raw() => return SessionEnd::Failed(message),
        Err(_) => None,
    };

    print_session_header(
        args,
        &handshake,
        source_frame_size,
        sink_frame_size,
        codec,
    );

    // O sink é SEMPRE aberto em 1920x1080; o restante é escalado no host.
    let mut sink = match Sink::open(&args.v4l2, SINK_WIDTH, SINK_HEIGHT, args.dry_run) {
        Ok(sink) => Some(sink),
        Err(message) => return SessionEnd::Failed(message),
    };

    let mut child: Option<Child> = None;
    let mut output: Option<(ChildStdout, Sink, u32)> = None;
    let needs_scale = width != SINK_WIDTH || height != SINK_HEIGHT;

    let target = match codec {
        StreamCodec::H264 | StreamCodec::Hevc | StreamCodec::Mpeg4 => {
            let input_format = ffmpeg_input_format(codec);
            let scale = if needs_scale {
                Some((SINK_WIDTH, SINK_HEIGHT))
            } else {
                None
            };
            let mut spawned = match ffmpeg::spawn_decode(input_format, scale, args.decoder, fps) {
                Ok(child) => child,
                Err(message) => return SessionEnd::Failed(message),
            };

            let stdin = match spawned.stdin.take() {
                Some(stdin) => stdin,
                None => {
                    ffmpeg::kill(&mut spawned);
                    return SessionEnd::Failed("ffmpeg não expôs stdin".to_string());
                }
            };
            let stdout = match spawned.stdout.take() {
                Some(stdout) => stdout,
                None => {
                    ffmpeg::kill(&mut spawned);
                    return SessionEnd::Failed("ffmpeg não expôs stdout".to_string());
                }
            };
            let pid = spawned.id();
            let sink_out = match sink.take() {
                Some(sink) => sink,
                None => {
                    ffmpeg::kill(&mut spawned);
                    return SessionEnd::Failed("sink de vídeo indisponível".to_string());
                }
            };

            child = Some(spawned);
            output = Some((stdout, sink_out, pid));
            VideoTarget::Compressed {
                codec,
                format: frame_format_for(codec),
                ffmpeg_in: stdin,
                csd: None,
                awaiting_keyframe: true,
                csd_written: false,
            }
        }

        StreamCodec::Raw => {
            let Some(source_frame_size) = source_frame_size else {
                return SessionEnd::Failed(
                    "não foi possível calcular o tamanho do frame NV12".to_string(),
                );
            };
            if !needs_scale {
                let sink_raw = match sink.take() {
                    Some(sink) => sink,
                    None => return SessionEnd::Failed("sink de vídeo indisponível".to_string()),
                };
                println!("[raw] NV12 direto no sink ({width}x{height})");
                VideoTarget::Raw {
                    sink: sink_raw,
                    frame_size: source_frame_size,
                    width,
                    height,
                }
            } else {
                // Raw em resolução menor que o sink: escala sem decodificar.
                let mut spawned = match ffmpeg::spawn_raw_scale(
                    width,
                    height,
                    SINK_WIDTH,
                    SINK_HEIGHT,
                    fps,
                ) {
                    Ok(child) => child,
                    Err(message) => return SessionEnd::Failed(message),
                };
                let stdin = match spawned.stdin.take() {
                    Some(stdin) => stdin,
                    None => {
                        ffmpeg::kill(&mut spawned);
                        return SessionEnd::Failed("ffmpeg não expôs stdin".to_string());
                    }
                };
                let stdout = match spawned.stdout.take() {
                    Some(stdout) => stdout,
                    None => {
                        ffmpeg::kill(&mut spawned);
                        return SessionEnd::Failed("ffmpeg não expôs stdout".to_string());
                    }
                };
                let pid = spawned.id();
                let sink_out = match sink.take() {
                    Some(sink) => sink,
                    None => {
                        ffmpeg::kill(&mut spawned);
                        return SessionEnd::Failed("sink de vídeo indisponível".to_string());
                    }
                };
                child = Some(spawned);
                output = Some((stdout, sink_out, pid));
                println!(
                    "[raw] NV12 {width}x{height} -> ffmpeg scale -> {SINK_WIDTH}x{SINK_HEIGHT}"
                );
                VideoTarget::RawScaled {
                    ffmpeg_in: stdin,
                    frame_size: source_frame_size,
                    width,
                    height,
                }
            }
        }
    };

    let writer_stream = match stream.try_clone() {
        Ok(socket) => socket,
        Err(err) => {
            kill_child(&mut child);
            return SessionEnd::Failed(format!("não foi possível clonar o socket: {err}"));
        }
    };
    let shutdown_stream = match stream.try_clone() {
        Ok(socket) => socket,
        Err(err) => {
            kill_child(&mut child);
            return SessionEnd::Failed(format!("não foi possível clonar o socket: {err}"));
        }
    };
    // O socket original não é mais necessário; os clones acima bastam.
    drop(stream);

    let stop = Arc::new(AtomicBool::new(false));
    // Sem consumidor no /dev/videoN não há decode: o ffmpeg fica ocioso e o
    // fluxo retoma com keyframe quando OBS/Chrome/ffplay abrir a câmera.
    let consumer = Arc::new(if args.dry_run || args.decode_always {
        ConsumerGate::always()
    } else {
        ConsumerGate::monitor(&args.v4l2, stop.clone())
    });
    let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let metrics = Arc::new(Metrics::new());
    // O app avisa (`stopped`) quando encerra a transmissão do lado dele: o
    // daemon deve parar em vez de ficar tentando reconectar.
    let device_stopped = Arc::new(AtomicBool::new(false));

    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // Correlaciona cada frame entregue ao ffmpeg com o NV12 que sai dele.
    let frame_marks: FrameMarks = Arc::new(Mutex::new(VecDeque::new()));

    // Informa ao app a banda estimada do link para o aviso de raw. No Wi-Fi
    // não há uma velocidade negociada como no USB; usamos uma estimativa
    // conservadora de 100 Mbps.
    let wifi = args.host.is_some();
    let usb_speed = if wifi {
        None
    } else {
        usb_speed_mbps(args.device.as_deref())
    };
    let link_bytes = if wifi {
        WIFI_LINK_BYTES
    } else {
        effective_link_bytes(usb_speed)
    };
    if wifi {
        println!(
            "[link] Wi-Fi -> ~{} MB/s estimados",
            link_bytes / 1_000_000
        );
    } else {
        println!(
            "[link] USB {} Mbps -> ~{} MB/s estimados",
            usb_speed.map(|s| s.to_string()).unwrap_or_else(|| "?".into()),
            link_bytes / 1_000_000
        );
    }
    send_text(
        &tx,
        &format!(
            "link={link_bytes} speed_mbps={}",
            usb_speed.map(|s| s.to_string()).unwrap_or_else(|| {
                if wifi {
                    "wifi".into()
                } else {
                    "unknown".into()
                }
            })
        ),
    );

    // Raw: limita o fps de envio à taxa que o link suporta. O app descarta o
    // excedente uniformemente, sem encher adb/TCP e sem pausas.
    if codec == StreamCodec::Raw {
        let frame_bytes = width as u64 * height as u64 * 3 / 2;
        let cap = ((if wifi {
            WIFI_LINK_BYTES
        } else {
            cap_bytes_per_sec(usb_speed)
        }) / frame_bytes.max(1))
            .clamp(1, fps as u64);
        send_text(&tx, &format!("rate={cap}"));
        println!("[rate] raw cap {cap} fps (frame {frame_bytes} B)");
    }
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
        let device_stopped_thread = device_stopped.clone();
        let marks_thread = frame_marks.clone();
        let consumer_thread = consumer.clone();
        spawned = threads.spawn("socket-reader", move || {
            reader_loop(
                reader,
                target,
                pending,
                marks_thread,
                tx_thread,
                metrics_thread,
                stop_thread,
                error_thread,
                device_stopped_thread,
                consumer_thread,
            )
        });
    }
    if spawned {
        let tx_thread = tx.clone();
        let stop_thread = stop.clone();
        spawned = threads.spawn("ping", move || ping_loop(tx_thread, stop_thread));
    }
    if let Some((stdout, sink_out, ffmpeg_pid)) = output {
        if spawned {
            let metrics_thread = metrics.clone();
            let stop_thread = stop.clone();
            let error_thread = error.clone();
            let marks_thread = frame_marks.clone();
            let consumer_thread = consumer.clone();
            spawned = threads.spawn("ffmpeg-out", move || {
                output_loop(
                    stdout,
                    sink_out,
                    sink_frame_size,
                    ffmpeg_pid,
                    marks_thread,
                    metrics_thread,
                    stop_thread,
                    error_thread,
                    consumer_thread,
                )
            });
        }
    }
    if spawned {
        let metrics_thread = metrics.clone();
        let stop_thread = stop.clone();
        spawned = threads.spawn("stats", move || {
            stats_loop(metrics_thread, stop_thread, codec)
        });
    }

    // Guarda um Sender para enviar o comando final `stop` ao app no teardown;
    // depois deste ponto apenas a leitora, o ping e este clone seguram Senders.
    let control_tx = tx.clone();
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

    // Encerramento pedido pelo host (GUI, Ctrl+C, reset): avisa o app para
    // ele parar junto, mantendo GUI e celular no mesmo estado. O writer ainda
    // está vivo porque `control_tx` segura um Sender.
    // No `--attach` o controle sobrevive à sessão e no Wi-Fi o app fica
    // escutando novas conexões: qualquer saída (erro, Ctrl+C, GUI) precisa
    // devolver o app ao modo ocioso. No AOA avulso só um encerramento pedido
    // pelo host manda `stop`.
    if (signals::requested() || args.attach || args.host.is_some())
        && !device_stopped.load(Ordering::SeqCst)
    {
        send_text(&control_tx, "stop");
        thread::sleep(Duration::from_millis(150));
    }
    drop(control_tx);

    // Teardown ordenado: para as threads, derruba o socket e mata o ffmpeg
    // (isso desbloqueia leituras/escritas pendentes nos pipes). No raw não
    // existe ffmpeg, então `child` é `None`.
    stop.store(true, Ordering::SeqCst);
    let _ = shutdown_stream.shutdown(Shutdown::Both);
    kill_child(&mut child);
    threads.join_all();

    let received = metrics.video_frames.load(Ordering::Relaxed);
    let output_frames = metrics.output_frames.load(Ordering::Relaxed);
    let drops = metrics.drops.load(Ordering::Relaxed);
    let bytes = metrics.video_bytes.load(Ordering::Relaxed);
    let label = if codec.is_compressed() {
        "decodificados"
    } else {
        "na saída"
    };
    println!(
        "[sessão] encerrada — {output_frames} frames {label}, {received} \
         recebidos, {drops} quedas, {bytes} bytes de vídeo"
    );

    if device_stopped.load(Ordering::SeqCst) || signals::requested() {
        SessionEnd::Shutdown
    } else {
        let message = lock(&error)
            .take()
            .unwrap_or_else(|| "sessão encerrada (motivo desconhecido)".to_string());
        SessionEnd::Failed(message)
    }
}

/// Mata o ffmpeg, se houver um processo em execução.
fn kill_child(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        ffmpeg::kill(&mut child);
    }
}

/// Nome do demuxer de entrada do ffmpeg (`-f`) para o codec comprimido.
fn ffmpeg_input_format(codec: StreamCodec) -> &'static str {
    match codec {
        StreamCodec::H264 => "h264",
        StreamCodec::Hevc => "hevc",
        StreamCodec::Mpeg4 => "mpeg4",
        StreamCodec::Raw => "rawvideo",
    }
}

/// Formato esperado no header para o codec ativo.
fn frame_format_for(codec: StreamCodec) -> FrameFormat {
    match codec {
        StreamCodec::H264 => FrameFormat::H264,
        StreamCodec::Hevc => FrameFormat::Hevc,
        StreamCodec::Mpeg4 => FrameFormat::Mpeg4,
        StreamCodec::Raw => FrameFormat::Nv12,
    }
}

/// Mapeia o formato do header para o codec. `None` para formato indefinido.
fn codec_from_format(format: FrameFormat) -> Option<StreamCodec> {
    match format {
        FrameFormat::H264 => Some(StreamCodec::H264),
        FrameFormat::Hevc => Some(StreamCodec::Hevc),
        FrameFormat::Mpeg4 => Some(StreamCodec::Mpeg4),
        FrameFormat::Nv12 => Some(StreamCodec::Raw),
        FrameFormat::None => None,
    }
}

/// Imprime um resumo legível do handshake.
fn print_session_header(
    args: &Args,
    handshake: &Handshake,
    source_frame_size: Option<usize>,
    sink_frame_size: usize,
    codec: StreamCodec,
) {
    let show = |key: &str| handshake.field(key).unwrap_or("?");
    let src_width = handshake.u32_field("width").unwrap_or(0);
    let src_height = handshake.u32_field("height").unwrap_or(0);
    let fps = match handshake.f64_field("fps") {
        Some(value) => format!("{value}"),
        None => "?".to_string(),
    };
    let parsed_modes = handshake.modes();
    let modes_text = if parsed_modes.is_empty() {
        show("modes").to_string()
    } else {
        format!("{} ({} válido(s))", show("modes"), parsed_modes.len())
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
    if let Some(cameras) = handshake.field("cameras").filter(|value| !value.is_empty()) {
        println!(" câmeras     : {cameras}");
    }
    println!(
        " resolução   : {}x{} @ {} fps",
        show("width"),
        show("height"),
        fps
    );
    println!(
        " modo        : {}   codec: {} (efetivo: {})",
        show("mode"),
        show("codec"),
        codec.name()
    );
    println!(" modos       : {modes_text}");
    println!(" bitrate     : {}", show("bitrate"));
    let scaled = src_width != SINK_WIDTH || src_height != SINK_HEIGHT;
    let path = if codec.is_compressed() {
        if scaled {
            format!("ffmpeg (decode {} + scale)", codec.name())
        } else {
            format!("ffmpeg (decode {} -> NV12)", codec.name())
        }
    } else if scaled {
        "raw NV12 -> ffmpeg scale".to_string()
    } else {
        "raw NV12 (escrita direta, sem ffmpeg)".to_string()
    };
    println!(" caminho     : {path}");
    println!(
        " decodificador: {}",
        if codec.is_compressed() {
            args.decoder.name()
        } else {
            "— (raw, sem decode)"
        }
    );
    if let Some(host) = args.host.as_deref() {
        println!(" transporte  : Wi-Fi (TCP direto)");
        println!(" host        : {host}:{}", args.port);
    } else {
        println!(" transporte  : AOA (USB bulk direto)");
        println!(
            " usb         : {}",
            args.device.as_deref().unwrap_or("(primeiro aparelho AOA)")
        );
        println!(" socket      : 127.0.0.1:{}", args.port);
    }
    println!(
        " sink        : {}{}",
        args.v4l2,
        if args.dry_run {
            " (dry-run, descartando)"
        } else {
            ""
        }
    );
    let origin = match (codec.is_raw(), source_frame_size) {
        (true, Some(size)) => format!("{size} bytes NV12"),
        (false, Some(size)) => format!(
            "{src_width}x{src_height} comprimido ({size} bytes NV12 equivalentes)"
        ),
        (_, None) => format!("{src_width}x{src_height} comprimido"),
    };
    println!(" frame origem: {origin}");
    println!(
        " sink formato: {SINK_WIDTH}x{SINK_HEIGHT} ({sink_frame_size} bytes, fixo)"
    );
    println!(
        " medição     : chegada (sensor→host), ffmpeg (stdin→stdout), \
         escrita (sink), total (sensor→sink)"
    );
    let fps_num = handshake.u32_field("fps").unwrap_or(30);
    if fps_num > 60 && !args.dry_run {
        let mbps =
            (SINK_WIDTH as u64 * SINK_HEIGHT as u64 * 3 / 2 * fps_num as u64) / 1_000_000;
        println!(
            " aviso       : {fps_num} fps no sink {SINK_WIDTH}x{SINK_HEIGHT} ≈ {mbps} MB/s; \
             use NVDEC e um viewer leve (ou --dry-run)"
        );
    }
    println!("{border}\n");
}

/// Lê a velocidade USB do aparelho pelo serial do adb em /sys.
fn usb_speed_mbps(serial: Option<&str>) -> Option<u32> {
    let serial = serial?;
    let entries = std::fs::read_dir("/sys/bus/usb/devices").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(candidate) = std::fs::read_to_string(path.join("serial")) else {
            continue;
        };
        if candidate.trim() != serial {
            continue;
        }
        let Ok(speed) = std::fs::read_to_string(path.join("speed")) else {
            continue;
        };
        let speed = speed.trim().parse::<f64>().ok()?;
        return Some(speed.round() as u32);
    }
    None
}

/// Capacidade usada para limitar o fps de raw (mais otimista que o aviso).
fn cap_bytes_per_sec(speed_mbps: Option<u32>) -> u64 {
    match speed_mbps.unwrap_or(0) {
        s if s >= 20_000 => 1_200_000_000,
        s if s >= 10_000 => 700_000_000,
        s if s >= 5_000 => 350_000_000,
        _ => 40_000_000, // USB 2.0 medido no A57
    }
}

/// Banda efetiva conservadora para o aviso de raw no app.
fn effective_link_bytes(speed_mbps: Option<u32>) -> u64 {
    match speed_mbps.unwrap_or(0) {
        s if s >= 20_000 => 1_200_000_000,
        s if s >= 10_000 => 700_000_000,
        s if s >= 5_000 => 350_000_000,
        _ => 25_000_000, // USB 2.0: conservador (medido 24–40 MB/s)
    }
}

/// Idade do frame no host, quando o offset de clock já é conhecido.
fn raw_frame_age(clock: &ClockOffset, header: &FrameHeader) -> Option<i128> {
    if !clock.has_sample() || header.pts_us == 0 {
        return None;
    }
    let age = mono_us() as i128 - clock.to_host(header.pts_us) as i128;
    if (0..5_000_000).contains(&age) {
        Some(age)
    } else {
        None
    }
}

/// Raw é independente por frame; descartar um atrasado não quebra o decode.
fn raw_frame_is_stale(clock: &ClockOffset, header: &FrameHeader) -> bool {
    raw_frame_age(clock, header).map(|age| age > RAW_MAX_AGE_US).unwrap_or(false)
}

/// Pede ao app para parar de enviar por um instante, drenando adb/TCP.
fn maybe_request_pause(
    clock: &ClockOffset,
    header: &FrameHeader,
    tx: &Sender<Vec<u8>>,
    last_pause: &mut Instant,
) {
    let Some(age) = raw_frame_age(clock, header) else {
        return;
    };
    if age <= FLOW_PAUSE_AGE_US {
        return;
    }
    if last_pause.elapsed() < Duration::from_millis(FLOW_PAUSE_INTERVAL_MS) {
        return;
    }
    send_text(tx, &format!("pause={FLOW_PAUSE_MS}"));
    eprintln!(
        "[flow] frame com {} ms; pausando {} ms para drenar o link",
        age / 1000,
        FLOW_PAUSE_MS
    );
    *last_pause = Instant::now();
}

/// Calcula o tamanho de um frame NV12 compacto (`w*h*3/2`).
///
/// NV12 exige dimensões pares e positivas. Erros são devolvidos como texto
/// para que a sessão possa encerrar com uma mensagem clara.
fn nv12_frame_size(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("handshake sem width/height válidos (esperado inteiros > 0)".to_string());
    }
    if width % 2 != 0 || height % 2 != 0 {
        return Err(format!(
            "resolução {width}x{height} é ímpar; NV12 exige largura/altura pares"
        ));
    }

    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .map(|value| value / 2)
        .filter(|size| *size > 0)
        .ok_or_else(|| "tamanho de frame NV12 inválido".to_string())
}

/// Confere se o payload recebido tem exatamente o tamanho de um frame NV12.
fn validate_nv12_payload(payload_len: usize, frame_size: usize) -> Result<(), String> {
    if payload_len == frame_size {
        Ok(())
    } else {
        Err(format!(
            "frame NV12 com {payload_len} bytes; esperado {frame_size} (w*h*3/2)"
        ))
    }
}

/// Primeiro frame lido durante a sondagem de codec.
struct Probe {
    codec: StreamCodec,
    /// Primeiro frame lido na sondagem, com o instante de chegada (µs).
    pending: Option<(FrameHeader, Vec<u8>, u64)>,
}

/// Decide o codec pelo formato do primeiro frame, quando o handshake não
/// informa `codec`, `mode` nem `modes`.
///
/// A leitura usa timeout curto para manter Ctrl+C responsivo; frames de
/// controle (TEXT/PING/PONG) são consumidos e apenas o primeiro VIDEO ou
/// CODEC_CONFIG é preservado para o leitor normal.
fn probe_codec(reader: &mut BufReader<TcpStream>) -> Result<Probe, String> {
    reader
        .get_ref()
        .set_read_timeout(Some(PROBE_TIMEOUT))
        .map_err(|e| format!("não foi possível configurar o timeout da sondagem: {e}"))?;

    let result = probe_loop(reader);

    reader
        .get_ref()
        .set_read_timeout(None)
        .map_err(|e| format!("não foi possível remover o timeout da sondagem: {e}"))?;

    result
}

fn probe_loop(reader: &mut BufReader<TcpStream>) -> Result<Probe, String> {
    loop {
        if signals::requested() {
            return Err("encerrado por sinal".to_string());
        }

        let mut raw_header = [0u8; HEADER_SIZE];
        match read_exact_interruptible(reader, &mut raw_header) {
            Ok(true) => {}
            Ok(false) => return Err("conexão encerrada antes do primeiro frame".to_string()),
            Err(err) => return Err(format!("falha ao ler o primeiro frame: {err}")),
        }

        let header = FrameHeader::parse(&raw_header).ok_or_else(|| {
            "header inválido durante a sondagem; stream dessincronizado".to_string()
        })?;

        let payload_size = header.payload_size as usize;
        if payload_size > MAX_PAYLOAD {
            return Err(format!(
                "payload de {payload_size} bytes excede o limite de {MAX_PAYLOAD}"
            ));
        }

        let mut payload = vec![0u8; payload_size];
        match read_exact_interruptible(reader, &mut payload) {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                return Err("conexão encerrada no meio do primeiro frame".to_string());
            }
        }
        // Instante de chegada antes de qualquer processamento.
        let arrival_us = mono_us();

        match header.type_ {
            FrameType::Video => {
                let codec = codec_from_format(header.format).ok_or_else(|| {
                    "primeiro frame VIDEO sem formato definido; impossível escolher o caminho"
                        .to_string()
                })?;
                return Ok(Probe {
                    codec,
                    pending: Some((header, payload, arrival_us)),
                });
            }
            FrameType::CodecConfig => {
                // O CSD só existe no caminho comprimido (H.264/HEVC/MPEG-4).
                let codec = codec_from_format(header.format)
                    .filter(|codec| codec.is_compressed())
                    .ok_or_else(|| {
                        format!(
                            "CODEC_CONFIG com formato {}; esperado H.264, HEVC ou MPEG-4",
                            header.format.name()
                        )
                    })?;
                return Ok(Probe {
                    codec,
                    pending: Some((header, payload, arrival_us)),
                });
            }
            FrameType::Text => {
                let text = String::from_utf8_lossy(&payload);
                println!("[texto do dispositivo] {}", text.trim());
            }
            FrameType::Ping | FrameType::Pong => {
                // Controle consumido antes de o relógio ser inicializado;
                // uma amostra perdida não afeta o restante da sessão.
            }
        }
    }
}

/// Lê exatamente `buf.len()` bytes, mantendo o progresso em timeouts.
///
/// Retorna `Ok(false)` em EOF limpo antes de qualquer byte. Usado apenas na
/// sondagem, onde o socket tem timeout curto para manter Ctrl+C responsivo.
fn read_exact_interruptible<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0usize;

    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "frame truncado (EOF no meio)",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if signals::requested() {
                    return Err(io::Error::new(
                        ErrorKind::Interrupted,
                        "encerrado por sinal",
                    ));
                }
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    Ok(true)
}

/// Destino dos frames de vídeo, escolhido pelo codec ativo.
enum VideoTarget {
    /// H.264/HEVC/MPEG-4: normaliza para Annex B e alimenta o ffmpeg.
    Compressed {
        codec: StreamCodec,
        /// Formato exigido no header para este codec.
        format: FrameFormat,
        ffmpeg_in: ChildStdin,
        csd: Option<Vec<u8>>,
        awaiting_keyframe: bool,
        /// CSD do MPEG-4 já foi enviado ao ffmpeg (VOL).
        csd_written: bool,
    },
    /// Raw: escreve NV12 compacto direto no sink.
    Raw {
        sink: Sink,
        frame_size: usize,
        width: u32,
        height: u32,
    },
    /// Raw em resolução menor: escala no ffmpeg para o sink fixo.
    RawScaled {
        ffmpeg_in: ChildStdin,
        frame_size: usize,
        width: u32,
        height: u32,
    },
}

/// Lê um frame completo (header + payload) reutilizando `payload`.
///
/// Retorna `Ok(None)` em EOF limpo antes do header. Erros de protocolo vêm
/// como `InvalidData` com uma mensagem já pronta para o usuário.
fn read_frame<R: Read>(
    reader: &mut R,
    payload: &mut Vec<u8>,
) -> io::Result<Option<FrameHeader>> {
    let raw_header = match read_header(reader)? {
        Some(header) => header,
        None => return Ok(None),
    };

    let header = FrameHeader::parse(&raw_header).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            "header inválido (magic/versão/tipo/formato); stream dessincronizado",
        )
    })?;

    let payload_size = header.payload_size as usize;
    if payload_size > MAX_PAYLOAD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("payload de {payload_size} bytes excede o limite de {MAX_PAYLOAD}"),
        ));
    }

    payload.resize(payload_size, 0);
    reader.read_exact(payload)?;
    Ok(Some(header))
}

/// Marca de um frame que entrou no stdin do ffmpeg, usada para correlacionar
/// a saída e medir a latência de decode/pipe.
#[derive(Debug, Clone, Copy)]
struct FrameMark {
    /// Instante (relógio monotônico do host) em que o frame foi escrito.
    wrote_us: u64,
    /// PTS do sensor já convertido para o relógio do host.
    pts_host_us: i64,
}

/// Fila compartilhada entre a leitura (entrada do ffmpeg) e a saída.
type FrameMarks = Arc<Mutex<VecDeque<FrameMark>>>;

fn push_mark(marks: &FrameMarks, mark: FrameMark) {
    let mut queue = lock(marks);
    if queue.len() >= PIPE_MARK_CAP {
        queue.pop_front();
    }
    queue.push_back(mark);
}

fn pop_mark(marks: &FrameMarks) -> Option<FrameMark> {
    lock(marks).pop_front()
}

/// Registra a duração do `write()` no sink.
fn record_write_latency(metrics: &Metrics, started_us: u64, done_us: u64) {
    let us = done_us.saturating_sub(started_us);
    if us <= 5_000_000 {
        lock(&metrics.sink_latency).push(us as f64 / 1000.0);
    }
}

/// Registra a latência total no host: PTS do sensor -> frame no sink.
fn record_output_latency(metrics: &Metrics, pts_host_us: i64, done_us: u64) {
    let us = done_us as i128 - pts_host_us as i128;
    if (-5_000..=5_000_000).contains(&us) {
        lock(&metrics.output_latency).push(us as f64 / 1000.0);
    }
}

/// Atualiza bytes/fps, quedas e latência de chegada de um frame de vídeo.
///
/// `arrival_us` é medido logo depois de ler o frame do USB/TCP, antes de
/// convertê-lo para Annex B ou entregá-lo ao ffmpeg/sink. Assim a métrica não
/// inclui o tempo de handoff do processamento.
fn record_video_frame(
    metrics: &Metrics,
    clock: &ClockOffset,
    header: &FrameHeader,
    arrival_us: u64,
    payload_len: usize,
    last_frame_id: &mut Option<u32>,
) {
    // Detecta perdas pelo salto de frame_id (fila do device etc.).
    if let Some(previous) = *last_frame_id {
        let delta = header.frame_id.wrapping_sub(previous);
        if delta > 1 && delta < 1_000_000 {
            metrics
                .drops
                .fetch_add((delta - 1) as u64, Ordering::Relaxed);
        }
    }
    *last_frame_id = Some(header.frame_id);

    metrics.video_frames.fetch_add(1, Ordering::Relaxed);
    metrics
        .video_bytes
        .fetch_add(payload_len as u64, Ordering::Relaxed);
    lock(&metrics.rate).record(payload_len, metrics.now_us());

    // Latência de chegada: arrival - (pts + offset).
    if clock.has_sample() {
        let host_pts = clock.to_host(header.pts_us);
        let latency_us = arrival_us as i128 - host_pts as i128;
        if (-5_000..=5_000_000).contains(&latency_us) {
            lock(&metrics.latency).push(latency_us as f64 / 1000.0);
        }
    }
}

/// Métricas compartilhadas entre as threads.
struct Metrics {
    started: Instant,
    video_frames: AtomicU64,
    video_bytes: AtomicU64,
    drops: AtomicU64,
    stale: AtomicU64,
    output_frames: AtomicU64,
    /// CPU (utime+stime) do ffmpeg acumulada por frame decodificado, em µs.
    decode_us: AtomicU64,
    decode_frames: AtomicU64,
    clock_ready: AtomicBool,
    rtt_us: AtomicU64,
    /// Chegada: PTS do sensor -> leitura do frame no host.
    latency: Mutex<LatencyStats>,
    /// Decode/pipe: stdin do ffmpeg -> stdout com o frame NV12.
    pipe_latency: Mutex<LatencyStats>,
    /// Duração da escrita de um frame no sink.
    sink_latency: Mutex<LatencyStats>,
    /// Total no host: PTS do sensor -> frame escrito no sink.
    output_latency: Mutex<LatencyStats>,
    rate: Mutex<RateCounter>,
}

impl Metrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            video_frames: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            stale: AtomicU64::new(0),
            output_frames: AtomicU64::new(0),
            decode_us: AtomicU64::new(0),
            decode_frames: AtomicU64::new(0),
            clock_ready: AtomicBool::new(false),
            rtt_us: AtomicU64::new(0),
            latency: Mutex::new(LatencyStats::new()),
            pipe_latency: Mutex::new(LatencyStats::new()),
            sink_latency: Mutex::new(LatencyStats::new()),
            output_latency: Mutex::new(LatencyStats::new()),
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

/// Thread leitora: faz o framing e alimenta o caminho escolhido (ffmpeg ou
/// escrita direta de NV12 no sink). É o único escritor do sink no modo raw.
fn reader_loop(
    mut reader: BufReader<TcpStream>,
    mut target: VideoTarget,
    mut pending: Option<(FrameHeader, Vec<u8>, u64)>,
    marks: FrameMarks,
    tx: Sender<Vec<u8>>,
    metrics: Arc<Metrics>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    device_stopped: Arc<AtomicBool>,
    consumer: Arc<ConsumerGate>,
) {
    let mut clock = ClockOffset::new();
    let mut last_frame_id: Option<u32> = None;
    let mut payload: Vec<u8> = Vec::new();
    let mut annex: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut last_pause = Instant::now() - Duration::from_secs(10);
    let mut consuming = consumer.active();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // No primeiro frame sondado (handshake sem codec), reaproveitamos o
        // payload já lido em vez de pedir outro ao socket. O instante de
        // chegada é o da leitura original, antes de qualquer processamento.
        let (header, arrival_us) = if let Some((header, data, arrival_us)) = pending.take() {
            payload = data;
            (header, arrival_us)
        } else {
            match read_frame(&mut reader, &mut payload) {
                Ok(Some(header)) => (header, mono_us()),
                Ok(None) => {
                    fail(
                        &stop,
                        &error,
                        "o dispositivo encerrou a conexão".to_string(),
                    );
                    break;
                }
                Err(err) if err.kind() == ErrorKind::InvalidData => {
                    fail(&stop, &error, err.to_string());
                    break;
                }
                Err(err) => {
                    fail(
                        &stop,
                        &error,
                        format!("falha ao ler o frame do socket: {err}"),
                    );
                    break;
                }
            }
        };

        let active = consumer.active();
        let resumed = active && !consuming;
        consuming = active;

        match header.type_ {
            FrameType::Text => {
                let text = String::from_utf8_lossy(&payload);
                // O app encerrou a transmissão: o daemon também deve parar,
                // em vez de tentar reconectar um stream que não existe mais.
                if text.trim().eq_ignore_ascii_case("stopped") {
                    println!("[sessão] o app encerrou a transmissão; parando o camifyd.");
                    device_stopped.store(true, Ordering::SeqCst);
                    fail(
                        &stop,
                        &error,
                        "o app encerrou a transmissão".to_string(),
                    );
                    break;
                }
                println!("[texto do dispositivo] {}", text.trim());
            }

            FrameType::CodecConfig => match &mut target {
                // No modo raw não existe CSD; ignora silenciosamente.
                VideoTarget::Raw { .. } | VideoTarget::RawScaled { .. } => continue,
                VideoTarget::Compressed {
                    codec,
                    csd,
                    awaiting_keyframe,
                    ..
                } => {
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
                            "[csd] {} CODEC_CONFIG: {} bytes {} -> {} bytes Annex B",
                            codec.name(),
                            payload.len(),
                            origem,
                            converted.len()
                        );
                        *csd = Some(converted);
                        *awaiting_keyframe = true;
                    } else {
                        eprintln!(
                            "[csd] CODEC_CONFIG {} inválido ({} bytes); pedindo keyframe",
                            codec.name(),
                            payload.len()
                        );
                        send_text(&tx, "request_keyframe");
                    }
                }
            },

            FrameType::Video => {
                match &mut target {
                    VideoTarget::Compressed {
                        codec,
                        format,
                        ffmpeg_in,
                        csd,
                        awaiting_keyframe,
                        csd_written,
                    } => {
                        if header.format != *format {
                            fail(
                                &stop,
                                &error,
                                format!(
                                    "recebido frame {} em sessão {} (esperado {}); encerrando \
                                     para não misturar os caminhos. Reinicie o app para alinhar \
                                     o codec do handshake.",
                                    header.format.name(),
                                    codec.name(),
                                    format.name()
                                ),
                            );
                            break;
                        }

                        if !active {
                            *awaiting_keyframe = true;
                            *csd_written = false;
                            continue;
                        }
                        if resumed {
                            *awaiting_keyframe = true;
                            *csd_written = false;
                            send_text(&tx, "request_keyframe");
                        }

                        annex.clear();
                        if !to_annexb(&payload, &mut annex) {
                            metrics.drops.fetch_add(1, Ordering::Relaxed);
                            eprintln!(
                                "[vídeo] access unit {} inválido ({} bytes, nem AVCC nem \
                                 Annex B); pedindo keyframe",
                                codec.name(),
                                payload.len()
                            );
                            send_text(&tx, "request_keyframe");
                            continue;
                        }

                        let keyframe = is_keyframe(header.flags);

                        // O encoder MPEG-4 do MediaCodec não marca keyframes de
                        // forma confiável; o ffmpeg decodifica o ES com o VOL
                        // inicial. Envia todos os frames após o CSD.
                        if *codec == StreamCodec::Mpeg4 {
                            if csd.is_none() {
                                send_text(&tx, "request_keyframe");
                                continue;
                            }
                            if !*csd_written || keyframe {
                                if let Some(config) = csd.as_deref() {
                                    if let Err(err) = ffmpeg_in.write_all(config) {
                                        fail(
                                            &stop,
                                            &error,
                                            format!("falha ao enviar VOL para o ffmpeg: {err}"),
                                        );
                                        break;
                                    }
                                    *csd_written = true;
                                }
                            }
                            push_mark(
                                &marks,
                                FrameMark {
                                    wrote_us: mono_us(),
                                    pts_host_us: clock.to_host(header.pts_us),
                                },
                            );
                            if let Err(err) = ffmpeg_in.write_all(&annex) {
                                fail(
                                    &stop,
                                    &error,
                                    format!("falha ao enviar vídeo para o ffmpeg: {err}"),
                                );
                                break;
                            }
                            // Segue para as métricas no fim do loop.
                        } else {
                        if *awaiting_keyframe && !keyframe {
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
                                        "[vídeo] keyframe {} recebido antes do CODEC_CONFIG; \
                                         pedindo keyframe",
                                        codec.name()
                                    );
                                    send_text(&tx, "request_keyframe");
                                    continue;
                                }
                            }
                            *awaiting_keyframe = false;
                        }

                        push_mark(
                            &marks,
                            FrameMark {
                                wrote_us: mono_us(),
                                pts_host_us: clock.to_host(header.pts_us),
                            },
                        );
                        if let Err(err) = ffmpeg_in.write_all(&annex) {
                            fail(
                                &stop,
                                &error,
                                format!("falha ao enviar vídeo para o ffmpeg: {err}"),
                            );
                            break;
                        }
                        }
                    }

                    VideoTarget::Raw {
                        sink,
                        frame_size,
                        width,
                        height,
                    } => {
                        if header.format != FrameFormat::Nv12 {
                            fail(
                                &stop,
                                &error,
                                format!(
                                    "recebido frame {} em sessão raw NV12 ({width}x{height}); \
                                     encerrando para não misturar os caminhos. Reinicie o app \
                                     para alinhar o codec do handshake.",
                                    header.format.name()
                                ),
                            );
                            break;
                        }

                        if !active {
                            continue;
                        }

                        if let Err(message) = validate_nv12_payload(payload.len(), *frame_size) {
                            fail(
                                &stop,
                                &error,
                                format!("{message} ({width}x{height}); encerrando"),
                            );
                            break;
                        }

                        maybe_request_pause(&clock, &header, &tx, &mut last_pause);
                        if raw_frame_is_stale(&clock, &header) {
                            metrics.stale.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        let write_started_us = mono_us();
                        if let Err(err) = sink.write_frame(&payload) {
                            fail(
                                &stop,
                                &error,
                                format!("falha ao escrever no sink v4l2: {err}"),
                            );
                            break;
                        }
                        let write_done_us = mono_us();
                        record_write_latency(&metrics, write_started_us, write_done_us);
                        if clock.has_sample() && header.pts_us != 0 {
                            record_output_latency(
                                &metrics,
                                clock.to_host(header.pts_us),
                                write_done_us,
                            );
                        }

                        // No raw a saída acontece aqui; não há thread de decode.
                        metrics.output_frames.fetch_add(1, Ordering::Relaxed);
                    }

                    VideoTarget::RawScaled {
                        ffmpeg_in,
                        frame_size,
                        width,
                        height,
                    } => {
                        if header.format != FrameFormat::Nv12 {
                            fail(
                                &stop,
                                &error,
                                format!(
                                    "recebido frame {} em sessão raw NV12 ({width}x{height}); \
                                     encerrando. Reinicie o app para alinhar o codec.",
                                    header.format.name()
                                ),
                            );
                            break;
                        }

                        if !active {
                            continue;
                        }

                        if let Err(message) = validate_nv12_payload(payload.len(), *frame_size) {
                            fail(
                                &stop,
                                &error,
                                format!("{message} ({width}x{height}); encerrando"),
                            );
                            break;
                        }
                        maybe_request_pause(&clock, &header, &tx, &mut last_pause);
                        if raw_frame_is_stale(&clock, &header) {
                            metrics.stale.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        push_mark(
                            &marks,
                            FrameMark {
                                wrote_us: mono_us(),
                                pts_host_us: clock.to_host(header.pts_us),
                            },
                        );
                        if let Err(err) = ffmpeg_in.write_all(&payload) {
                            fail(
                                &stop,
                                &error,
                                format!("falha ao enviar raw para o ffmpeg: {err}"),
                            );
                            break;
                        }
                    }
                }

                record_video_frame(
                    &metrics,
                    &clock,
                    &header,
                    arrival_us,
                    payload.len(),
                    &mut last_frame_id,
                );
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
                let host_recv_us = mono_us();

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

        let host_us = mono_us();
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
    marks: FrameMarks,
    metrics: Arc<Metrics>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    consumer: Arc<ConsumerGate>,
) {
    let mut frame = vec![0u8; frame_size];
    let mut last_cpu_us = procstat::cpu_us(ffmpeg_pid);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        match stdout.read_exact(&mut frame) {
            Ok(()) => {
                // Instante em que o frame NV12 ficou disponível na saída.
                let read_us = mono_us();
                let mark = pop_mark(&marks);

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

                // Sem leitor no /dev/videoN, drena a saída do ffmpeg sem
                // escrever frames velhos no loopback.
                if !consumer.active() {
                    continue;
                }

                let write_started_us = mono_us();
                if let Err(err) = sink.write_frame(&frame) {
                    fail(
                        &stop,
                        &error,
                        format!("falha ao escrever no sink v4l2: {err}"),
                    );
                    break;
                }
                let write_done_us = mono_us();
                record_write_latency(&metrics, write_started_us, write_done_us);
                if let Some(mark) = mark {
                    let pipe_us = read_us.saturating_sub(mark.wrote_us);
                    if pipe_us <= 5_000_000 {
                        lock(&metrics.pipe_latency).push(pipe_us as f64 / 1000.0);
                    }
                    record_output_latency(&metrics, mark.pts_host_us, write_done_us);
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
fn stats_loop(metrics: Arc<Metrics>, stop: Arc<AtomicBool>, codec: StreamCodec) {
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
            print_stats(&metrics, fps, kbps, codec);
        }
        ticks = ticks.wrapping_add(1);
    }
}

fn print_stats(metrics: &Metrics, fps: f64, kbps: f64, codec: StreamCodec) {
    let received = metrics.video_frames.load(Ordering::Relaxed);
    let output = metrics.output_frames.load(Ordering::Relaxed);
    let drops = metrics.drops.load(Ordering::Relaxed);

    let (p50, p95) = {
        let latency = lock(&metrics.latency);
        (latency.p50(), latency.p95())
    };

    // No modo raw a saída acontece na própria leitura, sem decode do ffmpeg.
    let label = if codec.is_compressed() {
        "decodificados"
    } else {
        "saída"
    };
    let decode = if codec.is_compressed() {
        let decode_frames = metrics.decode_frames.swap(0, Ordering::Relaxed);
        let decode_us = metrics.decode_us.swap(0, Ordering::Relaxed);
        let value = if decode_frames > 0 {
            format!(
                "{:5.2} ms",
                (decode_us as f64 / decode_frames as f64) / 1000.0
            )
        } else {
            "  -- ms".to_string()
        };
        format!(" | decode {value}")
    } else {
        String::new()
    };

    let stale = metrics.stale.load(Ordering::Relaxed);
    let rtt = if metrics.clock_ready.load(Ordering::Relaxed) {
        Some(metrics.rtt_us.load(Ordering::Relaxed) as f64 / 1000.0)
    } else {
        None
    };

    println!(
        "[stats] {:5.1} fps | {:7.2} Mbps | rx {received} | {label} {output} | \
         quedas {drops} | idade {stale} | lat p50 {} p95 {}{decode} | rtt {}",
        fps,
        kbps / 1000.0,
        format_ms(p50),
        format_ms(p95),
        format_ms(rtt)
    );

    let (pipe50, pipe95) = {
        let latency = lock(&metrics.pipe_latency);
        (latency.p50(), latency.p95())
    };
    let (sink50, sink95) = {
        let latency = lock(&metrics.sink_latency);
        (latency.p50(), latency.p95())
    };
    let (out50, out95) = {
        let latency = lock(&metrics.output_latency);
        (latency.p50(), latency.p95())
    };
    // Linha separada de propósito: o parser da GUI depende do formato de
    // `[stats]` e ignora linhas desconhecidas.
    println!(
        "[lat] chegada p50 {} p95 {} | ffmpeg p50 {} p95 {} | \
         escrita p50 {} p95 {} | total p50 {} p95 {}",
        format_ms(p50),
        format_ms(p95),
        format_ms(pipe50),
        format_ms(pipe95),
        format_ms(sink50),
        format_ms(sink95),
        format_ms(out50),
        format_ms(out95)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn tamanho_de_frame_nv12() {
        assert_eq!(nv12_frame_size(640, 480), Ok(460_800));
        assert_eq!(nv12_frame_size(960, 540), Ok(777_600));
        assert_eq!(nv12_frame_size(1920, 1080), Ok(3_110_400));

        assert!(nv12_frame_size(0, 480).is_err());
        assert!(nv12_frame_size(640, 0).is_err());
        assert!(nv12_frame_size(641, 480).is_err());
        assert!(nv12_frame_size(640, 481).is_err());
        assert!(nv12_frame_size(u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn mapeia_codecs_para_ffmpeg_e_formato_do_header() {
        assert_eq!(ffmpeg_input_format(StreamCodec::H264), "h264");
        assert_eq!(ffmpeg_input_format(StreamCodec::Hevc), "hevc");
        assert_eq!(ffmpeg_input_format(StreamCodec::Mpeg4), "mpeg4");

        assert_eq!(frame_format_for(StreamCodec::H264), FrameFormat::H264);
        assert_eq!(frame_format_for(StreamCodec::Hevc), FrameFormat::Hevc);
        assert_eq!(frame_format_for(StreamCodec::Mpeg4), FrameFormat::Mpeg4);
        assert_eq!(frame_format_for(StreamCodec::Raw), FrameFormat::Nv12);

        assert_eq!(codec_from_format(FrameFormat::H264), Some(StreamCodec::H264));
        assert_eq!(codec_from_format(FrameFormat::Hevc), Some(StreamCodec::Hevc));
        assert_eq!(
            codec_from_format(FrameFormat::Mpeg4),
            Some(StreamCodec::Mpeg4)
        );
        assert_eq!(codec_from_format(FrameFormat::Nv12), Some(StreamCodec::Raw));
        assert_eq!(codec_from_format(FrameFormat::None), None);

        for codec in [
            StreamCodec::H264,
            StreamCodec::Hevc,
            StreamCodec::Mpeg4,
            StreamCodec::Raw,
        ] {
            assert_eq!(codec_from_format(frame_format_for(codec)), Some(codec));
        }
    }

    #[test]
    fn valida_payload_nv12() {
        assert!(validate_nv12_payload(460_800, 460_800).is_ok());

        let err = validate_nv12_payload(460_799, 460_800).expect_err("tamanho errado");
        assert!(err.contains("460799"), "mensagem: {err}");
        assert!(err.contains("460800"), "mensagem: {err}");
    }

    #[test]
    fn marcas_do_pipeline_limitam_a_fila() {
        let marks: FrameMarks = Arc::new(Mutex::new(VecDeque::new()));
        for i in 0..(PIPE_MARK_CAP as u64 + 5) {
            push_mark(
                &marks,
                FrameMark {
                    wrote_us: i,
                    pts_host_us: i as i64,
                },
            );
        }
        assert_eq!(lock(&marks).len(), PIPE_MARK_CAP);
        // As mais antigas foram descartadas; a fila continua em ordem.
        assert_eq!(pop_mark(&marks).map(|mark| mark.wrote_us), Some(5));
    }

    #[test]
    fn latencia_de_saida_ignora_valores_absurdos() {
        let metrics = Metrics::new();
        // 1 ms: aceito.
        record_output_latency(&metrics, 1_000, 2_000);
        // 10 s: relógio/offset inválido, descartado.
        record_output_latency(&metrics, 0, 10_000_000);
        assert_eq!(lock(&metrics.output_latency).count(), 1);
    }

    /// Sobe um servidor local que envia o handshake, opcionalmente um CSD e
    /// alguns frames NV12 sintéticos. O sink do cliente é `--dry-run`, então
    /// `/dev/video10` nunca é tocado.
    fn spawn_raw_server(
        handshake: String,
        width: u16,
        height: u16,
        send_csd: bool,
        frames: u32,
    ) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("endereço local");

        let handle = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .write_all(handshake.as_bytes())
                .expect("enviar handshake");

            if send_csd {
                let payload = [0u8, 0, 0, 1, 0x67];
                let header = FrameHeader {
                    type_: FrameType::CodecConfig,
                    format: FrameFormat::H264,
                    flags: 0,
                    frame_id: 0,
                    pts_us: 0,
                    width,
                    height,
                    payload_size: payload.len() as u32,
                };
                send_packet(&mut socket, &header, &payload);
            }

            let frame_size = width as usize * height as usize * 3 / 2;
            for id in 0..frames {
                let header = FrameHeader {
                    type_: FrameType::Video,
                    format: FrameFormat::Nv12,
                    flags: 0,
                    frame_id: id,
                    pts_us: id as u64 * 33_333,
                    width,
                    height,
                    payload_size: frame_size as u32,
                };
                let payload: Vec<u8> = (0..frame_size).map(|i| (i % 251) as u8).collect();
                send_packet(&mut socket, &header, &payload);
            }

            // FIN no sentido servidor->cliente encerra a leitura do daemon.
            let _ = socket.shutdown(Shutdown::Write);
            // Mantém o lado de leitura aberto por um instante para que a
            // sessão termine por EOF, e não por uma escrita de PING tardia.
            thread::sleep(Duration::from_millis(300));
        });

        (addr, handle)
    }

    /// Servidor que entrega o handshake e avisa `stopped` (app encerrou).
    fn spawn_stopped_server(handshake: String) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("endereço local");

        let handle = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .write_all(handshake.as_bytes())
                .expect("enviar handshake");
            let payload = b"stopped";
            let header = FrameHeader {
                type_: FrameType::Text,
                format: FrameFormat::None,
                flags: 0,
                frame_id: 0,
                pts_us: 0,
                width: 64,
                height: 48,
                payload_size: payload.len() as u32,
            };
            send_packet(&mut socket, &header, payload);
            thread::sleep(Duration::from_millis(300));
        });

        (addr, handle)
    }

    /// Servidor que só entrega o handshake e fecha o sentido de escrita.
    fn spawn_handshake_only_server(handshake: String) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("endereço local");

        let handle = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .write_all(handshake.as_bytes())
                .expect("enviar handshake");
            let _ = socket.shutdown(Shutdown::Write);
            thread::sleep(Duration::from_millis(300));
        });

        (addr, handle)
    }

    fn ffmpeg_disponivel() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn send_packet(socket: &mut TcpStream, header: &FrameHeader, payload: &[u8]) {
        let mut packet = Vec::with_capacity(HEADER_SIZE + payload.len());
        packet.extend_from_slice(&header.write());
        packet.extend_from_slice(payload);
        socket.write_all(&packet).expect("enviar frame");
    }

    fn run_local_session(addr: SocketAddr) -> SessionEnd {
        let stream = TcpStream::connect(addr).expect("conectar");
        let reader_stream = stream.try_clone().expect("clonar socket");
        let mut reader = BufReader::new(reader_stream);
        let handshake = handshake::read(&mut reader).expect("handshake válido");

        let args = Args {
            port: 0,
            v4l2: "/dev/null".to_string(),
            dry_run: true,
            decode_always: false,
            probe: false,
            list_usb: false,
            reset_usb: false,
            control: false,
            attach: false,
            camera: None,
            mode: None,
            device: None,
            host: None,
            decoder: ffmpeg::Decoder::Cpu,
        };

        run_stream(&args, stream, reader, handshake)
    }

    #[test]
    fn sessao_raw_dry_run_com_servidor_local() {
        let (width, height) = (64u16, 48u16);
        let handshake = format!(
            "CAMIFY 1\ndevice=teste\nwidth={width}\nheight={height}\nfps=30\n\
             bitrate=110592000\ncodec=raw\n\
             mode={width}x{height}@30:110592000:raw\n\
             modes={width}x{height}@30:110592000:raw\n\n"
        );

        let (addr, server) = spawn_raw_server(handshake, width, height, true, 5);
        let end = run_local_session(addr);
        server.join().expect("servidor terminou com pânico");

        match end {
            SessionEnd::Failed(message) => assert!(
                message.contains("encerrou a conexão"),
                "motivo inesperado: {message}"
            ),
            SessionEnd::Shutdown => panic!("não deveria encerrar por sinal"),
        }
    }

    #[test]
    fn stopped_do_app_encerra_a_sessao_sem_reconectar() {
        let handshake = "CAMIFY 1\ndevice=teste\nwidth=64\nheight=48\nfps=30\n\
                         bitrate=110592000\ncodec=raw\n\
                         mode=64x48@30:110592000:raw\n\
                         modes=64x48@30:110592000:raw\n\n";

        let (addr, server) = spawn_stopped_server(handshake.to_string());
        let end = run_local_session(addr);
        server.join().expect("servidor terminou com pânico");

        assert!(
            matches!(end, SessionEnd::Shutdown),
            "o aviso `stopped` deveria encerrar o daemon, veio {end:?}"
        );
    }

    #[test]
    fn fallback_pelo_primeiro_frame_raw() {
        // Sem `codec`, `mode` nem `modes`: a sessão precisa decidir pelo
        // formato do primeiro frame e ainda processá-lo (sem perdê-lo).
        let (width, height) = (64u16, 48u16);
        let handshake = format!(
            "CAMIFY 1\ndevice=teste\nwidth={width}\nheight={height}\nfps=30\n\n"
        );

        let (addr, server) = spawn_raw_server(handshake, width, height, false, 3);
        let end = run_local_session(addr);
        server.join().expect("servidor terminou com pânico");

        match end {
            SessionEnd::Failed(message) => assert!(
                message.contains("encerrou a conexão"),
                "motivo inesperado (fallback não escolheu raw?): {message}"
            ),
            SessionEnd::Shutdown => panic!("não deveria encerrar por sinal"),
        }
    }

    #[test]
    fn sessao_comprimida_dry_run_escolhe_caminho_ffmpeg() {
        if !ffmpeg_disponivel() {
            eprintln!("ffmpeg ausente; teste de sessão comprimida ignorado");
            return;
        }

        for codec in ["hevc", "mpeg4"] {
            let handshake = format!(
                "CAMIFY 1\ndevice=teste\nwidth=1280\nheight=720\nfps=30\n\
                 bitrate=5000000\ncodec={codec}\n\
                 mode=1280x720@30:5000000:{codec}\n\
                 modes=1280x720@30:5000000:{codec}\n\n"
            );

            let (addr, server) = spawn_handshake_only_server(handshake);
            let end = run_local_session(addr);
            server.join().expect("servidor terminou com pânico");

            match end {
                SessionEnd::Failed(message) => assert!(
                    message.contains("encerrou a conexão"),
                    "motivo inesperado no codec {codec}: {message}"
                ),
                SessionEnd::Shutdown => panic!("não deveria encerrar por sinal"),
            }
        }
    }
}
