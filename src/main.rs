#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod app;
mod files;
mod input;
mod rdp;
mod script;
mod session;
mod ssh;
mod terminal;

fn name_matches(name: &str, query: &str) -> bool {
    query.is_empty()
        || name
            .as_bytes()
            .windows(query.len())
            .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
}

fn main() -> eframe::Result {
    let router = std::sync::Arc::new(parking_lot::Mutex::new(input::Router::default()));
    let shared = router.clone();
    let event_loop =
        winit::event_loop::EventLoop::<eframe::UserEvent>::with_user_event().build()?;
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1120., 760.])
            .with_min_inner_size([580., 400.]),
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            present_mode: wgpu::PresentMode::AutoNoVsync,
            desired_maximum_frame_latency: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };
    let app = eframe::create_native(
        "zterm",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, shared)?))),
        &event_loop,
    );
    event_loop.run_app(&mut input::NativeApp { app, router })?;
    Ok(())
}

#[cfg(test)]
mod live_tests;
