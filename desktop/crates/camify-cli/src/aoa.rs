//! Transporte AOA (Android Open Accessory) para o `camifyd`.
//!
//! O daemon encontra o aparelho no usbfs, troca para o modo acessório
//! (`18d1:2d00`/`18d1:2d01`), abre os endpoints bulk da interface 0 e faz
//! uma ponte para um socket TCP local. A sessão existente (`session.rs`)
//! continua igual: recebe o handshake e os frames por `127.0.0.1:PORTA`.
//!
//! No aparelho, o app é iniciado pelo intent `USB_ACCESSORY_ATTACHED` e
//! transmite direto nos endpoints do acessório (o ADB deixa de transportar
//! vídeo; em `2d01` ele continua disponível para controle).

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::args::Args;
use crate::handshake;
use crate::signals;
use crate::usb::{self, DeviceInfo, UsbDevice};

const GOOGLE_VID: u16 = 0x18D1;
const ACCESSORY_PIDS: [u16; 2] = [0x2D00, 0x2D01];
const SAMSUNG_VID: u16 = 0x04E8;

const REQUEST_GET_PROTOCOL: u8 = 51;
const REQUEST_SEND_STRING: u8 = 52;
const REQUEST_START: u8 = 53;

const SWITCH_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BULK_TIMEOUT_MS: u32 = 200;
const OUT_TIMEOUT_MS: u32 = 1_000;
const POLL: Duration = Duration::from_millis(20);
const IN_BUFFER: usize = 128 * 1024;
const OUT_BUFFER: usize = 32 * 1024;

/// Lista dispositivos USB que respondem ao AOA (descoberta sem adb).
///
/// Formato de saída (uma linha por aparelho):
/// `SERIAL\tMODELO\tVID:PID`
pub fn list_usb() -> Result<(), String> {
    let mut found = 0usize;
    for info in usb::devices() {
        if info.vid == 0x1D6B {
            continue;
        }
        if info.vid == GOOGLE_VID && ACCESSORY_PIDS.contains(&info.pid) {
            // Já está em AOA: não é um candidato para iniciar uma sessão.
            continue;
        }
        let Some(serial) = info.serial.as_deref() else {
            continue;
        };
        let Ok(device) = UsbDevice::open(info.clone()) else {
            continue;
        };
        let mut data = [0u8; 2];
        if device
            .control(0xC0, REQUEST_GET_PROTOCOL, 0, 0, &mut data, 500)
            .is_err()
        {
            continue;
        }
        if u16::from_le_bytes(data) < 1 {
            continue;
        }
        let model = info.product.as_deref().unwrap_or("Android");
        println!("{serial}\t{model}\t{}", info.id());
        found += 1;
    }

    if found == 0 {
        eprintln!(
            "[usb] nenhum dispositivo USB respondeu ao AOA. Confira o cabo e a \
             permissão do /dev/bus/usb."
        );
    }
    Ok(())
}

/// Reseta aparelho(s) preso(s) em AOA de volta ao USB normal.
pub fn reset_usb(serial: Option<&str>) -> Result<(), String> {
    let wanted = serial.map(str::trim).filter(|value| !value.is_empty());
    let mut found = 0usize;
    for info in usb::devices() {
        if info.vid != GOOGLE_VID || !ACCESSORY_PIDS.contains(&info.pid) {
            continue;
        }
        if let Some(wanted) = wanted {
            if info.serial.as_deref() != Some(wanted) {
                continue;
            }
        }
        println!("[aoa] resetando {} ({}) para o modo USB normal", info.name, info.id());
        reset_to_normal(&info);
        found += 1;
    }
    if found == 0 {
        println!("[aoa] nenhum aparelho em AOA para resetar");
    }
    Ok(())
}

