//! Anti-aliased fan icon drawn with GDI+ (part of Windows; plain GDI has no anti-aliasing,
//! which makes a 16 px fan look jagged). Flat-API calls are declared by hand.

use std::ffi::c_void;
use std::f32::consts::TAU;

use windows::Win32::Foundation::COLORREF;
use windows::Win32::Graphics::Gdi::HDC;

#[repr(C)]
struct StartupInput {
    version: u32,
    debug_callback: usize,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointF {
    x: f32,
    y: f32,
}

#[link(name = "gdiplus")]
extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const StartupInput, output: *mut c_void) -> i32;
    fn GdipCreateFromHDC(hdc: *mut c_void, graphics: *mut *mut c_void) -> i32;
    fn GdipDeleteGraphics(graphics: *mut c_void) -> i32;
    fn GdipSetSmoothingMode(graphics: *mut c_void, mode: i32) -> i32;
    fn GdipCreateSolidFill(argb: u32, brush: *mut *mut c_void) -> i32;
    fn GdipDeleteBrush(brush: *mut c_void) -> i32;
    fn GdipCreatePen1(argb: u32, width: f32, unit: i32, pen: *mut *mut c_void) -> i32;
    fn GdipDeletePen(pen: *mut c_void) -> i32;
    fn GdipFillPolygon(graphics: *mut c_void, brush: *mut c_void, pts: *const PointF, count: i32, fill: i32) -> i32;
    fn GdipFillEllipse(graphics: *mut c_void, brush: *mut c_void, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipDrawEllipse(graphics: *mut c_void, pen: *mut c_void, x: f32, y: f32, w: f32, h: f32) -> i32;
}

const SMOOTHING_ANTIALIAS: i32 = 4;
const UNIT_PIXEL: i32 = 2;
const BLADES: usize = 5;

/// Start GDI+ once for the process. Returns false if it is unavailable.
pub fn startup() -> bool {
    let input = StartupInput { version: 1, debug_callback: 0, suppress_background_thread: 0, suppress_external_codecs: 0 };
    let mut token = 0usize;
    unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) == 0 }
}

fn argb(c: COLORREF) -> u32 {
    let v = c.0;
    0xFF00_0000 | ((v & 0xFF) << 16) | (v & 0xFF00) | ((v >> 16) & 0xFF)
}

