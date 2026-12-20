use crate::ui_kit::{button, section_card, theme, BtnStyle};
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Vec2,
};
use esp_vault_core::{
    hex_decode, hex_encode, send_ipc, widget_spec, DisplayConfig, DisplayWidget, IpcRequest,
    IpcResponse, DISPLAY_CFG_SIZE, DISPLAY_HEIGHT, DISPLAY_WIDTH, DW_BIG_VALUE, DW_CUSTOM_TEXT,
    DW_GALLERY, DW_HEADER, DW_NONE, DW_SPACE_RING, DW_SPEED_GRAPH, DW_SPEED_READ, DW_SPEED_WRITE,
    DW_STORAGE_BAR, DW_STORAGE_TEXT, DW_SYSTEM_INFO, DW_VAULT_STATE, WIDGET_SPECS,
};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GrayImage, ImageFormat, ImageReader};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const CANVAS_SCALE: f32 = 4.0;
const FB_WIDTH: usize = 128;
const FB_HEIGHT: usize = 64;
const FB_BYTES: usize = 1024;
const MAX_SOURCE_FRAMES: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubTab {
    Constructor,
    Gallery,
}

#[derive(Clone)]
struct PreviewData {
    width: u32,
    height: u32,
    present: bool,
    panel: String,
    fb: Vec<u8>,
}

#[derive(Clone, Debug)]
struct DeviceAsset {
    name: String,
    size: u32,
    frames: u16,
    fps: u8,
}

enum Job {
    LoadAll,
    ApplyPreview(DisplayConfig),
    Save(DisplayConfig),
    ListAssets,
    Upload { name: String, data: Vec<u8> },
    Delete { name: String },
}

enum Res {
    Loaded {
        config: Result<DisplayConfig, String>,
        assets: Result<Vec<DeviceAsset>, String>,
        preview: Result<PreviewData, String>,
    },
    Preview(Result<PreviewData, String>),
    Saved {
        result: Result<(), String>,
        preview: Result<PreviewData, String>,
    },
    Assets(Result<Vec<DeviceAsset>, String>),
    Uploaded(Result<String, String>),
    Deleted(Result<String, String>),
}

fn parse_assets(list: &str) -> Vec<DeviceAsset> {
    let mut out = Vec::new();
    for line in list.lines() {
        let mut it = line.split('|');
        let name = it.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let size = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let frames = it.next().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
        let fps = it.next().and_then(|v| v.parse::<u8>().ok()).unwrap_or(8);
        out.push(DeviceAsset {
            name: name.to_string(),
            size,
            frames,
            fps,
        });
    }
    out
}

fn parse_preview_bytes(p: &[u8]) -> Result<PreviewData, String> {
    if p.len() < 4 + FB_BYTES {
        return Err("Short display preview response".into());
    }
    let present = p[0] != 0;
    let panel = match p[1] {
        1 => "SH1106".to_string(),
        _ => "SSD1306".to_string(),
    };
    Ok(PreviewData {
        width: p[2] as u32,
        height: p[3] as u32,
        present,
        panel,
        fb: p[4..4 + FB_BYTES].to_vec(),
    })
}