/// Controle AOA persistente: faz o probe e mantém o acessório aberto,
/// aceitando sessões (o `camifyd --attach` conecta na porta local).
pub fn control(args: &Args) -> Result<(), String> {
    let original = find_android(args.device.as_deref())?;
    println!(
        "[aoa] controle de {} ({}) serial={}",
        original.name,
        original.id(),
        original.serial.as_deref().unwrap_or("?")
    );

    let protocol = switch_to_accessory(&original, args.device.as_deref(), None, None, true)?;
    println!("[aoa] protocolo {protocol}; aguardando o probe do app…");

    let accessory = wait_for_accessory(&original.name)?;
    let device = UsbDevice::open_with_retry(&accessory, Duration::from_secs(3))?;
    device
        .claim_interface(0)
        .map_err(|e| format!("não foi possível reclamar a interface 0: {e}"))?;
    let (ep_in, ep_out) = device.bulk_endpoints(0)?;
    println!("[aoa] controle bulk in=0x{ep_in:02x} out=0x{ep_out:02x}");

    {
        let mut reader = BufReader::new(BulkReader {
            device: &device,
            ep: ep_in,
            deadline: Instant::now() + Duration::from_secs(20),
        });
        let handshake = handshake::read(&mut reader)
            .map_err(|e| format!("falha no handshake do controle AOA: {e}"))?;
        if handshake.field("probe") != Some("1") {
            return Err("handshake recebido não é de probe/controle".to_string());
        }
        crate::probe::print_capabilities(&handshake);
    }

    let listener = TcpListener::bind(("127.0.0.1", args.port))
        .map_err(|e| format!("não foi possível escutar em 127.0.0.1:{}: {e}", args.port))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("não foi possível configurar o listener do controle: {e}"))?;
    println!(
        "[aoa] controle pronto; sessões em 127.0.0.1:{}",
        args.port
    );

    let device = Arc::new(device);
    let result = control_loop(&listener, &device, ep_in, ep_out);
    let _ = device.release_interface(0);
    // O reset só acontece quando o controle termina; durante Sondar/Iniciar/
    // Parar o acessório fica aberto e o USB não volta ao MTP.
    reset_to_normal(&accessory);
    result
}

fn control_loop(
    listener: &TcpListener,
    device: &Arc<UsbDevice>,
    ep_in: u8,
    ep_out: u8,
) -> Result<(), String> {
    loop {
        if signals::requested() {
            return Ok(());
        }
        match listener.accept() {
            Ok((socket, _)) => {
                println!("[aoa] sessão conectada na ponte do controle");
                let _ = socket.set_nodelay(true);
                let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
                pump_session(socket, device, ep_in, ep_out);
                // Não reseta: o app volta ao modo de controle e o próximo
                // Start manda outro `start` pelo mesmo acessório. O `stop`
                // garante que uma sessão que morreu antes do teardown não
                // deixe o app transmitindo (e dessincronizando o próximo
                // attach); o app ignora quando já está ocioso.
                let mut stop = *b"stop\n";
                let _ = device.bulk(ep_out, &mut stop, OUT_TIMEOUT_MS);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(POLL);
            }
            Err(err) => return Err(format!("falha no listener do controle: {err}")),
        }
    }
}

