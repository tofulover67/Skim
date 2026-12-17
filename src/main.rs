#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use skim::{app::App, helper, view};

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, pipe, parent] = args.as_slice()
        && flag == helper::FLAG
    {
        let ok = parent.parse().is_ok_and(|p| helper::serve(pipe, p).is_ok());
        std::process::exit(if ok { 0 } else { 1 });
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Skim")
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([640.0, 360.0])
            .with_icon(view::icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Skim",
        options,
        Box::new(move |cc| {
            view::set_up(&cc.egui_ctx);
            let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
                _ => 0,
            };
            Ok(Box::new(App::new(cc.egui_ctx.clone(), hwnd, args.into_iter().next())))
        }),
    )
}
