//! Windows: the print spooler (winspool), pdfium to draw PDF pages on the printer, WinRT for
//! scanners and OCR, and PowerShell's Add-Printer for network printers.

use crate::*;
use pdfium_render::prelude::*;
use std::collections::HashMap;
use std::sync::Mutex;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::DEVPROPTYPE;
use windows::Win32::Foundation::{DEVPROPKEY, POINT};
use windows::Devices::Scanners::{ImageScanner, ImageScannerColorMode, ImageScannerFormat, ImageScannerResolution, ImageScannerScanSource};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode, ExifOrientationMode, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::{FileAccessMode, StorageFile, StorageFolder};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Printing::*;
use windows::Win32::Storage::Xps::{AbortDoc, DC_DUPLEX, DC_MEDIATYPENAMES, DC_MEDIATYPES, DC_PAPERS, DC_PAPERSIZE, DeviceCapabilitiesW, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW, PRINTER_DEVICE_CAPABILITIES};
use windows::Win32::System::SystemInformation::GetLocalTime;


/// The user's first display language, like "es-ES".
pub fn system_language() -> String {
    windows::Globalization::ApplicationLanguages::Languages()
        .and_then(|l| l.GetAt(0))
        .map(|l| l.to_string())
        .unwrap_or_default()
}

/// Printer of each job id seen, since winspool needs the printer to look a job up.
static JOB_PRINTER: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);
/// Jobs seen cancelled (7) or failed (8): the spooler drops them, and a job gone from it
/// otherwise counts as printed.
static ENDED: Mutex<Vec<(u32, i32)>> = Mutex::new(Vec::new());
/// PDFium C library is not re-entrant across concurrent threads (preview + print).
static PDFIUM_LOCK: Mutex<()> = Mutex::new(());

fn ended(id: u32, state: i32) {
    let mut ended = ENDED.lock().unwrap();
    if !ended.iter().any(|(j, _)| *j == id) {
        ended.push((id, state));
    }
}

fn remember(id: u32, printer: &str) {
    JOB_PRINTER.lock().unwrap().get_or_insert_default().insert(id, printer.to_string());
}

fn printer_of(id: &str) -> Option<(u32, String)> {
    let id: u32 = id.parse().ok()?;
    Some((id, JOB_PRINTER.lock().unwrap().as_ref()?.get(&id)?.clone()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn text(p: PWSTR) -> String {
    if p.is_null() { String::new() } else { unsafe { p.to_string() }.unwrap_or_default() }
}

/// Runs `f` with an open handle to `printer`.
fn with_printer<T>(printer: &str, f: impl FnOnce(PRINTER_HANDLE) -> T) -> Result<T, String> {
    let name = wide(printer);
    let mut h = PRINTER_HANDLE::default();
    unsafe { OpenPrinterW(PCWSTR(name.as_ptr()), &mut h, None) }.map_err(|e| format!("{printer}: {e}"))?;
    let out = f(h);
    let _ = unsafe { ClosePrinter(h) };
    Ok(out)
}

/// Calls a winspool "fill this buffer" function twice: once for the size, once for the data.
/// Returns the buffer (u64s, so the structs in it are aligned) and the number of entries.
fn enum_buffer(call: impl Fn(Option<&mut [u8]>, &mut u32, &mut u32) -> bool) -> (Vec<u64>, usize) {
    let (mut needed, mut count) = (0, 0);
    call(None, &mut needed, &mut count);
    if needed == 0 {
        return (Vec::new(), 0);
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, needed as usize) };
    if !call(Some(bytes), &mut needed, &mut count) {
        return (Vec::new(), 0);
    }
    (buf, count as usize)
}

/// Installed printers as (name, port, attributes, status).
fn installed() -> Vec<(String, String, u32, u32)> {
    let (buf, n) = enum_buffer(|b, need, count| unsafe {
        EnumPrintersW(PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS, PCWSTR::null(), 2, b, need, count).is_ok()
    });
    let infos = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const PRINTER_INFO_2W, n) };
    infos.iter().map(|p| (text(p.pPrinterName), text(p.pPortName), p.Attributes, p.Status)).collect()
}

/// Network address in a printer port: "IP_192.168.1.46", "192.168.1.46" or "http://host:631/...".
fn port_host(port: &str) -> Option<String> {
    if let Some((_, host)) = uri_host(port) {
        return Some(host.to_string());
    }
    let ip = port.strip_prefix("IP_").unwrap_or(port);
    ip.parse::<std::net::Ipv4Addr>().ok().map(|_| ip.to_string())
}

/// Installed printers, default printer first.
pub fn printers() -> Vec<String> {
    let mut list: Vec<String> = installed().into_iter().map(|(name, ..)| name).collect();
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    if unsafe { GetDefaultPrinterW(Some(PWSTR(buf.as_mut_ptr())), &mut len) }.as_bool() {
        let def = String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize]);
        if let Some(i) = list.iter().position(|p| *p == def) {
            list.swap(0, i);
        }
    }
    list
}

/// Checks whether the Windows Print Spooler service is stopped ("spooler-stopped").
pub fn backend_problem() -> Option<&'static str> {
    let (mut needed, mut count) = (0, 0);
    let res = unsafe { EnumPrintersW(PRINTER_ENUM_LOCAL, PCWSTR::null(), 2, None, &mut needed, &mut count) };
    if res.is_err() && needed == 0 { Some("spooler-stopped") } else { None }
}

