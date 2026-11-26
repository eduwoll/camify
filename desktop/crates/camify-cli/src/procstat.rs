//! Leitura do tempo de CPU de um processo em `/proc/<pid>/stat`.
//!
//! Usado para estimar o custo real de decode do ffmpeg (utime + stime) por
//! frame decodificado, sem depender de nenhuma crate externa.

use std::fs;

/// Retorna o tempo de CPU (user + system) do processo em microssegundos.
///
/// `None` se o processo não existe mais ou o arquivo não pôde ser lido.
pub fn cpu_us(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;

    // O campo `comm` pode conter espaços/parênteses; o último ')' fecha o nome.
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?.trim_start();

    // Depois de `comm`, os campos começam em `state` (campo 3 do stat).
    // utime = campo 14 (índice 11) e stime = campo 15 (índice 12).
    let mut fields = rest.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;

    let ticks = utime.checked_add(stime)?;
    let hz = clock_ticks_per_second();
    Some(ticks.saturating_mul(1_000_000) / hz)
}

/// `sysconf(_SC_CLK_TCK)`, com fallback para o valor padrão do Linux (100).
fn clock_ticks_per_second() -> u64 {
    const SC_CLK_TCK: i32 = 2;

    extern "C" {
        fn sysconf(name: i32) -> i64;
    }

    // SAFETY: sysconf é thread-safe e apenas consulta uma constante do sistema.
    let value = unsafe { sysconf(SC_CLK_TCK) };
    if value > 0 {
        value as u64
    } else {
        100
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_cpu_do_proprio_processo() {
        let pid = std::process::id();
        assert!(cpu_us(pid).is_some(), "deveria ler /proc/{pid}/stat");
        assert!(cpu_us(u32::MAX).is_none());
    }
}
