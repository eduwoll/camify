//! Detecta se a câmera virtual (`/dev/videoN`) está sendo consumida.
//!
//! O `camifyd` é o produtor: ele abre o v4l2loopback para escrita, mas o
//! kernel não informa de forma portátil quantos leitores existem. Para não
//! decodificar vídeo à toa, usamos `inotify` no dispositivo (eventos de
//! `open`/`close`) e, na dúvida, varremos `/proc/<pid>/fd` para confirmar.
//! Um consumidor é o OBS/Chrome/ffplay/viewer da GUI, incluindo o preview
//! opcional da listagem.

use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Intervalo do loop do monitor (também usado no fallback por `/proc`).
const POLL_PERIOD: Duration = Duration::from_millis(250);
/// Tempo sem eventos de close antes de confirmar via `/proc` que a câmera
/// ficou ociosa. Evita pausar/retomar em aberturas rápidas de enumeração.
const IDLE_GRACE: Duration = Duration::from_millis(1_000);

const IN_CLOSE_WRITE: u32 = 0x0000_0008;
const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
const IN_OPEN: u32 = 0x0000_0020;
const IN_Q_OVERFLOW: u32 = 0x0000_4000;
const IN_NONBLOCK: c_int = 0o4000;
const IN_CLOEXEC: c_int = 0o2000000;

extern "C" {
    fn inotify_init1(flags: c_int) -> c_int;
    fn inotify_add_watch(fd: c_int, pathname: *const c_char, mask: u32) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

/// Portão consultado pelas threads de decode/escrita.
///
/// `Always` é usado em `--dry-run` (sem sink real) e em `--decode-always`.
pub struct ConsumerGate {
    active: Option<Arc<AtomicBool>>,
}

impl ConsumerGate {
    /// Sempre ativo: comportamento anterior, sem monitorar o dispositivo.
    pub fn always() -> Self {
        Self { active: None }
    }

    /// Monitora `path` até `stop` ficar verdadeiro.
    ///
    /// O estado inicial já é lido de forma síncrona: se o OBS já estiver com a
    /// câmera aberta quando a sessão começa, o primeiro frame é processado.
    pub fn monitor(path: &str, stop: Arc<AtomicBool>) -> Self {
        let target = PathBuf::from(path);
        let target = fs::canonicalize(&target).unwrap_or(target);
        let own_pid = process::id();
        let active = Arc::new(AtomicBool::new(device_has_consumers(&target, own_pid)));
        if !active.load(Ordering::SeqCst) {
            println!(
                "[idle] sem consumidor em {}; decode pausado até a câmera ser aberta",
                target.display()
            );
        }

        let flag = active.clone();
        thread::spawn(move || {
            if let Some(inotify) = Inotify::new(&target) {
                monitor_inotify(inotify, &target, own_pid, flag, stop);
            } else {
                monitor_polling(&target, own_pid, flag, stop);
            }
        });

        Self {
            active: Some(active),
        }
    }

    /// Há consumidor? `Always` responde sempre `true`.
    pub fn active(&self) -> bool {
        self.active
            .as_ref()
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(true)
    }
}

/// Caminho rápido: eventos de open/close do dispositivo.
fn monitor_inotify(
    inotify: Inotify,
    target: &Path,
    own_pid: u32,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    // Fecha a corrida entre a varredura inicial e o add_watch: se alguém
    // abriu o dispositivo nesse intervalo, o evento não chegou.
    if device_has_consumers(target, own_pid) && !active.swap(true, Ordering::SeqCst) {
        println!(
            "[idle] consumidor detectado em {}; retomando o decode",
            target.display()
        );
    }

    let mut close_deadline: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let (saw_open, saw_close, overflow) = inotify.read_events();
        if overflow {
            // Eventos perdidos: uma varredura única resolve o estado.
            if device_has_consumers(target, own_pid) {
                if !active.swap(true, Ordering::SeqCst) {
                    println!(
                        "[idle] consumidor detectado em {}; retomando o decode",
                        target.display()
                    );
                }
            } else if active.swap(false, Ordering::SeqCst) {
                println!(
                    "[idle] nenhum consumidor em {}; decode pausado",
                    target.display()
                );
            }
            close_deadline = None;
        } else {
            if saw_open {
                close_deadline = None;
                if !active.swap(true, Ordering::SeqCst) {
                    println!(
                        "[idle] consumidor detectado em {}; retomando o decode",
                        target.display()
                    );
                }
            }
            if saw_close {
                close_deadline = Some(Instant::now());
            }
        }
        if let Some(deadline) = close_deadline {
            if deadline.elapsed() >= IDLE_GRACE {
                close_deadline = None;
                // Confirma no /proc: pode haver outro leitor ou um dup aberto.
                if !device_has_consumers(target, own_pid)
                    && active.swap(false, Ordering::SeqCst)
                {
                    println!(
                        "[idle] nenhum consumidor em {}; decode pausado",
                        target.display()
                    );
                }
            }
        }
        thread::sleep(POLL_PERIOD);
    }
}