/// Inspects USB PnP printers and mDNS IPP printers for the Printer Doctor popup.
pub fn doctor_scan() -> crate::DoctorScan {
    let prob = backend_problem();
    if prob.is_some() {
        return (prob, Vec::new(), Vec::new(), Vec::new());
    }
    let known = printers();
    let mut usb = Vec::new();
    let filter = wide("USBPRINT");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0;
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(filter.as_ptr()), flags) } == CR_SUCCESS && len > 0 {
        let mut ids = vec![0u16; len as usize];
        if unsafe { CM_Get_Device_ID_ListW(PCWSTR(filter.as_ptr()), &mut ids, flags) } == CR_SUCCESS {
            for id in ids.split(|&c| c == 0).filter(|s| !s.is_empty()) {
                let s = String::from_utf16_lossy(id);
                // USBPRINT\<Model>\<Instance>
                if let Some(model) = s.split('\\').nth(1)
                    && !known.iter().any(|p| p.to_ascii_lowercase().contains(&model.to_ascii_lowercase()))
                {
                    usb.push(model.replace('_', " "));
                }
            }
        }
    }
    usb.sort();
    usb.dedup();
    (None, usb, discover(), Vec::new())
}

/// The printer name, plus the network address for network printers.
pub fn printer_labels(queues: &[String]) -> Vec<String> {
    let all = installed();
    queues
        .iter()
        .map(|q| match all.iter().find(|(name, ..)| name == q).and_then(|(_, port, ..)| port_host(port)) {
            Some(host) => format!("{q} ({host})"),
            None => q.clone(),
        })
        .collect()
}

/// A list the printer's driver gives (DeviceCapabilitiesW), `T` being one entry.
fn driver_list<T: Copy>(printer: &str, port: &str, what: PRINTER_DEVICE_CAPABILITIES) -> Vec<T> {
    let (name, port) = (wide(printer), wide(port));
    let ask = |out: Option<PWSTR>| unsafe { DeviceCapabilitiesW(PCWSTR(name.as_ptr()), PCWSTR(port.as_ptr()), what, out, None) };
    let n = ask(None);
    if n <= 0 {
        return Vec::new();
    }
    // T is plain numbers (ids, sizes, names), for which zero is valid
    let mut list = vec![unsafe { std::mem::zeroed::<T>() }; n as usize];
    if ask(Some(PWSTR(list.as_mut_ptr() as *mut u16))) <= 0 {
        return Vec::new();
    }
    list
}

/// The driver's paper ids and their sizes in tenths of a millimetre.
fn driver_papers(printer: &str, port: &str) -> Vec<(u16, POINT)> {
    driver_list::<u16>(printer, port, DC_PAPERS).into_iter().zip(driver_list::<POINT>(printer, port, DC_PAPERSIZE)).collect()
}

/// The driver's id for a paper in PAPERS, found by its size (within 2 mm, either way round).
fn paper_id(papers: &[(u16, POINT)], paper: &str) -> Option<u16> {
    let (w, h) = paper_inches(paper);
    let (w, h) = ((w * 254.0) as i32, (h * 254.0) as i32);
    let near = |a: i32, b: i32| (a - b).abs() <= 20;
    papers.iter().find(|(_, s)| (near(s.x, w) && near(s.y, h)) || (near(s.x, h) && near(s.y, w))).map(|(id, _)| *id)
}

/// The driver's media type for glossy photo paper: the standard one, or one named so.
fn photo_media(printer: &str, port: &str) -> Option<u32> {
    let ids = driver_list::<u32>(printer, port, DC_MEDIATYPES);
    if ids.contains(&DMMEDIA_GLOSSY) {
        return Some(DMMEDIA_GLOSSY);
    }
    // 64 characters a name
    let names = driver_list::<[u16; 64]>(printer, port, DC_MEDIATYPENAMES);
    ids.into_iter().zip(names).find_map(|(id, name)| {
        let name = String::from_utf16_lossy(&name).to_lowercase();
        ["photo", "foto", "glossy"].iter().any(|w| name.contains(w)).then_some(id)
    })
}

fn port_of(printer: &str) -> String {
    installed().into_iter().find(|(name, ..)| name == printer).map(|(_, port, ..)| port).unwrap_or_default()
}

/// True when the printer's driver says it turns the sheet itself (so Double-sided needs no flipping).
pub fn supports_duplex(printer: &str) -> bool {
    let Some((_, port, ..)) = installed().into_iter().find(|(name, ..)| name == printer) else { return false };
    let (name, port) = (wide(printer), wide(&port));
    // DC_DUPLEX: 1 when the driver can print on both sides
    unsafe { DeviceCapabilitiesW(PCWSTR(name.as_ptr()), PCWSTR(port.as_ptr()), DC_DUPLEX, None, None) == 1 }
}

/// Hosts of the installed network printers, to try as eSCL scanners.
pub fn printer_hosts() -> Vec<String> {
    let mut hosts: Vec<String> = installed().iter().filter_map(|(_, port, ..)| port_host(port)).collect();
    hosts.extend(ipp_devices().iter().filter_map(|(_, _, u)| uri_host(u)).map(|(_, host)| host.to_string()));
    hosts.sort();
    hosts.dedup();
    hosts
}