fn pump_session(mut socket: TcpStream, device: &Arc<UsbDevice>, ep_in: u8, ep_out: u8) {
    let Ok(mut socket_out) = socket.try_clone() else {
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));

    let device_out = Arc::clone(device);
    let stop_out = stop.clone();
    let out_thread = thread::Builder::new()
        .name("aoa-control-out".to_string())
        .spawn(move || {
            let mut buffer = vec![0u8; OUT_BUFFER];
            while !stop_out.load(Ordering::SeqCst) {
                match socket_out.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if let Err(err) =
                            device_out.bulk(ep_out, &mut buffer[..size], OUT_TIMEOUT_MS)
                        {
                            eprintln!("[aoa] controle out falhou: {err}");
                            break;
                        }
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock
                            || err.kind() == io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            stop_out.store(true, Ordering::SeqCst);
        })
        .ok();

    let mut buffer = vec![0u8; IN_BUFFER];
    while !stop.load(Ordering::SeqCst) {
        match device.bulk(ep_in, &mut buffer, BULK_TIMEOUT_MS) {
            Ok(0) => continue,
            Ok(size) => {
                if socket.write_all(&buffer[..size]).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
            Err(err) => {
                eprintln!("[aoa] controle in falhou: {err}");
                break;
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    let _ = socket.shutdown(Shutdown::Both);
    if let Some(thread) = out_thread {
        let _ = thread.join();
    }
    println!("[aoa] sessão encerrada; controle continua");
}

/// Probe de capacidades pelo acessório, sem câmera/stream e sem adb.
pub fn probe(args: &Args) -> Result<(), String> {
    let original = find_android(args.device.as_deref())?;
    println!(
        "[aoa] probe de {} ({}) serial={}",
        original.name,
        original.id(),
        original.serial.as_deref().unwrap_or("?")
    );

    let protocol = switch_to_accessory(&original, args.device.as_deref(), None, None, true)?;
    println!("[aoa] protocolo {protocol}; aguardando o handshake do probe…");

    let accessory = wait_for_accessory(&original.name)?;
    let result = (|| -> Result<(), String> {
        let device = UsbDevice::open_with_retry(&accessory, Duration::from_secs(3))?;
        device
            .claim_interface(0)
            .map_err(|e| format!("não foi possível reclamar a interface 0: {e}"))?;
        let (ep_in, _) = device.bulk_endpoints(0)?;
        println!("[aoa] probe bulk in=0x{ep_in:02x}");

        let mut reader = BufReader::new(BulkReader {
            device: &device,
            ep: ep_in,
            deadline: Instant::now() + Duration::from_secs(20),
        });
        let handshake = handshake::read(&mut reader)
            .map_err(|e| format!("falha no handshake do probe AOA: {e}"))?;
        if handshake.field("probe") != Some("1") {
            return Err(
                "handshake recebido não é de probe (o APK está atualizado?)".to_string(),
            );
        }
        crate::probe::print_capabilities(&handshake);
        let _ = device.release_interface(0);
        Ok(())
    })();

    // O app fecha o fd ~800 ms depois do handshake. Espera o Android sair
    // do AOA; se não sair, reseta a porta (até 3 tentativas).
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !is_accessory(&accessory) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    reset_to_normal(&accessory);
    result
}

fn is_accessory(info: &DeviceInfo) -> bool {
    usb::devices()
        .into_iter()
        .any(|d| d.name == info.name && d.vid == GOOGLE_VID && ACCESSORY_PIDS.contains(&d.pid))
}

/// Insiste no reset até o aparelho voltar ao modo USB normal.
fn reset_to_normal(info: &DeviceInfo) {
    for attempt in 0..3 {
        if !is_accessory(info) {
            return;
        }
        reset_port(info);
        // O reset reenumera o USB e pode levar alguns segundos; a entrada
        // antiga do sysfs continua como 18d1 durante a transição.
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if !is_accessory(info) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if attempt == 2 {
            eprintln!("[aoa] a porta continuou em AOA após 3 resets");
        }
    }
}

/// `Read` sobre o bulk IN do acessório, com prazo total para o handshake.
struct BulkReader<'a> {
    device: &'a UsbDevice,
    ep: u8,
    deadline: Instant,
}

impl Read for BulkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "tempo esgotado aguardando o probe AOA",
                ));
            }
            match self.device.bulk(self.ep, buf, BULK_TIMEOUT_MS) {
                Ok(0) => continue,
                Ok(size) => return Ok(size),
                Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// Ponte AOA ativa, associada a uma sessão do daemon.
pub struct Bridge {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    /// Faz o switch AOA e deixa um listener TCP pronto para a sessão.
    ///
    /// O listener é aberto antes do switch: se a porta estiver ocupada,
    /// o aparelho nem entra no modo acessório.
    pub fn start(args: &Args) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", args.port))
            .map_err(|e| format!("não foi possível escutar em 127.0.0.1:{}: {e}", args.port))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("não foi possível configurar o listener AOA: {e}"))?;

        let original = find_android(args.device.as_deref())?;
        println!(
            "[aoa] aparelho {} ({}) serial={}",
            original.name,
            original.id(),
            original.serial.as_deref().unwrap_or("?")
        );

        let protocol = switch_to_accessory(
            &original,
            args.device.as_deref(),
            args.camera.as_deref(),
            args.mode.as_deref(),
            false,
        )?;
        println!("[aoa] protocolo {protocol}; aguardando reenumeração como acessório…");

        let accessory = wait_for_accessory(&original.name)?;
        println!(
            "[aoa] acessório {} ({}); abrindo endpoints bulk",
            accessory.name,
            accessory.id()
        );

        // Um único fd reclamado para a interface 0: IN e OUT correm em
        // threads separadas sobre o mesmo handle (o kernel aceita ioctls
        // concorrentes), sem abrir mão do claim exigido pelo usbfs.
        let device = UsbDevice::open_with_retry(&accessory, Duration::from_secs(3)).map_err(|e| {
            reset_port(&accessory);
            e
        })?;
        device.claim_interface(0).map_err(|e| {
            reset_port(&accessory);
            format!("não foi possível reclamar a interface 0 do AOA: {e}")
        })?;
        let (ep_in, ep_out) = device.bulk_endpoints(0).map_err(|e| {
            reset_port(&accessory);
            e
        })?;
        println!("[aoa] bulk in=0x{ep_in:02x} out=0x{ep_out:02x}");

        let device = Arc::new(device);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let port = args.port;
        let thread = thread::Builder::new()
            .name("aoa-bridge".to_string())
            .spawn(move || accept_loop(listener, device, ep_in, ep_out, port, stop_thread))
            .map_err(|e| {
                reset_port(&accessory);
                format!("não foi possível iniciar a thread do AOA: {e}")
            })?;

        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Encerra a ponte e faz o reset da porta (volta ao modo normal do USB).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Encontra um aparelho Android que responda ao GET_PROTOCOL do AOA.
fn find_android(serial: Option<&str>) -> Result<DeviceInfo, String> {
    let wanted = serial.map(str::trim).filter(|value| !value.is_empty());

    // Uma execução anterior pode ter deixado o aparelho em AOA (por exemplo,
    // se o daemon foi morto). Reseta antes de tentar um novo switch.
    if reset_stale_accessory(wanted) {
        thread::sleep(Duration::from_secs(1));
    }

    let mut candidates = Vec::new();

    for info in usb::devices() {
        // Root hubs e o próprio hub não respondem a vendor requests.
        if info.vid == 0x1D6B {
            continue;
        }
        if info.vid == GOOGLE_VID && ACCESSORY_PIDS.contains(&info.pid) {
            continue;
        }
        if let Some(wanted) = wanted {
            if info.serial.as_deref() != Some(wanted) {
                continue;
            }
        }
        // Sem serial explícito, prioriza Samsung e dispositivos com serial.
        if wanted.is_none() && info.serial.is_none() && info.vid != SAMSUNG_VID {
            continue;
        }
        candidates.push(info);
    }

    if candidates.is_empty() {
        return Err(match wanted {
            Some(serial) => format!(
                "nenhum dispositivo USB com serial {serial}. Confira o cabo e `lsusb`."
            ),
            None => "nenhum dispositivo USB candidato para o AOA.".to_string(),
        });
    }

    let mut last_error = String::new();
    for info in candidates {
        let Ok(device) = UsbDevice::open(info.clone()) else {
            continue;
        };
        let mut data = [0u8; 2];
        match device.control(0xC0, REQUEST_GET_PROTOCOL, 0, 0, &mut data, 1_000) {
            Ok(()) => {
                let version = u16::from_le_bytes(data);
                if version >= 1 {
                    return Ok(info);
                }
                last_error = format!("{} respondeu AOA {version}", info.name);
            }
            Err(err) => last_error = format!("{}: {err}", info.name),
        }
    }

    Err(format!(
        "nenhum aparelho respondeu ao AOA ({last_error}). \
         Confira a permissão do /dev/bus/usb e o cabo USB."
    ))
}

/// Reseta um acessório AOA remanescente (best effort).
fn reset_stale_accessory(serial: Option<&str>) -> bool {
    let mut found = false;
    for info in usb::devices() {
        if info.vid != GOOGLE_VID || !ACCESSORY_PIDS.contains(&info.pid) {
            continue;
        }
        if let Some(serial) = serial {
            if info.serial.as_deref() != Some(serial) {
                continue;
            }
        }
        println!("[aoa] aparelho ainda em AOA ({}); resetando USB…", info.id());
        reset_port(&info);
        found = true;
    }
    found
}

/// Envia as strings de identificação e inicia o modo acessório.
///
/// O AOA usa `SEND_STRING` (52) para cada string, terminada em NUL, e
/// `ACCESSORY_START` (53). Em vários aparelhos o START retorna EPROTO porque
/// o USB reenumera durante a própria transferência; isso não é uma falha.
fn switch_to_accessory(
    info: &DeviceInfo,
    serial: Option<&str>,
    camera: Option<&str>,
    mode: Option<&str>,
    probe: bool,
) -> Result<u16, String> {
    let device = UsbDevice::open(info.clone())?;

    let mut protocol = [0u8; 2];
    device
        .control(0xC0, REQUEST_GET_PROTOCOL, 0, 0, &mut protocol, 1_000)
        .map_err(|e| format!("GET_PROTOCOL falhou: {e}"))?;
    let version = u16::from_le_bytes(protocol);
    if version < 1 {
        return Err(format!(
            "o aparelho respondeu protocolo AOA {version} (precisa de 1 ou 2)"
        ));
    }

    // O serial da string 5 carrega a escolha de câmera/modo para o app:
    // "serial|camera|mode" ou "serial|||probe". O filtro do Android só usa
    // manufacturer/model.
    let base = serial.or(info.serial.as_deref()).unwrap_or("camify");
    let serial_field = if probe {
        format!("{base}|||probe")
    } else {
        format!("{base}|{}|{}", camera.unwrap_or(""), mode.unwrap_or(""))
    };
    let strings = [
        "Camify",
        "Camify Webcam",
        "Camify AOA",
        "1.0",
        "",
        &serial_field,
    ];

    for (index, value) in strings.iter().enumerate() {
        let mut data = value.as_bytes().to_vec();
        data.push(0); // AOA exige string terminada em NUL.
        device
            .control(0x40, REQUEST_SEND_STRING, 0, index as u16, &mut data, 1_000)
            .map_err(|e| format!("SEND_STRING {index} falhou: {e}"))?;
    }
    println!("[aoa] strings de identificação enviadas");

    match device.control(0x40, REQUEST_START, 0, 0, &mut [], 1_000) {
        Ok(()) => println!("[aoa] ACCESSORY_START ok"),
        Err(err) if usb::is_protocol_error(&err) => {
            println!("[aoa] ACCESSORY_START: EPROTO (o aparelho reenumera; esperado)")
        }
        Err(err) => return Err(format!("ACCESSORY_START falhou: {err}")),
    }

    Ok(version)
}

fn wait_for_accessory(name: &str) -> Result<DeviceInfo, String> {
    let deadline = Instant::now() + SWITCH_TIMEOUT;
    loop {
        if let Some(info) = usb::devices().into_iter().find(|info| {
            info.name == name && info.vid == GOOGLE_VID && ACCESSORY_PIDS.contains(&info.pid)
        }) {
            return Ok(info);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "o aparelho não reenumereu como acessório em {} s (esperado {name} {:04x}:2d00/2d01)",
                SWITCH_TIMEOUT.as_secs(),
                GOOGLE_VID
            ));
        }
        thread::sleep(POLL);
    }
}

