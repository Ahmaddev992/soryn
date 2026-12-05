//! D4.2: the region-screenshot capture layer.
//!
//! A capture is a machine-local screen read: the OS grabs the pixels of
//! a rectangle, the flow crops to the requested region, and the bytes
//! travel in-process to the `vision.extract_text` capability. Nothing
//! here touches the network; the frame never persists unless the user
//! saves the OCR result as a note.
//!
//! Platform support follows the driver-absent/driver-present convention
//! (D2.2): Windows captures through GDI; every other platform reports
//! typed unavailability — the capability degrades, it never guesses.
//! The pure pieces (region math, crop, PNG encode/decode) are what CI
//! exercises; the fixture-driven flow tests run the exact path a real
//! capture feeds.

use std::path::Path;

/// The rectangle a capture covers, in virtual-screen coordinates
/// (`x, y` may be negative on multi-monitor layouts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// A region that covers the whole frame the shell can see. Used
    /// when the user leaves the region field empty — capture everything.
    pub fn full_frame(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Typed validation: a capture needs positive extents and must stay
    /// inside the coordinate lattice (x+width, y+height computed without
    /// overflow). An invalid region is a typed error, never a clamp —
    /// clamping would capture pixels the user did not select.
    pub fn validate(&self) -> Result<(), CaptureError> {
        if self.width == 0 || self.height == 0 {
            return Err(CaptureError::InvalidRegion {
                reason: "region extents must be positive".to_string(),
            });
        }
        self.x
            .checked_add_unsigned(self.width)
            .ok_or(CaptureError::InvalidRegion {
                reason: "region exceeds the coordinate space".to_string(),
            })?;
        self.y
            .checked_add_unsigned(self.height)
            .ok_or(CaptureError::InvalidRegion {
                reason: "region exceeds the coordinate space".to_string(),
            })?;
        Ok(())
    }

    /// Parse the keyboard-first region entry: `x,y,w,h`. Whitespace
    /// tolerant, four unsigned parts — anything else is a typed error
    /// naming the field, never a guessed default.
    pub fn parse(entry: &str) -> Result<Self, CaptureError> {
        let parts: Vec<&str> = entry.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(CaptureError::InvalidRegion {
                reason: "region entry needs exactly four comma-separated parts: x,y,w,h"
                    .to_string(),
            });
        }
        let mut numbers = [0i64; 4];
        for (slot, part) in numbers.iter_mut().zip(parts) {
            *slot = part.parse().map_err(|_| CaptureError::InvalidRegion {
                reason: format!("region entry has a non-numeric part: '{part}'"),
            })?;
        }
        let [x, y, width, height] = numbers;
        if width <= 0 || height <= 0 {
            return Err(CaptureError::InvalidRegion {
                reason: "region extents must be positive".to_string(),
            });
        }
        if x < i32::MIN as i64
            || x > i32::MAX as i64
            || y < i32::MIN as i64
            || y > i32::MAX as i64
            || width > u32::MAX as i64
            || height > u32::MAX as i64
        {
            return Err(CaptureError::InvalidRegion {
                reason: "region entry overflows the coordinate space".to_string(),
            });
        }
        if x < 0 || y < 0 {
            return Err(CaptureError::InvalidRegion {
                reason: "region origin must be non-negative in the entry field (multi-monitor \
                         offsets enter as positive virtual-screen coordinates)"
                    .to_string(),
            });
        }
        Ok(Self {
            x: x as i32,
            y: y as i32,
            width: width as u32,
            height: height as u32,
        })
    }
}

/// One captured frame: RGBA8 pixels, row-major, top-down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA order.
    pub rgba: Vec<u8>,
}

impl CapturedFrame {
    /// An empty frame is never valid — construction goes through
    /// [`CapturedFrame::new`], which enforces the byte-count invariant.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, CaptureError> {
        let expected = width as usize * height as usize * 4;
        if rgba.len() != expected {
            return Err(CaptureError::InvalidFrame {
                reason: format!("frame payload is {} bytes, expected {expected}", rgba.len()),
            });
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// A solid-color frame — the test fixture constructor.
    #[cfg(test)]
    pub fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        Self {
            width,
            height,
            rgba: vec![rgba; (width as usize) * (height as usize)]
                .into_iter()
                .flatten()
                .collect(),
        }
    }
}