/// Printers Windows added over IPP (`Add-Printer -IppURL`, or found on the network) as
/// `(device_id, friendly_name, ipp_url)`: their port is "WSD-<id>", the URL lives on their `SWD\IPP\...` node.
fn ipp_devices() -> Vec<(String, String, String)> {
    const URI: DEVPROPKEY = DEVPROPKEY { fmtid: windows::core::GUID::from_u128(0xa35996ab_11cf_4935_8b61_a6761081ecdf), pid: 12 };
    const NAME: DEVPROPKEY = DEVPROPKEY { fmtid: windows::core::GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac), pid: 10 };
    let filter = wide("SWD");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0;
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(filter.as_ptr()), flags) } != CR_SUCCESS {
        return Vec::new();
    }
    let mut ids = vec![0u16; len as usize];
    if unsafe { CM_Get_Device_ID_ListW(PCWSTR(filter.as_ptr()), &mut ids, flags) } != CR_SUCCESS {
        return Vec::new();
    }
    let prop = |node: u32, key: &DEVPROPKEY| -> Option<String> {
        let mut buf = [0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        let mut kind = DEVPROPTYPE::default();
        if unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, Some(buf.as_mut_ptr().cast()), &mut size, 0) } != CR_SUCCESS {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..size as usize / 2]).trim_end_matches('\0').to_string())
    };
    ids.split(|&c| c == 0)
        .filter(|id| String::from_utf16_lossy(id).to_ascii_uppercase().starts_with("SWD\\IPP\\"))
        .filter_map(|raw| {
            let dev_id = String::from_utf16_lossy(raw);
            let id: Vec<u16> = raw.iter().copied().chain([0]).collect();
            let mut node = 0;
            if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
                return None;
            }
            let url = prop(node, &URI)?;
            let name = prop(node, &NAME).unwrap_or_default();
            Some((dev_id, name, url))
        })
        .collect()
}

/// Finds the IPP URL for an installed Windows queue (either from its port or its `SWD\IPP` device).
fn ipp_url_for(queue: &str, port: &str) -> Option<String> {
    if let Some(host) = port_host(port) {
        return Some(format!("ipp://{host}/ipp/print"));
    }
    let devs = ipp_devices();
    let wsd_id = port.strip_prefix("WSD-").and_then(|s| s.split('.').next()).unwrap_or_default().to_ascii_lowercase();
    devs.iter()
        .find(|(dev_id, name, _)| {
            (!name.is_empty() && name.eq_ignore_ascii_case(queue))
                || (!wsd_id.is_empty() && dev_id.to_ascii_lowercase().contains(&wsd_id))
        })
        .or_else(|| (devs.len() == 1 && port.starts_with("WSD-")).then(|| &devs[0]))
        .map(|(_, _, url)| url.clone())
}

/// pdfium.dll, embedded at build time (see build.rs) and unpacked next to the settings on first use.
/// It can only be loaded once per process, so every print shares it.
fn pdfium() -> Result<&'static Pdfium, String> {
    static PDFIUM: std::sync::OnceLock<Pdfium> = std::sync::OnceLock::new();
    if let Some(p) = PDFIUM.get() {
        return Ok(p);
    }
    const DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pdfium.dll"));
    let dir = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir).join("printertui");
    let path = dir.join("pdfium-7881.dll");
    if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(DLL.len() as u64) {
        std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, DLL)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let bindings = Pdfium::bind_to_library(&path).map_err(|e| format!("pdfium: {e}"))?;
    Ok(PDFIUM.get_or_init(|| Pdfium::new(bindings)))
}