fn worker_get_config() -> Result<DisplayConfig, String> {
    match send_ipc(&IpcRequest::DisplayGetConfig, 8) {
        Ok(IpcResponse::DisplayConfig { config_hex }) => {
            let bytes = hex_decode(&config_hex).map_err(|e| e.to_string())?;
            if bytes.len() < DISPLAY_CFG_SIZE {
                return Err("Malformed display config from device".into());
            }
            DisplayConfig::decode(&bytes).ok_or_else(|| "Unsupported display config version".into())
        }
        Ok(IpcResponse::Err { error }) => Err(error),
        Ok(_) => Err("Unexpected daemon response".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn worker_preview() -> Result<PreviewData, String> {
    match send_ipc(&IpcRequest::DisplayPreview, 8) {
        Ok(IpcResponse::DisplayPreview {
            pixels_hex, present, panel, width, height,
        }) => {
            let fb = hex_decode(&pixels_hex).map_err(|e| e.to_string())?;
            if fb.len() < FB_BYTES {
                return Err("Malformed preview pixels".into());
            }
            Ok(PreviewData {
                width,
                height,
                present,
                panel,
                fb,
            })
        }
        Ok(IpcResponse::Err { error }) => Err(error),
        Ok(_) => Err("Unexpected daemon response".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn worker_list_assets() -> Result<Vec<DeviceAsset>, String> {
    match send_ipc(&IpcRequest::GalleryList, 8) {
        Ok(IpcResponse::GalleryList { list }) => Ok(parse_assets(&list)),
        Ok(IpcResponse::Err { error }) => Err(error),
        Ok(_) => Err("Unexpected daemon response".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn worker_apply(cfg: &DisplayConfig, persist: bool) -> Result<(), String> {
    let bytes = cfg.encode();
    let req = IpcRequest::DisplayApplyConfig {
        config_hex: hex_encode(&bytes),
        persist,
    };
    match send_ipc(&req, 14) {
        Ok(IpcResponse::Ok { .. }) => Ok(()),
        Ok(IpcResponse::Err { error }) => Err(error),
        Ok(_) => Err("Unexpected daemon response".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn spawn_worker() -> (Sender<Job>, Receiver<Res>) {
    let (tx, rx) = mpsc::channel::<Job>();
    let (rtx, rrx) = mpsc::channel::<Res>();
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            let res = match job {
                Job::LoadAll => {
                    let config = worker_get_config();
                    let assets = worker_list_assets();
                    let preview = worker_preview();
                    Res::Loaded {
                        config,
                        assets,
                        preview,
                    }
                }
                Job::ApplyPreview(cfg) => {
                    let applied = worker_apply(&cfg, false);
                    let preview = match applied {
                        Ok(()) => worker_preview(),
                        Err(e) => Err(e),
                    };
                    Res::Preview(preview)
                }
                Job::Save(cfg) => {
                    let result = worker_apply(&cfg, true);
                    let preview = if result.is_ok() { worker_preview() } else { Err("not saved".into()) };
                    Res::Saved { result, preview }
                }
                Job::ListAssets => Res::Assets(worker_list_assets()),
                Job::Upload { name, data } => {
                    let req = IpcRequest::GalleryUpload {
                        name: name.clone(),
                        data_hex: hex_encode(&data),
                    };
                    let res = match send_ipc(&req, 30) {
                        Ok(IpcResponse::Ok { message, .. }) => Ok(message.unwrap_or_else(|| format!("Uploaded '{}'", name))),
                        Ok(IpcResponse::Err { error }) => Err(error),
                        Ok(_) => Err("Unexpected daemon response".into()),
                        Err(e) => Err(e.to_string()),
                    };
                    Res::Uploaded(res)
                }
                Job::Delete { name } => {
                    let req = IpcRequest::GalleryDelete { name: name.clone() };
                    match send_ipc(&req, 15) {
                        Ok(IpcResponse::Ok { message, .. }) => Res::Deleted(Ok(message.unwrap_or_else(|| format!("Deleted '{}'", name)))),
                        Ok(IpcResponse::Err { error }) => Res::Deleted(Err(error)),
                        Ok(_) => Res::Deleted(Err("Unexpected daemon response".into())),
                        Err(e) => Res::Deleted(Err(e.to_string())),
                    }
                }
            };
            let _ = rtx.send(res);
        }
    });
    (tx, rrx)
}

#[derive(Clone)]
struct GallerySource {
    frames: Vec<GrayImage>,
    delays_ms: Vec<u32>,
    total_ms: u32,
}

#[derive(Clone, Debug)]
struct GalleryOptions {
    fit: u8,       // 0 contain, 1 cover, 2 stretch
    dither: u8,    // 0 FS, 1 Atkinson, 2 Bayer4x4, 3 threshold
    threshold: u8, // 0..255 (bias for dither modes, cut-off for threshold mode)
    brightness: i32,
    contrast: i32,
    invert: bool,
    fps: u8,
    max_frames: u8,
}

impl Default for GalleryOptions {
    fn default() -> Self {
        Self {
            fit: 0,
            dither: 0,
            threshold: 128,
            brightness: 0,
            contrast: 0,
            invert: false,
            fps: 10,
            max_frames: 48,
        }
    }
}

#[derive(Clone)]
struct ConvertedAsset {
    frames: Vec<Vec<u8>>,
    fps: u8,
}

impl ConvertedAsset {
    fn to_evg_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.frames.len() * FB_BYTES);
        out.extend_from_slice(b"EVG1");
        out.extend_from_slice(&(self.frames.len() as u16).to_le_bytes());
        out.push(self.fps.clamp(1, 15));
        out.push(0u8);
        out.extend_from_slice(&(FB_BYTES as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for f in &self.frames {
            out.extend_from_slice(f);
        }
        out
    }
}

fn sanitize_asset_name(input: &str) -> String {
    let stem = Path::new(input)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let mut base = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' {
            base.push(ch);
        } else {
            base.push('_');
        }
        if base.len() >= 24 {
            break;
        }
    }
    while base.starts_with('_') {
        base.remove(0);
    }
    if base.is_empty() {
        base.push_str("image");
    }
    format!("{}.evg", base)
}

fn decode_source(path: &Path) -> Result<GallerySource, String> {
    let reader = ImageReader::open(path)
        .map_err(|e| format!("Cannot open image: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("Cannot detect image format: {}", e))?;
    let format = reader.format();
    let raw_frames: Vec<(DynamicImage, u32)> = if format == Some(ImageFormat::Gif) {
        let file = File::open(path).map_err(|e| format!("Cannot open GIF: {}", e))?;
        let decoder = GifDecoder::new(BufReader::new(file))
            .map_err(|e| format!("Cannot decode GIF: {}", e))?;
        let mut out = Vec::new();
        for frame in decoder.into_frames() {
            let frame = frame.map_err(|e| format!("GIF frame decode error: {}", e))?;
            let (num, den) = frame.delay().numer_denom_ms();
            let delay = if den > 0 { (num / den).max(20) } else { 100 };
            out.push((DynamicImage::ImageRgba8(frame.into_buffer()), delay));
            if out.len() >= MAX_SOURCE_FRAMES {
                break;
            }
        }
        if out.is_empty() {
            return Err("GIF contains no frames".into());
        }
        out
    } else {
        let img = reader.decode().map_err(|e| format!("Cannot decode image: {}", e))?;
        vec![(img, 100)]
    };

    let mut frames: Vec<GrayImage> = Vec::with_capacity(raw_frames.len());
    let mut delays_ms: Vec<u32> = Vec::with_capacity(raw_frames.len());
    let mut total_ms: u32 = 0;
    for (img, delay) in raw_frames {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut gray = GrayImage::new(w, h);
        for (x, y, p) in rgba.enumerate_pixels() {
            let [r, g, b, a] = p.0;
            let alpha = a as f32 / 255.0;
            let lum = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) * alpha;
            gray.put_pixel(x, y, image::Luma([lum.round().clamp(0.0, 255.0) as u8]));
        }
        // Bound source memory: fit inside 256x256 while preserving aspect
        let scale = (256.0f32 / w as f32).min(256.0f32 / h as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        let frame = if nw == w && nh == h {
            gray
        } else {
            image::imageops::resize(&gray, nw, nh, FilterType::Triangle)
        };
        total_ms = total_ms.saturating_add(delay);
        frames.push(frame);
        delays_ms.push(delay);
    }
    Ok(GallerySource {
        frames,
        delays_ms,
        total_ms: total_ms.max(20),
    })
}

fn sample_bilinear(img: &GrayImage, sx: f32, sy: f32) -> f32 {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w <= 0 || h <= 0 {
        return 0.0;
    }
    let x = sx.clamp(0.0, (w - 1) as f32);
    let y = sy.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let p00 = img.get_pixel(x0 as u32, y0 as u32).0[0] as f32;
    let p10 = img.get_pixel(x1 as u32, y0 as u32).0[0] as f32;
    let p01 = img.get_pixel(x0 as u32, y1 as u32).0[0] as f32;
    let p11 = img.get_pixel(x1 as u32, y1 as u32).0[0] as f32;
    let top = p00 + (p10 - p00) * fx;
    let bot = p01 + (p11 - p01) * fx;
    top + (bot - top) * fy
}

fn frame_to_luma_fit(img: &GrayImage, fit: u8, opts: &GalleryOptions, out: &mut [f32; 8192]) {
    let sw = img.width() as f32;
    let sh = img.height() as f32;
    let dw = DISPLAY_WIDTH as f32;
    let dh = DISPLAY_HEIGHT as f32;
    let (scale, ox, oy) = match fit {
        0 => {
            // contain
            let s = (dw / sw).min(dh / sh);
            (s, (dw - sw * s) * 0.5, (dh - sh * s) * 0.5)
        }
        1 => {
            // cover
            let s = (dw / sw).max(dh / sh);
            (s, (dw - sw * s) * 0.5, (dh - sh * s) * 0.5)
        }
        _ => (0.0, 0.0, 0.0),
    };
    let contrast = 1.0 + opts.contrast as f32 / 100.0;
    let bias = opts.brightness as f32 * 2.55;
    let invert = opts.invert;
    for y in 0..FB_HEIGHT {
        for x in 0..FB_WIDTH {
            let lum = if fit == 2 {
                // stretch
                let sx = ((x as f32 + 0.5) * sw / dw) - 0.5;
                let sy = ((y as f32 + 0.5) * sh / dh) - 0.5;
                sample_bilinear(img, sx, sy)
            } else {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                if px < ox || px >= ox + sw * scale || py < oy || py >= oy + sh * scale {
                    0.0
                } else {
                    let sx = (px - ox) / scale - 0.5;
                    let sy = (py - oy) / scale - 0.5;
                    sample_bilinear(img, sx, sy)
                }
            };
            let mut v = (lum - 128.0) * contrast + 128.0 + bias;
            if invert {
                v = 255.0 - v;
            }
            out[y * FB_WIDTH + x] = v.clamp(0.0, 255.0);
        }
    }
}

fn pack_luma_1bit(luma: &[f32; 8192], dither: u8, threshold: u8, out: &mut [u8; FB_BYTES]) {
    out.fill(0);
    let set = |out: &mut [u8; FB_BYTES], x: usize, y: usize, on: bool| {
        if on {
            out[(y >> 3) * FB_WIDTH + x] |= 1u8 << (y & 7);
        }
    };
    match dither {
        3 => {
            // hard threshold
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    set(out, x, y, luma[y * FB_WIDTH + x] >= th);
                }
            }
        }
        2 => {
            // ordered Bayer 4x4
            const M: [[f32; 4]; 4] = [
                [0.0, 8.0, 2.0, 10.0],
                [12.0, 4.0, 14.0, 6.0],
                [3.0, 11.0, 1.0, 9.0],
                [15.0, 7.0, 13.0, 5.0],
            ];
            let bias = threshold as f32 - 128.0;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let t = (M[y & 3][x & 3] + 0.5) / 16.0 * 255.0 + bias * 0.4;
                    set(out, x, y, luma[y * FB_WIDTH + x] >= t);
                }
            }
        }
        0 => {
            // Floyd–Steinberg
            let mut buf = *luma;
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    let old = buf[i];
                    let on = old >= th;
                    set(out, x, y, on);
                    let new = if on { 255.0 } else { 0.0 };
                    let err = old - new;
                    if x + 1 < FB_WIDTH {
                        buf[i + 1] += err * 7.0 / 16.0;
                    }
                    if y + 1 < FB_HEIGHT {
                        let j = i + FB_WIDTH;
                        if x > 0 {
                            buf[j - 1] += err * 3.0 / 16.0;
                        }
                        buf[j] += err * 5.0 / 16.0;
                        if x + 1 < FB_WIDTH {
                            buf[j + 1] += err * 1.0 / 16.0;
                        }
                    }
                }
            }
        }
        _ => {
            // Atkinson
            let mut buf = *luma;
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    let old = buf[i];
                    let on = old >= th;
                    set(out, x, y, on);
                    let new = if on { 255.0 } else { 0.0 };
                    let err = (old - new) / 8.0;
                    if x + 1 < FB_WIDTH {
                        buf[i + 1] += err;
                    }
                    if x + 2 < FB_WIDTH {
                        buf[i + 2] += err;
                    }
                    if y + 1 < FB_HEIGHT {
                        let j = i + FB_WIDTH;
                        if x > 0 {
                            buf[j - 1] += err;
                        }
                        buf[j] += err;
                        if x + 1 < FB_WIDTH {
                            buf[j + 1] += err;
                        }
                    }
                    if y + 2 < FB_HEIGHT {
                        buf[i + 2 * FB_WIDTH] += err;
                    }
                }
            }
        }
    }
}

fn convert_source(source: &GallerySource, opts: &GalleryOptions) -> ConvertedAsset {
    let fps = opts.fps.clamp(1, 15);
    let frame_ms = 1000u32 / fps as u32;
    let n_src = source.frames.len();
    let (indices, output_frames): (Vec<usize>, usize) = if n_src <= 1 {
        (vec![0], 1)
    } else {
        let count = ((source.total_ms + frame_ms / 2) / frame_ms)
            .max(1)
            .min(opts.max_frames.max(1) as u32) as usize;
        let mut idxs = Vec::with_capacity(count);
        let mut cum = Vec::with_capacity(n_src);
        let mut t = 0u32;
        for d in &source.delays_ms {
            t = t.saturating_add(*d);
            cum.push(t);
        }
        for i in 0..count {
            let t_ms = (i as u32) * frame_ms;
            let mut si = 0usize;
            for (k, end) in cum.iter().enumerate() {
                if t_ms < *end {
                    si = k;
                    break;
                }
                si = k;
            }
            idxs.push(si.min(n_src - 1));
        }
        (idxs, count)
    };
    let mut frames = Vec::with_capacity(output_frames);
    let mut luma = [0f32; 8192];
    for si in indices {
        frame_to_luma_fit(&source.frames[si], opts.fit, opts, &mut luma);
        let mut out = [0u8; FB_BYTES];
        pack_luma_1bit(&luma, opts.dither, opts.threshold, &mut out);
        frames.push(out.to_vec());
    }
    ConvertedAsset { frames, fps }
}

fn fb_to_color_image(fb: &[u8]) -> ColorImage {
    let mut rgba = vec![0u8; FB_WIDTH * FB_HEIGHT * 4];
    for y in 0..FB_HEIGHT {
        for x in 0..FB_WIDTH {
            let bit = if y / 8 * FB_WIDTH + x < fb.len() {
                (fb[(y / 8) * FB_WIDTH + x] >> (y & 7)) & 1
            } else {
                0
            };
            let off = (y * FB_WIDTH + x) * 4;
            if bit != 0 {
                rgba[off] = 228;
                rgba[off + 1] = 246;
                rgba[off + 2] = 255;
                rgba[off + 3] = 255;
            } else {
                rgba[off] = 7;
                rgba[off + 1] = 12;
                rgba[off + 2] = 20;
                rgba[off + 3] = 255;
            }
        }
    }
    ColorImage::from_rgba_unmultiplied([FB_WIDTH, FB_HEIGHT], &rgba)
}

#[derive(Clone, Copy)]
enum DragMode {
    Move { idx: usize, grab_x: f32, grab_y: f32 },
    Resize { idx: usize },
}

pub struct DisplayTab {
    worker_tx: Sender<Job>,
    worker_rx: Receiver<Res>,
    busy: bool,
    preview_pending: bool,
    sub_tab: SubTab,
    config: DisplayConfig,
    selected_widget: Option<usize>,
    preview: Option<PreviewData>,
    preview_tex: Option<TextureHandle>,
    drag: Option<DragMode>,
    assets: Vec<DeviceAsset>,
    status: Option<(String, bool)>,
    loaded_once: bool,
    last_preview_try: Instant,

    // Gallery editor
    source: Option<GallerySource>,
    source_path: Option<PathBuf>,
    opts: GalleryOptions,
    converted: Option<ConvertedAsset>,
    convert_err: Option<String>,
    gallery_name: String,
    local_tex: Option<TextureHandle>,
    local_frame: usize,
    last_local_frame_ms: Instant,
    opts_dirty: bool,
}

impl DisplayTab {
    pub fn new() -> Self {
        let (worker_tx, worker_rx) = spawn_worker();
        let _ = worker_tx.send(Job::LoadAll);
        Self {
            worker_tx,
            worker_rx,
            busy: true,
            preview_pending: false,
            sub_tab: SubTab::Constructor,
            config: DisplayConfig::default(),
            selected_widget: None,
            preview: None,
            preview_tex: None,
            drag: None,
            assets: Vec::new(),
            status: None,
            loaded_once: false,
            last_preview_try: Instant::now(),
            source: None,
            source_path: None,
            opts: GalleryOptions::default(),
            converted: None,
            convert_err: None,
            gallery_name: String::new(),
            local_tex: None,
            local_frame: 0,
            last_local_frame_ms: Instant::now(),
            opts_dirty: false,
        }
    }

    fn set_status(&mut self, ok: bool, text: impl Into<String>) {
        self.status = Some((text.into(), ok));
    }

    fn mark_changed(&mut self) {
        self.preview_pending = true;
    }

    fn update_preview_texture(&mut self, ctx: &egui::Context, fb: &[u8]) {
        let img = fb_to_color_image(fb);
        if let Some(tex) = &mut self.preview_tex {
            tex.set(img, TextureOptions::NEAREST);
        } else {
            self.preview_tex =
                Some(ctx.load_texture("oled_device_preview", img, TextureOptions::NEAREST));
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        loop {
            match self.worker_rx.try_recv() {
                Ok(Res::Loaded { config, assets, preview }) => {
                    self.busy = false;
                    match config {
                        Ok(c) => {
                            self.config = c;
                            if self.selected_widget.map_or(false, |i| i >= self.config.widgets.len()) {
                                self.selected_widget = None;
                            }
                            self.loaded_once = true;
                        }
                        Err(e) => self.set_status(false, format!("Display config: {}", e)),
                    }
                    match assets {
                        Ok(a) => self.assets = a,
                        Err(e) => self.set_status(false, format!("Gallery list: {}", e)),
                    }
                    match preview {
                        Ok(p) => {
                            self.update_preview_texture(ctx, &p.fb);
                            self.preview = Some(p);
                        }
                        Err(e) => self.set_status(false, format!("Preview: {}", e)),
                    }
                }
                Ok(Res::Preview(res)) => {
                    self.busy = false;
                    match res {
                        Ok(p) => {
                            self.update_preview_texture(ctx, &p.fb);
                            self.preview = Some(p);
                        }
                        Err(e) => self.set_status(false, format!("Preview failed: {}", e)),
                    }
                }
                Ok(Res::Saved { result, preview }) => {
                    self.busy = false;
                    match result {
                        Ok(()) => self.set_status(true, "Display configuration saved to ESP32 flash."),
                        Err(e) => self.set_status(false, format!("Save failed: {}", e)),
                    }
                    if let Ok(p) = preview {
                        self.update_preview_texture(ctx, &p.fb);
                        self.preview = Some(p);
                    }
                }
                Ok(Res::Assets(res)) => {
                    self.busy = false;
                    match res {
                        Ok(a) => self.assets = a,
                        Err(e) => self.set_status(false, format!("Gallery list: {}", e)),
                    }
                }
                Ok(Res::Uploaded(res)) => {
                    self.busy = false;
                    match res {
                        Ok(msg) => {
                            self.set_status(true, msg);
                            self.busy = true;
                            let _ = self.worker_tx.send(Job::ListAssets);
                        }
                        Err(e) => self.set_status(false, format!("Upload failed: {}", e)),
                    }
                }
                Ok(Res::Deleted(res)) => {
                    self.busy = false;
                    match res {
                        Ok(msg) => {
                            self.set_status(true, msg);
                            self.busy = true;
                            let _ = self.worker_tx.send(Job::ListAssets);
                        }
                        Err(e) => self.set_status(false, format!("Delete failed: {}", e)),
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if self.busy || self.preview_pending {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    fn pump(&mut self, ctx: &egui::Context) {
        if !self.busy && self.preview_pending {
            self.preview_pending = false;
            self.busy = true;
            let _ = self.worker_tx.send(Job::ApplyPreview(self.config.clone()));
        }
        if self.busy {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    pub fn render(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll(ctx);
        self.pump(ctx);
        if !self.loaded_once && !self.busy && self.last_preview_try.elapsed() > Duration::from_secs(8) {
            self.last_preview_try = Instant::now();
            self.busy = true;
            let _ = self.worker_tx.send(Job::LoadAll);
        }

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sub_tab, SubTab::Constructor, "Constructor");
            ui.selectable_value(&mut self.sub_tab, SubTab::Gallery, "Gallery & GIF converter");
            ui.add_space(10.0);
            if let Some(p) = &self.preview {
                let (dot, label) = if p.present {
                    (theme::SUCCESS, format!("OLED online · {} 128×64", p.panel))
                } else {
                    (theme::WARNING, "OLED not detected on I2C (SDA=GPIO32, SCL=GPIO0)".to_string())
                };
                ui.colored_label(dot, "●");
                ui.label(egui::RichText::new(label).size(12.0).color(theme::TEXT_SECONDARY));
            } else {
                ui.label(egui::RichText::new("Connecting to device…").size(12.0).color(theme::TEXT_MUTED));
            }
        });
        ui.add_space(6.0);

        if let Some((msg, ok)) = self.status.clone() {
            let (bg, border, fg) = if ok {
                (theme::SUCCESS_BG, theme::SUCCESS, theme::SUCCESS_FG)
            } else {
                (theme::DANGER_BG, theme::DANGER, theme::DANGER_FG)
            };
            egui::Frame::new()
                .fill(bg)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(fg, msg);
                });
            ui.add_space(6.0);
        }

        match self.sub_tab {
            SubTab::Constructor => self.render_constructor(ui, ctx),
            SubTab::Gallery => self.render_gallery(ui, ctx),
        }
    }

    fn render_constructor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                // ------------------------- LEFT: canvas + global settings -------------------------
                ui.vertical(|ui| {
                    ui.set_width(560.0);
                    section_card(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("OLED live constructor").size(15.0).strong());
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new("drag widgets on the canvas · changes preview live on the real display").size(11.5).color(theme::TEXT_MUTED));
                        });
                        ui.add_space(8.0);
                        self.constructor_canvas(ui, ctx);
                        ui.add_space(8.0);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("Panel").size(12.0).color(theme::TEXT_SECONDARY));
                            let mut panel = self.config.panel;
                            egui::ComboBox::from_id_salt("panel_type")
                                .selected_text(if panel == 1 { "SH1106 (1.3\")" } else { "SSD1306 (0.96\")" })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut panel, 0, "SSD1306 (0.96\")");
                                    ui.selectable_value(&mut panel, 1, "SH1106 (1.3\")");
                                });
                            if panel != self.config.panel {
                                self.config.panel = panel;
                                self.mark_changed();
                            }
                            let mut invert = self.config.flags & 1 != 0;
                            if ui.checkbox(&mut invert, "Invert").changed() {
                                self.config.flags = if invert { 1 } else { 0 };
                                self.mark_changed();
                            }
                            let mut contrast = self.config.contrast;
                            ui.label(egui::RichText::new("Contrast").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut contrast, 16..=255).show_value(true)).changed() {
                                self.config.contrast = contrast;
                                self.mark_changed();
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("Idle slideshow").size(12.0).color(theme::TEXT_SECONDARY));
                            let mut idle = self.config.gallery_idle_sec as u32;
                            if ui.add(egui::Slider::new(&mut idle, 0..=300).suffix(" s")).changed() {
                                self.config.gallery_idle_sec = idle.min(3600) as u16;
                                self.mark_changed();
                            }
                            if self.config.gallery_idle_sec == 0 {
                                ui.label(egui::RichText::new("(disabled)").size(11.0).color(theme::TEXT_MUTED));
                            }
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if button(ui, !self.busy, BtnStyle::Primary, "Save to device").clicked() {
                                self.busy = true;
                                self.preview_pending = false;
                                let _ = self.worker_tx.send(Job::Save(self.config.clone()));
                            }
                            if button(ui, !self.busy, BtnStyle::Secondary, "Reload from device").clicked() {
                                self.busy = true;
                                let _ = self.worker_tx.send(Job::LoadAll);
                            }
                            if button(ui, true, BtnStyle::Secondary, "Default dashboard").clicked() {
                                self.config = DisplayConfig::default();
                                self.selected_widget = None;
                                self.mark_changed();
                            }
                            if button(ui, true, BtnStyle::Secondary, "Minimal").clicked() {
                                self.config.widgets = vec![
                                    DisplayWidget { type_id: DW_HEADER, x: 0, y: 0, w: 128, h: 10, p1: 0, p2: 0, text: String::new() },
                                    DisplayWidget { type_id: DW_SPACE_RING, x: 4, y: 12, w: 48, h: 48, p1: 0, p2: 0, text: String::new() },
                                    DisplayWidget { type_id: DW_SPEED_READ, x: 58, y: 16, w: 68, h: 13, p1: 0, p2: 0, text: String::new() },
                                    DisplayWidget { type_id: DW_SPEED_WRITE, x: 58, y: 32, w: 68, h: 13, p1: 0, p2: 0, text: String::new() },
                                ];
                                self.selected_widget = Some(0);
                                self.mark_changed();
                            }
                            if button(ui, true, BtnStyle::Secondary, "Speeds").clicked() {
                                self.config.widgets = vec![
                                    DisplayWidget { type_id: DW_HEADER, x: 0, y: 0, w: 128, h: 10, p1: 0, p2: 0, text: String::new() },
                                    DisplayWidget { type_id: DW_BIG_VALUE, x: 0, y: 12, w: 64, h: 24, p1: 1, p2: 2, text: String::new() },
                                    DisplayWidget { type_id: DW_BIG_VALUE, x: 64, y: 12, w: 64, h: 24, p1: 2, p2: 2, text: String::new() },
                                    DisplayWidget { type_id: DW_SPEED_GRAPH, x: 0, y: 40, w: 128, h: 24, p1: 0, p2: 0, text: String::new() },
                                ];
                                self.selected_widget = Some(1);
                                self.mark_changed();
                            }
                            if button(ui, true, BtnStyle::Secondary, "Gallery").clicked() {
                                self.config.widgets = vec![
                                    DisplayWidget { type_id: DW_GALLERY, x: 0, y: 0, w: 128, h: 64, p1: 1, p2: 0, text: String::new() },
                                ];
                                self.selected_widget = Some(0);
                                self.mark_changed();
                            }
                        });
                    });
                });

                ui.add_space(10.0);

                // ------------------------- RIGHT: widgets + properties + tips -------------------------
                ui.vertical(|ui| {
                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("Widgets").size(14.0).strong());
                        ui.label(egui::RichText::new("Up to 8 widgets. Later widgets draw on top.").size(11.0).color(theme::TEXT_MUTED));
                        ui.add_space(4.0);
                        let mut action: Option<(usize, i32)> = None;
                        let mut new_selected: Option<usize> = self.selected_widget;
                        egui::ScrollArea::vertical().id_salt("widget_list").max_height(170.0).show(ui, |ui| {
                            let len = self.config.widgets.len();
                            for i in 0..len {
                                let w = &self.config.widgets[i];
                                let spec = widget_spec(w.type_id);
                                let selected = self.selected_widget == Some(i);
                                ui.horizontal(|ui| {
                                    let label = format!("#{} {}  [{},{} {}×{}]", i + 1, spec.name, w.x, w.y, w.w, w.h);
                                    if ui.selectable_label(selected, egui::RichText::new(label).size(12.0)).clicked() {
                                        new_selected = Some(i);
                                    }
                                    if ui.add_enabled(i > 0, egui::Button::new("↑").small()).clicked() {
                                        action = Some((i, -1));
                                    }
                                    if ui.add_enabled(i + 1 < len, egui::Button::new("↓").small()).clicked() {
                                        action = Some((i, 1));
                                    }
                                    if ui.add(egui::Button::new("✕").small()).clicked() {
                                        action = Some((i, 99));
                                    }
                                });
                            }
                        });
                        self.selected_widget = new_selected;
                        if let Some((i, kind)) = action {
                            match kind {
                                -1 => {
                                    if i > 0 {
                                        self.config.widgets.swap(i, i - 1);
                                        self.selected_widget = Some(i - 1);
                                    }
                                }
                                1 => {
                                    if i + 1 < self.config.widgets.len() {
                                        self.config.widgets.swap(i, i + 1);
                                        self.selected_widget = Some(i + 1);
                                    }
                                }
                                _ => {
                                    if i < self.config.widgets.len() {
                                        self.config.widgets.remove(i);
                                        self.selected_widget = if self.config.widgets.is_empty() {
                                            None
                                        } else {
                                            Some(i.min(self.config.widgets.len() - 1))
                                        };
                                    }
                                }
                            }
                            self.mark_changed();
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Add widget").size(12.0).color(theme::TEXT_SECONDARY));
                            let mut add_type: u8 = DW_STORAGE_BAR;
                            egui::ComboBox::from_id_salt("add_widget_type")
                                .selected_text(widget_spec(add_type).name)
                                .show_ui(ui, |ui| {
                                    for spec in WIDGET_SPECS {
                                        ui.selectable_value(&mut add_type, spec.type_id, spec.name);
                                    }
                                });
                            let full = self.config.widgets.len() >= 8;
                            if button(ui, !full, BtnStyle::Secondary, "Add").clicked() {
                                let mut w = DisplayWidget::new(add_type);
                                // place near bottom-left if room, otherwise center
                                w.x = 2;
                                w.y = (64u8.saturating_sub(w.h)).min(12);
                                w.w = w.w.min(128u8.saturating_sub(w.x));
                                w.h = w.h.min(64u8.saturating_sub(w.y));
                                self.config.widgets.push(w);
                                self.selected_widget = Some(self.config.widgets.len() - 1);
                                self.mark_changed();
                            }
                        });
                    });

                    ui.add_space(10.0);

                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("Selected widget").size(14.0).strong());
                        let Some(idx) = self.selected_widget else {
                            ui.label(egui::RichText::new("Click a widget on the canvas or in the list to edit it.").size(12.0).color(theme::TEXT_MUTED));
                            return;
                        };
                        if idx >= self.config.widgets.len() {
                            self.selected_widget = None;
                            return;
                        }
                        let spec = widget_spec(self.config.widgets[idx].type_id);
                        ui.label(egui::RichText::new(spec.name).size(13.0).strong().color(theme::ACCENT_SOFT_FG));
                        ui.label(egui::RichText::new(spec.desc).size(11.5).color(theme::TEXT_MUTED));
                        ui.add_space(4.0);
                        let mut changed = false;
                        {
                            let w = &mut self.config.widgets[idx];
                            ui.horizontal(|ui| {
                                ui.label("X"); if ui.add(egui::DragValue::new(&mut w.x).range(0..=127)).changed() { changed = true; }
                                ui.label("Y"); if ui.add(egui::DragValue::new(&mut w.y).range(0..=63)).changed() { changed = true; }
                                ui.label("W"); if ui.add(egui::DragValue::new(&mut w.w).range(4..=128)).changed() { changed = true; }
                                ui.label("H"); if ui.add(egui::DragValue::new(&mut w.h).range(4..=64)).changed() { changed = true; }
                            });
                            w.w = w.w.max(4).min(128u8.saturating_sub(w.x).max(4));
                            w.h = w.h.max(4).min(64u8.saturating_sub(w.y).max(4));

                            if !spec.p1_options.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(if spec.p1_label.is_empty() { "Option" } else { spec.p1_label }).size(12.0).color(theme::TEXT_SECONDARY));
                                    let cur = *spec.p1_options.get(w.p1 as usize).unwrap_or(&"");
                                    egui::ComboBox::from_id_salt("widget_p1").selected_text(cur).show_ui(ui, |ui| {
                                        for (i, opt) in spec.p1_options.iter().enumerate() {
                                            if ui.selectable_value(&mut w.p1, i as u8, *opt).changed() { changed = true; }
                                        }
                                    });
                                });
                            }
                            if !spec.p2_options.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(if spec.p2_label.is_empty() { "Option 2" } else { spec.p2_label }).size(12.0).color(theme::TEXT_SECONDARY));
                                    let cur = *spec.p2_options.get(w.p2 as usize).unwrap_or(&"");
                                    egui::ComboBox::from_id_salt("widget_p2").selected_text(cur).show_ui(ui, |ui| {
                                        for (i, opt) in spec.p2_options.iter().enumerate() {
                                            if ui.selectable_value(&mut w.p2, i as u8, *opt).changed() { changed = true; }
                                        }
                                    });
                                });
                            }
                            if w.type_id == DW_CUSTOM_TEXT || spec.has_text {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("Text").size(12.0).color(theme::TEXT_SECONDARY));
                                    if ui.add(egui::TextEdit::singleline(&mut w.text).char_limit(15).desired_width(200.0)).changed() {
                                        changed = true;
                                    }
                                });
                            }
                        }
                        if changed {
                            self.mark_changed();
                        }
                    });

                    ui.add_space(10.0);
                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("On-device controls").size(13.0).strong());
                        ui.label(egui::RichText::new("Short click: open menu / next item\nHold 1 s in menu: activate item\nDouble click anywhere: lock vault (wipe key)\nMenu items: Gallery · Lock Vault · Flash Mode · Contrast · LED Bright · Panel · Exit\nLegacy 5 s hold still enters Flash Mode when menu is closed.").size(11.5).color(theme::TEXT_SECONDARY));
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("Wake the constructor: edits are first applied in RAM for live preview; press “Save to device” to persist them in ESP32 LittleFS.").size(11.0).color(theme::TEXT_MUTED));
                    });
                });
            });
        });
    }

    fn constructor_canvas(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let size = Vec2::new(DISPLAY_WIDTH as f32 * CANVAS_SCALE, DISPLAY_HEIGHT as f32 * CANVAS_SCALE + 14.0);
        let (outer, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let canvas = Rect::from_min_size(outer.min, Vec2::new(DISPLAY_WIDTH as f32 * CANVAS_SCALE, DISPLAY_HEIGHT as f32 * CANVAS_SCALE));
        let p = ui.painter_at(outer);

        // Bezel
        p.rect_filled(outer, CornerRadius::same(8), Color32::from_rgb(12, 14, 18));
        // Preview framebuffer
        if let Some(tex) = &self.preview_tex {
            p.image(
                tex.id(),
                canvas,
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            p.rect_filled(canvas, CornerRadius::same(0), Color32::from_rgb(7, 12, 20));
            p.text(
                canvas.center(),
                egui::Align2::CENTER_CENTER,
                "waiting for device preview…",
                egui::FontId::monospace(13.0),
                theme::TEXT_MUTED,
            );
        }
        // Subtle pixel grid (every 8 px in display units)
        for gx in (0..=128).step_by(8) {
            let x = canvas.left() + gx as f32 * CANVAS_SCALE;
            p.line_segment(
                [Pos2::new(x, canvas.top()), Pos2::new(x, canvas.bottom())],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(70, 110, 160, 28)),
            );
        }
        for gy in (0..=64).step_by(8) {
            let y = canvas.top() + gy as f32 * CANVAS_SCALE;
            p.line_segment(
                [Pos2::new(canvas.left(), y), Pos2::new(canvas.right(), y)],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(70, 110, 160, 28)),
            );
        }
        p.rect_stroke(canvas, CornerRadius::same(0), Stroke::new(1.0, theme::BORDER_STRONG), StrokeKind::Inside);

        // Widget outlines
        for (i, w) in self.config.widgets.iter().enumerate() {
            let r = Rect::from_min_size(
                Pos2::new(canvas.left() + w.x as f32 * CANVAS_SCALE, canvas.top() + w.y as f32 * CANVAS_SCALE),
                Vec2::new(w.w as f32 * CANVAS_SCALE, w.h as f32 * CANVAS_SCALE),
            );
            let selected = self.selected_widget == Some(i);
            let hovered = resp.hover_pos().map_or(false, |pos| r.contains(pos));
            let stroke_col = if selected {
                theme::ACCENT_SOFT_FG
            } else if hovered {
                Color32::from_rgb(125, 211, 252)
            } else {
                Color32::from_rgba_unmultiplied(147, 197, 253, 90)
            };
            p.rect_stroke(
                r.shrink(0.5),
                CornerRadius::same(2),
                Stroke::new(if selected { 2.0 } else { 1.0 }, stroke_col),
                StrokeKind::Inside,
            );
            if selected || hovered {
                let tag = format!("#{} {}", i + 1, widget_spec(w.type_id).name);
                let tag_pos = Pos2::new(r.left() + 3.0, (r.top() - 11.0).max(canvas.top() + 1.0));
                let galley = ui.fonts(|f| f.layout_no_wrap(tag, egui::FontId::proportional(10.5), Color32::WHITE));
                let bg = Rect::from_min_size(tag_pos - Vec2::new(2.0, 0.0), galley.size() + Vec2::new(4.0, 2.0));
                p.rect_filled(bg, CornerRadius::same(2), Color32::from_rgba_unmultiplied(20, 28, 44, 225));
                p.galley(tag_pos, galley, Color32::WHITE);
            }
            if selected {
                let hs = 10.0;
                let hr = Rect::from_min_max(r.max - Vec2::splat(hs), r.max);
                p.rect_filled(hr, CornerRadius::same(1), theme::ACCENT);
                p.rect_stroke(hr, CornerRadius::same(1), Stroke::new(1.0, Color32::WHITE), StrokeKind::Inside);
            }
        }

        // Hint strip under the canvas
        p.text(
            Pos2::new(outer.left() + 2.0, canvas.bottom() + 2.0),
            egui::Align2::LEFT_TOP,
            "128×64 · drag to move · drag the blue corner handle to resize",
            egui::FontId::proportional(10.0),
            theme::TEXT_MUTED,
        );

        // Pointer interaction
        let to_disp = |pos: Pos2| -> (f32, f32) {
            ((pos.x - canvas.left()) / CANVAS_SCALE, (pos.y - canvas.top()) / CANVAS_SCALE)
        };
        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let (lx, ly) = to_disp(pos);
                let mut hit: Option<usize> = None;
                for (i, w) in self.config.widgets.iter().enumerate().rev() {
                    let in_rect = lx >= w.x as f32 && lx < (w.x + w.w) as f32 && ly >= w.y as f32 && ly < (w.y + w.h) as f32;
                    let near_corner = lx >= (w.x + w.w) as f32 - 4.5 && lx <= (w.x + w.w) as f32 + 1.0
                        && ly >= (w.y + w.h) as f32 - 4.5 && ly <= (w.y + w.h) as f32 + 1.0;
                    if near_corner {
                        hit = Some(i);
                        self.selected_widget = Some(i);
                        self.drag = Some(DragMode::Resize { idx: i });
                        break;
                    }
                    if in_rect {
                        hit = Some(i);
                        self.selected_widget = Some(i);
                        self.drag = Some(DragMode::Move {
                            idx: i,
                            grab_x: lx - w.x as f32,
                            grab_y: ly - w.y as f32,
                        });
                        break;
                    }
                }
                if hit.is_none() {
                    self.drag = None;
                }
            }
        }
        if resp.dragged() {
            if let (Some(drag), Some(pos)) = (self.drag, ctx.input(|i| i.pointer.interact_pos())) {
                let (lx, ly) = to_disp(pos);
                match drag {
                    DragMode::Move { idx, grab_x, grab_y } => {
                        if let Some(w) = self.config.widgets.get_mut(idx) {
                            let nx = (lx - grab_x).round() as i32;
                            let ny = (ly - grab_y).round() as i32;
                            let nx = nx.clamp(0, (DISPLAY_WIDTH as i32 - w.w as i32).max(0)) as u8;
                            let ny = ny.clamp(0, (DISPLAY_HEIGHT as i32 - w.h as i32).max(0)) as u8;
                            if nx != w.x || ny != w.y {
                                w.x = nx;
                                w.y = ny;
                                self.preview_pending = true;
                            }
                        }
                    }
                    DragMode::Resize { idx } => {
                        if let Some(w) = self.config.widgets.get_mut(idx) {
                            let nw = (lx.round() as i32 - w.x as i32).clamp(4, (DISPLAY_WIDTH as i32 - w.x as i32).max(4)) as u8;
                            let nh = (ly.round() as i32 - w.y as i32).clamp(4, (DISPLAY_HEIGHT as i32 - w.y as i32).max(4)) as u8;
                            if nw != w.w || nh != w.h {
                                w.w = nw;
                                w.h = nh;
                                self.preview_pending = true;
                            }
                        }
                    }
                }
            }
        }
        if resp.drag_stopped() {
            self.drag = None;
        }
        if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let (lx, ly) = to_disp(pos);
                let mut hit: Option<usize> = None;
                for (i, w) in self.config.widgets.iter().enumerate().rev() {
                    if lx >= w.x as f32 && lx < (w.x + w.w) as f32 && ly >= w.y as f32 && ly < (w.y + w.h) as f32 {
                        hit = Some(i);
                        break;
                    }
                }
                self.selected_widget = hit;
            }
        }
    }

    fn render_gallery(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.opts_dirty {
            self.opts_dirty = false;
            if let Some(src) = &self.source {
                self.converted = Some(convert_source(src, &self.opts));
                self.convert_err = None;
                self.local_frame = 0;
                self.last_local_frame_ms = Instant::now();
            }
        }
        // Advance local preview animation
        if let Some(conv) = &self.converted {
            let fps = conv.fps.max(1) as u64;
            let frame_dur = Duration::from_millis(1000 / fps);
            if self.last_local_frame_ms.elapsed() >= frame_dur {
                self.local_frame = (self.local_frame + 1) % conv.frames.len().max(1);
                self.last_local_frame_ms = Instant::now();
            }
            if conv.frames.len() > 1 {
                ctx.request_repaint_after(frame_dur);
            }
            if let Some(frame) = conv.frames.get(self.local_frame) {
                let img = fb_to_color_image(frame);
                if let Some(tex) = &mut self.local_tex {
                    tex.set(img, TextureOptions::NEAREST);
                } else {
                    self.local_tex = Some(ctx.load_texture("local_gallery_preview", img, TextureOptions::NEAREST));
                }
            }
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                // ----------------------- LEFT: conversion settings -----------------------
                ui.vertical(|ui| {
                    ui.set_width(410.0);
                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("Source image / GIF").size(14.0).strong());
                        ui.label(egui::RichText::new("PNG · JPEG · GIF · WebP · BMP. Converted to 128×64 1-bit OLED frames in ESP32 flash.").size(11.0).color(theme::TEXT_MUTED));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if button(ui, true, BtnStyle::Primary, "Choose file…").clicked() {
                                if let Some(path) = rfd::FileDialog::new()
                                    .add_filter("Images & GIF", &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
                                    .pick_file()
                                {
                                    self.load_source_file(path);
                                }
                            }
                            if let Some(path) = &self.source_path {
                                ui.label(egui::RichText::new(path.file_name().and_then(|s| s.to_str()).unwrap_or("")).size(12.0).color(theme::TEXT_SECONDARY));
                            } else {
                                ui.label(egui::RichText::new("no file selected").size(12.0).color(theme::TEXT_MUTED));
                            }
                        });
                        if let Some(src) = &self.source {
                            let dims = src.frames.first().map(|f| (f.width(), f.height())).unwrap_or((0, 0));
                            ui.label(egui::RichText::new(format!("Decoded {} frame(s) · {}×{} source cap · {:.1} s", src.frames.len(), dims.0, dims.1, src.total_ms as f32 / 1000.0)).size(11.0).color(theme::TEXT_MUTED));
                        }
                        if let Some(err) = &self.convert_err {
                            ui.colored_label(theme::DANGER_FG, err);
                        }
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("Display parameters").size(13.0).strong());
                        let mut changed = false;
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Fit").size(12.0).color(theme::TEXT_SECONDARY));
                            egui::ComboBox::from_id_salt("gallery_fit").selected_text(match self.opts.fit { 1 => "Cover (crop)", 2 => "Stretch", _ => "Contain (letterbox)" }).show_ui(ui, |ui| {
                                if ui.selectable_value(&mut self.opts.fit, 0, "Contain (letterbox)").changed() { changed = true; }
                                if ui.selectable_value(&mut self.opts.fit, 1, "Cover (crop)").changed() { changed = true; }
                                if ui.selectable_value(&mut self.opts.fit, 2, "Stretch").changed() { changed = true; }
                            });
                            ui.label(egui::RichText::new("Dither").size(12.0).color(theme::TEXT_SECONDARY));
                            egui::ComboBox::from_id_salt("gallery_dither").selected_text(match self.opts.dither { 1 => "Atkinson", 2 => "Bayer 4×4", 3 => "Threshold", _ => "Floyd–Steinberg" }).show_ui(ui, |ui| {
                                if ui.selectable_value(&mut self.opts.dither, 0, "Floyd–Steinberg").changed() { changed = true; }
                                if ui.selectable_value(&mut self.opts.dither, 1, "Atkinson").changed() { changed = true; }
                                if ui.selectable_value(&mut self.opts.dither, 2, "Bayer 4×4").changed() { changed = true; }
                                if ui.selectable_value(&mut self.opts.dither, 3, "Threshold").changed() { changed = true; }
                            });
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Brightness").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut self.opts.brightness, -100..=100)).changed() { changed = true; }
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Contrast").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut self.opts.contrast, -100..=100)).changed() { changed = true; }
                        });
                        ui.horizontal(|ui| {
                            let mut th = self.opts.threshold as u32;
                            ui.label(egui::RichText::new("Threshold").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut th, 1..=254)).changed() { self.opts.threshold = th as u8; changed = true; }
                            if ui.checkbox(&mut self.opts.invert, "Invert").changed() { changed = true; }
                        });
                        ui.horizontal(|ui| {
                            let mut fps = self.opts.fps as u32;
                            ui.label(egui::RichText::new("Target FPS").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut fps, 1..=15)).changed() { self.opts.fps = fps as u8; changed = true; }
                            let mut mf = self.opts.max_frames as u32;
                            ui.label(egui::RichText::new("Max frames").size(12.0).color(theme::TEXT_SECONDARY));
                            if ui.add(egui::Slider::new(&mut mf, 1..=80)).changed() { self.opts.max_frames = mf as u8; changed = true; }
                        });
                        if changed {
                            self.opts_dirty = true;
                        }
                    });

                    ui.add_space(10.0);
                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("Upload to ESP32").size(14.0).strong());
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Asset name").size(12.0).color(theme::TEXT_SECONDARY));
                            if !self.gallery_name.ends_with(".evg") && !self.gallery_name.contains('.') {
                                // keep editable while typing; add suffix on upload
                            }
                            ui.add(egui::TextEdit::singleline(&mut self.gallery_name).desired_width(220.0).hint_text("my_animation"));
                        });
                        let clean = if self.gallery_name.trim().is_empty() {
                            String::new()
                        } else {
                            sanitize_asset_name(self.gallery_name.trim())
                        };
                        if !clean.is_empty() {
                            ui.label(egui::RichText::new(format!("Stored on device as {}", clean)).size(11.0).color(theme::TEXT_MUTED));
                        }
                        if let Some(conv) = &self.converted {
                            let bytes = 12 + conv.frames.len() * FB_BYTES;
                            let dur_ms = conv.frames.len() as u64 * 1000 / conv.fps.max(1) as u64;
                            ui.label(egui::RichText::new(format!(
                                "{} frames · {} fps · {:.2} s · {:.1} KB (1-bit 128×64)",
                                conv.frames.len(), conv.fps, dur_ms as f32 / 1000.0, bytes as f32 / 1024.0
                            )).size(12.0).color(theme::SUCCESS_FG));
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let can_upload = self.converted.is_some() && !clean.is_empty() && !self.busy;
                            if button(ui, can_upload, BtnStyle::Primary, "Upload to device").clicked() {
                                if let Some(conv) = &self.converted {
                                    if check_name_unique(&self.assets, &clean) || !asset_exists(&self.assets, &clean) {
                                        self.busy = true;
                                        let data = conv.to_evg_bytes();
                                        let _ = self.worker_tx.send(Job::Upload { name: clean.clone(), data });
                                    } else {
                                        self.set_status(false, format!("Asset '{}' already exists — rename it or delete it first.", clean));
                                    }
                                }
                            }
                            if self.busy {
                                ui.spinner();
                                ui.label(egui::RichText::new("working…").size(12.0).color(theme::TEXT_MUTED));
                            }
                        });
                    });
                });

                ui.add_space(10.0);

                // ----------------------- MIDDLE: local preview -----------------------
                ui.vertical(|ui| {
                    ui.set_width(300.0);
                    section_card(ui, |ui| {
                        ui.label(egui::RichText::new("Monochrome preview").size(14.0).strong());
                        ui.add_space(6.0);
                        let (preview_rect, _) = ui.allocate_exact_size(
                            Vec2::new(DISPLAY_WIDTH as f32 * 2.0, DISPLAY_HEIGHT as f32 * 2.0),
                            Sense::hover(),
                        );
                        let p = ui.painter_at(preview_rect);
                        p.rect_filled(preview_rect, CornerRadius::same(6), Color32::from_rgb(7, 12, 20));
                        if let Some(tex) = &self.local_tex {
                            p.image(
                                tex.id(),
                                preview_rect,
                                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else {
                            p.text(
                                preview_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "choose an image or GIF",
                                egui::FontId::proportional(12.0),
                                theme::TEXT_MUTED,
                            );
                        }
                        p.rect_stroke(preview_rect, CornerRadius::same(6), Stroke::new(1.0, theme::BORDER), StrokeKind::Inside);
                        if let Some(conv) = &self.converted {
                            ui.label(egui::RichText::new(format!("Frame {} / {}", self.local_frame + 1, conv.frames.len().max(1))).size(11.5).color(theme::TEXT_MUTED));
                        }
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("On the device, gallery assets live in 1.4 MB LittleFS flash — they stay available even when the vault is locked. After the idle timeout the dashboard automatically switches to a slideshow; the menu item “Gallery” opens it immediately.").size(11.0).color(theme::TEXT_MUTED));
                    });
                });

                ui.add_space(10.0);

                // ----------------------- RIGHT: device gallery assets -----------------------
                ui.vertical(|ui| {
                    ui.set_width(340.0);
                    section_card(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("On device").size(14.0).strong());
                            ui.add_space(6.0);
                            if button(ui, !self.busy, BtnStyle::Secondary, "Refresh").clicked() {
                                self.busy = true;
                                let _ = self.worker_tx.send(Job::ListAssets);
                            }
                        });
                        ui.add_space(4.0);
                        if self.assets.is_empty() {
                            ui.label(egui::RichText::new("No gallery assets on the ESP32 yet. Convert an image/GIF and upload it here.").size(12.0).color(theme::TEXT_MUTED));
                        }
                        let mut to_delete: Option<String> = None;
                        egui::ScrollArea::vertical().id_salt("asset_list").max_height(260.0).show(ui, |ui| {
                            for a in &self.assets {
                                egui::Frame::new()
                                    .fill(theme::BG_SUBTLE)
                                    .stroke(Stroke::new(1.0, theme::BORDER))
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.vertical(|ui| {
                                                ui.label(egui::RichText::new(&a.name).size(12.5).strong());
                                                ui.label(egui::RichText::new(format!("{} frames · {} fps · {:.1} KB", a.frames, a.fps, a.size as f32 / 1024.0)).size(11.0).color(theme::TEXT_MUTED));
                                            });
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                if ui.add_enabled(!self.busy, egui::Button::new("Delete").small()).clicked() {
                                                    to_delete = Some(a.name.clone());
                                                }
                                            });
                                        });
                                    });
                            }
                        });
                        if let Some(name) = to_delete {
                            self.busy = true;
                            let _ = self.worker_tx.send(Job::Delete { name });
                        }
                        ui.add_space(4.0);
                        let total_bytes: u32 = self.assets.iter().map(|a| a.size).sum();
                        ui.label(egui::RichText::new(format!("{} asset(s) · {:.1} KB used of ~1.4 MB flash", self.assets.len(), total_bytes as f32 / 1024.0)).size(11.0).color(theme::TEXT_MUTED));
                    });
                });
            });
        });
    }

    fn load_source_file(&mut self, path: PathBuf) {
        match decode_source(&path) {
            Ok(src) => {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
                self.gallery_name = stem.to_string();
                self.convert_err = None;
                self.source = Some(src);
                self.source_path = Some(path);
                self.local_frame = 0;
                self.last_local_frame_ms = Instant::now();
                if let Some(src) = &self.source {
                    self.converted = Some(convert_source(src, &self.opts));
                } else {
                    self.converted = None;
                }
                self.local_tex = None;
            }
            Err(e) => {
                self.convert_err = Some(e);
                self.set_status(false, "Could not decode the selected file.");
            }
        }
    }
}

fn asset_exists(assets: &[DeviceAsset], name: &str) -> bool {
    assets.iter().any(|a| a.name == name)
}

fn check_name_unique(_assets: &[DeviceAsset], _name: &str) -> bool {
    true
}