/// Everything that can go wrong on a capture, typed. The flow surfaces
/// these in the panel; none of them is ever a silent empty frame. (No
/// `PartialEq`: the `Read` variant holds a real `std::io::Error`, and
/// error comparison happens on the rendered message, never the type.)
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("screen capture is unavailable on this platform: {reason}")]
    Unavailable { reason: String },
    #[error("invalid capture region: {reason}")]
    InvalidRegion { reason: String },
    #[error("invalid captured frame: {reason}")]
    InvalidFrame { reason: String },
    #[error("image encoding failed: {reason}")]
    Encode { reason: String },
    #[error("image decoding failed: {reason}")]
    Decode { reason: String },
    #[error("reading {path} failed: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("the OS capture call failed: {reason}")]
    Platform { reason: String },
}

/// Crop a frame to a region of its own coordinates. The region must sit
/// inside the frame — a capture cannot contain pixels it did not grab,
/// so out-of-bounds is a typed error, never a clamp.
pub fn crop_rgba(frame: &CapturedFrame, region: Region) -> Result<CapturedFrame, CaptureError> {
    region.validate()?;
    let frame_right =
        region
            .x
            .checked_add_unsigned(region.width)
            .ok_or_else(|| CaptureError::InvalidRegion {
                reason: "region exceeds the coordinate space".to_string(),
            })?;
    let frame_bottom = region
        .y
        .checked_add_unsigned(region.height)
        .ok_or_else(|| CaptureError::InvalidRegion {
            reason: "region exceeds the coordinate space".to_string(),
        })?;
    if region.x < 0
        || region.y < 0
        || frame_right as u32 > frame.width
        || frame_bottom as u32 > frame.height
    {
        return Err(CaptureError::InvalidRegion {
            reason: format!(
                "region {}x{}+{},{} does not fit the captured frame {}x{}",
                region.width, region.height, region.x, region.y, frame.width, frame.height
            ),
        });
    }
    let mut out = Vec::with_capacity(region.width as usize * region.height as usize * 4);
    for row in region.y as usize..frame_bottom as usize {
        let start = row * frame.width as usize * 4 + region.x as usize * 4;
        let end = start + region.width as usize * 4;
        out.extend_from_slice(&frame.rgba[start..end]);
    }
    CapturedFrame::new(region.width, region.height, out)
}

/// Encode a frame as PNG — the transport shape `vision.extract_text`
/// takes (encoded image bytes, same as the other vision capabilities).
pub fn encode_png(frame: &CapturedFrame) -> Result<Vec<u8>, CaptureError> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    let mut encoder = png::Encoder::new(&mut buffer, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| CaptureError::Encode {
            reason: error.to_string(),
        })?;
    writer
        .write_image_data(&frame.rgba)
        .map_err(|error| CaptureError::Encode {
            reason: error.to_string(),
        })?;
    writer.finish().map_err(|error| CaptureError::Encode {
        reason: error.to_string(),
    })?;
    Ok(buffer.into_inner())
}

/// Decode a PNG into a frame — the path a pasted or fixture image takes
/// into the flow, so a real capture and a fixture feed one transport.
pub fn decode_png(bytes: &[u8]) -> Result<CapturedFrame, CaptureError> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().map_err(|error| CaptureError::Decode {
        reason: error.to_string(),
    })?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| CaptureError::Decode {
            reason: "the PNG's output size is not computable — the file is not a decodable image"
                .to_string(),
        })?;
    let mut buffer = vec![0; size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|error| CaptureError::Decode {
            reason: error.to_string(),
        })?;
    // The flow's transport is RGBA8; a source PNG in another mode is
    // normalized here rather than rejected — the pixels are what count.
    let frame = match info.color_type {
        png::ColorType::Rgba => CapturedFrame::new(
            info.width,
            info.height,
            buffer[..info.buffer_size()].to_vec(),
        )?,
        png::ColorType::Rgb => {
            let width = info.width as usize;
            let height = info.height as usize;
            let mut rgba = Vec::with_capacity(width * height * 4);
            for px in buffer[..info.buffer_size()].chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            CapturedFrame::new(info.width, info.height, rgba)?
        }
        other => {
            return Err(CaptureError::Decode {
                reason: format!("unsupported PNG color mode {other:?} — the flow reads RGB/RGBA"),
            })
        }
    };
    Ok(frame)
}