/// Printer settings for the job: paper, orientation, color, and the sides (the printer's own duplexer, or
/// one side at a time).
fn devmode(printer: &str, job: &Job, landscape: bool) -> Result<Vec<u64>, String> {
    let name = wide(printer);
    let port = port_of(printer);
    let paper_id = paper_id(&driver_papers(printer, &port), job.paper);
    let photo = if job.quality == PHOTO { photo_media(printer, &port) } else { None };
    with_printer(printer, |h| unsafe {
        let size = DocumentPropertiesW(None, h, PCWSTR(name.as_ptr()), None, None, 0);
        if size <= 0 {
            return Err(format!("{printer}: cannot read its settings"));
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let dm = buf.as_mut_ptr() as *mut DEVMODEW;
        DocumentPropertiesW(None, h, PCWSTR(name.as_ptr()), Some(dm), None, DM_OUT_BUFFER.0);
        let paper = paper_id.map_or_else(
            || match job.paper {
                "Letter" => DMPAPER_LETTER,
                "Legal" => DMPAPER_LEGAL,
                "A5" => DMPAPER_A5,
                "A3" => DMPAPER_A3,
                "A6" => DMPAPER_A6,
                _ => DMPAPER_A4,
            },
            u32::from,
        );
        (*dm).Anonymous1.Anonymous1.dmPaperSize = paper as i16;
        if let Some(media) = photo {
            (*dm).dmMediaType = media;
            (*dm).dmFields |= DM_MEDIATYPE;
        }
        (*dm).dmDuplex = if !job.sides { DMDUP_SIMPLEX } else if landscape { DMDUP_HORIZONTAL } else { DMDUP_VERTICAL };
        (*dm).dmFields |= DM_PAPERSIZE | DM_DUPLEX;
        if landscape {
            (*dm).Anonymous1.Anonymous1.dmOrientation = DMORIENT_LANDSCAPE as i16;
            (*dm).dmFields |= DM_ORIENTATION;
        }
        if !job.color {
            (*dm).dmColor = DMCOLOR_MONOCHROME;
            (*dm).dmFields |= DM_COLOR;
        }
        // normal keeps the driver's own setting
        if job.quality != 4 {
            (*dm).Anonymous1.Anonymous1.dmPrintQuality = (if job.quality < 4 { DMRES_DRAFT } else { DMRES_HIGH }) as i16;
            (*dm).dmFields |= DM_PRINTQUALITY;
        }
        // let the driver check the changes against what the printer can do
        DocumentPropertiesW(None, h, PCWSTR(name.as_ptr()), Some(dm), Some(dm), DM_IN_BUFFER.0 | DM_OUT_BUFFER.0);
        Ok(buf)
    })?
}

/// Draws the job's pages onto the printer with pdfium and GDI; returns the spooler job id.
/// `output` sends it to a file instead of the device (for printers like "Microsoft Print to PDF").
fn print_pdf(job: &Job, output: Option<&str>) -> Result<u32, String> {
    let bytes = std::fs::read(&job.file).map_err(|e| format!("{}: {e}", job.file))?;
    let _guard = PDFIUM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pdfium = pdfium()?;
    let doc = pdfium.load_pdf_from_byte_vec(bytes, None).map_err(|e| format!("{}: {e}", job.file))?;
    let total = doc.pages().len() as u32;
    let pages = parse_ranges(job.pages.as_deref().unwrap_or(""), total)?;
    let mut sheets: Vec<&[u32]> = pages.chunks(job.per_sheet as usize).collect();
    if job.reverse {
        sheets.reverse();
    }
    let copies = job.copies.max(1) as usize;
    let order: Vec<&[u32]> = if job.collate {
        (0..copies).flat_map(|_| sheets.iter().copied()).collect()
    } else {
        sheets.iter().flat_map(|s| std::iter::repeat_n(*s, copies)).collect()
    };

    // CUPS prints 2 and 6 per sheet sideways so pages use the full cell instead of half of it
    // (see `grid` and `sheet_png`); match it here, and fall back to the page's own shape otherwise.
    let landscape = match job.per_sheet {
        2 | 6 => true,
        1 => pages.first().and_then(|&n| doc.pages().get((n - 1) as PdfPageIndex).ok()).is_some_and(|p| p.is_landscape()),
        _ => false,
    };
    let dm = devmode(&job.printer, job, landscape)?;
    let name = wide(&job.printer);
    let hdc = unsafe { CreateDCW(windows::core::w!("WINSPOOL"), PCWSTR(name.as_ptr()), PCWSTR::null(), Some(dm.as_ptr() as *const DEVMODEW)) };
    if hdc.is_invalid() {
        return Err(format!("{}: cannot open the printer", job.printer));
    }
    let doc_name = wide(std::path::Path::new(&job.file).file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()).as_str());
    let output = output.map(wide);
    let info = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: PCWSTR(doc_name.as_ptr()),
        lpszOutput: output.as_ref().map_or(PCWSTR::null(), |o| PCWSTR(o.as_ptr())),
        ..Default::default()
    };
    let id = unsafe { StartDocW(hdc, &info) };
    let res = if id <= 0 {
        Err(format!("{}: the printer refused the job", job.printer))
    } else {
        remember(id as u32, &job.printer);
        // the spooler reuses ids: this job is not the cancelled one that had it before
        ENDED.lock().unwrap().retain(|(j, _)| *j != id as u32);
        let res = order.iter().try_for_each(|sheet| draw_sheet(hdc, &doc, sheet, job));
        unsafe {
            if res.is_ok() { EndDoc(hdc) } else { AbortDoc(hdc) };
        }
        res.map(|_| id as u32)
    };
    let _ = unsafe { DeleteDC(hdc) };
    res
}

/// Pixels in one band of a page: 64 MB of BGRA.
const BAND_PIXELS: Pixels = 16 << 20;

