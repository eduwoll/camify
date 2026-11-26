//! Tratamento mínimo de SIGINT/SIGTERM sem crates externas.
//!
//! O handler apenas levanta uma flag atômica (async-signal-safe). O loop
//! principal consulta essa flag e faz o encerramento ordenado: mata o ffmpeg,
//! derruba o socket e junta as threads.

use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};

/// Pedido de encerramento (SIGINT/SIGTERM).
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;

extern "C" {
    // Declaração direta da função da libc; o símbolo já vem linkado pelo std.
    fn signal(signum: c_int, handler: extern "C" fn(c_int)) -> usize;
}

extern "C" fn handle_signal(_signum: c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Instala os handlers de SIGINT e SIGTERM.
pub fn install() {
    // SAFETY: o handler é async-signal-safe (apenas store atômico) e a libc
    // está disponível no processo. Ignoramos o valor de retorno de `signal`.
    unsafe {
        let _ = signal(SIGINT, handle_signal);
        let _ = signal(SIGTERM, handle_signal);
    }
}

/// Retorna `true` se o usuário pediu para encerrar.
pub fn requested() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}