/// Draw a fan centred on (cx, cy) with outer radius `r`, rotor turned by `angle` radians.
pub unsafe fn draw(hdc: HDC, cx: f32, cy: f32, r: f32, angle: f32, color: COLORREF, hub: COLORREF) {
    let mut g: *mut c_void = std::ptr::null_mut();
    if GdipCreateFromHDC(hdc.0, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SMOOTHING_ANTIALIAS);

    let mut brush: *mut c_void = std::ptr::null_mut();
    let mut pen: *mut c_void = std::ptr::null_mut();
    GdipCreateSolidFill(argb(color), &mut brush);
    GdipCreatePen1(argb(color), (r * 0.13).max(1.0), UNIT_PIXEL, &mut pen);

    // Housing ring
    let ring = r - r * 0.07;
    GdipDrawEllipse(g, pen, cx - ring, cy - ring, ring * 2.0, ring * 2.0);

    // Swept blades: angular width grows from hub to tip, leading edge curves forward.
    let (r0, r1) = (r * 0.22, r * 0.74);
    const STEPS: usize = 6;
    for b in 0..BLADES {
        let a = angle + b as f32 * TAU / BLADES as f32;
        let mut pts: Vec<PointF> = Vec::with_capacity(STEPS * 2 + 6);
        let at = |rad: f32, ang: f32| PointF { x: cx + rad * ang.cos(), y: cy + rad * ang.sin() };
        let lead = |t: f32| a + 0.55 * t * t;
        let width = |t: f32| 0.45 + 0.45 * t;
        for i in 0..=STEPS {
            let t = i as f32 / STEPS as f32;
            pts.push(at(r0 + (r1 - r0) * t, lead(t)));
        }
        // Rounded tip
        for i in 1..4 {
            let f = i as f32 / 4.0;
            pts.push(at(r1 + r * 0.04 * (f * std::f32::consts::PI).sin(), lead(1.0) + width(1.0) * f));
        }
        for i in (0..=STEPS).rev() {
            let t = i as f32 / STEPS as f32;
            pts.push(at(r0 + (r1 - r0) * t, lead(t) + width(t)));
        }
        GdipFillPolygon(g, brush, pts.as_ptr(), pts.len() as i32, 0);
    }

    // Hub: solid disc with a dark centre
    let hr = r * 0.27;
    GdipFillEllipse(g, brush, cx - hr, cy - hr, hr * 2.0, hr * 2.0);
    let mut hub_brush: *mut c_void = std::ptr::null_mut();
    GdipCreateSolidFill(argb(hub), &mut hub_brush);
    let cr = r * 0.11;
    GdipFillEllipse(g, hub_brush, cx - cr, cy - cr, cr * 2.0, cr * 2.0);

    GdipDeleteBrush(hub_brush);
    GdipDeleteBrush(brush);
    GdipDeletePen(pen);
    GdipDeleteGraphics(g);
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::*;

    /// Renders a contact sheet (stopped + 6 rotation steps, at 16/24/48 px) to
    /// %TEMP%\rustmon_fan_sheet.bmp for eyeballing the icon.
    #[test]
    fn render_sheet() {
        assert!(startup());
        unsafe {
            let (w, h) = (7 * 56, 3 * 56);
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp.into());
            let bg = CreateSolidBrush(COLORREF(0x001D1916));
            FillRect(mem, &RECT { left: 0, top: 0, right: w, bottom: h }, bg);
            for (row, size) in [16.0f32, 24.0, 48.0].iter().enumerate() {
                for col in 0..7 {
                    let (cx, cy) = (28.0 + col as f32 * 56.0, 28.0 + row as f32 * 56.0);
                    let (angle, color) = if col == 0 {
                        (0.0, COLORREF(0x009E948C)) // stopped: dim grey
                    } else {
                        (col as f32 * TAU / 5.0 / 6.0, COLORREF(0x00FFC36E)) // spinning: blue
                    };
                    draw(mem, cx, cy, size / 2.0, angle, color, COLORREF(0x000F0C0A));
                }
            }
            // Save as a 24-bit BMP
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: h,
                    biPlanes: 1,
                    biBitCount: 24,
                    ..Default::default()
                },
                ..Default::default()
            };
            let stride = ((w * 3 + 3) & !3) as usize;
            let mut px = vec![0u8; stride * h as usize];
            GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
            let mut file = Vec::new();
            let off = 14 + 40;
            file.extend_from_slice(b"BM");
            file.extend_from_slice(&((off + px.len()) as u32).to_le_bytes());
            file.extend_from_slice(&0u32.to_le_bytes());
            file.extend_from_slice(&(off as u32).to_le_bytes());
            let hdr: [u8; 40] = std::mem::transmute(info.bmiHeader);
            file.extend_from_slice(&hdr);
            file.extend_from_slice(&px);
            std::fs::write(std::env::temp_dir().join("rustmon_fan_sheet.bmp"), file).unwrap();
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteObject(bg.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
        }
    }
}

/// Visual spin rate (revolutions/second) for a fan reading. Real speeds (thousands of rpm)
/// would just alias, so this only conveys "faster vs slower", capped below the rate where
/// 5 blades at ~33 fps would appear to turn backwards.
pub fn spin_rate(value: f32, unit: &str) -> f32 {
    if value <= 0.0 {
        return 0.0;
    }
    let rpm = if unit == "%" { value * 30.0 } else { value };
    (0.4 + rpm / 1200.0).min(2.5)
}