/// One sheet side: its pages in a grid, each drawn at the printer's own resolution and fitted to its cell.
fn draw_sheet(hdc: HDC, doc: &PdfDocument, sheet: &[u32], job: &Job) -> Result<(), String> {
    let cap = |i| unsafe { GetDeviceCaps(Some(hdc), i) };
    let (width, height) = (cap(HORZRES), cap(VERTRES));
    let (cols, rows) = grid(job.per_sheet);
    // the sheet itself is landscape for 2 and 6 per sheet (see print_pdf), so the grid transposes
    let (cols, rows) = if matches!(job.per_sheet, 2 | 6) { (rows, cols) } else { (cols, rows) };
    let (cols, rows) = (cols as i32, rows as i32);
    let (cell_w, cell_h) = (width / cols, height / rows);
    if unsafe { StartPage(hdc) } <= 0 {
        return Err("The printer stopped accepting pages".into());
    }
    for (k, &n) in sheet.iter().enumerate() {
        let err = |e: PdfiumError| format!("page {n}: {e}");
        let page = doc.pages().get((n - 1) as PdfPageIndex).map_err(err)?;
        let (pw, ph) = (page.width().value, page.height().value);
        let fit = (cell_w as f32 / pw.max(1.0)).min(cell_h as f32 / ph.max(1.0));
        let (tw, th) = ((pw * fit).round().max(1.0) as Pixels, (ph * fit).round().max(1.0) as Pixels);
        let (col, row) = (k as i32 % cols, k as i32 / cols);
        let (x, y) = (col * cell_w + (cell_w - tw) / 2, row * cell_h + (cell_h - th) / 2);
        // a whole page at 600 dpi or more would need hundreds of MB, so it goes down in bands
        let band = (BAND_PIXELS / tw).clamp(1, th);
        for top in (0..th).step_by(band as usize) {
            let rows = band.min(th - top);
            let mut bitmap = PdfBitmap::empty(tw, rows, PdfBitmapFormat::BGRA).map_err(err)?;
            let config = PdfRenderConfig::new()
                .set_fixed_size(tw, th)
                .set_origin(0, -top)
                .use_grayscale_rendering(!job.color)
                .render_form_data(true);
            page.render_into_bitmap_with_config(&mut bitmap, &config).map_err(err)?;
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: tw,
                    biHeight: -rows, // top-down rows, as pdfium writes them
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let pixels = bitmap.as_raw_bytes();
            unsafe { StretchDIBits(hdc, x, y + top, tw, rows, 0, 0, tw, rows, Some(pixels.as_ptr().cast()), &bmi, DIB_RGB_COLORS, SRCCOPY) };
        }
    }
    if unsafe { EndPage(hdc) } <= 0 {
        return Err("The printer stopped accepting pages".into());
    }
    Ok(())
}

/// Spooler status bits and the IPP printer-state-reasons they stand for.
const PROBLEMS: [(u32, &str); 8] = [
    (PRINTER_STATUS_PAUSED, "stopped"),
    (PRINTER_STATUS_PAPER_JAM, "media-jam"),
    (PRINTER_STATUS_PAPER_OUT, "media-empty"),
    (PRINTER_STATUS_OFFLINE, "offline"),
    (PRINTER_STATUS_NOT_AVAILABLE, "offline"),
    (PRINTER_STATUS_DOOR_OPEN, "door-open"),
    (PRINTER_STATUS_NO_TONER, "marker-supply-empty"),
    (PRINTER_STATUS_OUTPUT_BIN_FULL, "output-area-full"),
];

/// The printer's problems from the spooler, and its ink asked over IPP when it is on the network
/// (including IPP printers added via Windows' `WSD-...` port).
pub fn printer_state(queue: &str) -> PrinterState {
    let Some((_, port, _, status)) = installed().into_iter().find(|(name, ..)| name == queue) else {
        return PrinterState::default();
    };
    let mut state = ipp_url_for(queue, &port)
        .and_then(|url| ipp_attributes(&url, None, &STATE_ATTRIBUTES).ok())
        .map_or_else(PrinterState::default, |attrs| {
            let mut state = PrinterState::from(&attrs);
            state.ink_source = InkSource::Ipp;
            state
        });
    for (bit, problem) in PROBLEMS {
        if status & bit != 0 && !state.problems.iter().any(|p| p == problem) {
            state.problems.push(problem.into());
        }
    }
    // the driver knows what the printer takes
    let papers = driver_papers(queue, &port);
    state.papers = (!papers.is_empty()).then(|| PAPERS.into_iter().filter(|p| paper_id(&papers, p).is_some()).collect());
    state.photo = photo_media(queue, &port).is_some();
    state
}

/// An iPhone photo (HEIC, HEIF, AVIF) as a JPEG, decoded by Windows itself; None for other files.
pub fn photo_to_jpeg(file: &str) -> Option<Result<String, String>> {
    let ext = std::path::Path::new(file).extension()?.to_string_lossy().to_lowercase();
    if !matches!(ext.as_str(), "heic" | "heif" | "hif" | "avif") {
        return None;
    }
    Some(work_dir(file).and_then(|dir| {
        let out = dir.join("photo.jpg");
        if out.is_file() {
            return Ok(out.to_string_lossy().into_owned());
        }
        let path = std::path::absolute(file).map_err(|e| format!("{file}: {e}"))?;
        let decode = || -> windows::core::Result<(u32, u32, Vec<u8>)> {
            let stream = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?.OpenAsync(FileAccessMode::Read)?.join()?;
            let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
            let pixels = decoder
                .GetPixelDataTransformedAsync(
                    BitmapPixelFormat::Rgba8,
                    BitmapAlphaMode::Ignore,
                    &BitmapTransform::new()?,
                    ExifOrientationMode::RespectExifOrientation,
                    ColorManagementMode::ColorManageToSRgb,
                )?
                .join()?
                .DetachPixelData()?;
            Ok((decoder.OrientedPixelWidth()?, decoder.OrientedPixelHeight()?, pixels.to_vec()))
        };
        let (w, h, pixels) = decode().map_err(|_| {
            format!("{file}: Windows needs 'HEIF Image Extensions' and 'HEVC Video Extensions' from the Microsoft Store to open this photo")
        })?;
        let img = image::RgbaImage::from_raw(w, h, pixels).ok_or_else(|| format!("{file}: Windows returned a damaged image"))?;
        // whole or not at all: the preview and a print can be converting it together
        let mut data = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).to_rgb8().write_to(&mut data, ImageFormat::Jpeg).map_err(|e| format!("{}: {e}", out.display()))?;
        write_atomic(&out, data.get_ref())?;
        Ok(out.to_string_lossy().into_owned())
    }))
}