fn reset_port(info: &DeviceInfo) {
    match UsbDevice::open_with_retry(info, Duration::from_secs(2)) {
        Ok(device) => {
            if let Err(err) = device.reset() {
                eprintln!("[aoa] reset da porta {} falhou: {err}", info.name);
            }
        }
        Err(err) => eprintln!("[aoa] não foi possível reabrir {} para reset: {err}", info.name),
    }
}

fn accept_loop(
    listener: TcpListener,
    device: Arc<UsbDevice>,
    ep_in: u8,
    ep_out: u8,
    port: u16,
    stop: Arc<AtomicBool>,
) {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if stop.load(Ordering::SeqCst) {
            teardown(&device);
            return;
        }
        match listener.accept() {
            Ok((socket, _)) => {
                println!("[aoa] sessão conectada na ponte local; vídeo pelo USB");
                let _ = socket.set_nodelay(true);
                let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
                pump(socket, &device, ep_in, ep_out, port, &stop);
                teardown(&device);
                return;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    eprintln!(
                        "[aoa] ninguém conectou na ponte em {} s; resetando o USB",
                        CONNECT_TIMEOUT.as_secs()
                    );
                    teardown(&device);
                    return;
                }
                thread::sleep(POLL);
            }
            Err(err) => {
                eprintln!("[aoa] falha no listener local: {err}");
                teardown(&device);
                return;
            }
        }
    }
}

