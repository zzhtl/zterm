use eframe::{
    egui,
    egui_wgpu::{self, wgpu},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}
impl Area {
    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }
}

#[derive(Default)]
pub struct Surface {
    pub size: [usize; 2],
    pub(super) pixels: Vec<u8>,
    pub(super) dirty: Option<Area>,
}

impl Surface {
    #[cfg(target_os = "linux")]
    pub(super) fn invalidate(&mut self) {
        let [w, h] = self.size;
        if w > 0 && h > 0 {
            self.dirty = Some(Area { x: 0, y: 0, w, h });
        }
    }
    pub fn patch(&mut self, size: [usize; 2], stride: usize, pixels: &[u8], area: Area) {
        let mut area = area;
        if size != self.size {
            self.size = size;
            self.pixels = vec![0; size[0] * size[1] * 4];
            area = Area {
                x: 0,
                y: 0,
                w: size[0],
                h: size[1],
            };
            self.dirty = None;
        }
        for y in area.y..area.y + area.h {
            let src = y * stride + area.x * 4;
            let dst = (y * size[0] + area.x) * 4;
            self.pixels[dst..dst + area.w * 4].copy_from_slice(&pixels[src..src + area.w * 4]);
        }
        self.dirty = Some(self.dirty.map_or(area, |d| d.union(area)));
    }
}

/// Uploads from the composed backing store, even if multiple paints arrive between redraws.
pub struct DesktopTexture {
    #[cfg(target_os = "linux")]
    native: Option<super::x11::View>,
    render: egui_wgpu::RenderState,
    current: Option<(wgpu::Texture, egui::TextureId)>,
}
impl DesktopTexture {
    pub fn new(
        render: egui_wgpu::RenderState,
        frame: &eframe::Frame,
        desktop: std::sync::Arc<super::Desktop>,
        ui: egui::Context,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let native = super::x11::View::new(frame, &render, desktop, ui);
        #[cfg(not(target_os = "linux"))]
        let _ = (frame, desktop, ui);
        Self {
            render,
            current: None,
            #[cfg(target_os = "linux")]
            native,
        }
    }
    pub fn native(&self, rect: Option<egui::Rect>, scale: f32) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.native.as_ref().is_some_and(|n| n.place(rect, scale))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (rect, scale);
            false
        }
    }
    pub fn update(&mut self, frame: &mut Surface) -> Option<egui::TextureId> {
        if let Some(area) = frame.dirty.take() {
            let [w, h] = frame.size;
            let size = wgpu::Extent3d {
                width: w as u32,
                height: h as u32,
                depth_or_array_layers: 1,
            };
            if self.current.as_ref().is_none_or(|(t, _)| t.size() != size) {
                self.release();
                let texture = self.render.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("RDP desktop"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                let id = self.render.renderer.write().register_native_texture(
                    &self.render.device,
                    &texture.create_view(&Default::default()),
                    wgpu::FilterMode::Linear,
                );
                self.current = Some((texture, id));
            }
            if let Some((texture, _)) = &self.current {
                self.render.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: area.x as u32,
                            y: area.y as u32,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &frame.pixels[(area.y * w + area.x) * 4..],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(w as u32 * 4),
                        rows_per_image: None,
                    },
                    wgpu::Extent3d {
                        width: area.w as u32,
                        height: area.h as u32,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        self.current.as_ref().map(|(_, id)| *id)
    }
    fn release(&mut self) {
        if let Some((_, id)) = self.current.take() {
            self.render.renderer.write().free_texture(&id);
        }
    }
}
impl Drop for DesktopTexture {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
impl Surface {
    pub fn rgb(&self, x: usize, y: usize) -> Option<[u8; 3]> {
        if x >= self.size[0] || y >= self.size[1] {
            return None;
        }
        let i = (y * self.size[0] + x) * 4;
        Some([self.pixels[i], self.pixels[i + 1], self.pixels[i + 2]])
    }
    pub fn sample(&self, x: usize, y: usize) -> Option<u8> {
        if x >= self.size[0] || y >= self.size[1] {
            return None;
        }
        self.pixels.get((y * self.size[0] + x) * 4).copied()
    }
}