/// One page of a PDF as a PNG for the preview, drawn by pdfium.
pub fn render_page(pdf: &str, page: u32, png: &str) -> Result<(), String> {
    let bytes = std::fs::read(pdf).map_err(|e| format!("{pdf}: {e}"))?;
    let img = {
        let _guard = PDFIUM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = pdfium()?.load_pdf_from_byte_vec(bytes, None).map_err(|e| format!("{pdf}: {e}"))?;
        let err = |e: PdfiumError| format!("page {page}: {e}");
        // the bitmap borrows the page, so it has to outlive it
        let pdf_page = doc.pages().get((page - 1) as PdfPageIndex).map_err(err)?;
        let bitmap = pdf_page.render_with_config(&PdfRenderConfig::new().set_target_width(1000).render_form_data(true)).map_err(err)?;
        image::RgbaImage::from_raw(bitmap.width() as u32, bitmap.height() as u32, bitmap.as_rgba_bytes()).ok_or("pdfium: bad bitmap")?
    };
    save_png(&DynamicImage::ImageRgba8(img), png)
}

/// Prints a job, returns "request id is <id> (<printer>)" like `lp` does.
pub fn submit(job: &Job) -> Result<String, String> {
    let id = print_pdf(job, None)?;
    JOBS.lock().unwrap().push(id.to_string());
    Ok(format!("request id is {id} ({})", job.printer))
}

/// True while the job is still in the printer's queue.
pub fn job_active(id: &str) -> bool {
    let Some((id, printer)) = printer_of(id) else { return false };
    with_printer(&printer, |h| {
        let mut needed = 0;
        // with no buffer the call fails either way, but it reports a size only for a job that exists
        let _ = unsafe { GetJobW(h, id, 1, None, &mut needed) };
        needed > 0
    })
    .unwrap_or(false)
}

/// A job's state as IPP numbers it (5 printing, 7 cancelled, 8 error, 9 done) and pages printed so far.
pub fn job_progress(id: &str) -> (i32, u32) {
    let Some((id, printer)) = printer_of(id) else { return (9, 0) };
    let gone = || ENDED.lock().unwrap().iter().find(|(j, _)| *j == id).map_or(9, |(_, s)| *s);
    with_printer(&printer, |h| {
        let (buf, _) = enum_buffer(|b, need, _| unsafe { GetJobW(h, id, 1, b, need).as_bool() });
        if buf.is_empty() {
            return (gone(), 0);
        }
        let j = unsafe { &*(buf.as_ptr() as *const JOB_INFO_1W) };
        let state = if j.Status & (JOB_STATUS_DELETING | JOB_STATUS_DELETED) != 0 {
            7
        } else if j.Status & JOB_STATUS_ERROR != 0 {
            8
        } else if j.Status & (JOB_STATUS_PRINTED | JOB_STATUS_COMPLETE) != 0 {
            9
        } else {
            5
        };
        if state == 7 || state == 8 {
            ended(id, state);
        }
        (state, j.PagesPrinted)
    })
    .unwrap_or_else(|_| (gone(), 0))
}

/// Unfinished jobs on all printers as (job id, "file  (owner, printer, pages)") for the queue popup.
pub fn queue() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (printer, ..) in installed() {
        let _ = with_printer(&printer, |h| {
            let (buf, n) = enum_buffer(|b, need, count| unsafe { EnumJobsW(h, 0, 999, 1, b, need, count).is_ok() });
            let jobs = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const JOB_INFO_1W, n) };
            for j in jobs {
                remember(j.JobId, &printer);
                let pages = if j.TotalPages > 0 { format!(", {} pages", j.TotalPages) } else { String::new() };
                out.push((j.JobId.to_string(), format!("{}  ({}, {printer}{pages})", text(j.pDocument), text(j.pUserName))));
            }
        });
    }
    out
}

pub fn cancel_job(id: &str) -> Result<(), String> {
    let (id, printer) = printer_of(id).ok_or(format!("Unknown job {id}"))?;
    let ok = with_printer(&printer, |h| unsafe { SetJobW(h, id, 0, None, JOB_CONTROL_DELETE) }.as_bool())?;
    if !ok {
        return Err(format!("Could not cancel job {id}"));
    }
    ended(id, 7);
    Ok(())
}

/// IPP printers announced on the network (mDNS `_ipp._tcp`) that are not installed yet,
/// as (name, IPP uri) for Add-Printer.
pub fn discover() -> Vec<(String, String)> {
    let Ok(mdns) = mdns_sd::ServiceDaemon::new() else { return Vec::new() };
    let Ok(events) = mdns.browse("_ipp._tcp.local.") else { return Vec::new() };
    let known = printer_hosts();
    let mut found = Vec::new();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while let Ok(event) = events.recv_deadline(end) {
        let mdns_sd::ServiceEvent::ServiceResolved(s) = event else { continue };
        let Some(ip) = s.get_addresses_v4().into_iter().next() else { continue };
        if known.contains(&ip.to_string()) {
            continue;
        }
        let path = s.get_property_val_str("rp").unwrap_or("ipp/print");
        let model = s.get_property_val_str("ty").map(str::to_string);
        let name = model.unwrap_or_else(|| s.fullname.split("._ipp").next().unwrap_or(&s.fullname).to_string());
        found.push((name, format!("ipp://{ip}:{}/{path}", s.get_port())));
    }
    let _ = mdns.shutdown();
    found.sort();
    found.dedup();
    found
}

