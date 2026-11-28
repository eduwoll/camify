//! `camifyd` — daemon desktop do Camify.
//!
//! Fluxo: AOA (USB bulk) ou Wi-Fi (TCP) -> handshake -> ffmpeg
//! (H.264/HEVC/MPEG-4 -> NV12) ou escrita direta de NV12 raw ->
//! v4l2loopback. Sem dependências externas além de `camify-core`; o adb não
//! é usado em runtime.

mod aoa;
mod args;
mod consumer;
mod ffmpeg;
mod handshake;
mod probe;
mod procstat;
mod session;
mod signals;
mod sink;
mod usb;
mod util;
mod wifi;

use std::process::ExitCode;
use std::time::Duration;

use args::ParseOutcome;
use session::SessionEnd;

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match args::parse(raw) {
        Ok(ParseOutcome::Help) => {
            print!("{}", args::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Run(parsed)) => parsed,
        Err(message) => {
            eprintln!("erro: {message}\n\n{}", args::USAGE);
            return ExitCode::from(2);
        }
    };

    signals::install();

    if parsed.list_usb {
        return match aoa::list_usb() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("[usb] {message}");
                ExitCode::from(1)
            }
        };
    }

    if parsed.probe {
        return match probe::run(&parsed) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("[probe] {message}");
                ExitCode::from(1)
            }
        };
    }

    if parsed.reset_usb {
        return match aoa::reset_usb(parsed.device.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("[usb] {message}");
                ExitCode::from(1)
            }
        };
    }

    if parsed.control && parsed.host.is_some() {
        eprintln!(
            "[control] --control é exclusivo do AOA; no Wi-Fi use --probe --host ou --host direto."
        );
        return ExitCode::from(2);
    }
    if parsed.attach && parsed.host.is_some() {
        eprintln!(
            "[attach] --attach é exclusivo do controle AOA; no Wi-Fi a sessão conecta \
             direto com --host."
        );
        return ExitCode::from(2);
    }

    if parsed.control {
        return match aoa::control(&parsed) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("[control] {message}");
                ExitCode::from(1)
            }
        };
    }

    println!(
        "Camify daemon {} — Ctrl+C para encerrar",
        env!("CARGO_PKG_VERSION")
    );

    loop {
        if signals::requested() {
            break;
        }

        match session::run(&parsed) {
            SessionEnd::Shutdown => break,
            SessionEnd::Failed(message) => {
                eprintln!("[sessão] {message}");
            }
        }

        if signals::requested() {
            break;
        }
        eprintln!("[reconexão] nova tentativa em 2 s...");
        if !util::sleep_interruptible(Duration::from_secs(2), None) {
            break;
        }
    }

    println!("[camifyd] encerrado");
    ExitCode::SUCCESS
}
