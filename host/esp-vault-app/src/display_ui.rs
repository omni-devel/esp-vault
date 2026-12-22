use crate::ui_kit::{button, section_card, theme, BtnStyle};
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Vec2,
};
use esp_vault_core::{
    hex_decode, hex_encode, send_ipc, widget_spec, DisplayConfig, DisplayWidget, IpcRequest,
    IpcResponse, DISPLAY_CFG_SIZE, DISPLAY_HEIGHT, DISPLAY_WIDTH, DW_BIG_VALUE, DW_CUSTOM_TEXT,
    DW_GALLERY, DW_HEADER, DW_SPACE_RING, DW_SPEED_GRAPH, DW_SPEED_READ, DW_SPEED_WRITE,
    DW_STORAGE_BAR, WIDGET_SPECS,
};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GrayAlphaImage, ImageFormat, ImageReader, LumaA};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const MAX_CANVAS_SCALE: f32 = 4.0;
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
    _width: u32,
    _height: u32,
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

fn worker_get_config() -> Result<DisplayConfig, String> {
    match send_ipc(&IpcRequest::DisplayGetConfig, 8) {
        Ok(IpcResponse::DisplayConfig { config_hex }) => {
            let bytes = hex_decode(&config_hex).map_err(|e| e.to_string())?;
            if bytes.len() < DISPLAY_CFG_SIZE {
                return Err("Malformed display config from device".into());
            }
            DisplayConfig::decode(&bytes)
                .ok_or_else(|| "Unsupported display config version".into())
        }
        Ok(IpcResponse::Err { error }) => Err(error),
        Ok(_) => Err("Unexpected daemon response".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn worker_preview() -> Result<PreviewData, String> {
    match send_ipc(&IpcRequest::DisplayPreview, 8) {
        Ok(IpcResponse::DisplayPreview {
            pixels_hex,
            present,
            panel,
            width,
            height,
        }) => {
            let fb = hex_decode(&pixels_hex).map_err(|e| e.to_string())?;
            if fb.len() < FB_BYTES {
                return Err("Malformed preview pixels".into());
            }
            Ok(PreviewData {
                _width: width,
                _height: height,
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
                    let preview = if result.is_ok() {
                        worker_preview()
                    } else {
                        Err("not saved".into())
                    };
                    Res::Saved { result, preview }
                }
                Job::ListAssets => Res::Assets(worker_list_assets()),
                Job::Upload { name, data } => {
                    let req = IpcRequest::GalleryUpload {
                        name: name.clone(),
                        data_hex: hex_encode(&data),
                    };
                    let res = match send_ipc(&req, 30) {
                        Ok(IpcResponse::Ok { message, .. }) => {
                            Ok(message.unwrap_or_else(|| format!("Uploaded '{}'", name)))
                        }
                        Ok(IpcResponse::Err { error }) => Err(error),
                        Ok(_) => Err("Unexpected daemon response".into()),
                        Err(e) => Err(e.to_string()),
                    };
                    Res::Uploaded(res)
                }
                Job::Delete { name } => {
                    let req = IpcRequest::GalleryDelete { name: name.clone() };
                    match send_ipc(&req, 15) {
                        Ok(IpcResponse::Ok { message, .. }) => Res::Deleted(Ok(
                            message.unwrap_or_else(|| format!("Deleted '{}'", name)),
                        )),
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
    frames: Vec<GrayAlphaImage>,
    orig_dims: (u32, u32),
    delays_ms: Vec<u32>,
    total_ms: u32,
}

#[derive(Clone, Debug)]
struct GalleryOptions {
    fit: u8,       // 0 contain (letterbox), 1 cover (crop), 2 stretch, 3 center (1:1 / no upscale)
    bg_fill: u8,   // 0 black (off), 1 white (lit), 2 checker 50%, 3 dots 25%, 4 stripes
    dither: u8,    // 0 FS, 1 Atkinson, 2 Bayer4x4, 3 threshold
    threshold: u8, // 0..255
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
            bg_fill: 0,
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
    let trimmed = input.trim();
    let stem = if trimmed.to_ascii_lowercase().ends_with(".evg") && trimmed.len() > 4 {
        &trimmed[..trimmed.len() - 4]
    } else {
        Path::new(trimmed)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image")
    };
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
        let img = reader
            .decode()
            .map_err(|e| format!("Cannot decode image: {}", e))?;
        vec![(img, 100)]
    };

    let orig_dims = raw_frames
        .first()
        .map(|(img, _)| (img.width(), img.height()))
        .unwrap_or((0, 0));

    let mut frames: Vec<GrayAlphaImage> = Vec::with_capacity(raw_frames.len());
    let mut delays_ms: Vec<u32> = Vec::with_capacity(raw_frames.len());
    let mut total_ms: u32 = 0;
    for (img, delay) in raw_frames {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut ga = GrayAlphaImage::new(w, h);
        for (x, y, p) in rgba.enumerate_pixels() {
            let [r, g, b, a] = p.0;
            let lum = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32)
                .round()
                .clamp(0.0, 255.0) as u8;
            ga.put_pixel(x, y, LumaA([lum, a]));
        }
        // Bound source memory: fit inside 256x256 while preserving aspect and exact original size if <= 256
        let scale = (256.0f32 / w as f32).min(256.0f32 / h as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        let frame = if nw == w && nh == h {
            ga
        } else {
            image::imageops::resize(&ga, nw, nh, FilterType::Triangle)
        };
        total_ms = total_ms.saturating_add(delay);
        frames.push(frame);
        delays_ms.push(delay);
    }
    Ok(GallerySource {
        frames,
        orig_dims,
        delays_ms,
        total_ms: total_ms.max(20),
    })
}

fn sample_bilinear_ga(img: &GrayAlphaImage, sx: f32, sy: f32) -> (f32, f32) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w <= 0 || h <= 0 {
        return (0.0, 0.0);
    }
    let x = sx.clamp(0.0, (w - 1) as f32);
    let y = sy.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let p00 = img.get_pixel(x0 as u32, y0 as u32).0;
    let p10 = img.get_pixel(x1 as u32, y0 as u32).0;
    let p01 = img.get_pixel(x0 as u32, y1 as u32).0;
    let p11 = img.get_pixel(x1 as u32, y1 as u32).0;

    let l_top = p00[0] as f32 + (p10[0] as f32 - p00[0] as f32) * fx;
    let l_bot = p01[0] as f32 + (p11[0] as f32 - p01[0] as f32) * fx;
    let lum = l_top + (l_bot - l_top) * fy;

    let a_top = p00[1] as f32 + (p10[1] as f32 - p00[1] as f32) * fx;
    let a_bot = p01[1] as f32 + (p11[1] as f32 - p01[1] as f32) * fx;
    let alpha = (a_top + (a_bot - a_top) * fy) / 255.0;
    (lum, alpha.clamp(0.0, 1.0))
}

fn bg_fill_bit(mode: u8, x: usize, y: usize) -> bool {
    match mode {
        1 => true,                               // White (lit)
        2 => ((x + y) & 1) == 0,                 // Checker 50%
        3 => (x & 1) == 0 && (y & 1) == 0,       // Dots 25%
        4 => ((x + y) & 3) == 0,                 // Diagonal stripes
        _ => false,                              // Black (off)
    }
}

fn bg_effective_luma(mode: u8) -> f32 {
    match mode {
        1 => 255.0,
        2 => 128.0,
        3 | 4 => 64.0,
        _ => 0.0,
    }
}

fn frame_to_luma_fit(
    img: &GrayAlphaImage,
    opts: &GalleryOptions,
    out: &mut [f32; 8192],
    bg_mask: &mut [bool; 8192],
) {
    let sw = img.width() as f32;
    let sh = img.height() as f32;
    let dw = DISPLAY_WIDTH as f32;
    let dh = DISPLAY_HEIGHT as f32;
    let (scale, ox, oy) = match opts.fit {
        0 => {
            // Contain (letterbox / pillarbox)
            let s = (dw / sw).min(dh / sh);
            (s, (dw - sw * s) * 0.5, (dh - sh * s) * 0.5)
        }
        1 => {
            // Cover (crop)
            let s = (dw / sw).max(dh / sh);
            (s, (dw - sw * s) * 0.5, (dh - sh * s) * 0.5)
        }
        3 => {
            // Center (1:1 original size if smaller than 128x64; scale down only if larger)
            let s = (dw / sw).min(dh / sh).min(1.0);
            (s, (dw - sw * s) * 0.5, (dh - sh * s) * 0.5)
        }
        _ => (0.0, 0.0, 0.0),
    };
    let contrast = 1.0 + opts.contrast as f32 / 100.0;
    let bias = opts.brightness as f32 * 2.55;
    let invert = opts.invert;
    let bg_lum = bg_effective_luma(opts.bg_fill);

    for y in 0..FB_HEIGHT {
        for x in 0..FB_WIDTH {
            let idx = y * FB_WIDTH + x;
            let sample = if opts.fit == 2 {
                // Stretch to full 128x64
                let sx = ((x as f32 + 0.5) * sw / dw) - 0.5;
                let sy = ((y as f32 + 0.5) * sh / dh) - 0.5;
                Some(sample_bilinear_ga(img, sx, sy))
            } else {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                if px < ox || px >= ox + sw * scale || py < oy || py >= oy + sh * scale {
                    None
                } else {
                    let sx = (px - ox) / scale - 0.5;
                    let sy = (py - oy) / scale - 0.5;
                    Some(sample_bilinear_ga(img, sx, sy))
                }
            };

            match sample {
                None => {
                    // Outside image bounds -> fill directly with pure background pattern
                    bg_mask[idx] = true;
                    out[idx] = bg_lum;
                }
                Some((_lum, alpha)) if alpha < 0.06 => {
                    // Fully transparent pixel -> fill directly with pure background pattern
                    bg_mask[idx] = true;
                    out[idx] = bg_lum;
                }
                Some((lum, alpha)) => {
                    bg_mask[idx] = false;
                    let mut v = (lum - 128.0) * contrast + 128.0 + bias;
                    if invert {
                        v = 255.0 - v;
                    }
                    let fg = v.clamp(0.0, 255.0);
                    out[idx] = fg * alpha + bg_lum * (1.0 - alpha);
                }
            }
        }
    }
}

fn pack_luma_1bit(
    luma: &[f32; 8192],
    bg_mask: &[bool; 8192],
    bg_fill: u8,
    dither: u8,
    threshold: u8,
    out: &mut [u8; FB_BYTES],
) {
    out.fill(0);
    let set = |out: &mut [u8; FB_BYTES], x: usize, y: usize, on: bool| {
        if on {
            out[(y >> 3) * FB_WIDTH + x] |= 1u8 << (y & 7);
        }
    };
    match dither {
        3 => {
            // Hard threshold
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    let on = if bg_mask[i] {
                        bg_fill_bit(bg_fill, x, y)
                    } else {
                        luma[i] >= th
                    };
                    set(out, x, y, on);
                }
            }
        }
        2 => {
            // Ordered Bayer 4x4
            const M: [[f32; 4]; 4] = [
                [0.0, 8.0, 2.0, 10.0],
                [12.0, 4.0, 14.0, 6.0],
                [3.0, 11.0, 1.0, 9.0],
                [15.0, 7.0, 13.0, 5.0],
            ];
            let bias = threshold as f32 - 128.0;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    let on = if bg_mask[i] {
                        bg_fill_bit(bg_fill, x, y)
                    } else {
                        let t = (M[y & 3][x & 3] + 0.5) / 16.0 * 255.0 + bias * 0.4;
                        luma[i] >= t
                    };
                    set(out, x, y, on);
                }
            }
        }
        0 => {
            // Floyd–Steinberg (confines error diffusion to foreground pixels so background stays crisp)
            let mut buf = *luma;
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    if bg_mask[i] {
                        set(out, x, y, bg_fill_bit(bg_fill, x, y));
                        continue;
                    }
                    let old = buf[i];
                    let on = old >= th;
                    set(out, x, y, on);
                    let new = if on { 255.0 } else { 0.0 };
                    let err = old - new;
                    if x + 1 < FB_WIDTH && !bg_mask[i + 1] {
                        buf[i + 1] += err * 7.0 / 16.0;
                    }
                    if y + 1 < FB_HEIGHT {
                        let j = i + FB_WIDTH;
                        if x > 0 && !bg_mask[j - 1] {
                            buf[j - 1] += err * 3.0 / 16.0;
                        }
                        if !bg_mask[j] {
                            buf[j] += err * 5.0 / 16.0;
                        }
                        if x + 1 < FB_WIDTH && !bg_mask[j + 1] {
                            buf[j + 1] += err * 1.0 / 16.0;
                        }
                    }
                }
            }
        }
        _ => {
            // Atkinson (confines error diffusion to foreground pixels)
            let mut buf = *luma;
            let th = threshold as f32;
            for y in 0..FB_HEIGHT {
                for x in 0..FB_WIDTH {
                    let i = y * FB_WIDTH + x;
                    if bg_mask[i] {
                        set(out, x, y, bg_fill_bit(bg_fill, x, y));
                        continue;
                    }
                    let old = buf[i];
                    let on = old >= th;
                    set(out, x, y, on);
                    let new = if on { 255.0 } else { 0.0 };
                    let err = (old - new) / 8.0;
                    if x + 1 < FB_WIDTH && !bg_mask[i + 1] {
                        buf[i + 1] += err;
                    }
                    if x + 2 < FB_WIDTH && !bg_mask[i + 2] {
                        buf[i + 2] += err;
                    }
                    if y + 1 < FB_HEIGHT {
                        let j = i + FB_WIDTH;
                        if x > 0 && !bg_mask[j - 1] {
                            buf[j - 1] += err;
                        }
                        if !bg_mask[j] {
                            buf[j] += err;
                        }
                        if x + 1 < FB_WIDTH && !bg_mask[j + 1] {
                            buf[j + 1] += err;
                        }
                    }
                    if y + 2 < FB_HEIGHT && !bg_mask[i + 2 * FB_WIDTH] {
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
    let mut bg_mask = [false; 8192];
    for si in indices {
        frame_to_luma_fit(&source.frames[si], opts, &mut luma, &mut bg_mask);
        let mut out = [0u8; FB_BYTES];
        pack_luma_1bit(
            &luma,
            &bg_mask,
            opts.bg_fill,
            opts.dither,
            opts.threshold,
            &mut out,
        );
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
    add_widget_type: u8,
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
            add_widget_type: DW_STORAGE_BAR,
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
                Ok(Res::Loaded {
                    config,
                    assets,
                    preview,
                }) => {
                    self.busy = false;
                    match config {
                        Ok(c) => {
                            self.config = c;
                            if self
                                .selected_widget
                                .map_or(false, |i| i >= self.config.widgets.len())
                            {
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
                        Ok(()) => {
                            self.set_status(true, "Display configuration saved to ESP32 flash.")
                        }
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
            let _ = self
                .worker_tx
                .send(Job::ApplyPreview(self.config.clone()));
        }
        if self.busy {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    pub fn render(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll(ctx);
        self.pump(ctx);
        if !self.loaded_once
            && !self.busy
            && self.last_preview_try.elapsed() > Duration::from_secs(8)
        {
            self.last_preview_try = Instant::now();
            self.busy = true;
            let _ = self.worker_tx.send(Job::LoadAll);
        }

        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.sub_tab, SubTab::Constructor, "Constructor");
            ui.selectable_value(
                &mut self.sub_tab,
                SubTab::Gallery,
                "Gallery & GIF converter",
            );
            ui.add_space(6.0);
            if let Some(p) = &self.preview {
                let (dot, label) = if p.present {
                    (theme::SUCCESS, format!("OLED online · {} 128×64", p.panel))
                } else {
                    (
                        theme::WARNING,
                        "OLED not detected on I2C (SDA=GPIO13, SCL=GPIO0)".to_string(),
                    )
                };
                ui.colored_label(dot, "●");
                ui.label(
                    egui::RichText::new(label)
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
            } else {
                ui.label(
                    egui::RichText::new("Connecting to device…")
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                );
            }
        });
        ui.add_space(8.0);

        if let Some((msg, ok)) = self.status.clone() {
            let (bg, border, fg) = if ok {
                (theme::SUCCESS_BG, theme::SUCCESS, theme::SUCCESS_FG)
            } else {
                (theme::DANGER_BG, theme::DANGER, theme::DANGER_FG)
            };
            egui::Frame::new()
                .fill(bg)
                .stroke(Stroke::new(1.0_f32, border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.colored_label(fg, msg);
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui.small_button("✕").clicked() {
                                    self.status = None;
                                }
                            },
                        );
                    });
                });
            ui.add_space(8.0);
        }

        match self.sub_tab {
            SubTab::Constructor => self.render_constructor(ui, ctx),
            SubTab::Gallery => self.render_gallery(ui, ctx),
        }
    }

    fn render_constructor_canvas_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        section_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("OLED live constructor")
                        .size(15.0)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new("drag widgets on canvas · live preview on hardware")
                        .size(11.5)
                        .color(theme::TEXT_MUTED),
                );
            });
            ui.add_space(8.0);
            self.constructor_canvas(ui, ctx);
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Panel")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                let mut panel = self.config.panel;
                egui::ComboBox::from_id_salt("panel_type")
                    .selected_text(if panel == 1 {
                        "SH1106 (1.3\")"
                    } else {
                        "SSD1306 (0.96\")"
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut panel, 0, "SSD1306 (0.96\")");
                        ui.selectable_value(&mut panel, 1, "SH1106 (1.3\")");
                    });
                if panel != self.config.panel {
                    self.config.panel = panel;
                    self.mark_changed();
                }

                let mut invert = self.config.is_inverted();
                if ui.checkbox(&mut invert, "Invert").changed() {
                    self.config.set_inverted(invert);
                    self.mark_changed();
                }

                let mut contrast = self.config.contrast;
                ui.label(
                    egui::RichText::new("Contrast")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                if ui
                    .add(egui::Slider::new(&mut contrast, 16..=255).show_value(true))
                    .changed()
                {
                    self.config.contrast = contrast;
                    self.mark_changed();
                }
            });

            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                let mut screensaver_on = self.config.screensaver_enabled();
                if ui
                    .checkbox(&mut screensaver_on, "Open screensaver after idle")
                    .changed()
                {
                    self.config.set_screensaver_enabled(screensaver_on);
                    self.mark_changed();
                }
                let mut idle = self.config.gallery_idle_sec.max(5) as u32;
                if ui
                    .add_enabled(
                        screensaver_on,
                        egui::Slider::new(&mut idle, 5..=300).suffix(" s"),
                    )
                    .changed()
                {
                    self.config.gallery_idle_sec = idle.min(3600) as u16;
                    self.mark_changed();
                }
                if !screensaver_on {
                    ui.label(
                        egui::RichText::new("(auto-screensaver off)")
                            .size(11.0)
                            .color(theme::TEXT_MUTED),
                    );
                }
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if button(ui, !self.busy, BtnStyle::Primary, "Save to device").clicked() {
                    self.busy = true;
                    self.preview_pending = false;
                    let _ = self.worker_tx.send(Job::Save(self.config.clone()));
                }
                if button(ui, !self.busy, BtnStyle::Secondary, "Reload").clicked() {
                    self.busy = true;
                    let _ = self.worker_tx.send(Job::LoadAll);
                }
                if button(ui, true, BtnStyle::Secondary, "Default").clicked() {
                    let keep_flags = self.config.flags;
                    let keep_idle = self.config.gallery_idle_sec;
                    let keep_panel = self.config.panel;
                    self.config = DisplayConfig::default();
                    self.config.flags = keep_flags;
                    self.config.gallery_idle_sec = keep_idle;
                    self.config.panel = keep_panel;
                    self.selected_widget = None;
                    self.mark_changed();
                }
                if button(ui, true, BtnStyle::Secondary, "Minimal").clicked() {
                    self.config.widgets = vec![
                        DisplayWidget {
                            type_id: DW_HEADER,
                            x: 0,
                            y: 0,
                            w: 128,
                            h: 10,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_SPACE_RING,
                            x: 4,
                            y: 12,
                            w: 48,
                            h: 48,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_SPEED_READ,
                            x: 58,
                            y: 16,
                            w: 68,
                            h: 13,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_SPEED_WRITE,
                            x: 58,
                            y: 34,
                            w: 68,
                            h: 13,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                    ];
                    self.selected_widget = Some(0);
                    self.mark_changed();
                }
                if button(ui, true, BtnStyle::Secondary, "Speeds").clicked() {
                    self.config.widgets = vec![
                        DisplayWidget {
                            type_id: DW_HEADER,
                            x: 0,
                            y: 0,
                            w: 128,
                            h: 10,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_BIG_VALUE,
                            x: 0,
                            y: 12,
                            w: 64,
                            h: 24,
                            p1: 1,
                            p2: 2,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_BIG_VALUE,
                            x: 64,
                            y: 12,
                            w: 64,
                            h: 24,
                            p1: 2,
                            p2: 2,
                            text: String::new(),
                        },
                        DisplayWidget {
                            type_id: DW_SPEED_GRAPH,
                            x: 0,
                            y: 40,
                            w: 128,
                            h: 24,
                            p1: 0,
                            p2: 0,
                            text: String::new(),
                        },
                    ];
                    self.selected_widget = Some(1);
                    self.mark_changed();
                }
                if button(ui, true, BtnStyle::Secondary, "Gallery").clicked() {
                    self.config.widgets = vec![DisplayWidget {
                        type_id: DW_GALLERY,
                        x: 0,
                        y: 0,
                        w: 128,
                        h: 64,
                        p1: 1,
                        p2: 0,
                        text: String::new(),
                    }];
                    self.selected_widget = Some(0);
                    self.mark_changed();
                }
            });
        });
    }

    fn render_widgets_list_card(&mut self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("Widgets").size(14.0).strong());
            ui.label(
                egui::RichText::new("Up to 8 widgets. Later widgets draw on top.")
                    .size(11.0)
                    .color(theme::TEXT_MUTED),
            );
            ui.add_space(4.0);
            let mut action: Option<(usize, i32)> = None;
            let mut new_selected: Option<usize> = self.selected_widget;
            egui::ScrollArea::vertical()
                .id_salt("widget_list")
                .max_height(170.0)
                .show(ui, |ui| {
                    let len = self.config.widgets.len();
                    for i in 0..len {
                        let w = &self.config.widgets[i];
                        let spec = widget_spec(w.type_id);
                        let selected = self.selected_widget == Some(i);
                        ui.horizontal(|ui| {
                            let label = format!(
                                "#{} {} [{},{} {}×{}]",
                                i + 1,
                                spec.name,
                                w.x,
                                w.y,
                                w.w,
                                w.h
                            );
                            if ui
                                .selectable_label(selected, egui::RichText::new(label).size(12.0))
                                .clicked()
                            {
                                new_selected = Some(i);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.add(egui::Button::new("✕").small()).clicked() {
                                        action = Some((i, 99));
                                    }
                                    if ui
                                        .add_enabled(i + 1 < len, egui::Button::new("↓").small())
                                        .clicked()
                                    {
                                        action = Some((i, 1));
                                    }
                                    if ui
                                        .add_enabled(i > 0, egui::Button::new("↑").small())
                                        .clicked()
                                    {
                                        action = Some((i, -1));
                                    }
                                },
                            );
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
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Add widget")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                egui::ComboBox::from_id_salt("add_widget_type")
                    .selected_text(widget_spec(self.add_widget_type).name)
                    .show_ui(ui, |ui| {
                        for spec in WIDGET_SPECS {
                            ui.selectable_value(&mut self.add_widget_type, spec.type_id, spec.name);
                        }
                    });
                let full = self.config.widgets.len() >= 8;
                if button(ui, !full, BtnStyle::Secondary, "Add").clicked() {
                    let mut w = DisplayWidget::new(self.add_widget_type);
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
    }

    fn render_selected_widget_card(&mut self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("Selected widget").size(14.0).strong());
            let Some(idx) = self.selected_widget else {
                ui.label(
                    egui::RichText::new(
                        "Click a widget on the canvas or in the list to edit its properties.",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
                return;
            };
            if idx >= self.config.widgets.len() {
                self.selected_widget = None;
                return;
            }
            let spec = widget_spec(self.config.widgets[idx].type_id);
            ui.label(
                egui::RichText::new(spec.name)
                    .size(13.0)
                    .strong()
                    .color(theme::ACCENT_SOFT_FG),
            );
            ui.label(
                egui::RichText::new(spec.desc)
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
            ui.add_space(4.0);
            let mut changed = false;
            {
                let w = &mut self.config.widgets[idx];
                ui.horizontal_wrapped(|ui| {
                    ui.label("X");
                    if ui.add(egui::DragValue::new(&mut w.x).range(0..=127)).changed() {
                        changed = true;
                    }
                    ui.label("Y");
                    if ui.add(egui::DragValue::new(&mut w.y).range(0..=63)).changed() {
                        changed = true;
                    }
                    ui.label("W");
                    if ui.add(egui::DragValue::new(&mut w.w).range(4..=128)).changed() {
                        changed = true;
                    }
                    ui.label("H");
                    if ui.add(egui::DragValue::new(&mut w.h).range(4..=64)).changed() {
                        changed = true;
                    }
                });
                w.w = w.w.max(4).min(128u8.saturating_sub(w.x).max(4));
                w.h = w.h.max(4).min(64u8.saturating_sub(w.y).max(4));

                if !spec.p1_options.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(if spec.p1_label.is_empty() {
                                "Option"
                            } else {
                                spec.p1_label
                            })
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                        let cur = *spec.p1_options.get(w.p1 as usize).unwrap_or(&"");
                        egui::ComboBox::from_id_salt("widget_p1")
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                for (i, opt) in spec.p1_options.iter().enumerate() {
                                    if ui.selectable_value(&mut w.p1, i as u8, *opt).changed() {
                                        changed = true;
                                    }
                                }
                            });
                    });
                }
                if !spec.p2_options.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(if spec.p2_label.is_empty() {
                                "Option 2"
                            } else {
                                spec.p2_label
                            })
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                        let cur = *spec.p2_options.get(w.p2 as usize).unwrap_or(&"");
                        egui::ComboBox::from_id_salt("widget_p2")
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                for (i, opt) in spec.p2_options.iter().enumerate() {
                                    if ui.selectable_value(&mut w.p2, i as u8, *opt).changed() {
                                        changed = true;
                                    }
                                }
                            });
                    });
                }
                if w.type_id == DW_CUSTOM_TEXT || spec.has_text {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new("Text")
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                        let tw = (ui.available_width() - 12.0).clamp(100.0, 220.0);
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut w.text)
                                    .char_limit(15)
                                    .desired_width(tw),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    });
                }
            }
            if changed {
                self.mark_changed();
            }
        });
    }

    fn render_controls_help_card(&self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("On-device controls").size(13.0).strong());
            ui.label(
                egui::RichText::new(
                    "• Short click on main screen: open menu (auto-closes after 10 s)\n\
                     • Short click during screensaver / error alert: close & return to main screen\n\
                     • Short click in menu / logs / value bar: next item, scroll log, or step value (+20%)\n\
                     • Hold ~0.85 s in menu: activate item (Logs / Contrast / LED Bright; Hold exits)\n\
                     • Triple click (3×) on main screen: lock vault immediately\n\
                     • Hold 5 s on main screen: enter USB OTA Flash Mode",
                )
                .size(11.5)
                .color(theme::TEXT_SECONDARY),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Edits preview live in ESP32 RAM; click “Save to device” to persist in LittleFS.",
                )
                .size(11.0)
                .color(theme::TEXT_MUTED),
            );
        });
    }

    fn render_constructor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let avail = ui.available_width();
        let gap = 12.0;

        if avail >= 880.0 {
            let left_w = (avail * 0.56).clamp(480.0, 560.0);
            let right_w = (avail - left_w - gap).max(280.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(left_w);
                        self.render_constructor_canvas_card(ui, ctx);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(right_w);
                        self.render_widgets_list_card(ui);
                        ui.add_space(10.0);
                        self.render_selected_widget_card(ui);
                        ui.add_space(10.0);
                        self.render_controls_help_card(ui);
                    },
                );
            });
        } else {
            // Responsive windowed mode: full-width canvas card on top, neat 2-col or 1-col below
            self.render_constructor_canvas_card(ui, ctx);
            ui.add_space(12.0);
            if avail >= 560.0 {
                let col_w = (avail - gap) * 0.5;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            ui.set_width(col_w);
                            self.render_widgets_list_card(ui);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            ui.set_width(col_w);
                            self.render_selected_widget_card(ui);
                        },
                    );
                });
            } else {
                self.render_widgets_list_card(ui);
                ui.add_space(10.0);
                self.render_selected_widget_card(ui);
            }
            ui.add_space(10.0);
            self.render_controls_help_card(ui);
        }
    }

    fn constructor_canvas(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let max_canvas_w = ui.available_width().max(256.0);
        let scale = (max_canvas_w / DISPLAY_WIDTH as f32).clamp(2.0, MAX_CANVAS_SCALE);
        let cw = DISPLAY_WIDTH as f32 * scale;
        let ch = DISPLAY_HEIGHT as f32 * scale;
        let size = Vec2::new(cw, ch + 16.0);

        let (outer, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let canvas = Rect::from_min_size(outer.min, Vec2::new(cw, ch));
        let p = ui.painter_at(outer);

        // Bezel
        p.rect_filled(outer, CornerRadius::same(8), Color32::from_rgb(12, 14, 18));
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
            let x = canvas.left() + gx as f32 * scale;
            p.line_segment(
                [Pos2::new(x, canvas.top()), Pos2::new(x, canvas.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(70, 110, 160, 28)),
            );
        }
        for gy in (0..=64).step_by(8) {
            let y = canvas.top() + gy as f32 * scale;
            p.line_segment(
                [Pos2::new(canvas.left(), y), Pos2::new(canvas.right(), y)],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(70, 110, 160, 28)),
            );
        }
        p.rect_stroke(
            canvas,
            CornerRadius::same(0),
            Stroke::new(1.0_f32, theme::BORDER_STRONG),
            StrokeKind::Inside,
        );

        // Widget outlines
        for (i, w) in self.config.widgets.iter().enumerate() {
            let r = Rect::from_min_size(
                Pos2::new(
                    canvas.left() + w.x as f32 * scale,
                    canvas.top() + w.y as f32 * scale,
                ),
                Vec2::new(w.w as f32 * scale, w.h as f32 * scale),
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
                Stroke::new(if selected { 2.0_f32 } else { 1.0_f32 }, stroke_col),
                StrokeKind::Inside,
            );
            if selected || hovered {
                let tag = format!("#{} {}", i + 1, widget_spec(w.type_id).name);
                let tag_pos = Pos2::new(r.left() + 3.0, (r.top() - 11.0).max(canvas.top() + 1.0));
                let galley = ui.fonts(|f| {
                    f.layout_no_wrap(tag, egui::FontId::proportional(10.5), Color32::WHITE)
                });
                let bg = Rect::from_min_size(
                    tag_pos - Vec2::new(2.0, 0.0),
                    galley.size() + Vec2::new(4.0, 2.0),
                );
                p.rect_filled(
                    bg,
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(20, 28, 44, 225),
                );
                p.galley(tag_pos, galley, Color32::WHITE);
            }
            if selected {
                let hs = 10.0;
                let hr = Rect::from_min_max(r.max - Vec2::splat(hs), r.max);
                p.rect_filled(hr, CornerRadius::same(1), theme::ACCENT);
                p.rect_stroke(
                    hr,
                    CornerRadius::same(1),
                    Stroke::new(1.0_f32, Color32::WHITE),
                    StrokeKind::Inside,
                );
            }
        }

        p.text(
            Pos2::new(outer.left() + 4.0, canvas.bottom() + 2.0),
            egui::Align2::LEFT_TOP,
            "128×64 · drag to move · drag blue corner to resize",
            egui::FontId::proportional(10.0),
            theme::TEXT_MUTED,
        );

        let to_disp = |pos: Pos2| -> (f32, f32) {
            (
                (pos.x - canvas.left()) / scale,
                (pos.y - canvas.top()) / scale,
            )
        };
        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let (lx, ly) = to_disp(pos);
                let mut hit: Option<usize> = None;
                for (i, w) in self.config.widgets.iter().enumerate().rev() {
                    let in_rect = lx >= w.x as f32
                        && lx < (w.x + w.w) as f32
                        && ly >= w.y as f32
                        && ly < (w.y + w.h) as f32;
                    let near_corner = lx >= (w.x + w.w) as f32 - 4.5
                        && lx <= (w.x + w.w) as f32 + 1.0
                        && ly >= (w.y + w.h) as f32 - 4.5
                        && ly <= (w.y + w.h) as f32 + 1.0;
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
                    DragMode::Move {
                        idx,
                        grab_x,
                        grab_y,
                    } => {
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
                            let nw = (lx.round() as i32 - w.x as i32)
                                .clamp(4, (DISPLAY_WIDTH as i32 - w.x as i32).max(4))
                                as u8;
                            let nh = (ly.round() as i32 - w.y as i32)
                                .clamp(4, (DISPLAY_HEIGHT as i32 - w.y as i32).max(4))
                                as u8;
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
                    if lx >= w.x as f32
                        && lx < (w.x + w.w) as f32
                        && ly >= w.y as f32
                        && ly < (w.y + w.h) as f32
                    {
                        hit = Some(i);
                        break;
                    }
                }
                self.selected_widget = hit;
            }
        }
    }

    fn render_gallery_source_card(&mut self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("Source image / GIF").size(14.0).strong());
            ui.label(
                egui::RichText::new(
                    "PNG · JPEG · GIF · WebP · BMP. Converted to 128×64 1-bit OLED frames in ESP32 flash.",
                )
                .size(11.0)
                .color(theme::TEXT_MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if button(ui, true, BtnStyle::Primary, "Choose file…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter(
                            "Images & GIF",
                            &["png", "jpg", "jpeg", "gif", "webp", "bmp"],
                        )
                        .pick_file()
                    {
                        self.load_source_file(path);
                    }
                }
                if let Some(path) = &self.source_path {
                    ui.label(
                        egui::RichText::new(
                            path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        )
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                } else {
                    ui.label(
                        egui::RichText::new("no file selected")
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                    );
                }
            });
            if let Some(src) = &self.source {
                ui.label(
                    egui::RichText::new(format!(
                        "Decoded {} frame(s) · {}×{} px · {:.1} s",
                        src.frames.len(),
                        src.orig_dims.0,
                        src.orig_dims.1,
                        src.total_ms as f32 / 1000.0
                    ))
                    .size(11.0)
                    .color(theme::TEXT_MUTED),
                );
            }
            if let Some(err) = &self.convert_err {
                ui.colored_label(theme::DANGER_FG, err);
            }

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Display parameters").size(13.0).strong());
            ui.add_space(2.0);

            let mut changed = false;
            let slider_w = (ui.available_width() - 145.0).clamp(90.0, 210.0);
            let prev_spacing = ui.spacing().slider_width;
            ui.spacing_mut().slider_width = slider_w;

            egui::Grid::new("gallery_params_grid")
                .num_columns(2)
                .spacing([12.0, 7.0])
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Fit")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    egui::ComboBox::from_id_salt("gallery_fit")
                        .selected_text(match self.opts.fit {
                            1 => "Cover (crop)",
                            2 => "Stretch (128×64)",
                            3 => "Center (1:1 / no upscale)",
                            _ => "Contain (letterbox)",
                        })
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.opts.fit, 0, "Contain (letterbox)")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(
                                    &mut self.opts.fit,
                                    3,
                                    "Center (1:1 / no upscale)",
                                )
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.fit, 1, "Cover (crop)")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.fit, 2, "Stretch (128×64)")
                                .changed()
                            {
                                changed = true;
                            }
                        });
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Background")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    egui::ComboBox::from_id_salt("gallery_bg_fill")
                        .selected_text(match self.opts.bg_fill {
                            1 => "White (lit)",
                            2 => "Checker 50%",
                            3 => "Dots 25%",
                            4 => "Diagonal stripes",
                            _ => "Black (off)",
                        })
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.opts.bg_fill, 0, "Black (off)")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.bg_fill, 1, "White (lit)")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.bg_fill, 2, "Checker 50%")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.bg_fill, 3, "Dots 25%")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.bg_fill, 4, "Diagonal stripes")
                                .changed()
                            {
                                changed = true;
                            }
                        });
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Dither")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    egui::ComboBox::from_id_salt("gallery_dither")
                        .selected_text(match self.opts.dither {
                            1 => "Atkinson",
                            2 => "Bayer 4×4",
                            3 => "Threshold",
                            _ => "Floyd–Steinberg",
                        })
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.opts.dither, 0, "Floyd–Steinberg")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.dither, 1, "Atkinson")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.dither, 2, "Bayer 4×4")
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .selectable_value(&mut self.opts.dither, 3, "Threshold")
                                .changed()
                            {
                                changed = true;
                            }
                        });
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Brightness")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    if ui
                        .add(egui::Slider::new(&mut self.opts.brightness, -100..=100))
                        .changed()
                    {
                        changed = true;
                    }
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Contrast")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    if ui
                        .add(egui::Slider::new(&mut self.opts.contrast, -100..=100))
                        .changed()
                    {
                        changed = true;
                    }
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Threshold")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    let mut th = self.opts.threshold as u32;
                    if ui.add(egui::Slider::new(&mut th, 1..=254)).changed() {
                        self.opts.threshold = th as u8;
                        changed = true;
                    }
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Target FPS")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    let mut fps = self.opts.fps as u32;
                    if ui.add(egui::Slider::new(&mut fps, 1..=15)).changed() {
                        self.opts.fps = fps as u8;
                        changed = true;
                    }
                    ui.end_row();

                    ui.label(
                        egui::RichText::new("Max frames")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    let mut mf = self.opts.max_frames as u32;
                    if ui.add(egui::Slider::new(&mut mf, 1..=80)).changed() {
                        self.opts.max_frames = mf as u8;
                        changed = true;
                    }
                    ui.end_row();
                });

            ui.spacing_mut().slider_width = prev_spacing;
            ui.add_space(4.0);
            if ui
                .checkbox(&mut self.opts.invert, "Invert image polarity")
                .changed()
            {
                changed = true;
            }
            if changed {
                self.opts_dirty = true;
            }
        });
    }

    fn render_gallery_upload_card(&mut self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("Upload to ESP32").size(14.0).strong());
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Asset name")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                let tw = (ui.available_width() - 8.0).clamp(120.0, 220.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.gallery_name)
                        .desired_width(tw)
                        .hint_text("my_animation"),
                );
            });
            let clean = if self.gallery_name.trim().is_empty() {
                String::new()
            } else {
                sanitize_asset_name(self.gallery_name.trim())
            };
            if !clean.is_empty() {
                ui.label(
                    egui::RichText::new(format!("Stored on device as {}", clean))
                        .size(11.0)
                        .color(theme::TEXT_MUTED),
                );
            }
            if let Some(conv) = &self.converted {
                let bytes = 12 + conv.frames.len() * FB_BYTES;
                let dur_ms = conv.frames.len() as u64 * 1000 / conv.fps.max(1) as u64;
                ui.label(
                    egui::RichText::new(format!(
                        "{} frames · {} fps · {:.2} s · {:.1} KB (1-bit 128×64)",
                        conv.frames.len(),
                        conv.fps,
                        dur_ms as f32 / 1000.0,
                        bytes as f32 / 1024.0
                    ))
                    .size(12.0)
                    .color(theme::SUCCESS_FG),
                );
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let can_upload = self.converted.is_some() && !clean.is_empty() && !self.busy;
                if button(ui, can_upload, BtnStyle::Primary, "Upload to device").clicked() {
                    if let Some(conv) = &self.converted {
                        self.busy = true;
                        let data = conv.to_evg_bytes();
                        let _ = self.worker_tx.send(Job::Upload {
                            name: clean.clone(),
                            data,
                        });
                    }
                }
                if self.busy {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("working…")
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                    );
                }
            });
        });
    }

    fn render_gallery_preview_card(&self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.label(egui::RichText::new("Monochrome preview").size(14.0).strong());
            ui.add_space(6.0);
            let max_pw = ui.available_width().max(128.0);
            let pscale = (max_pw / DISPLAY_WIDTH as f32).clamp(1.0, 2.0);
            let (preview_rect, _) = ui.allocate_exact_size(
                Vec2::new(DISPLAY_WIDTH as f32 * pscale, DISPLAY_HEIGHT as f32 * pscale),
                Sense::hover(),
            );
            let p = ui.painter_at(preview_rect);
            p.rect_filled(
                preview_rect,
                CornerRadius::same(6),
                Color32::from_rgb(7, 12, 20),
            );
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
            p.rect_stroke(
                preview_rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, theme::BORDER),
                StrokeKind::Inside,
            );
            if let Some(conv) = &self.converted {
                ui.label(
                    egui::RichText::new(format!(
                        "Frame {} / {}",
                        self.local_frame + 1,
                        conv.frames.len().max(1)
                    ))
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
                );
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Gallery assets live in 1.4 MB ESP32 LittleFS flash and stay available even when the vault is locked. Use Background fill above to fill margins around smaller or transparent images.",
                )
                .size(11.0)
                .color(theme::TEXT_MUTED),
            );
        });
    }

    fn render_gallery_device_card(&mut self, ui: &mut egui::Ui) {
        section_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("On device").size(14.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, !self.busy, BtnStyle::Secondary, "Refresh").clicked() {
                        self.busy = true;
                        let _ = self.worker_tx.send(Job::ListAssets);
                    }
                });
            });
            ui.add_space(4.0);
            if self.assets.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "No gallery assets on the ESP32 yet. Convert an image/GIF and upload it.",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
            }
            let mut to_delete: Option<String> = None;
            egui::ScrollArea::vertical()
                .id_salt("asset_list")
                .max_height(260.0)
                .show(ui, |ui| {
                    for a in &self.assets {
                        egui::Frame::new()
                            .fill(theme::BG_SUBTLE)
                            .stroke(Stroke::new(1.0_f32, theme::BORDER))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let row_w = ui.available_width();
                                let text_max_w = (row_w - 68.0).max(80.0);
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(text_max_w, 0.0),
                                        egui::Layout::top_down(egui::Align::LEFT),
                                        |ui| {
                                            ui.set_max_width(text_max_w);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&a.name)
                                                        .size(12.5)
                                                        .strong(),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&a.name);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{} frames · {} fps · {:.1} KB",
                                                    a.frames,
                                                    a.fps,
                                                    a.size as f32 / 1024.0
                                                ))
                                                .size(11.0)
                                                .color(theme::TEXT_MUTED),
                                            );
                                        },
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    !self.busy,
                                                    egui::Button::new("Delete").small(),
                                                )
                                                .clicked()
                                            {
                                                to_delete = Some(a.name.clone());
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0);
                    }
                });
            if let Some(name) = to_delete {
                self.busy = true;
                let _ = self.worker_tx.send(Job::Delete { name });
            }
            ui.add_space(4.0);
            let total_bytes: u32 = self.assets.iter().map(|a| a.size).sum();
            ui.label(
                egui::RichText::new(format!(
                    "{} asset(s) · {:.1} KB used of ~1.4 MB flash",
                    self.assets.len(),
                    total_bytes as f32 / 1024.0
                ))
                .size(11.0)
                .color(theme::TEXT_MUTED),
            );
        });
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
                    self.local_tex = Some(ctx.load_texture(
                        "local_gallery_preview",
                        img,
                        TextureOptions::NEAREST,
                    ));
                }
            }
        }

        let avail = ui.available_width();
        let gap = 12.0;

        if avail >= 1000.0 {
            // Wide desktop: 3 balanced columns
            let left_w = (avail * 0.38).clamp(350.0, 420.0);
            let mid_w = 296.0;
            let right_w = (avail - left_w - mid_w - gap * 2.0).max(270.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(left_w);
                        self.render_gallery_source_card(ui);
                        ui.add_space(10.0);
                        self.render_gallery_upload_card(ui);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(mid_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(mid_w);
                        self.render_gallery_preview_card(ui);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(right_w);
                        self.render_gallery_device_card(ui);
                    },
                );
            });
        } else if avail >= 600.0 {
            // Standard windowed mode (e.g. 920x680): 2 columns — zero horizontal overflow!
            let left_w = ((avail - gap) * 0.53).max(300.0);
            let right_w = (avail - left_w - gap).max(250.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(left_w);
                        self.render_gallery_source_card(ui);
                        ui.add_space(10.0);
                        self.render_gallery_upload_card(ui);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(right_w);
                        self.render_gallery_preview_card(ui);
                        ui.add_space(10.0);
                        self.render_gallery_device_card(ui);
                    },
                );
            });
        } else {
            // Narrow window (<600px content area): clean single column
            self.render_gallery_source_card(ui);
            ui.add_space(10.0);
            self.render_gallery_preview_card(ui);
            ui.add_space(10.0);
            self.render_gallery_upload_card(ui);
            ui.add_space(10.0);
            self.render_gallery_device_card(ui);
        }
    }

    fn load_source_file(&mut self, path: PathBuf) {
        match decode_source(&path) {
            Ok(src) => {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image");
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