/// Adds an IPP printer with Windows' own IPP driver; Windows asks for administrator rights.
pub fn add_printer(name: &str, uri: &str) -> Result<(), String> {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let add = format!("Add-Printer -Name {} -IppURL {}", quote(name), quote(uri));
    let elevate = format!(
        "$p = Start-Process powershell -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',{}; exit $p.ExitCode",
        quote(&add)
    );
    run("powershell", &["-NoProfile", "-Command", &elevate])?;
    if printers().iter().any(|p| p == name) { Ok(()) } else { Err(format!("Windows did not add {name}")) }
}

/// The Windows file dialog.
pub fn pick_files() -> Vec<String> {
    rfd::FileDialog::new()
        .set_title("Files to print")
        .pick_files()
        .unwrap_or_default()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// Scanners Windows knows (USB, and network scanners it added itself) as ("wia:<id>", name).
pub fn local_scanners() -> Vec<(String, String)> {
    let find = || -> windows::core::Result<Vec<(String, String)>> {
        let all = DeviceInformation::FindAllAsyncAqsFilter(&ImageScanner::GetDeviceSelector()?)?.join()?;
        Ok(all.into_iter().filter_map(|d| Some((format!("wia:{}", d.Id().ok()?), d.Name().ok()?.to_string()))).collect())
    };
    find().unwrap_or_default()
}

/// What a scanner can do, from Windows' scanner API: its glass's resolutions and whether it
/// has a feeder.
pub fn local_scanner_caps(device: &str) -> Option<ScannerCaps> {
    let id = device.strip_prefix("wia:")?;
    let caps = || -> windows::core::Result<ScannerCaps> {
        let scanner = ImageScanner::FromIdAsync(&HSTRING::from(id))?.join()?;
        let feeder = scanner.IsScanSourceSupported(ImageScannerScanSource::Feeder)?;
        let glass = scanner.FlatbedConfiguration()?;
        let (min, max) = (glass.MinResolution()?.DpiX, glass.MaxResolution()?.DpiX);
        Ok(ScannerCaps { dpi: dpi_between(min as u32, max as u32), feeder, duplex: false })
    };
    caps().ok()
}

/// Scans one page from the glass or the document feeder with Windows' scanner API into `out`.
pub fn scan_local(device: &str, mode: &str, dpi: u32, out: &str, source: &str) -> Result<(), String> {
    let id = device.strip_prefix("wia:").ok_or(format!("Unknown scanner {device}"))?;
    let dir = std::env::temp_dir().join(format!("printertui-wia-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let scan = || -> windows::core::Result<String> {
        let scanner = ImageScanner::FromIdAsync(&HSTRING::from(id))?.join()?;
        let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(dir.as_os_str()))?.join()?;
        // the glass and the feeder are configured apart (and typed apart in Rust)
        // ponytail: both sides through Windows' scanner API is not offered (see local_scanner_caps)
        let result = if source != "Flatbed" {
            let feeder = scanner.FeederConfiguration()?;
            feeder.SetColorMode(if mode == "Gray" { ImageScannerColorMode::Grayscale } else { ImageScannerColorMode::Color })?;
            feeder.SetDesiredResolution(ImageScannerResolution { DpiX: dpi as f32, DpiY: dpi as f32 })?;
            feeder.SetMaxNumberOfPages(1)?;
            let format = if feeder.IsFormatSupported(ImageScannerFormat::Png)? { ImageScannerFormat::Png } else { ImageScannerFormat::Jpeg };
            feeder.SetFormat(format)?;
            scanner.ScanFilesToFolderAsync(ImageScannerScanSource::Feeder, &folder)?.join()?
        } else {
            let flatbed = scanner.FlatbedConfiguration()?;
            flatbed.SetColorMode(if mode == "Gray" { ImageScannerColorMode::Grayscale } else { ImageScannerColorMode::Color })?;
            flatbed.SetDesiredResolution(ImageScannerResolution { DpiX: dpi as f32, DpiY: dpi as f32 })?;
            let format = if flatbed.IsFormatSupported(ImageScannerFormat::Png)? { ImageScannerFormat::Png } else { ImageScannerFormat::Jpeg };
            flatbed.SetFormat(format)?;
            scanner.ScanFilesToFolderAsync(ImageScannerScanSource::Flatbed, &folder)?.join()?
        };
        Ok(result.ScannedFiles()?.GetAt(0)?.Path()?.to_string())
    };
    // Windows picks the file name; move the page where the caller wants it
    let res = scan().map_err(|e| format!("Scan failed: {}", e.message())).and_then(|f| std::fs::rename(&f, out).map_err(|e| e.to_string()));
    let _ = std::fs::remove_dir_all(&dir);
    res
}

/// Stops running tools and their children.
pub fn kill_tree(pids: &[u32]) {
    for pid in pids {
        let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
    }
}

/// LibreOffice's soffice.exe in Program Files, else whatever is on the PATH.
pub fn soffice() -> String {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|d| std::path::Path::new(&d).join(r"LibreOffice\program\soffice.exe"))
        .find(|p| p.is_file())
        .map_or("soffice".into(), |p| p.to_string_lossy().into_owned())
}

