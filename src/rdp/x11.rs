//! On a software GPU, presenting a small RDP update through a fullscreen GPU
//! swapchain still rasterizes the whole window. Use an X11 child drawable for
//! the desktop while eframe continues to own the controls, input and dialogs.
use super::{
    Desktop,
    surface::{Area, Surface},
};
use anyhow::{Context, Result, ensure};
use crossbeam_channel::Sender;
use eframe::egui;
use parking_lot::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::{
    COPY_DEPTH_FROM_PARENT,
    connection::{Connection, RequestConnection},
    protocol::xproto::*,
    rust_connection::RustConnection,
};

#[derive(PartialEq, Eq, Clone, Copy)]
struct Geometry {
    x: i32,
    y: i32,
    w: u16,
    h: u16,
}

pub(super) struct View {
    geometry: Arc<Mutex<Option<Geometry>>>,
    alive: Arc<AtomicBool>,
    wake: Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    desktop: Arc<Desktop>,
}
impl View {
    pub fn new(
        frame: &eframe::Frame,
        render: &eframe::egui_wgpu::RenderState,
        desktop: Arc<Desktop>,
        egui: egui::Context,
    ) -> Option<Self> {
        if render.adapter.get_info().device_type != wgpu::DeviceType::Cpu {
            return None;
        }
        let parent = match frame.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(h) => h.window.try_into().ok()?,
            RawWindowHandle::Xcb(h) => h.window.get(),
            _ => return None,
        };
        let output = Output::new(parent).ok()?;
        let (wake, rx) = crossbeam_channel::bounded(1);
        let geometry = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));
        let (position, running, screen) = (geometry.clone(), alive.clone(), desktop.clone());
        let thread = std::thread::Builder::new()
            .name("x11-present".into())
            .spawn(move || {
                let mut output = output;
                let result = (|| -> Result<()> {
                    while rx.recv().is_ok() && running.load(Ordering::Acquire) {
                        let rect = *position.lock();
                        if let Some(rect) = rect {
                            output.present(rect, &screen)?;
                        } else if output.mapped {
                            output.conn.unmap_window(output.window)?;
                            output.conn.flush()?;
                            output.mapped = false;
                            screen.frame.lock().invalidate();
                            egui.request_repaint();
                        }
                    }
                    Ok(())
                })();
                running.store(false, Ordering::Release);
                if result.is_err() {
                    screen.native_wake.lock().take();
                    screen.frame.lock().invalidate();
                    egui.request_repaint();
                }
            })
            .ok()?;
        Some(Self {
            geometry,
            alive,
            wake,
            thread: Some(thread),
            desktop,
        })
    }
    pub fn place(&self, rect: Option<egui::Rect>, scale: f32) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let next = rect.map(|r| Geometry {
            x: (r.left() * scale).round() as i32,
            y: (r.top() * scale).round() as i32,
            w: (r.width() * scale).round().clamp(1., 16384.) as u16,
            h: (r.height() * scale).round().clamp(1., 16384.) as u16,
        });
        let mut at = self.geometry.lock();
        if *at != next {
            *at = next;
            *self.desktop.native_wake.lock() = next.map(|_| self.wake.clone());
            self.desktop.frame.lock().invalidate();
            let _ = self.wake.try_send(());
        }
        next.is_some()
    }
}
impl Drop for View {
    fn drop(&mut self) {
        self.desktop.native_wake.lock().take();
        self.alive.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Output {
    conn: RustConnection,
    window: u32,
    gc: u32,
    pixmap: Option<u32>,
    depth: u8,
    size: [u16; 2],
    mapped: bool,
    position: Option<Geometry>,
    scratch: Vec<u8>,
}
impl Output {
    fn new(parent: u32) -> Result<Self> {
        let (conn, _) = x11rb::connect(None)?;
        let geometry = conn.get_geometry(parent)?.reply()?;
        let depth = geometry.depth;
        let setup = conn.setup();
        let visual = conn.get_window_attributes(parent)?.reply()?.visual;
        let color = setup
            .roots
            .iter()
            .flat_map(|s| &s.allowed_depths)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == visual)
            .context("X11 visual")?;
        ensure!(
            setup.image_byte_order == ImageOrder::LSB_FIRST
                && color.red_mask == 0xff0000
                && color.green_mask == 0x00ff00
                && color.blue_mask == 0x0000ff
                && setup
                    .pixmap_formats
                    .iter()
                    .any(|f| f.depth == depth && f.bits_per_pixel == 32),
            "X11 pixel format"
        );
        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            parent,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(0),
        )?
        .check()?;
        conn.create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        Ok(Self {
            conn,
            window,
            gc,
            pixmap: None,
            depth,
            size: [0, 0],
            mapped: false,
            position: None,
            scratch: vec![],
        })
    }
    fn present(&mut self, rect: Geometry, desktop: &Desktop) -> Result<()> {
        let geometry_changed = self.position != Some(rect);
        if geometry_changed {
            self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x(rect.x)
                    .y(rect.y)
                    .width(u32::from(rect.w))
                    .height(u32::from(rect.h)),
            )?;
            self.position = Some(rect);
        }
        let size = [rect.w, rect.h];
        if size != self.size {
            let id = self.conn.generate_id()?;
            self.conn
                .create_pixmap(self.depth, id, self.window, rect.w, rect.h)?
                .check()?;
            self.conn.change_window_attributes(
                self.window,
                &ChangeWindowAttributesAux::new().background_pixmap(id),
            )?;
            if let Some(old) = self.pixmap.replace(id) {
                self.conn.free_pixmap(old)?;
            }
            self.size = size;
        }
        // Copy just the damaged destination rectangle; never hold the decoder
        // lock while waiting for the X server or allocating protocol buffers.
        let patch = {
            let mut frame = desktop.frame.lock();
            if geometry_changed || !self.mapped {
                frame.invalidate();
            }
            let Some(area) = frame.dirty.take() else {
                return Ok(());
            };
            scale_patch(&frame, area, size, &mut self.scratch)
        };
        if patch.w == 0 || patch.h == 0 {
            return Ok(());
        }
        let stride = patch.w * 4;
        let max_rows =
            ((self.conn.maximum_request_bytes().saturating_sub(32)) / stride).clamp(1, 65535);
        let pixmap = self.pixmap.context("X11 pixmap")?;
        for (i, rows) in self.scratch.chunks(stride * max_rows).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                self.gc,
                patch.w as u16,
                (rows.len() / stride) as u16,
                patch.x as i16,
                (patch.y + i * max_rows) as i16,
                0,
                self.depth,
                rows,
            )?;
        }
        if !self.mapped {
            self.conn.map_window(self.window)?;
            self.mapped = true;
        }
        self.conn.clear_area(
            false,
            self.window,
            patch.x as i16,
            patch.y as i16,
            patch.w as u16,
            patch.h as u16,
        )?;
        // Fence the presentation worker so a slow X server cannot accumulate stale frames.
        self.conn.get_input_focus()?.reply()?;
        Ok(())
    }
}
fn scale_patch(src: &Surface, a: Area, size: [u16; 2], out: &mut Vec<u8>) -> Area {
    let [sw, sh] = src.size;
    let [dw, dh] = size.map(usize::from);
    let x = (a.x * dw).div_ceil(sw);
    let y = (a.y * dh).div_ceil(sh);
    let w = ((a.x + a.w) * dw).div_ceil(sw) - x;
    let h = ((a.y + a.h) * dh).div_ceil(sh) - y;
    out.resize(w * h * 4, 0);
    for dy in 0..h {
        let row = (y + dy) * sh / dh * sw * 4;
        for dx in 0..w {
            let s = row + (x + dx) * sw / dw * 4;
            let i = (dy * w + dx) * 4;
            out[i..i + 4].copy_from_slice(&[
                src.pixels[s + 2],
                src.pixels[s + 1],
                src.pixels[s],
                255,
            ]);
        }
    }
    Area { x, y, w, h }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaled_damage_matches_a_full_present() {
        let mut src = Surface::default();
        let whole = Area {
            x: 0,
            y: 0,
            w: 5,
            h: 3,
        };
        let mut rgba = vec![0; 5 * 3 * 4];
        src.patch([5, 3], 20, &rgba, whole);
        let mut composite = Vec::new();
        scale_patch(&src, whole, [7, 4], &mut composite);
        let patch = Area {
            x: 1,
            y: 1,
            w: 2,
            h: 1,
        };
        rgba[24..32].copy_from_slice(&[15, 34, 53, 255, 60, 72, 84, 255]);
        src.patch([5, 3], 20, &rgba, patch);
        let mut delta = Vec::new();
        let rect = scale_patch(&src, patch, [7, 4], &mut delta);
        for y in 0..rect.h {
            let off = ((y + rect.y) * 7 + rect.x) * 4;
            composite[off..off + rect.w * 4]
                .copy_from_slice(&delta[y * rect.w * 4..(y + 1) * rect.w * 4]);
        }
        let mut full = Vec::new();
        scale_patch(&src, whole, [7, 4], &mut full);
        assert_eq!(composite, full);
    }
}