/// A fixture image loaded from disk — the acceptance-test path. The
/// bytes go straight through [`decode_png`]; a missing or corrupt
/// fixture is a typed error naming the path.
pub fn load_image_file(path: &Path) -> Result<CapturedFrame, CaptureError> {
    let bytes = std::fs::read(path).map_err(|source| CaptureError::Read {
        path: path.display().to_string(),
        source,
    })?;
    decode_png(&bytes)
}

/// Capture `region` from the screen. Platform-gated: GDI on Windows,
/// typed unavailability everywhere else (the driver-absent convention —
/// the CI-testable path feeds fixtures through [`decode_png`] instead).
pub fn capture_region(region: &Region) -> Result<CapturedFrame, CaptureError> {
    region.validate()?;
    capture_region_platform(region)
}

/// The full virtual screen's bounds — the default region when the user
/// leaves the entry empty.
pub fn virtual_screen_region() -> Result<Region, CaptureError> {
    virtual_screen_region_platform()
}

#[cfg(target_os = "windows")]
fn virtual_screen_region_platform() -> Result<Region, CaptureError> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err(CaptureError::Platform {
            reason: format!("virtual screen metrics report {width}x{height}"),
        });
    }
    // Virtual-screen origins can be negative on multi-monitor layouts.
    let region = Region {
        x,
        y,
        width: width as u32,
        height: height as u32,
    };
    region.validate().map_err(|error| CaptureError::Platform {
        reason: error.to_string(),
    })?;
    Ok(region)
}

#[cfg(not(target_os = "windows"))]
fn virtual_screen_region_platform() -> Result<Region, CaptureError> {
    Err(CaptureError::Unavailable {
        reason: "screen metrics need the platform capture backend (Windows GDI); on this \
                 platform the OCR flow reads a picked or pasted image instead"
            .to_string(),
    })
}

#[cfg(target_os = "windows")]
fn capture_region_platform(region: &Region) -> Result<CapturedFrame, CaptureError> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
        DIB_RGB_COLORS, SRCCOPY,
    };

    if region.x < 0 || region.y < 0 {
        // GDI's BitBlt accepts negative sources, but the frame buffer
        // we hand the flow is the positive rectangle that was asked
        // for; the shell's entry field normalizes to this contract.
        return Err(CaptureError::InvalidRegion {
            reason: "region origin must be non-negative for a direct capture".to_string(),
        });
    }

    let (width, height) = (region.width as i32, region.height as i32);
    unsafe {
        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return Err(CaptureError::Platform {
                reason: "GetDC(NULL) returned null".to_string(),
            });
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return Err(CaptureError::Platform {
                reason: "CreateCompatibleDC returned null".to_string(),
            });
        }
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return Err(CaptureError::Platform {
                reason: "CreateCompatibleBitmap returned null".to_string(),
            });
        }
        let previous = SelectObject(mem_dc, bitmap);
        // CAPTUREBLT includes layered windows; SRCCOPY is the plain copy.
        let blit = BitBlt(
            mem_dc,
            0,
            0,
            width,
            height,
            screen_dc,
            region.x,
            region.y,
            SRCCOPY | CAPTUREBLT,
        );
        let mut rgba = if blit != 0 {
            read_bitmap_pixels(mem_dc, bitmap, width, height)
        } else {
            Err(CaptureError::Platform {
                reason: "BitBlt failed for the requested region".to_string(),
            })
        };
        SelectObject(mem_dc, previous);
        DeleteObject(bitmap);
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        // BGRA from GDI reads as RGBA through the pixel-swap in
        // read_bitmap_pixels; a failed read surfaces typed here.
        rgba
    }
}