/// Local time for file names: 2026-09-26_154200.
pub fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{}-{:02}-{:02}_{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Searchable PDF with Windows' built-in OCR in the user's profile languages, laid invisibly
/// over the pages (the app's language does not pick the engine: Windows has no per-language one).
pub fn ocr_pdf(pages: &[String], out: &str, dpi: &[u32], _lang: &str) -> Result<Vec<String>, String> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| {
        "Searchable PDF needs a Windows OCR language: Settings > Time & language > Language, add your language with 'Optical character recognition'".to_string()
    })?;
    let words = pages.iter().map(|p| ocr_page(&engine, p)).collect::<Result<Vec<_>, _>>()?;
    let path = format!("{out}.pdf");
    std::fs::write(&path, images_to_pdf(pages, dpi, &words)?).map_err(|e| format!("{path}: {e}"))?;
    Ok(vec![path])
}

fn ocr_page(engine: &OcrEngine, page: &str) -> Result<Vec<Word>, String> {
    let img = open(page)?.to_luma8();
    // the engine has a size limit; shrink big scans and scale the boxes back
    let max = OcrEngine::MaxImageDimension().unwrap_or(10000).max(1);
    let scale = (max as f32 / img.width().max(img.height()) as f32).min(1.0);
    let img = if scale < 1.0 {
        image::imageops::resize(&img, (img.width() as f32 * scale) as u32, (img.height() as f32 * scale) as u32, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let recognise = || -> windows::core::Result<Vec<Word>> {
        let buffer = CryptographicBuffer::CreateFromByteArray(img.as_raw())?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Gray8, img.width() as i32, img.height() as i32)?;
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        let mut words = Vec::new();
        for line in result.Lines()? {
            for word in line.Words()? {
                let r = word.BoundingRect()?;
                words.push(Word { text: word.Text()?.to_string(), x: r.X / scale, y: r.Y / scale, w: r.Width / scale, h: r.Height / scale });
            }
        }
        Ok(words)
    };
    recognise().map_err(|e| format!("OCR failed: {}", e.message()))
}

#[test]
fn prints_to_microsoft_print_to_pdf() {
    // Windows ships this printer; it writes the printed pages to a PDF file
    const PRINTER: &str = "Microsoft Print to PDF";
    if !printers().iter().any(|p| p == PRINTER) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("printertui-print-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (img, src, out) = (dir.join("page"), dir.join("in.pdf"), dir.join("out.pdf"));
    image::GrayImage::from_pixel(600, 800, image::Luma([80])).save_with_format(&img, image::ImageFormat::Png).unwrap();
    let img = img.to_string_lossy().into_owned();
    std::fs::write(&src, images_to_pdf(&[img.clone(), img.clone(), img.clone(), img], &[100], &[]).unwrap()).unwrap();
    let job = Job {
        printer: PRINTER.into(), file: src.to_string_lossy().into_owned(), color: false, sides: false, paper: "A4",
        pages: Some("1-4".into()), reverse: true, copies: 1, collate: true, per_sheet: 2, quality: 4,
    };
    print_pdf(&job, Some(&out.to_string_lossy())).unwrap();
    // the spooler writes the file after EndDoc returns
    let out = out.to_string_lossy().into_owned();
    for _ in 0..50 {
        if page_count(&out).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // 4 pages, 2 per sheet side
    assert_eq!(page_count(&out), Some(2));
    // 2 per sheet prints the sheet sideways, like CUPS, so pages use the full cell
    let doc = lopdf::Document::load(&out).unwrap();
    let pages = doc.get_pages();
    let (&_first_num, &page_id) = pages.iter().next().unwrap();
    let [x0, y0, x1, y1] = crate::page_box(&doc, page_id).unwrap();
    assert!(x1 - x0 > y1 - y0, "expected a landscape sheet for 2-up, got {}x{}", x1 - x0, y1 - y0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn system_bits() {
    let t = timestamp();
    assert_eq!(t.len(), 17, "{t}");
    assert!(config_path().unwrap().ends_with(r"printertui\config"));
    let _ = queue();
    let _ = local_scanners();
}

#[test]
fn renders_a_preview_page() {
    let dir = std::env::temp_dir().join(format!("printertui-render-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    image::RgbImage::from_pixel(200, 100, image::Rgb([0, 0, 0])).save(p("black.png")).unwrap();
    std::fs::write(p("in.pdf"), images_to_pdf(&[p("black.png")], &[100], &[]).unwrap()).unwrap();
    // scaled to half: the page stays white at the corner and black in the middle
    render_page(&scale_pdf(&p("in.pdf"), 50).unwrap(), 1, &p("page.png")).unwrap();
    let img = image::open(p("page.png")).unwrap().to_luma8();
    assert_eq!(img.width(), 1000);
    assert!(img.get_pixel(2, 2)[0] > 200 && img.get_pixel(500, img.height() / 2)[0] < 50);
    std::fs::remove_dir_all(&dir).unwrap();
}
