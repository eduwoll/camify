//! `camify-gui` — gerenciador nativo do daemon Camify.
//!
//! Janela eframe/egui que lista dispositivos USB (AOA), inicia/para o
//! `camifyd`, abre o viewer e mostra handshake, `[stats]` ao vivo e o log.

mod app;
mod parse;
mod process;
mod sources;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([820.0, 580.0])
            .with_title("Camify Desktop"),
        ..Default::default()
    };

    eframe::run_native(
        "Camify Desktop",
        options,
        Box::new(|cc| Ok(Box::new(app::CamifyApp::new(cc)))),
    )
}