/// Fallback quando `inotify` não está disponível.
fn monitor_polling(
    target: &Path,
    own_pid: u32,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut misses = 0u32;
    while !stop.load(Ordering::Relaxed) {
        if device_has_consumers(target, own_pid) {
            misses = 0;
            if !active.swap(true, Ordering::SeqCst) {
                println!(
                    "[idle] consumidor detectado em {}; retomando o decode",
                    target.display()
                );
            }
        } else {
            misses = misses.saturating_add(1);
            if misses >= 4 && active.swap(false, Ordering::SeqCst) {
                println!(
                    "[idle] nenhum consumidor em {}; decode pausado",
                    target.display()
                );
            }
        }
        thread::sleep(POLL_PERIOD);
    }
}

/// Handle mínimo de inotify.
struct Inotify {
    fd: c_int,
}

impl Inotify {
    fn new(path: &Path) -> Option<Self> {
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: vetor de bytes com NUL final e fd usado somente aqui.
        let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let watch = unsafe {
            inotify_add_watch(
                fd,
                c_path.as_ptr(),
                IN_OPEN | IN_CLOSE_NOWRITE | IN_CLOSE_WRITE,
            )
        };
        if watch < 0 {
            unsafe {
                close(fd);
            }
            return None;
        }
        Some(Self { fd })
    }

    /// Lê os eventos pendentes. O fd é nonblocking; `EAGAIN` vira "nada".
    fn read_events(&self) -> (bool, bool, bool) {
        let mut buf = [0u8; 4096];
        let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n <= 0 {
            return (false, false, false);
        }
        let n = n as usize;
        let mut saw_open = false;
        let mut saw_close = false;
        let mut overflow = false;
        let mut offset = 0usize;
        while offset + 16 <= n {
            let mask = u32::from_ne_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
            let len =
                u32::from_ne_bytes(buf[offset + 12..offset + 16].try_into().unwrap()) as usize;
            if mask & IN_OPEN != 0 {
                saw_open = true;
            }
            if mask & (IN_CLOSE_NOWRITE | IN_CLOSE_WRITE) != 0 {
                saw_close = true;
            }
            if mask & IN_Q_OVERFLOW != 0 {
                overflow = true;
            }
            offset += 16 + len;
        }
        (saw_open, saw_close, overflow)
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        unsafe {
            close(self.fd);
        }
    }
}

/// Varre `/proc` atrás de algum fd aberto em `target`, ignorando `own_pid`.
///
/// Falha ao ler `/proc` é tratada como "em uso" para não deixar a câmera
/// travada sem decode em ambientes restritos.
fn device_has_consumers(target: &Path, own_pid: u32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = fs::read_link(fd.path()) {
                if link == target {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn always_fica_ativo() {
        assert!(ConsumerGate::always().active());
    }

    #[test]
    fn inotify_detecta_abertura_e_fechamento() {
        let path = std::env::temp_dir().join(format!(
            "camify-inotify-{}-{}.tmp",
            process::id(),
            thread::current().name().unwrap_or("test")
        ));
        fs::write(&path, b"x").unwrap();
        let inotify = Inotify::new(&path).expect("inotify disponível");

        let file = fs::File::open(&path).unwrap();
        let mut opened = false;
        for _ in 0..20 {
            if inotify.read_events().0 {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        drop(file);

        let mut closed = false;
        for _ in 0..20 {
            if inotify.read_events().1 {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_file(path);
        assert!(opened, "IN_OPEN não chegou");
        assert!(closed, "IN_CLOSE não chegou");
    }

    #[test]
    fn detecta_fd_aberto_no_proprio_processo() {
        let path = std::env::temp_dir().join(format!(
            "camify-consumer-{}-{}.tmp",
            process::id(),
            thread::current().name().unwrap_or("test")
        ));
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"x").unwrap();
        let target = fs::canonicalize(&path).unwrap();

        // Excluir um pid inexistente faz a varredura considerar o próprio teste.
        assert!(device_has_consumers(&target, 0));

        drop(file);
        assert!(!device_has_consumers(&target, 0));
        let _ = fs::remove_file(path);
    }
}