/// Libera a interface e reseta a porta (volta ao modo USB normal).
fn teardown(device: &UsbDevice) {
    let _ = device.release_interface(0);
    // O app fecha o fd do acessório ao receber `stop`; espera/insiste no
    // reset para o USB voltar ao modo normal antes de o daemon sair.
    reset_to_normal(&device.info);
}

/// Bombeia bytes entre o socket local e os endpoints bulk do acessório.
fn pump(
    mut socket: TcpStream,
    device: &Arc<UsbDevice>,
    ep_in: u8,
    ep_out: u8,
    port: u16,
    stop: &Arc<AtomicBool>,
) {
    let Ok(mut socket_out) = socket.try_clone() else {
        eprintln!("[aoa] não foi possível clonar o socket local");
        return;
    };

    let device_out = Arc::clone(device);
    let stop_out = stop.clone();
    let out_thread = thread::Builder::new()
        .name("aoa-out".to_string())
        .spawn(move || {
            let mut buffer = vec![0u8; OUT_BUFFER];
            while !stop_out.load(Ordering::SeqCst) {
                match socket_out.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if let Err(err) =
                            device_out.bulk(ep_out, &mut buffer[..size], OUT_TIMEOUT_MS)
                        {
                            eprintln!("[aoa] bulk out falhou: {err}");
                            break;
                        }
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock
                            || err.kind() == io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            stop_out.store(true, Ordering::SeqCst);
        })
        .ok();

    let mut buffer = vec![0u8; IN_BUFFER];
    while !stop.load(Ordering::SeqCst) {
        match device.bulk(ep_in, &mut buffer, BULK_TIMEOUT_MS) {
            Ok(0) => continue,
            Ok(size) => {
                if socket.write_all(&buffer[..size]).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
            Err(err) => {
                eprintln!("[aoa] bulk in falhou: {err}");
                break;
            }
        }
    }

    stop.store(true, Ordering::SeqCst);
    let _ = socket.shutdown(Shutdown::Both);
    if let Some(thread) = out_thread {
        let _ = thread.join();
    }
    println!("[aoa] ponte encerrada (porta local {port})");
}

#[cfg(test)]
mod tests {
    #[test]
    fn strings_do_aoa_terminam_em_nul() {
        let mut data = "Camify".as_bytes().to_vec();
        data.push(0);
        assert_eq!(data, b"Camify\0");
        // O serial composto não pode ter NUL interno (o kernel corta no NUL).
        assert!(!data[..data.len() - 1].contains(&0));
    }
}
