use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::process::Command;

use ab_glyph::{point, Font, FontVec, ScaleFont};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{delegate_noop, QueueHandle};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_v2::ZwpInputMethodV2, zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
};

use super::{Client, Result};
use crate::View;

const BACKGROUND: u8 = 28;
const ROW_HEIGHT: usize = 36;
const PADDING: usize = 9;
const MAX_WIDTH: usize = 900;

pub(super) struct Popup {
    _role: ZwpInputPopupSurfaceV2,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    font: FontVec,
    visible: bool,
}

impl Popup {
    pub(super) fn new(
        surface: wl_surface::WlSurface,
        shm: wl_shm::WlShm,
        method: &ZwpInputMethodV2,
        handle: &QueueHandle<Client>,
    ) -> Result<Self> {
        let output = Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}\n", ":lang=zh-cn"])
            .output()?;
        if !output.status.success() {
            return Err("cannot find a Chinese candidate font".into());
        }
        let output = String::from_utf8(output.stdout)?;
        let mut lines = output.lines();
        let path = lines.next().ok_or("no Chinese candidate font installed")?;
        let index = lines.next().unwrap_or("0").parse()?;
        let font = FontVec::try_from_vec_and_index(std::fs::read(path)?, index)?;
        let role = method.get_input_popup_surface(&surface, handle, ());
        Ok(Self {
            _role: role,
            surface,
            shm,
            font,
            visible: false,
        })
    }

    pub(super) fn hide(&mut self) {
        if self.visible {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            self.visible = false;
        }
    }

    pub(super) fn update(&mut self, view: &View, handle: &QueueHandle<Client>) -> Result<()> {
        let (first, page_size) = if view.show_lookup && view.page_size > 0 {
            let first = (view.cursor / view.page_size) * view.page_size;
            (first, view.page_size)
        } else {
            (0, 0)
        };
        let page = view
            .candidates
            .iter()
            .skip(first)
            .take(page_size)
            .enumerate();
        let has_candidates = page.len() > 0;
        if view.preedit.is_empty() && !has_candidates {
            self.hide();
            return Ok(());
        }
        let mut rows = Vec::new();
        if !view.preedit.is_empty() {
            let mut preedit = view.preedit.clone();
            if view.caret < preedit.len() && preedit.is_char_boundary(view.caret) {
                preedit.insert(view.caret, '|');
            }
            rows.push(vec![(preedit, false)]);
        }
        if has_candidates {
            rows.push(
                page.map(|(index, candidate)| {
                    (
                        format!("{} {}   ", index + 1, candidate),
                        index == view.cursor % view.page_size,
                    )
                })
                .collect(),
            );
        }
        let height = ROW_HEIGHT * rows.len();

        let mut glyphs = Vec::new();
        let font = self.font.as_scaled(22.0);
        let mut width = 2 * PADDING;
        let baseline = (ROW_HEIGHT as f32 + font.ascent() + font.descent()) / 2.0;
        for (row, labels) in rows.iter().enumerate() {
            let mut x = PADDING as f32;
            'labels: for (label, selected) in labels {
                for character in label.chars() {
                    let mut glyph = font.scaled_glyph(character);
                    glyph.position = point(x, baseline + (row * ROW_HEIGHT) as f32);
                    x += font.h_advance(glyph.id);
                    if x.ceil() as usize + PADDING > MAX_WIDTH {
                        break 'labels;
                    }
                    glyphs.push((glyph, *selected));
                }
            }
            width = width.max((x.ceil() as usize + PADDING).min(MAX_WIDTH));
        }
        let mut pixels = vec![BACKGROUND; width * height * 4];
        for (glyph, selected) in glyphs {
            if let Some(outline) = self.font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                let color = if selected {
                    [248, 208, 124]
                } else {
                    [235, 235, 235]
                };
                outline.draw(|gx, gy, coverage| {
                    let gx = bounds.min.x as i32 + gx as i32;
                    let gy = bounds.min.y as i32 + gy as i32;
                    if gx >= 0 && gy >= 0 && (gx as usize) < width && (gy as usize) < height {
                        let offset = (gy as usize * width + gx as usize) * 4;
                        let blend = |channel: u8| {
                            (f32::from(BACKGROUND)
                                + (f32::from(channel) - f32::from(BACKGROUND)) * coverage)
                                as u32
                        };
                        let pixel = blend(color[0]) << 16 | blend(color[1]) << 8 | blend(color[2]);
                        pixels[offset..offset + 4].copy_from_slice(&pixel.to_ne_bytes());
                    }
                });
            }
        }
        // Each commit owns an immutable buffer, so it remains valid while the compositor reads it.
        let fd = unsafe { libc::memfd_create(c"waypinyin-candidates".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(&pixels)?;
        let pool = self
            .shm
            .create_pool(file.as_fd(), pixels.len() as i32, handle, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Xrgb8888,
            handle,
            (),
        );
        pool.destroy();
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage(0, 0, width as i32, height as i32);
        self.surface.commit();
        buffer.destroy();
        self.visible = true;
        Ok(())
    }
}

delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