#[cfg(target_os = "windows")]
/// Read the blitted bitmap's pixels as top-down RGBA. GDI hands back
/// BGRA bottom-up by default; the negative height asks for top-down
/// and the channels swap in place.
unsafe fn read_bitmap_pixels(
    mem_dc: windows_sys::Win32::Graphics::Gdi::HDC,
    bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    width: i32,
    height: i32,
) -> Result<CapturedFrame, CaptureError> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGBQUAD,
    };

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Negative height: request top-down rows.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }; 1],
    };
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let copied = GetDIBits(
        mem_dc,
        bitmap,
        0,
        height as u32,
        pixels.as_mut_ptr().cast(),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if copied != height {
        return Err(CaptureError::Platform {
            reason: format!("GetDIBits copied {copied} of {height} rows"),
        });
    }
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2); // BGRA -> RGBA
    }
    CapturedFrame::new(width as u32, height as u32, pixels)
}

#[cfg(not(target_os = "windows"))]
fn capture_region_platform(_region: &Region) -> Result<CapturedFrame, CaptureError> {
    Err(CaptureError::Unavailable {
        reason: "screen capture needs the platform backend (Windows GDI); on this platform the \
                 OCR flow reads a picked or pasted image instead"
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_parse_accepts_four_parts_and_rejects_the_rest() {
        assert_eq!(
            Region::parse("10, 20, 300, 200").unwrap(),
            Region {
                x: 10,
                y: 20,
                width: 300,
                height: 200
            }
        );
        assert!(matches!(
            Region::parse("10,20,300"),
            Err(CaptureError::InvalidRegion { .. })
        ));
        assert!(matches!(
            Region::parse("10,20,300,zero"),
            Err(CaptureError::InvalidRegion { .. })
        ));
        assert!(matches!(
            Region::parse("10,20,0,300"),
            Err(CaptureError::InvalidRegion { .. })
        ));
    }

    #[test]
    fn region_validation_rejects_zero_and_overflow() {
        assert!(Region::full_frame(10, 10).validate().is_ok());
        assert!(matches!(
            Region {
                x: 0,
                y: 0,
                width: 0,
                height: 10
            }
            .validate(),
            Err(CaptureError::InvalidRegion { .. })
        ));
        assert!(matches!(
            Region {
                x: i32::MAX,
                y: 0,
                width: 10,
                height: 10
            }
            .validate(),
            Err(CaptureError::InvalidRegion { .. })
        ));
    }

    #[test]
    fn crop_cuts_exactly_the_asked_rectangle() {
        let frame = CapturedFrame::solid(4, 4, [1, 2, 3, 255]);
        let cropped = crop_rgba(
            &frame,
            Region {
                x: 1,
                y: 2,
                width: 2,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!(cropped.width, 2);
        assert_eq!(cropped.height, 2);
        assert_eq!(cropped.rgba, [1, 2, 3, 255].repeat(4));
    }

    #[test]
    fn crop_rejects_out_of_bounds_typed() {
        let frame = CapturedFrame::solid(4, 4, [0, 0, 0, 255]);
        assert!(matches!(
            crop_rgba(
                &frame,
                Region {
                    x: 3,
                    y: 0,
                    width: 2,
                    height: 2
                }
            ),
            Err(CaptureError::InvalidRegion { .. })
        ));
    }

    #[test]
    fn png_round_trip_preserves_pixels() {
        let frame = CapturedFrame::solid(3, 2, [7, 8, 9, 255]);
        let encoded = encode_png(&frame).unwrap();
        let decoded = decode_png(&encoded).unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn decode_rejects_corrupt_bytes_typed() {
        assert!(matches!(
            decode_png(b"not a png"),
            Err(CaptureError::Decode { .. })
        ));
    }

    #[test]
    fn non_windows_capture_degrades_typed() {
        // The driver-absent convention: on this platform the capture is
        // a typed unavailability, and the message says what to use
        // instead — never a panic, never a fake frame.
        let error = capture_region(&Region::full_frame(10, 10)).unwrap_err();
        assert!(matches!(error, CaptureError::Unavailable { .. }));
        assert!(error.to_string().contains("unavailable"));
    }
}
