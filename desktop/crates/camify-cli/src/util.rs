//! Utilitários pequenos compartilhados pelo daemon.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::signals;

/// Trava um mutex recuperando o conteúdo mesmo se outra thread entrou em
/// pânico (evita `unwrap` e mantém o daemon vivo).
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Dorme por `duration`, mas acorda cedo (em fatias de até 100 ms) se houver
/// pedido de encerramento ou se `stop` for levantado.
///
/// Retorna `true` se dormiu o tempo completo, `false` se foi interrompido.
pub fn sleep_interruptible(duration: Duration, stop: Option<&AtomicBool>) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if signals::requested() {
            return false;
        }
        if let Some(flag) = stop {
            if flag.load(Ordering::Relaxed) {
                return false;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

/// Relógio wall clock do host em microssegundos desde a epoch.
///
/// É o mesmo relógio usado nos timestamps de PING/PONG; se o relógio do
/// sistema for ajustado durante a sessão, a latência pode ficar estranha até
/// o próximo PONG com RTT menor.
pub fn unix_us() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_micros().min(u64::MAX as u128) as u64,
        Err(_) => 0,
    }
}
