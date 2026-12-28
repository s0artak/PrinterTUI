//! Printing, scanning and scan editing. What differs per system (CUPS/SANE, or the Windows
//! print spooler and scanner API) lives in `unix` and `win`, with the same functions.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ColorType, DynamicImage, GrayImage, ImageFormat, Luma};
use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, TextRenderingMode, UnicodeCmap};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub type Thumb = (usize, usize, Vec<u8>);
pub type DoctorScan = (Option<&'static str>, Vec<String>, Vec<(String, String)>, Vec<String>);

/// Running child pids, and CUPS job ids / eSCL job urls this process started; `stop_all` ends them.
static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static JOBS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// One document conversion at a time: LibreOffice locks its profile, so runs in parallel can fail.
static CONVERT: Mutex<()> = Mutex::new(());
/// Serializes PDF preparation so concurrent preview and print threads never race on work_dir outputs.
static PREPARE: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Paper sizes, as CUPS names them; the printer's own list hides the ones it does not take.
pub const PAPERS: [&str; 8] = ["A4", "Letter", "Legal", "A5", "A3", "A6", "4x6", "5x7"];
/// Pages per sheet side (`number-up`).
pub const PER_SHEET: [u32; 6] = [1, 2, 4, 6, 9, 16];
/// Content size in percent of the page, see `scale_pdf`.
pub const SCALES: [u32; 9] = [25, 50, 75, 90, 100, 110, 125, 150, 200];
/// Print quality; IPP's `print-quality` is 3 + the index (3 draft, 4 normal, 5 high).
/// Photo (6 in a Job) is high quality on glossy photo paper, for printers that take it.
pub const QUALITIES: [&str; 4] = ["draft", "normal", "high", "photo"];
/// `Job::quality` for photo paper.
pub const PHOTO: u32 = 6;
/// Hit & Run: how long the stack has to be flipped before the back side prints by itself.
pub const HIT_AND_RUN_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Waits until a job is out of the printer: true when it printed, false when it was cancelled.
pub fn wait_for_job(id: &str) -> bool {
    loop {
        match job_progress(id).0 {
            9 => return true,
            s if s >= 7 => return false,
            _ => std::thread::sleep(std::time::Duration::from_secs(1)),
        }
    }
}

/// Text as a PowerShell string. PowerShell ends one at a typographic quote too, and names come from the network.
#[cfg(any(windows, test))]
fn ps_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted + "'"
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let ctype = std::env::var_os("LC_ALL").or_else(|| std::env::var_os("LC_CTYPE")).or_else(|| std::env::var_os("LANG"));
    let mut command = Command::new(cmd);
    command.args(args).env_remove("LC_ALL").env("LC_MESSAGES", "C").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(ct) = ctype {
        command.env("LC_CTYPE", ct);
    }
    let child = command.spawn().map_err(|e| format!("{cmd}: {e}"))?;
    let pid = child.id();
    CHILDREN.lock().unwrap().push(pid);
    let out = child.wait_with_output();
    CHILDREN.lock().unwrap().retain(|&p| p != pid);
    let out = out.map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { err })
    }
}

/// Page count of a PDF, None for anything that is not one. Remembered for each version of the file,
/// since reading a long PDF takes a while and the preview asks often.
pub fn page_count(file: &str) -> Option<u32> {
    type Key = (String, u64, Option<std::time::SystemTime>);
    static COUNTS: Mutex<Option<std::collections::HashMap<Key, u32>>> = Mutex::new(None);
    let meta = std::fs::metadata(file).ok()?;
    let key = (file.to_string(), meta.len(), meta.modified().ok());
    if let Some(n) = COUNTS.lock().unwrap().as_ref().and_then(|c| c.get(&key)) {
        return Some(*n);
    }
    let n = lopdf::Document::load(file).ok()?.get_pages().len() as u32;
    // what is not a PDF yet (still being written) is read again next time
    if n > 0 {
        COUNTS.lock().unwrap().get_or_insert_default().insert(key, n);
    }
    (n > 0).then_some(n)
}

/// PrinterTUI's temp folder. On Linux it is in the user's cache (~/.cache/printertui, private),
/// since /tmp is shared with other users; on Windows and macOS the temp folder is per-user already.
pub fn temp_base() -> std::path::PathBuf {
    static BASE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let cache = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
            if let Some(dir) = cache.or_else(|| Some(std::env::home_dir()?.join(".cache"))).map(|c| c.join("printertui"))
                && std::fs::create_dir_all(&dir).is_ok()
                && std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).is_ok()
            {
                return dir;
            }
        }
        std::env::temp_dir().join("printertui")
    })
    .clone()
}

/// A temp folder of its own for each version of a source file, so same-named files never overwrite
/// each other and a file replaced by another (even an older one) is never served from the cache.
pub fn work_dir(file: &str) -> Result<std::path::PathBuf, String> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    file.hash(&mut h);
    if let Ok(meta) = std::fs::metadata(file) {
        (meta.len(), meta.modified().ok()).hash(&mut h);
    }
    let dir = temp_base().join(format!("{:016x}", Hasher::finish(&h)));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// True when `out` was written after `src` last changed, so it can be reused.
pub fn fresh(src: &str, out: &std::path::Path) -> bool {
    let modified = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified());
    matches!((modified(src.as_ref()), modified(out)), (Ok(s), Ok(o)) if o >= s)
}

/// A unique temporary sibling path for atomic writes across concurrent threads.
pub fn unique_tmp(out: &std::path::Path, ext: &str) -> std::path::PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    out.with_extension(format!("{}.{}.{ext}", std::process::id(), seq))
}

/// Writes aside and renames, so a print reading the previous version never sees half a file.
fn write_atomic(out: &std::path::Path, data: &[u8]) -> Result<(), String> {
    let tmp = unique_tmp(out, "tmp");
    std::fs::write(&tmp, data).map_err(|e| format!("{}: {e}", out.display()))?;
    if std::fs::rename(&tmp, out).is_ok() {
        return Ok(());
    }
    // On Windows a concurrent reader can momentarily block replacing an existing file.
    let res = std::fs::write(out, data).map_err(|e| format!("{}: {e}", out.display()));
    let _ = std::fs::remove_file(&tmp);
    res
}

/// Paper size in inches, portrait (width, height).
pub fn paper_inches(paper: &str) -> (f32, f32) {
    match paper {
        "Letter" => (8.5, 11.0),
        "Legal" => (8.5, 14.0),
        "A5" => (5.83, 8.27),
        "A3" => (11.69, 16.54),
        "A6" => (4.13, 5.83),
        "4x6" => (4.0, 6.0),
        "5x7" => (5.0, 7.0),
        _ => (8.27, 11.69),
    }
}

/// The start of a paper's IPP (PWG 5101.1) name, as printers list it in media-supported.
fn paper_pwg(paper: &str) -> &'static str {
    match paper {
        "Letter" => "na_letter_",
        "Legal" => "na_legal_",
        "A5" => "iso_a5_",
        "A3" => "iso_a3_",
        "A6" => "iso_a6_",
        "4x6" => "na_index-4x6_",
        "5x7" => "na_5x7_",
        _ => "iso_a4_",
    }
}

/// The next (or previous) of `n` choices from `cur` that is `ok`; `cur` when none is.
pub fn step_to(cur: usize, n: usize, fwd: bool, ok: impl Fn(usize) -> bool) -> usize {
    (1..=n).map(|k| if fwd { (cur + k) % n } else { (cur + n - k) % n }).find(|&i| ok(i)).unwrap_or(cur)
}

/// Converts a document, text or image to PDF with LibreOffice, returns the PDF path.
/// The PDF is reused while it is newer than the file, so the preview does not convert it again.
pub fn to_pdf(file: &str) -> Result<String, String> {
    let dir = work_dir(file)?;
    let stem = std::path::Path::new(file).file_stem().ok_or("Bad file name")?;
    // appended, not with_extension: "Report v1.2.docx" becomes "Report v1.2.pdf"
    let mut pdf_name = stem.to_os_string();
    pdf_name.push(".pdf");
    let pdf_path = dir.join(&pdf_name);
    let pdf = pdf_path.to_string_lossy().into_owned();
    let _one = CONVERT.lock().unwrap_or_else(|e| e.into_inner());
    if fresh(file, &pdf_path) && page_count(&pdf).is_some() {
        return Ok(pdf);
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = dir.join(format!("conv-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let d = stage.to_str().ok_or("Bad temp dir")?;
    // own profile, so a running LibreOffice window does not swallow the conversion
    // (a file URL: file:///tmp/... or file:///C:/Users/...)
    let base = temp_base();
    let profile_path = base.to_string_lossy().replace('\\', "/").replace('%', "%25").replace(' ', "%20").replace('#', "%23");
    let profile = format!("-env:UserInstallation=file:///{}/profile", profile_path.trim_start_matches('/'));
    let res = run(&soffice(), &[&profile, "--headless", "--convert-to", "pdf", "--outdir", d, file])
        .map_err(|e| format!("Could not convert {file} to PDF (is libreoffice installed?): {e}"))
        .and_then(|_| {
            let staged_pdf = stage.join(&pdf_name);
            let staged_str = staged_pdf.to_string_lossy();
            if page_count(&staged_str).is_none() {
                return Err(format!("LibreOffice could not convert {file} to PDF"));
            }
            let bytes = std::fs::read(&staged_pdf).map_err(|e| format!("{}: {e}", staged_pdf.display()))?;
            write_atomic(&pdf_path, &bytes)
        });
    let _ = std::fs::remove_dir_all(&stage);
    res?;
    page_count(&pdf).map(|_| pdf).ok_or(format!("LibreOffice could not convert {file} to PDF"))
}

/// A copy of the PDF with each page's content scaled by `percent` around the page centre; the
/// paper size stays, so above 100 the edges are cut off. Returns the copy's path.
// ponytail: links and form fields (annotations) keep their size and place; scale them too if a form ever prints wrong
pub fn scale_pdf(file: &str, percent: u32) -> Result<String, String> {
    use lopdf::{Dictionary, Object, Stream};
    let _guard = PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    let out = work_dir(file)?.join(format!("scaled-{percent}.pdf"));
    let out_str = out.to_string_lossy().into_owned();
    if fresh(file, &out) && page_count(&out_str).is_some() {
        return Ok(out_str);
    }
    let err = |e: lopdf::Error| format!("{file}: {e}");
    let mut doc = lopdf::Document::load(file).map_err(err)?;
    let s = percent as f64 / 100.0;
    let pages: Vec<_> = doc.page_iter().collect();
    for id in pages {
        let [x0, y0, x1, y1] = page_box(&doc, id).unwrap_or([0.0, 0.0, 612.0, 792.0]);
        let (dx, dy) = ((x0 + x1) / 2.0 * (1.0 - s), (y0 + y1) / 2.0 * (1.0 - s));
        let mut contents: Vec<Object> = doc.get_page_contents(id).into_iter().map(Object::Reference).collect();
        let pre = doc.add_object(Stream::new(Dictionary::new(), format!("q {s:.4} 0 0 {s:.4} {dx:.4} {dy:.4} cm\n").into_bytes()));
        let post = doc.add_object(Stream::new(Dictionary::new(), b"\nQ\n".to_vec()));
        contents.insert(0, pre.into());
        contents.push(post.into());
        doc.get_dictionary_mut(id).map_err(err)?.set("Contents", contents);
    }
    let mut data = Vec::new();
    doc.save_to(&mut data).map_err(|e| format!("{file}: {e}"))?;
    write_atomic(&out, &data)?;
    Ok(out_str)
}

/// Appends a blank page at the end of a PDF (with the same dimensions as the last page),
/// saving it to a temporary file in `work_dir`. Returns the path to the padded PDF.
pub fn append_blank_page(file: &str) -> Result<String, String> {
    use lopdf::{Dictionary, Object, Stream};
    let _guard = PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    let err = |e: lopdf::Error| format!("{file}: {e}");
    let mut doc = lopdf::Document::load(file).map_err(err)?;
    let pages = doc.get_pages();
    let (&_last_num, &last_page_id) = pages.iter().last().ok_or_else(|| format!("{file}: no pages found"))?;

    // straight under the root of the page tree, so it is the last page however the tree is nested
    let count = pages.len() as i64 + 1;
    let root = doc.catalog().and_then(|c| c.get(b"Pages")).and_then(Object::as_reference).map_err(err)?;
    let mut kids = doc.get_dictionary(root).and_then(|d| d.get_deref(b"Kids", &doc)).and_then(Object::as_array).map_err(err)?.clone();

    let media_box = page_box(&doc, last_page_id).unwrap_or([0.0, 0.0, 595.0, 842.0]);
    let media_box_obj = Object::Array(vec![
        Object::Real(media_box[0] as f32),
        Object::Real(media_box[1] as f32),
        Object::Real(media_box[2] as f32),
        Object::Real(media_box[3] as f32),
    ]);

    let contents_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
    let mut page_dict = Dictionary::new();
    page_dict.set("Type", "Page");
    page_dict.set("Parent", root);
    page_dict.set("MediaBox", media_box_obj);
    page_dict.set("Contents", contents_id);
    page_dict.set("Resources", Dictionary::new());
    kids.push(doc.add_object(page_dict).into());
    let tree = doc.get_dictionary_mut(root).map_err(err)?;
    tree.set("Kids", kids);
    tree.set("Count", count);

    let out = work_dir(file)?.join("padded-duplex.pdf");
    let mut data = Vec::new();
    doc.save_to(&mut data).map_err(|e| format!("{file}: {e}"))?;
    write_atomic(&out, &data)?;
    Ok(out.to_string_lossy().into_owned())
}

/// Prepares sides for manual duplex: detects the total sides, and if odd (> 1),
/// appends a blank page to the PDF so that all sheets of the first run can be
/// reinserted together into the tray without leaving an odd pending page hanging.
/// Returns `(pdf_path, front_pages, back_pages)`.
pub fn prepare_duplex(pdf: &str, total: u32, pages: &[u32], per_sheet: usize) -> Result<(String, Vec<u32>, Vec<u32>), String> {
    let per_sheet = per_sheet.max(1);
    let mut sides: Vec<Vec<u32>> = pages.chunks(per_sheet).map(|c| c.to_vec()).collect();
    let mut out_pdf = pdf.to_string();
    if sides.len() > 1 && !sides.len().is_multiple_of(2) {
        out_pdf = append_blank_page(pdf)?;
        let blank_page = total + 1;
        sides.push(vec![blank_page]);
    }
    let (front, back) = split_duplex(&sides);
    Ok((out_pdf, front.concat(), back.concat()))
}

/// The visible area of a page (CropBox, else MediaBox), which pages may inherit from their parents.
fn page_box(doc: &lopdf::Document, page: lopdf::ObjectId) -> Option<[f64; 4]> {
    for key in [&b"CropBox"[..], b"MediaBox"] {
        let mut dict = doc.get_dictionary(page).ok()?;
        loop {
            if let Ok(arr) = dict.get_deref(key, doc).and_then(lopdf::Object::as_array) {
                let v: Vec<f64> = arr.iter().filter_map(|o| o.as_float().ok()).map(f64::from).collect();
                if let [a, b, c, d] = v[..] {
                    return Some([a.min(c), b.min(d), a.max(c), b.max(d)]);
                }
            }
            match dict.get(b"Parent").and_then(lopdf::Object::as_reference).and_then(|p| doc.get_dictionary(p)) {
                Ok(parent) => dict = parent,
                Err(_) => break,
            }
        }
    }
    None
}

/// A photo (PNG or JPEG) as a one-page PDF that fills the paper, turned whichever way it prints
/// larger: the print system shrinks big pages to the paper, but prints small ones as they are.
// ponytail: only CUPS turns a sideways photo to fit; on Windows it prints upright and smaller
fn photo_pdf(file: &str, paper: &str) -> Result<String, String> {
    let _guard = PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    let out = work_dir(file)?.join(format!("photo-{paper}.pdf"));
    let out_str = out.to_string_lossy().into_owned();
    if !fresh(file, &out) || page_count(&out_str).is_none() {
        let (w, h) = { let img = open(file)?; (img.width() as f32, img.height() as f32) };
        let (pw, ph) = paper_inches(paper);
        let dpi = (w / pw).max(h / ph).min((w / ph).max(h / pw)).ceil().max(1.0);
        write_atomic(&out, &images_to_pdf(&[file.to_string()], &[dpi as u32], &[])?)?;
    }
    Ok(out_str)
}

/// The PDF that gets printed for a file: a photo, a text file or a document converted if it is
/// not one (only documents need LibreOffice), then scaled.
pub fn printable(file: &str, percent: u32, paper: &str) -> Result<String, String> {
    let mut head = [0; 5];
    let pdf = if page_count(file).is_some() {
        file.to_string()
    } else if lopdf::Document::load(file).is_ok_and(|d| d.is_encrypted()) {
        return Err(format!("{file}: the PDF needs a password to open. Save a copy without the password and print that."));
    } else if std::fs::File::open(file).is_ok_and(|mut f| std::io::Read::read_exact(&mut f, &mut head).is_ok()) && head == *b"%PDF-" {
        // LibreOffice would not read it either, and one that is all text would print as its source
        return Err(format!("{file}: the PDF is damaged. Open it in a PDF viewer, save a copy and print that."));
    } else if image::ImageReader::open(file).and_then(|r| r.with_guessed_format()).is_ok_and(|r| r.format().is_some_and(|f| f.reading_enabled())) {
        photo_pdf(file, paper)?
    } else if let Some(jpeg) = photo_to_jpeg(file) {
        // iPhone photos (HEIC) and other image formats the system can read
        photo_pdf(&jpeg?, paper)?
    } else if let Some(text) = plain_text(file) {
        // letters the built-in font has not got print through LibreOffice when it is there
        if text.chars().all(|c| win_ansi_byte(c).is_some() || matches!(c, '\n' | '\r' | '\t')) {
            text_pdf(file, &text, paper)?
        } else {
            to_pdf(file).or_else(|_| text_pdf(file, &text, paper))?
        }
    } else {
        to_pdf(file)?
    };
    if percent == 100 { Ok(pdf) } else { scale_pdf(&pdf, percent) }
}

/// The file's text if it is plain text (not markup, which LibreOffice lays out better).
fn plain_text(file: &str) -> Option<String> {
    let ext = std::path::Path::new(file).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "html" | "htm" | "xhtml" | "rtf" | "svg" | "xml") || std::fs::metadata(file).ok()?.len() > 20 << 20 {
        return None;
    }
    let text = String::from_utf8(std::fs::read(file).ok()?).ok().filter(|t| !t.contains('\0'))?;
    // Notepad's byte order mark is not a letter
    Some(text.trim_start_matches('\u{feff}').to_string())
}

/// Plain text on pages of the paper in Courier 10 pt, long lines wrapped.
fn text_pdf(file: &str, text: &str, paper: &str) -> Result<String, String> {
    let _guard = PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    let out = work_dir(file)?.join(format!("text-{paper}.pdf"));
    let out_str = out.to_string_lossy().into_owned();
    if fresh(file, &out) && page_count(&out_str).is_some() {
        return Ok(out_str);
    }
    const MARGIN: f32 = 56.0;
    const SIZE: f32 = 10.0;
    const LEADING: f32 = 12.0;
    let (pw, ph) = paper_inches(paper);
    let (pw, ph) = (pw * 72.0, ph * 72.0);
    // Courier is monospaced: every letter is 0.6 of the font size wide
    let cols = ((pw - 2.0 * MARGIN) / (0.6 * SIZE)) as usize;
    let rows = ((ph - 2.0 * MARGIN) / LEADING) as usize;
    let mut lines = Vec::new();
    for line in text.replace('\t', "    ").replace('\r', "").lines() {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            lines.push(String::new());
        }
        lines.extend(chars.chunks(cols.max(1)).map(|c| c.iter().collect::<String>()));
    }
    let pages: Vec<&[String]> = if lines.is_empty() { vec![&[][..]] } else { lines.chunks(rows.max(1)).collect() };
    let mut pdf = Pdf::new();
    let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
    let mut kids = Vec::new();
    for (i, page_lines) in pages.iter().enumerate() {
        let (page_id, content_id) = (Ref::new(2 * i as i32 + 4), Ref::new(2 * i as i32 + 5));
        let mut page = pdf.page(page_id);
        page.media_box(Rect::new(0.0, 0.0, pw, ph)).parent(tree).contents(content_id);
        page.resources().fonts().pair(Name(b"F0"), font);
        page.finish();
        let mut content = Content::new();
        content.begin_text().set_font(Name(b"F0"), SIZE).set_leading(LEADING).next_line(MARGIN, ph - MARGIN - SIZE);
        for line in page_lines.iter() {
            content.show(Str(&win_ansi(line))).next_line_using_leading();
        }
        content.end_text();
        pdf.stream(content_id, &content.finish());
        kids.push(page_id);
    }
    pdf.type1_font(font).base_font(Name(b"Courier")).encoding_predefined(Name(b"WinAnsiEncoding"));
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).count(kids.len() as i32).kids(kids);
    write_atomic(&out, &pdf.finish())?;
    Ok(out_str)
}

/// Width and height of an image, whatever its file name.
pub fn image_size(path: &str) -> Result<(u32, u32), String> {
    image::ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| format!("{path}: {e}"))?.into_dimensions().map_err(|e| format!("{path}: {e}"))
}

/// Pages per sheet side as (columns, rows) on upright paper.
pub fn grid(per_sheet: u32) -> (u32, u32) {
    match per_sheet {
        2 => (1, 2),
        4 => (2, 2),
        6 => (2, 3),
        9 => (3, 3),
        16 => (4, 4),
        _ => (1, 1),
    }
}

/// One sheet side for the preview: the page images in their grid, left to right and top to
/// bottom. The sheet prints sideways for 2 and 6 per sheet, on every platform, so pages use
/// the full cell instead of half of it.
pub fn sheet_png(pages: &[String], paper: &str, per_sheet: u32, out: &str) -> Result<(), String> {
    let (mut cols, mut rows) = grid(per_sheet);
    let (mut pw, mut ph) = paper_inches(paper);
    if matches!(per_sheet, 2 | 6) {
        (cols, rows, pw, ph) = (rows, cols, ph, pw);
    }
    let px = 1400.0 / pw.max(ph);
    let (w, h) = ((pw * px) as u32, (ph * px) as u32);
    let (cw, ch) = (w / cols, h / rows);
    let mut sheet = image::RgbImage::from_pixel(w, h, image::Rgb([255, 255, 255]));
    for (k, page) in pages.iter().enumerate() {
        let img = open(page)?.resize(cw - 8, ch - 8, FilterType::Triangle).to_rgb8();
        let (x, y) = ((k as u32 % cols) * cw + (cw - img.width()) / 2, (k as u32 / cols) * ch + (ch - img.height()) / 2);
        image::imageops::overlay(&mut sheet, &img, x.into(), y.into());
        // an outline, or white pages vanish into the white sheet
        let edge = image::Rgb([170, 170, 170]);
        for i in 0..img.width() {
            sheet.put_pixel(x + i, y, edge);
            sheet.put_pixel(x + i, y + img.height() - 1, edge);
        }
        for j in 0..img.height() {
            sheet.put_pixel(x, y + j, edge);
            sheet.put_pixel(x + img.width() - 1, y + j, edge);
        }
    }
    save_png(&DynamicImage::ImageRgb8(sheet), out)
}

/// Paths in the File field are separated by ';'.
// ponytail: a name with ';' in it works alone, not among several files; keep a list instead of a text field if that matters
pub fn split_files(field: &str) -> Vec<String> {
    if field.contains(';') && std::path::Path::new(field.trim()).is_file() {
        return vec![field.trim().to_string()];
    }
    field.split(';').map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect()
}

/// Expands "1-3,7,9-" into a sorted page list. Empty or "all" means every page.
pub fn parse_ranges(spec: &str, total: u32) -> Result<Vec<u32>, String> {
    let spec = spec.trim();
    if spec.is_empty() || spec == "all" {
        return Ok((1..=total).collect());
    }
    let bad = || format!("Invalid page range: {spec}");
    let num = |s: &str, dflt: u32| -> Result<u32, String> {
        if s.is_empty() { Ok(dflt) } else { s.parse().map_err(|_| bad()) }
    };
    let mut pages = Vec::new();
    for part in spec.split(',').map(str::trim) {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (num(a.trim(), 1)?, num(b.trim(), total)?),
            None => { let n = num(part, 0)?; (n, n) }
        };
        if a == 0 || a > b || b > total {
            return Err(format!("Pages must be within 1-{total}: {part}"));
        }
        pages.extend(a..=b);
    }
    pages.sort_unstable();
    pages.dedup();
    Ok(pages)
}

/// Splits sheet sides into (front, back) for manual duplex: 1st, 3rd, 5th... on the front.
pub fn split_duplex<T: Clone>(sides: &[T]) -> (Vec<T>, Vec<T>) {
    let front = sides.iter().step_by(2).cloned().collect();
    let back = sides.iter().skip(1).step_by(2).cloned().collect();
    (front, back)
}

/// Sorted pages back to a range string: [1, 2, 3, 7] -> "1-3,7".
pub fn join(pages: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < pages.len() {
        let start = i;
        while i + 1 < pages.len() && pages[i + 1] == pages[i] + 1 {
            i += 1;
        }
        out.push(if i > start { format!("{}-{}", pages[start], pages[i]) } else { pages[i].to_string() });
        i += 1;
    }
    out.join(",")
}

#[derive(Clone)]
pub struct Job {
    pub printer: String,
    pub file: String,
    pub color: bool,
    /// Print both sides in the printer itself instead of by hand.
    pub sides: bool,
    pub paper: &'static str,
    pub pages: Option<String>,
    pub reverse: bool,
    pub copies: u32,
    pub collate: bool,
    pub per_sheet: u32,
    /// IPP print-quality: 3 draft, 4 normal (the printer's default), 5 high.
    pub quality: u32,
}

/// Settings file: $XDG_CONFIG_HOME/printertui/config, else ~/.config/printertui/config;
/// %APPDATA%\printertui\config on Windows.
pub fn config_path() -> Option<std::path::PathBuf> {
    let var = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let base = if cfg!(windows) { var("APPDATA")? } else { var("XDG_CONFIG_HOME").or_else(|| Some(std::env::home_dir()?.join(".config")))? };
    Some(base.join("printertui").join("config"))
}

/// `key=value` lines as trimmed pairs; other lines are skipped.
pub fn parse_config(text: &str) -> Vec<(&str, &str)> {
    // Notepad and Windows PowerShell start UTF-8 files with a byte order mark
    let text = text.trim_start_matches('\u{feff}');
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim(), v.trim())).collect()
}

/// On quit: cancels this session's unfinished print and scan jobs, kills running tools
/// (their children first, e.g. LibreOffice's soffice.bin, so none are left orphaned),
/// and prunes old temporary files.
pub fn stop_all() {
    let pids = CHILDREN.lock().unwrap().clone();
    if !pids.is_empty() {
        kill_tree(&pids);
    }
    let jobs = std::mem::take(&mut *JOBS.lock().unwrap());
    let (scans, prints): (Vec<String>, Vec<String>) = jobs.into_iter().partition(|j| j.starts_with("http"));
    for id in prints.iter().filter(|id| job_active(id)) {
        let _ = cancel_job(id);
    }
    for job in scans {
        let _ = minreq::delete(job).with_timeout(2).send();
    }
    prune_temp(std::time::Duration::from_secs(6 * 3600));
}

/// Removes temporary preview/conversion folders and raw scans older than `max_age`.
pub fn prune_temp(max_age: std::time::Duration) {
    let cutoff = std::time::SystemTime::now().checked_sub(max_age);
    let stale = |p: &std::path::Path| cutoff.is_some_and(|c| std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t < c));
    let base = temp_base();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for e in entries.flatten() {
            let name = e.file_name();
            if name != "sounds" && name != "profile" && name != "scan" && stale(&e.path()) {
                let _ = if e.path().is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(base.join("scan")) {
        for e in entries.flatten() {
            if stale(&e.path()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Deletes temporary files belonging to saved scans (`orig`, `.preview.png`, and rotated/filtered copies).
pub fn clean_scan_files(origs: &[String]) {
    let Some(dir) = origs.first().and_then(|p| std::path::Path::new(p).parent()).map(std::path::Path::to_path_buf) else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path().to_string_lossy().into_owned();
        if origs.iter().any(|o| path == *o || path.starts_with(&format!("{o}.")) || path.starts_with(&format!("{o}-r"))) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// "request id is P-12 (1 file(s))" -> "P-12". lp answers in the user's language
/// ("la id solicitada es P-12 (1 archivo(s))"), there the id is the word ending in -number.
pub fn job_id(lp_out: &str) -> Option<&str> {
    let queue_job = |w: &&str| w.rsplit_once('-').is_some_and(|(q, n)| !q.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    lp_out.strip_prefix("request id is ").and_then(|s| s.split_whitespace().next()).or_else(|| lp_out.split_whitespace().find(queue_job))
}

/// Printer name for a network printer at `host`: printer_192_168_1_46.
pub fn queue_name(host: &str) -> String {
    format!("printer_{}", host.trim_matches(['[', ']']).replace(|c: char| !c.is_ascii_alphanumeric(), "_"))
}

/// ("ipp", "192.168.1.46") from "ipp://192.168.1.46/ipp/print", or ("ipp", "[fe80::1]") for IPv6.
pub fn uri_host(uri: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = uri.split_once("://")?;
    let host = if rest.starts_with('[') {
        &rest[..=rest.find(']')?]
    } else {
        rest.split(['/', ':', '?']).next()?
    };
    (!host.is_empty()).then_some((scheme, host))
}

/// A value of an IPP attribute: integers and enums, or text (keywords, names, uris).
#[derive(Debug, Clone, PartialEq)]
pub enum IppValue {
    Int(i32),
    Text(String),
}

pub type IppAttributes = std::collections::HashMap<String, Vec<IppValue>>;

/// What the printer state shows: ink, and the problems that need a person.
pub const STATE_ATTRIBUTES: [&str; 5] = ["printer-state", "printer-state-reasons", "marker-colors", "marker-levels", "marker-low-levels"];

fn ipp_request(url: &str, op: u16, job: Option<i32>, extra: &[(&str, &[u8])], names: &[&str]) -> Result<Vec<u8>, String> {
    let (scheme, rest) = url.split_once("://").ok_or(format!("Bad printer address: {url}"))?;
    let (transport, ipp_scheme, default_port) = match scheme {
        "ipp" => ("http", "ipp", 631),
        "ipps" => ("https", "ipps", 631),
        "http" => ("http", "ipp", 80),
        "https" => ("https", "ipps", 443),
        _ => return Err(format!("Unsupported printer address scheme: {scheme}")),
    };
    let (authority, path) = rest.find('/').map_or((rest, "/ipp/print"), |i| (&rest[..i], &rest[i..]));
    let has_port = authority.rsplit_once(':').is_some_and(|(_, p)| !p.contains(']') && !p.is_empty());
    let authority = if has_port { authority.to_string() } else { format!("{authority}:{default_port}") };
    let [op_hi, op_lo] = op.to_be_bytes();
    let mut body = vec![1, 1, op_hi, op_lo, 0, 0, 0, 1, 0x01];
    let mut attr = |tag: u8, name: &str, value: &[u8]| {
        body.push(tag);
        body.extend((name.len() as u16).to_be_bytes());
        body.extend(name.as_bytes());
        body.extend((value.len() as u16).to_be_bytes());
        body.extend(value);
    };
    attr(0x47, "attributes-charset", b"utf-8");
    attr(0x48, "attributes-natural-language", b"en");
    attr(0x45, "printer-uri", format!("{ipp_scheme}://{authority}{path}").as_bytes());
    if let Some(id) = job {
        attr(0x21, "job-id", &id.to_be_bytes());
    }
    for (name, value) in extra {
        attr(0x44, name, value);
    }
    for (i, name) in names.iter().enumerate() {
        // more values of the same attribute have no name
        attr(0x44, if i == 0 { "requested-attributes" } else { "" }, name.as_bytes());
    }
    body.push(0x03);
    let send = |transport: &str| {
        minreq::post(format!("{transport}://{authority}{path}"))
            .with_header("Content-Type", "application/ipp")
            .with_body(body.clone())
            .with_timeout(3)
            .send()
    };
    let res = match send(transport) {
        // printers and CUPS sign their own certificates, and answer plain IPP on the same port
        // too; these are status questions only, documents go through the print system
        Err(e) if scheme == "ipps" && e.to_string().contains("certificate") => send("http"),
        res => res,
    };
    Ok(res.map_err(|e| e.to_string())?.into_bytes())
}

/// Asks a printer for attributes over IPP (Get-Printer-Attributes), or about one of its jobs
/// (Get-Job-Attributes). `url` is its ipp://, ipps://, http:// or https:// address.
pub fn ipp_attributes(url: &str, job: Option<i32>, names: &[&str]) -> Result<IppAttributes, String> {
    let bytes = ipp_request(url, if job.is_some() { 0x0009 } else { 0x000B }, job, &[], names)?;
    parse_ipp(&bytes).ok_or(format!("{url}: not an IPP answer"))
}

/// Lists jobs from an IPP printer or queue (`which` is e.g. `"not-completed"` or `"completed"`).
pub fn ipp_jobs(url: &str, which: &str, names: &[&str]) -> Result<Vec<IppAttributes>, String> {
    let bytes = ipp_request(url, 0x000A, None, &[("which-jobs", which.as_bytes())], names)?;
    let groups = parse_ipp_groups(&bytes).ok_or(format!("{url}: not an IPP answer"))?;
    Ok(groups.into_iter().filter(|(tag, attrs)| *tag == 0x02 && !attrs.is_empty()).map(|(_, attrs)| attrs).collect())
}

/// An IPP response's attribute groups; None when malformed or reporting an IPP error status.
fn parse_ipp_groups(data: &[u8]) -> Option<Vec<(u8, IppAttributes)>> {
    let take = |i: &mut usize, n: usize| {
        let part = data.get(*i..*i + n)?;
        *i += n;
        Some(part)
    };
    let short = |i: &mut usize| take(i, 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize);
    if u16::from_be_bytes([*data.get(2)?, *data.get(3)?]) >= 0x0400 {
        return None;
    }
    let (mut i, mut groups, mut cur_tag, mut cur, mut last) = (8, Vec::new(), 0u8, IppAttributes::new(), String::new());
    while let Some(&tag) = data.get(i) {
        i += 1;
        match tag {
            0x03 => break,
            // the start of an attribute group
            0x00..=0x0F => {
                if !cur.is_empty() {
                    groups.push((cur_tag, std::mem::take(&mut cur)));
                }
                cur_tag = tag;
                last.clear();
                continue;
            }
            _ => {}
        }
        let n = short(&mut i)?;
        let name = String::from_utf8_lossy(take(&mut i, n)?).into_owned();
        let n = short(&mut i)?;
        let value = take(&mut i, n)?;
        if !name.is_empty() {
            last = name;
        }
        let value = match (tag, value) {
            (0x21 | 0x23, &[a, b, c, d]) => IppValue::Int(i32::from_be_bytes([a, b, c, d])),
            _ => IppValue::Text(String::from_utf8_lossy(value).into_owned()),
        };
        cur.entry(last.clone()).or_default().push(value);
    }
    if !cur.is_empty() {
        groups.push((cur_tag, cur));
    }
    Some(groups)
}

/// An IPP response's merged attributes; None when malformed or reporting an error.
fn parse_ipp(data: &[u8]) -> Option<IppAttributes> {
    let mut merged = IppAttributes::new();
    for (_, group) in parse_ipp_groups(data)? {
        for (k, v) in group {
            merged.entry(k).or_default().extend(v);
        }
    }
    Some(merged)
}

/// What a printer reports about itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum InkSource {
    #[default]
    Unknown,
    Ipp,
    CupsCache,
    Demo,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PrinterState {
    /// Each ink or toner as (RGB color, percent or -1 when unknown, running low).
    pub ink: Vec<(u32, i32, bool)>,
    /// Whether those levels came directly from the device or from a local cache.
    pub ink_source: InkSource,
    /// What needs a person, as IPP printer-state-reasons without their -error / -warning
    /// ending: "media-empty", "media-jam", "door-open", "offline", "stopped"...
    pub problems: Vec<String>,
    /// The PAPERS the printer takes; None when it does not say.
    pub papers: Option<Vec<&'static str>>,
    /// It takes glossy photo paper (IPP media-type photographic-glossy).
    pub photo: bool,
}

impl PrinterState {
    /// From IPP attributes, or from CUPS' copy of them (see `STATE_ATTRIBUTES`).
    pub fn from(attrs: &IppAttributes) -> PrinterState {
        let ints = |key: &str| -> Vec<i32> {
            attrs.get(key).into_iter().flatten().map(|v| match v {
                IppValue::Int(n) => *n,
                IppValue::Text(t) => t.trim().parse().unwrap_or(-1),
            }).collect()
        };
        let texts = |key: &str| -> Vec<String> {
            attrs.get(key).into_iter().flatten().filter_map(|v| match v {
                IppValue::Text(t) => Some(t.clone()),
                IppValue::Int(_) => None,
            }).collect()
        };
        let (levels, lows) = (ints("marker-levels"), ints("marker-low-levels"));
        let ink = texts("marker-colors")
            .iter()
            .zip(&levels)
            .enumerate()
            .map(|(i, (color, &level))| {
                // a marker with several colors ("#00FFFF#FF00FF") shows the first
                let rgb = color.get(1..7).and_then(|c| u32::from_str_radix(c, 16).ok()).unwrap_or(0x808080);
                let level = if level < 0 { -1 } else { level };
                (rgb, level, level >= 0 && level <= lows.get(i).copied().unwrap_or(10).max(10))
            })
            .collect();
        let mut problems: Vec<String> = texts("printer-state-reasons")
            .iter()
            // -report ones are just news
            .filter(|r| !r.ends_with("-report"))
            .map(|r| r.trim_end_matches("-error").trim_end_matches("-warning").to_string())
            // low ink shows on the tanks; CUPS' own notes are not the printer's
            .filter(|r| r != "none" && !r.starts_with("cups-") && !r.ends_with("-low"))
            .collect();
        // 5: stopped (a paused queue, or a printer that gave up)
        if ints("printer-state") == [5] {
            problems.push("stopped".into());
        }
        problems.dedup();
        let media = texts("media-supported");
        let papers = (!media.is_empty()).then(|| PAPERS.into_iter().filter(|p| media.iter().any(|m| m.starts_with(paper_pwg(p)))).collect());
        let photo = texts("media-type-supported").iter().any(|t| t == "photographic-glossy");
        PrinterState { ink, ink_source: InkSource::Unknown, problems, papers, photo }
    }

    /// Whether the printer takes a paper in PAPERS; yes when it does not say.
    pub fn takes(&self, paper: &str) -> bool {
        self.papers.as_ref().is_none_or(|p| p.contains(&paper))
    }

    /// Whether a quality in QUALITIES suits the printer: photo needs photo paper.
    pub fn offers(&self, quality: usize) -> bool {
        3 + quality as u32 != PHOTO || self.photo
    }
}

pub const SCAN_MODES: [&str; 2] = ["Color", "Gray"];
pub const SCAN_DPI: [u32; 3] = [150, 300, 600];
/// What a scanner reads from: the glass, the document feeder, or the feeder reading both sides.
pub const SCAN_SOURCES: [&str; 3] = ["Flatbed", "Feeder", "Duplex"];

/// What a scanner can do, as far as it says.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannerCaps {
    /// The SCAN_DPI it scans at; empty when it does not say.
    pub dpi: Vec<u32>,
    pub feeder: bool,
    /// Its feeder reads both sides of each sheet.
    pub duplex: bool,
}

impl ScannerCaps {
    /// A scanner that does not say: everything but both-sided feeding is offered.
    pub fn unknown() -> ScannerCaps {
        ScannerCaps { dpi: Vec::new(), feeder: true, duplex: false }
    }

    pub fn offers_dpi(&self, dpi: u32) -> bool {
        self.dpi.is_empty() || self.dpi.contains(&dpi)
    }

    pub fn offers_source(&self, source: &str) -> bool {
        match source {
            "Feeder" => self.feeder,
            "Duplex" => self.duplex,
            _ => true,
        }
    }
}

/// The SCAN_DPI between two resolutions.
pub fn dpi_between(min: u32, max: u32) -> Vec<u32> {
    SCAN_DPI.into_iter().filter(|d| (min..=max).contains(d)).collect()
}

/// Asks the scanner what it can do (eSCL ScannerCapabilities, SANE's option list, or Windows'
/// scanner API); None when it does not answer.
pub fn scanner_caps(device: &str) -> Option<ScannerCaps> {
    if device == "dummy" {
        return Some(ScannerCaps { dpi: SCAN_DPI.to_vec(), feeder: true, duplex: true });
    }
    if device.starts_with("file:") {
        return Some(ScannerCaps { dpi: SCAN_DPI.to_vec(), feeder: false, duplex: false });
    }
    match device.strip_prefix("escl:") {
        Some(url) => Some(escl_caps(minreq::get(format!("{url}/ScannerCapabilities")).with_timeout(3).send().ok()?.as_str().ok()?)),
        None => local_scanner_caps(device),
    }
}

/// eSCL ScannerCapabilities: the resolutions of the glass and the feeder, and whether the
/// feeder reads both sides.
fn escl_caps(xml: &str) -> ScannerCaps {
    let numbers = |tag: &str| -> Vec<u32> {
        xml.split(&format!("<scan:{tag}>")).skip(1).filter_map(|s| s.split('<').next()?.trim().parse().ok()).collect()
    };
    let mut dpi: Vec<u32> = numbers("XResolution").into_iter().filter(|d| SCAN_DPI.contains(d)).collect();
    // or a range: <scan:XResolutionRange><scan:Min>75</scan:Min><scan:Max>1200</scan:Max>...
    if let Some(range) = xml.split("<scan:XResolutionRange>").nth(1).and_then(|r| r.split("</scan:XResolutionRange>").next()) {
        let get = |tag: &str| range.split(&format!("<scan:{tag}>")).nth(1)?.split('<').next()?.trim().parse::<u32>().ok();
        if let (Some(min), Some(max)) = (get("Min"), get("Max")) {
            dpi.extend(dpi_between(min, max));
        }
    }
    dpi.sort_unstable();
    dpi.dedup();
    ScannerCaps { dpi, feeder: xml.contains("<scan:Adf>") || xml.contains("<scan:Adf "), duplex: xml.contains("<scan:AdfDuplexInputCaps>") }
}
/// Save formats: one PDF, one PDF with a text layer (OCR), or one PNG per page.
pub const SCAN_FORMATS: [&str; 3] = ["PDF", "OCR", "PNG"];

/// Scanners as (device, description). Network printers already installed are tried first
/// as eSCL scanners by address, which is instant and reliable; the system's own discovery
/// (SANE or Windows, slow, finds USB scanners too) runs when `full` is set or nothing was found that way.
pub fn scanners(full: bool) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = printer_hosts()
        .iter()
        .filter_map(|host| {
            for base in [format!("http://{host}/eSCL"), format!("http://{host}:631/eSCL")] {
                let Ok(caps) = minreq::get(format!("{base}/ScannerCapabilities")).with_timeout(2).send() else { continue };
                let Some(caps) = caps.as_str().ok().filter(|_| caps.status_code == 200) else { continue };
                if let Some(model) = caps.split("<pwg:MakeAndModel>").nth(1).and_then(|s| s.split('<').next()) {
                    return Some((format!("escl:{base}"), model.to_string()));
                }
            }
            None
        })
        .collect();
    if full || found.is_empty() {
        for (d, v) in local_scanners() {
            // the same device found by address already is the reliable entry
            if !found.iter().any(|(_, model)| v.contains(model.as_str())) {
                found.push((d, v));
            }
        }
    }
    // testing without a scanner (test/printer-debug.sh): one that "scans" this image
    if let Some(page) = std::env::var_os("PRINTERTUI_FAKE_SCAN") {
        found.insert(0, (format!("file:{}", page.to_string_lossy()), "Fake scanner".into()));
    }
    found
}

/// Scans one page from the glass or the document feeder into an image file (PNG or JPEG).
/// `escl:<url>` devices are driven directly over HTTP, which also works on macOS where there is
/// no SANE AirScan backend; any other device goes through the system (SANE's `scanimage`, or
/// Windows' scanner API).
pub fn scan(device: &str, mode: &str, dpi: u32, out: &str, source: &str) -> Result<(), String> {
    if device == "dummy" {
        return dummy_scan(1, mode, dpi, out);
    }
    if let Some(page) = device.strip_prefix("file:") {
        // the fake scanner has no feeder; refusing beats looping on it forever
        if source != "Flatbed" {
            return Err("The test scanner has no document feeder".into());
        }
        return fake_scan(page, mode, dpi, out);
    }
    match device.strip_prefix("escl:") {
        Some(url) => escl_scan(url, mode, dpi, "A4", out, source),
        None => scan_local(device, mode, dpi, out, source),
    }
}

/// Scans one page or a full feeder stack (`stack = true`), calling `out_for(i)` for each page's path.
/// On eSCL, a single `ScanJob` reads the entire feeder stack until `NextDocument` returns 404.
pub fn scan_pages(device: &str, mode: &str, dpi: u32, paper: &str, source: &str, stack: bool, mut out_for: impl FnMut(usize) -> String) -> Result<Vec<String>, String> {
    if device == "dummy" {
        let count = if stack { 3 } else { 1 };
        return (0..count)
            .map(|i| {
                let path = out_for(i);
                dummy_scan(i + 1, mode, dpi, &path).map(|_| path)
            })
            .collect();
    }
    if let Some(url) = device.strip_prefix("escl:") {
        return escl_scan_pages(url, mode, dpi, paper, source, stack, out_for);
    }
    // one scanimage for the whole stack: each run lets go of the sheet, and with it of its back side
    #[cfg(unix)]
    if stack && !device.starts_with("file:") {
        return scan_stack(device, mode, dpi, source, out_for);
    }
    let mut pages = Vec::new();
    loop {
        let path = out_for(pages.len());
        match scan(device, mode, dpi, &path, source) {
            Ok(()) => pages.push(path),
            Err(e) if pages.is_empty() => return Err(e),
            Err(_) => break,
        }
        if !stack {
            break;
        }
    }
    Ok(pages)
}

/// The fake scanner: the image as an A4 page at that resolution, after a pause like a real scan.
fn fake_scan(page: &str, mode: &str, dpi: u32, out: &str) -> Result<(), String> {
    std::thread::sleep(std::time::Duration::from_secs(2));
    let img = open(page)?.resize_exact(2480 * dpi / 300, 3508 * dpi / 300, image::imageops::FilterType::Triangle);
    save_png(&if mode == "Gray" { img.grayscale() } else { img }, out)
}

/// Simulated scanner page for `--dummy` mode: asymmetric header and text blocks so rotation and filters show clearly.
fn dummy_scan(page_no: usize, mode: &str, dpi: u32, out: &str) -> Result<(), String> {
    std::thread::sleep(std::time::Duration::from_millis(350));
    let (w, h) = ((827 * dpi / 100).max(200), (1169 * dpi / 100).max(280));
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([248, 247, 243]));
    let mx = w / 10;
    // colored banner at top-left (width varies slightly with page_no)
    let banner_w = (w * 6 / 10).saturating_sub((page_no as u32 % 3) * (w / 14));
    for y in h / 14..h / 9 {
        for x in mx..mx + banner_w {
            img.put_pixel(x, y, image::Rgb([58, 108, 212]));
        }
    }
    // simulated paragraph lines
    for line in 0..18u32 {
        if line % 5 == 4 {
            continue;
        }
        let y0 = h / 6 + line * (h / 26);
        let len = if line % 5 == 3 { w * 4 / 10 } else { w * 8 / 10 };
        for y in y0..(y0 + (h / 90).max(2)).min(h) {
            for x in mx..(mx + len).min(w) {
                img.put_pixel(x, y, image::Rgb([40, 42, 46]));
            }
        }
    }
    let dyn_img = DynamicImage::ImageRgb8(img);
    save_png(&if mode == "Gray" { dyn_img.grayscale() } else { dyn_img }, out)
}

/// Scan area in 1/300 inch (`ThreeHundredthsOfInches`) matching the selected paper.
fn escl_size(paper: &str) -> (u32, u32) {
    match paper {
        "Letter" => (2550, 3300),
        "Legal" => (2550, 4200),
        "A5" => (1748, 2480),
        "A3" => (3508, 4960),
        _ => (2480, 3508),
    }
}

/// eSCL (AirScan): POST the settings to ScanJobs, then download one page from NextDocument.
fn escl_scan(url: &str, mode: &str, dpi: u32, paper: &str, out: &str, source: &str) -> Result<(), String> {
    escl_scan_pages(url, mode, dpi, paper, source, false, |_| out.to_string()).map(drop)
}

/// eSCL single-page or multi-page feeder scan within one `ScanJob`.
fn escl_scan_pages(url: &str, mode: &str, dpi: u32, paper: &str, source: &str, stack: bool, mut out_for: impl FnMut(usize) -> String) -> Result<Vec<String>, String> {
    let color = if mode == "Gray" { "Grayscale8" } else { "RGB24" };
    // eSCL's own name for the glass, ours for the feeder; both sides is the feeder too
    let duplex = if source == "Duplex" { "\n<scan:Duplex>true</scan:Duplex>" } else { "" };
    let source = if source == "Flatbed" { "Platen" } else { "Feeder" };
    let (w, h) = escl_size(paper);
    let settings = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
<pwg:Version>2.0</pwg:Version>
<scan:Intent>Document</scan:Intent>
<pwg:ScanRegions><pwg:ScanRegion><pwg:Height>{h}</pwg:Height><pwg:Width>{w}</pwg:Width><pwg:XOffset>0</pwg:XOffset><pwg:YOffset>0</pwg:YOffset><pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits></pwg:ScanRegion></pwg:ScanRegions>
<pwg:InputSource>{source}</pwg:InputSource>{duplex}
<scan:ColorMode>{color}</scan:ColorMode>
<scan:XResolution>{dpi}</scan:XResolution>
<scan:YResolution>{dpi}</scan:YResolution>
<pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
</scan:ScanSettings>"#
    );
    // right after a page the scanner answers 503 for a few seconds while the head returns
    let res = retry_busy(15, || minreq::post(format!("{url}/ScanJobs")).with_header("Content-Type", "text/xml").with_body(settings.as_str()).with_timeout(30).send())
        .map_err(|e| format!("The scanner refused the scan job (busy?) {e}"))?;
    let job = res.header("location").map(str::trim).ok_or("The scanner did not return a scan job")?;
    // Location may be relative to the scanner ("/eSCL/ScanJobs/..."), keep scheme://host from the url
    let job = if job.starts_with('/') { format!("{}{job}", url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")) } else { job.to_string() };
    JOBS.lock().unwrap().push(job.clone());
    let mut pages = Vec::new();
    let mut first_err = None;
    loop {
        // the scanner answers 503 until the page is ready; 404 means the feeder stack is finished
        match retry_busy(30, || minreq::get(format!("{job}/NextDocument")).with_timeout(600).send()) {
            Ok(page) => {
                let path = out_for(pages.len());
                if let Err(e) = std::fs::write(&path, page.as_bytes()) {
                    first_err = Some(e.to_string());
                    break;
                }
                pages.push(path);
                if !stack {
                    let _ = minreq::delete(&job).with_timeout(2).send();
                    break;
                }
            }
            Err(e) => {
                if pages.is_empty() {
                    first_err = Some(format!("Could not download the scanned page: {e}"));
                }
                break;
            }
        }
    }
    JOBS.lock().unwrap().retain(|j| *j != job);
    match first_err {
        Some(e) => Err(e),
        None => Ok(pages),
    }
}

/// Sends a request until it gets a 2xx answer, waiting 2 s after each 503 (busy), `tries` times at most.
fn retry_busy(tries: u32, send: impl Fn() -> Result<minreq::Response, minreq::Error>) -> Result<minreq::Response, String> {
    for _ in 1..tries {
        match send() {
            Ok(r) if r.status_code == 503 => std::thread::sleep(std::time::Duration::from_secs(2)),
            res => return answer(res),
        }
    }
    answer(send())
}

fn answer(res: Result<minreq::Response, minreq::Error>) -> Result<minreq::Response, String> {
    match res {
        Ok(r) if (200..300).contains(&r.status_code) => Ok(r),
        Ok(r) => Err(format!("HTTP {} {}", r.status_code, r.reason_phrase)),
        Err(e) => Err(e.to_string()),
    }
}

/// Decodes a PNG or JPEG whatever its file name (scans have no extension), turned upright as its
/// EXIF orientation says (phone photos).
fn open(path: &str) -> Result<DynamicImage, String> {
    let reader = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| format!("{path}: {e}"))?;
    Ok(decode(reader, path)?.0)
}

/// The image and whether it had to be turned upright.
fn decode<R: std::io::BufRead + std::io::Seek>(reader: image::ImageReader<R>, path: &str) -> Result<(DynamicImage, bool), String> {
    use image::ImageDecoder;
    let err = |e: image::ImageError| format!("{path}: {e}");
    let mut dec = reader.into_decoder().map_err(err)?;
    let orientation = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(err)?;
    img.apply_orientation(orientation);
    Ok((img, orientation != image::metadata::Orientation::NoTransforms))
}

fn save_png(img: &DynamicImage, path: &str) -> Result<(), String> {
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
        .map_err(|e| format!("{path}: {e}"))?;
    write_atomic(std::path::Path::new(path), &buf)
}

/// Grayscale thumbnail of an image as (width, height, pixels), plus `<image>.preview.png`
/// in full quality for terminals with the kitty graphics protocol.
pub fn thumbnail(image: &str) -> Result<Thumb, String> {
    let img = open(image)?;
    save_png(&img.resize(1200, u32::MAX, FilterType::Triangle), &format!("{image}.preview.png"))?;
    // thicken text before shrinking, or it fades to near-white at terminal resolution
    let gray = erode(&erode(&img.to_luma8()));
    let h = (gray.height() * 400 / gray.width().max(1)).max(1);
    let small = image::imageops::resize(&gray, 400, h, FilterType::Triangle);
    Ok((400, h as usize, small.into_raw()))
}

/// 3x3 minimum filter: dark strokes grow by one pixel.
fn erode(img: &GrayImage) -> GrayImage {
    let (w, h) = img.dimensions();
    GrayImage::from_fn(w, h, |x, y| {
        let mut min = 255;
        for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
            for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                min = min.min(img.get_pixel(xx, yy)[0]);
            }
        }
        Luma([min])
    })
}

/// Black and white: stretches the gray levels (2% darkest to black, 1% lightest to white) so the
/// threshold works on pale or uneven scans, then cuts at 60%.
fn black_and_white(mut g: GrayImage) -> GrayImage {
    let mut hist = [0u64; 256];
    for p in g.pixels() {
        hist[p[0] as usize] += 1;
    }
    let total = (g.width() as u64 * g.height() as u64) as f64;
    let level = |share: f64| {
        let mut seen = 0;
        (0..256).find(|&v| {
            seen += hist[v];
            seen as f64 >= share * total
        }).unwrap_or(255) as f64
    };
    let (lo, hi) = (level(0.02), level(0.99));
    let cut = lo + 0.6 * (hi - lo).max(1.0);
    for p in g.pixels_mut() {
        p[0] = if p[0] as f64 > cut { 255 } else { 0 };
    }
    g
}

/// How many color components a JPEG has (4: CMYK, from print shops), from its frame header; None for other files.
fn jpeg_components(data: &[u8]) -> Option<u8> {
    let mut i = data.starts_with(&[0xFF, 0xD8]).then_some(2)?;
    loop {
        match *data.get(i..i + 4)? {
            // fill bytes before a marker
            [0xFF, 0xFF, ..] => i += 1,
            [0xFF, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF, ..] => return data.get(i + 9).copied(),
            [0xFF, _, hi, lo] => i += 2 + u16::from_be_bytes([hi, lo]) as usize,
            _ => return None,
        }
    }
}

/// The page as JPEG for a PDF: (width, height, grayscale, bytes). JPEG scans go in as they are.
fn jpeg(path: &str) -> Result<(u32, u32, bool, Vec<u8>), String> {
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let reader = image::ImageReader::new(std::io::Cursor::new(&data)).with_guessed_format().map_err(|e| format!("{path}: {e}"))?;
    let (img, turned) = decode(reader, path)?;
    let (w, h) = (img.width(), img.height());
    let gray = matches!(img.color(), ColorType::L8 | ColorType::La8 | ColorType::L16 | ColorType::La16);
    // a JPEG goes in as it is, unless it had to be turned (PDF viewers ignore EXIF)
    if !turned && jpeg_components(&data).is_some_and(|n| n < 4) && matches!(img.color(), ColorType::L8 | ColorType::Rgb8) {
        return Ok((w, h, gray, data));
    }
    // JPEG has no transparency: what shows through is the paper, not black
    let img = if img.color().has_alpha() {
        let mut paper = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(w, h, image::Rgba([255; 4])));
        image::imageops::overlay(&mut paper, &img.to_rgba8(), 0, 0);
        paper
    } else {
        img
    };
    let img = if gray { DynamicImage::ImageLuma8(img.to_luma8()) } else { DynamicImage::ImageRgb8(img.to_rgb8()) };
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img).map_err(|e| e.to_string())?;
    Ok((w, h, gray, out))
}

/// A recognised word and its box in image pixels, for the invisible text layer of a searchable PDF.
pub struct Word {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Single byte in PDF's WinAnsiEncoding (Windows-1252), None for characters outside it.
fn win_ansi_byte(c: char) -> Option<u8> {
    Some(match c {
        '\u{0020}'..='\u{007E}' | '\u{00A0}'..='\u{00FF}' => c as u8,
        '€' => 0x80, '‚' => 0x82, 'ƒ' => 0x83, '„' => 0x84, '…' => 0x85,
        '†' => 0x86, '‡' => 0x87, 'ˆ' => 0x88, '‰' => 0x89, 'Š' => 0x8A,
        '‹' => 0x8B, 'Œ' => 0x8C, 'Ž' => 0x8E, '‘' => 0x91, '’' => 0x92,
        '“' => 0x93, '”' => 0x94, '•' => 0x95, '–' => 0x96, '—' => 0x97,
        '˜' => 0x98, '™' => 0x99, 'š' => 0x9A, '›' => 0x9B, 'œ' => 0x9C,
        'ž' => 0x9E, 'Ÿ' => 0x9F,
        _ => return None,
    })
}

/// Text in the PDF's WinAnsi encoding (Windows-1252); other characters become '?'.
fn win_ansi(text: &str) -> Vec<u8> {
    text.chars().map(|c| win_ansi_byte(c).unwrap_or(b'?')).collect()
}

/// One PDF page per image; `dpi[i]` (the last one for any page after it) sets its size (pixels / dpi). `words[i]`, when given, is laid
/// invisibly over page i with a Unicode CID font (`Identity-H` + `/ToUnicode`) so any script can be searched and copied.
pub fn images_to_pdf(pages: &[String], dpi: &[u32], words: &[Vec<Word>]) -> Result<Vec<u8>, String> {
    let mut pdf = Pdf::new();
    let mut next_id = 1i32;
    let mut alloc = || {
        let r = Ref::new(next_id);
        next_id += 1;
        r
    };
    let (catalog, tree) = (alloc(), alloc());
    let mut cids: std::collections::HashMap<char, u16> = std::collections::HashMap::new();
    let mut ordered: Vec<char> = Vec::new();
    for page_words in words {
        for word in page_words {
            for ch in word.text.chars() {
                if !cids.contains_key(&ch) && ordered.len() < 65_534 {
                    let cid = (ordered.len() + 1) as u16;
                    cids.insert(ch, cid);
                    ordered.push(ch);
                }
            }
        }
    }
    let font_ids = (!ordered.is_empty()).then(|| (alloc(), alloc(), alloc(), alloc()));
    let mut kids = Vec::new();
    for (i, path) in pages.iter().enumerate() {
        let pt = 72.0 / dpi.get(i).or(dpi.last()).copied().unwrap_or(300) as f32;
        let (page_id, image_id, content_id) = (alloc(), alloc(), alloc());
        let (w, h, gray, data) = jpeg(path)?;
        let (pw, ph) = (w as f32 * pt, h as f32 * pt);
        let mut page = pdf.page(page_id);
        page.media_box(Rect::new(0.0, 0.0, pw, ph)).parent(tree).contents(content_id);
        let mut res = page.resources();
        res.x_objects().pair(Name(b"Im0"), image_id);
        if let Some((font, ..)) = font_ids {
            res.fonts().pair(Name(b"F0"), font);
        }
        res.finish();
        page.finish();
        let mut image = pdf.image_xobject(image_id, &data);
        image.filter(Filter::DctDecode);
        image.width(w as i32).height(h as i32).bits_per_component(8);
        if gray { image.color_space().device_gray() } else { image.color_space().device_rgb() };
        image.finish();
        let mut content = Content::new();
        content.save_state().transform([pw, 0.0, 0.0, ph, 0.0, 0.0]).x_object(Name(b"Im0")).restore_state();
        if let (Some(_), Some(words)) = (font_ids, words.get(i).filter(|w| !w.is_empty())) {
            content.begin_text().set_text_rendering_mode(TextRenderingMode::Invisible);
            for word in words {
                // default glyph width is 500/1000 (half the font size); stretch it to the word's box
                let size = word.h * pt;
                let encoded: Vec<u16> = word.text.chars().filter_map(|c| cids.get(&c).copied()).collect();
                if encoded.is_empty() {
                    continue;
                }
                let bytes: Vec<u8> = encoded.iter().flat_map(|c| c.to_be_bytes()).collect();
                let natural = 0.5 * size * encoded.len() as f32;
                content.set_font(Name(b"F0"), size).set_horizontal_scaling(100.0 * word.w * pt / natural.max(0.01));
                // baseline a fifth of the box above its bottom edge
                content.set_text_matrix([1.0, 0.0, 0.0, 1.0, word.x * pt, ph - (word.y + 0.8 * word.h) * pt]);
                content.show(Str(&bytes));
            }
            content.end_text();
        }
        pdf.stream(content_id, &content.finish());
        kids.push(page_id);
    }
    if let Some((font, cid_font, desc, cmap_id)) = font_ids {
        let sys = SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"Identity"), supplement: 0 };
        let mut cmap = UnicodeCmap::new(Name(b"Custom"), sys);
        for (idx, &ch) in ordered.iter().enumerate() {
            cmap.pair((idx + 1) as u16, ch);
        }
        pdf.cmap(cmap_id, &cmap.finish());
        pdf.font_descriptor(desc)
            .name(Name(b"GlyphlessFont"))
            .flags(FontFlags::SYMBOLIC)
            .bbox(Rect::new(0.0, -200.0, 1000.0, 800.0))
            .italic_angle(0.0)
            .ascent(800.0)
            .descent(-200.0)
            .cap_height(700.0)
            .stem_v(80.0);
        pdf.cid_font(cid_font)
            .subtype(CidFontType::Type2)
            .base_font(Name(b"GlyphlessFont"))
            .system_info(sys)
            .font_descriptor(desc)
            .default_width(500.0)
            .cid_to_gid_map_predefined(Name(b"Identity"));
        pdf.type0_font(font)
            .base_font(Name(b"GlyphlessFont"))
            .encoding_predefined(Name(b"Identity-H"))
            .descendant_font(cid_font)
            .to_unicode(cmap_id);
    }
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).count(kids.len() as i32).kids(kids);
    Ok(pdf.finish())
}

/// Box-average downscale of a grayscale image to `ow` x `oh`.
pub fn downscale(w: usize, h: usize, px: &[u8], ow: usize, oh: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(ow * oh);
    for y in 0..oh {
        let (y0, y1) = (y * h / oh, ((y + 1) * h / oh).max(y * h / oh + 1));
        for x in 0..ow {
            let (x0, x1) = (x * w / ow, ((x + 1) * w / ow).max(x * w / ow + 1));
            let sum: u32 = (y0..y1).flat_map(|yy| (x0..x1).map(move |xx| px[yy * w + xx] as u32)).sum();
            out.push((sum / ((y1 - y0) * (x1 - x0)) as u32) as u8);
        }
    }
    out
}

/// `out`, or `out-2`, `out-3`... when its files are taken: a save never overwrites an older scan.
fn free_name(out: &str, format: &str, pages: usize) -> String {
    let ext = if format == "PNG" { "png" } else { "pdf" };
    let exists = |base: &str| {
        let mut names = vec![format!("{base}.{ext}")];
        if format == "PNG" && pages > 1 {
            names.extend((1..=pages).map(|i| format!("{base}-{i}.{ext}")));
        }
        names.iter().any(|p| std::path::Path::new(p).exists())
    };
    if !exists(out) {
        return out.to_string();
    }
    (2..).map(|n| format!("{out}-{n}")).find(|c| !exists(c)).unwrap_or_default()
}

/// Saves scanned pages as one PDF, one searchable PDF (the text read in `lang`), or as
/// `out.png` / `out-1.png`, `out-2.png`... `dpi` is each page's. Returns the written paths.
pub fn save_scans(pages: &[String], out: &str, format: &str, dpi: &[u32], lang: &str) -> Result<Vec<String>, String> {
    if let Some(parent) = std::path::Path::new(out).parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    // saving again with the same name numbers the new file (out-2, out-3...) instead of overwriting the old one
    let out = free_name(out, format, pages.len());
    if format == "OCR" {
        return ocr_pdf(pages, &out, dpi, lang);
    }
    if format == "PDF" {
        let path = format!("{out}.pdf");
        std::fs::write(&path, images_to_pdf(pages, dpi, &[])?).map_err(|e| format!("{path}: {e}"))?;
        return Ok(vec![path]);
    }
    let mut written = Vec::new();
    for (i, p) in pages.iter().enumerate() {
        let path = if pages.len() == 1 { format!("{out}.png") } else { format!("{out}-{}.png", i + 1) };
        // pages can be PNG (SANE) or JPEG (eSCL), so convert instead of copying
        save_png(&open(p)?, &path)?;
        written.push(path);
    }
    Ok(written)
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// A kitty graphics protocol command; inside tmux it is wrapped for passthrough.
pub fn kitty(control: &str, payload: &str, tmux: bool) -> String {
    let cmd = format!("\x1b_G{control};{payload}\x1b\\");
    if tmux { format!("\x1bPtmux;{}\x1b\\", cmd.replace('\x1b', "\x1b\x1b")) } else { cmd }
}

/// Encodes an 8-bit grayscale image buffer into a Sixel escape sequence (16 gray levels with run-length encoding).
pub fn sixel_encode(w: usize, h: usize, px: &[u8]) -> String {
    if w == 0 || h == 0 || px.len() < w * h {
        return String::new();
    }
    let mut out = format!("\x1bPq\"1;1;{w};{h}");
    for i in 0..16 {
        let pct = i * 100 / 15;
        out.push_str(&format!("#{i};2;{pct};{pct};{pct}"));
    }
    for y in (0..h).step_by(6) {
        let band_h = (h - y).min(6);
        let mut used = [false; 16];
        for dy in 0..band_h {
            let row = (y + dy) * w;
            for x in 0..w {
                used[(px[row + x] >> 4) as usize] = true;
            }
        }
        for (color, &is_used) in used.iter().enumerate() {
            if !is_used {
                continue;
            }
            out.push_str(&format!("#{color}"));
            let mut last_char = None;
            let mut count = 0;
            for x in 0..w {
                let mut mask = 0u8;
                for dy in 0..band_h {
                    if (px[(y + dy) * w + x] >> 4) == color as u8 {
                        mask |= 1 << dy;
                    }
                }
                let ch = (0x3F + mask) as char;
                if last_char == Some(ch) {
                    count += 1;
                } else {
                    if let Some(c) = last_char {
                        if count > 3 {
                            out.push_str(&format!("!{count}{c}"));
                        } else {
                            for _ in 0..count {
                                out.push(c);
                            }
                        }
                    }
                    last_char = Some(ch);
                    count = 1;
                }
            }
            if let Some(c) = last_char {
                if count > 3 {
                    out.push_str(&format!("!{count}{c}"));
                } else {
                    for _ in 0..count {
                        out.push(c);
                    }
                }
            }
            out.push('$');
        }
        out.push('-');
    }
    out.push_str("\x1b\\");
    out
}

pub const FILTERS: [&str; 3] = ["Original", "Gray", "B&W"];

/// Rotates (degrees clockwise) and filters a scanned page, always starting from the original scan.
/// Returns the edited file (the original itself when there is nothing to do) and its thumbnail.
pub fn edit_page(orig: &str, rot: u16, filter: usize) -> Result<(String, Thumb), String> {
    let out = if rot == 0 && filter == 0 {
        orig.to_string()
    } else {
        let out = format!("{orig}-r{rot}-f{filter}.png");
        let img = open(orig)?;
        let img = match rot {
            90 => img.rotate90(),
            180 => img.rotate180(),
            270 => img.rotate270(),
            _ => img,
        };
        let img = match filter {
            1 => DynamicImage::ImageLuma8(img.to_luma8()),
            2 => DynamicImage::ImageLuma8(black_and_white(img.to_luma8())),
            _ => img,
        };
        save_png(&img, &out)?;
        out
    };
    let thumb = thumbnail(&out)?;
    Ok((out, thumb))
}

#[test]
fn pages_to_pdf_and_back() {
    let dir = std::env::temp_dir().join(format!("printertui-pdf-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    // a color PNG and a gray JPEG, like SANE and eSCL scans (no file extension)
    DynamicImage::ImageRgb8(image::RgbImage::from_pixel(300, 150, image::Rgb([200, 30, 30]))).save_with_format(p("a"), ImageFormat::Png).unwrap();
    DynamicImage::ImageLuma8(GrayImage::from_pixel(150, 300, Luma([90]))).save_with_format(p("b"), ImageFormat::Jpeg).unwrap();
    let pdf = save_scans(&[p("a"), p("b")], &p("out"), "PDF", &[150], "en").unwrap().remove(0);
    assert_eq!(page_count(&pdf), Some(2));
    assert_eq!(page_count(&p("a")), None);

    let (edited, (w, h, px)) = edit_page(&p("a"), 90, 2).unwrap();
    let img = open(&edited).unwrap();
    assert_eq!((img.width(), img.height()), (150, 300));
    assert!(img.to_luma8().pixels().all(|v| v[0] == 0 || v[0] == 255));
    assert_eq!((w, px.len()), (400, w * h));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn saving_again_numbers_the_file() {
    let dir = std::env::temp_dir().join(format!("printertui-save-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("scan").to_string_lossy().into_owned();
    assert_eq!(free_name(&out, "PDF", 1), out);
    std::fs::write(format!("{out}.pdf"), b"old").unwrap();
    assert_eq!(free_name(&out, "PDF", 1), format!("{out}-2"));
    std::fs::write(format!("{out}-2.pdf"), b"old").unwrap();
    assert_eq!(free_name(&out, "PDF", 1), format!("{out}-3"));
    // a PNG set counts every page (and the single-page name): the leftover scan-2-2.png
    // takes both the scan-2 and the scan-2-2 bases, so the new set goes to scan-2-3
    let png = dir.join("scan-2").to_string_lossy().into_owned();
    std::fs::write(format!("{png}-2.png"), b"old").unwrap();
    assert_eq!(free_name(&png, "PNG", 2), format!("{png}-3"));
    assert_eq!(std::fs::read(format!("{out}.pdf")).unwrap(), b"old");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_fake_scanner_has_no_feeder() {
    // refusing keeps the feeder loop from scanning that device forever
    assert!(scan("file:/nonexistent.png", "Color", 75, "/tmp/none.png", "Feeder").is_err());
}

#[test]
fn scale_pdf_wraps_every_page() {
    let dir = std::env::temp_dir().join(format!("printertui-scale-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("p.png").to_string_lossy().into_owned();
    GrayImage::from_pixel(200, 100, Luma([0])).save(&img).unwrap();
    let pdf = dir.join("in.pdf");
    std::fs::write(&pdf, images_to_pdf(&[img.clone(), img], &[100], &[]).unwrap()).unwrap();
    let out = scale_pdf(&pdf.to_string_lossy(), 50).unwrap();
    let doc = lopdf::Document::load(&out).unwrap();
    assert_eq!(doc.get_pages().len(), 2);
    for id in doc.page_iter() {
        let content = String::from_utf8_lossy(&doc.get_page_content(id)).into_owned();
        // 200x100 px at 100 dpi = 144x72 pt, centre (72, 36): moved by half of it
        assert!(content.starts_with("q 0.5000 0 0 0.5000 36.0000 18.0000 cm"), "{content}");
        assert!(content.trim_end().ends_with('Q'), "{content}");
    }
    // pdftoppm (poppler) draws it, when installed; one tool at a time, as stop_all's test kills them
    #[cfg(unix)]
    let _one = unix::SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    if run("pdftoppm", &["-v"]).is_ok() {
        let png = dir.join("p1.png").to_string_lossy().into_owned();
        render_page(&out, 2, &png).unwrap();
        let page = open(&png).unwrap().to_luma8();
        // the black image now fills only the middle half: corners white, centre black
        assert!(page.get_pixel(1, 1)[0] > 200 && page.get_pixel(page.width() / 2, page.height() / 2)[0] < 50);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn photo_fills_the_paper_and_sheets_hold_their_pages() {
    let dir = std::env::temp_dir().join(format!("printertui-photo-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wide = dir.join("wide.png").to_string_lossy().into_owned();
    DynamicImage::ImageRgb8(image::RgbImage::from_pixel(3000, 1000, image::Rgb([0, 0, 0]))).save(&wide).unwrap();
    let pdf = printable(&wide, 100, "A4").unwrap();
    let doc = lopdf::Document::load(&pdf).unwrap();
    let [_, _, w, h] = page_box(&doc, doc.page_iter().next().unwrap()).unwrap();
    // turned sideways it fills the A4's long side (842 pt)
    assert!((w - 842.0).abs() < 5.0 && h < 595.0, "{w} x {h}");

    let sheet = dir.join("sheet.png").to_string_lossy().into_owned();
    sheet_png(&[wide.clone(), wide.clone(), wide], "A4", 4, &sheet).unwrap();
    let img = open(&sheet).unwrap().to_luma8();
    // upright sheet, 2x2: three cells hold a black page, the bottom right one stays white
    let (sw, sh) = img.dimensions();
    assert!(sh > sw);
    assert!(img.get_pixel(sw / 4, sh / 4)[0] < 50 && img.get_pixel(sw * 3 / 4, sh / 4)[0] < 50 && img.get_pixel(sw / 4, sh * 3 / 4)[0] < 50);
    assert!(img.get_pixel(sw * 3 / 4, sh * 3 / 4)[0] > 200);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn text_files_print_without_libreoffice() {
    let dir = std::env::temp_dir().join(format!("printertui-plaintext-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("notes.txt").to_string_lossy().into_owned();
    // 150 lines, one far longer than a line of paper: three A4 pages
    let mut text: String = (1..=150).map(|i| format!("línea {i}\n")).collect();
    text.push_str(&"x".repeat(300));
    std::fs::write(&txt, &text).unwrap();
    let pdf = printable(&txt, 100, "A4").unwrap();
    assert_eq!(page_count(&pdf), Some(3));
    let doc = lopdf::Document::load(&pdf).unwrap();
    let first = String::from_utf8_lossy(&doc.get_page_content(doc.page_iter().next().unwrap())).into_owned();
    // "línea 1" with the í in WinAnsi (0xED), as pdf-writer's hex string
    assert!(first.contains("<6CED6E65612031> Tj"), "{first}");
    // markup and binary files are left to LibreOffice
    std::fs::write(dir.join("a.html"), "<p>hi</p>").unwrap();
    assert!(plain_text(&dir.join("a.html").to_string_lossy()).is_none());
    assert!(plain_text(&pdf).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn papers_and_photo_paper_come_from_the_printer() {
    let text = |v: &[&str]| v.iter().map(|s| IppValue::Text(s.to_string())).collect::<Vec<_>>();
    // part of an HP Smart Tank's lists
    let attrs: IppAttributes = [
        ("media-supported".to_string(), text(&["na_letter_8.5x11in", "na_legal_8.5x14in", "iso_a4_210x297mm", "iso_a5_148x210mm", "iso_a6_105x148mm", "na_index-4x6_4x6in", "na_5x7_5x7in", "om_small-photo_100x150mm"])),
        ("media-type-supported".to_string(), text(&["stationery", "photographic-glossy", "com.hp-advanced-photo"])),
    ]
    .into();
    let state = PrinterState::from(&attrs);
    assert_eq!(state.papers.as_deref(), Some(&["A4", "Letter", "Legal", "A5", "A6", "4x6", "5x7"][..]));
    assert!(!state.takes("A3") && state.takes("4x6"));
    assert!(state.photo && state.offers(3));
    // a printer that does not say takes every paper, but photo paper is not offered
    let unknown = PrinterState::default();
    assert!(unknown.takes("A3") && !unknown.offers(3) && unknown.offers(2));
    // stepping skips what the printer does not take: A3 (4) on from A5 (3), and back
    assert_eq!(step_to(3, PAPERS.len(), true, |i| state.takes(PAPERS[i])), 5);
    assert_eq!(step_to(5, PAPERS.len(), false, |i| state.takes(PAPERS[i])), 3);
    assert_eq!(step_to(2, QUALITIES.len(), true, |i| unknown.offers(i)), 0);
}

#[test]
fn page_counts_follow_the_file() {
    let dir = std::env::temp_dir().join(format!("printertui-count-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pdf = dir.join("doc.pdf");
    let pdf_str = pdf.to_string_lossy();
    std::fs::copy("test/fisica_3paginas.pdf", &pdf).unwrap();
    assert_eq!(page_count(&pdf_str), Some(3));
    assert_eq!(page_count(&pdf_str), Some(3));
    std::fs::copy("test/one-page.pdf", &pdf).unwrap();
    assert_eq!(page_count(&pdf_str), Some(1));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn scanner_capabilities_from_escl() {
    let xml = r#"<scan:ScannerCapabilities><pwg:MakeAndModel>HP Smart Tank</pwg:MakeAndModel>
<scan:Platen><scan:PlatenInputCaps><scan:SettingProfiles><scan:SettingProfile><scan:SupportedResolutions><scan:DiscreteResolutions>
<scan:DiscreteResolution><scan:XResolution>75</scan:XResolution><scan:YResolution>75</scan:YResolution></scan:DiscreteResolution>
<scan:DiscreteResolution><scan:XResolution>300</scan:XResolution><scan:YResolution>300</scan:YResolution></scan:DiscreteResolution>
<scan:DiscreteResolution><scan:XResolution>600</scan:XResolution><scan:YResolution>600</scan:YResolution></scan:DiscreteResolution>
</scan:DiscreteResolutions></scan:SupportedResolutions></scan:SettingProfile></scan:SettingProfiles></scan:PlatenInputCaps></scan:Platen>
</scan:ScannerCapabilities>"#;
    assert_eq!(escl_caps(xml), ScannerCaps { dpi: vec![300, 600], feeder: false, duplex: false });
    let adf = xml.replace("</scan:ScannerCapabilities>", "<scan:Adf><scan:AdfSimplexInputCaps/><scan:AdfDuplexInputCaps></scan:AdfDuplexInputCaps></scan:Adf></scan:ScannerCapabilities>");
    let caps = escl_caps(&adf);
    assert!(caps.feeder && caps.duplex && caps.offers_source("Duplex") && !caps.offers_dpi(150));
    let range = "<scan:XResolutionRange><scan:Min>100</scan:Min><scan:Max>300</scan:Max></scan:XResolutionRange>";
    assert_eq!(escl_caps(range).dpi, [150, 300]);
    // a scanner that does not say offers everything but both sides
    let unknown = ScannerCaps::unknown();
    assert!(unknown.offers_dpi(600) && unknown.offers_source("Feeder") && !unknown.offers_source("Duplex"));
}

#[test]
fn an_iphone_photo_prints_or_says_what_to_install() {
    // test/photo.heic: 64x48, made with heif-enc; never handed to LibreOffice
    match printable("test/photo.heic", 100, "A4") {
        Ok(pdf) => assert_eq!(page_count(&pdf), Some(1)),
        Err(e) => {
            #[cfg(target_os = "linux")]
            assert!(run("heif-dec", &["--version"]).is_err(), "{e}");
            assert!(e.contains("photo"), "{e}");
        }
    }
}

#[test]
fn a_pdf_with_a_password_says_so() {
    // test/locked.pdf: password "secret"
    let start = std::time::Instant::now();
    let err = printable("test/locked.pdf", 100, "A4").unwrap_err();
    assert!(err.contains("password"), "{err}");
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn a_file_replaced_by_an_older_one_is_not_served_from_the_cache() {
    let dir = std::env::temp_dir().join(format!("printertui-stale-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("notes.txt").to_string_lossy().into_owned();
    std::fs::write(&txt, "one page\n").unwrap();
    assert_eq!(page_count(&printable(&txt, 100, "A4").unwrap()), Some(1));
    // the new version is dated a day earlier, as a file copied with its old date would be
    let text: String = (1..=150).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&txt, text).unwrap();
    let day_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    std::fs::File::options().write(true).open(&txt).unwrap().set_modified(day_ago).unwrap();
    assert_eq!(page_count(&printable(&txt, 100, "A4").unwrap()), Some(3));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn the_temp_folder_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(temp_base()).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
}

#[test]
fn config_with_a_byte_order_mark() {
    assert_eq!(parse_config("\u{feff}printer=Tank\r\nlang=es\n"), [("printer", "Tank"), ("lang", "es")]);
}

#[test]
fn job_id_in_any_language() {
    // what CUPS 2.4's lp says with LANG=es_ES, zh_CN, ru_RU and ja_JP
    for out in ["request id is Smart_Tank-16 (1 file(s))", "la id solicitada es Smart_Tank-16 (1 archivo(s))", "请求 ID 为 Smart_Tank-16 (1 个文件)",
                "id запроса Smart_Tank-16 (1 файл.)", "リクエスト ID は Smart_Tank-16 です (1 個のファイル)"] {
        assert_eq!(job_id(out), Some("Smart_Tank-16"), "{out}");
    }
    // Windows' own answer
    assert_eq!(job_id("request id is 12 (HP)"), Some("12"));
    assert_eq!(job_id("Anfrage-ID ist"), None);
}

#[test]
fn ipp_answer_to_state() {
    // a Get-Printer-Attributes answer: status ok, printer group, then the attributes
    let mut data = vec![1, 1, 0, 0, 0, 0, 0, 1, 0x04];
    let mut attr = |tag: u8, name: &str, value: &[u8]| {
        data.push(tag);
        data.extend((name.len() as u16).to_be_bytes());
        data.extend(name.as_bytes());
        data.extend((value.len() as u16).to_be_bytes());
        data.extend(value);
    };
    attr(0x23, "printer-state", &3i32.to_be_bytes());
    attr(0x44, "printer-state-reasons", b"media-empty-error");
    attr(0x44, "", b"marker-supply-low-warning");
    attr(0x42, "marker-colors", b"#00FFFF");
    attr(0x42, "", b"#000000");
    attr(0x21, "marker-levels", &8i32.to_be_bytes());
    attr(0x21, "", &60i32.to_be_bytes());
    attr(0x21, "marker-low-levels", &2i32.to_be_bytes());
    attr(0x21, "", &2i32.to_be_bytes());
    data.push(0x03);
    let state = PrinterState::from(&parse_ipp(&data).unwrap());
    assert_eq!(state.ink, [(0x00FFFF, 8, true), (0, 60, false)]);
    assert_eq!(state.problems, ["media-empty"]);
    // an error status, or a cut-off answer, is no answer
    assert!(parse_ipp(&[1, 1, 0x04, 0x06, 0, 0, 0, 1, 3]).is_none());
    assert!(parse_ipp(&data[..30]).is_none());
    // Get-Jobs splits each 0x02 job-attributes group cleanly
    let mut jobs = vec![1, 1, 0, 0, 0, 0, 0, 1, 0x02];
    jobs.push(0x21); jobs.extend(6u16.to_be_bytes()); jobs.extend(b"job-id"); jobs.extend(4u16.to_be_bytes()); jobs.extend(1i32.to_be_bytes());
    jobs.push(0x02);
    jobs.push(0x21); jobs.extend(6u16.to_be_bytes()); jobs.extend(b"job-id"); jobs.extend(4u16.to_be_bytes()); jobs.extend(2i32.to_be_bytes());
    jobs.push(0x03);
    let groups = parse_ipp_groups(&jobs).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].1.get("job-id"), Some(&vec![IppValue::Int(1)]));
    assert_eq!(groups[1].1.get("job-id"), Some(&vec![IppValue::Int(2)]));
}

#[test]
fn black_and_white_keeps_text_on_pale_paper() {
    // pale gray paper (200) with darker gray text (150): a fixed 60% cut would blacken the paper
    let img = GrayImage::from_fn(100, 100, |x, _| Luma([if x < 10 { 150 } else { 200 }]));
    let bw = black_and_white(img);
    assert_eq!(bw.get_pixel(5, 5)[0], 0);
    assert_eq!(bw.get_pixel(50, 5)[0], 255);
}

#[test]
fn searchable_pdf_text_layer() {
    let dir = std::env::temp_dir().join(format!("printertui-text-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("p").to_string_lossy().into_owned();
    DynamicImage::ImageLuma8(GrayImage::from_pixel(1200, 300, Luma([255]))).save_with_format(&img, ImageFormat::Png).unwrap();
    let words = vec![
        Word { text: "Hola".into(), x: 50.0, y: 100.0, w: 140.0, h: 60.0 },
        Word { text: "cañón€".into(), x: 210.0, y: 100.0, w: 200.0, h: 60.0 },
        Word { text: "Привет".into(), x: 430.0, y: 100.0, w: 200.0, h: 60.0 },
        Word { text: "你好".into(), x: 650.0, y: 100.0, w: 120.0, h: 60.0 },
        Word { text: "नमस्ते".into(), x: 790.0, y: 100.0, w: 160.0, h: 60.0 },
        Word { text: "বাংলা".into(), x: 970.0, y: 100.0, w: 160.0, h: 60.0 },
    ];
    let pdf = dir.join("out.pdf");
    std::fs::write(&pdf, images_to_pdf(&[img], &[150], &[words]).unwrap()).unwrap();
    assert_eq!(page_count(&pdf.to_string_lossy()), Some(1));
    // pdftotext (poppler) reads every script back, when installed
    if let Ok(text) = run("pdftotext", &["-enc", "UTF-8", &pdf.to_string_lossy(), "-"]) {
        for expected in ["Hola", "cañón€", "Привет", "你好", "नमस्ते", "বাংলা"] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn ipv6_hosts_and_nested_save_folders() {
    assert_eq!(uri_host("ipp://[fe80::1]:631/ipp/print"), Some(("ipp", "[fe80::1]")));
    assert_eq!(uri_host("ipps://[2001:db8::42]/ipp/print"), Some(("ipps", "[2001:db8::42]")));
    assert_eq!(queue_name("[fe80::1]"), "printer_fe80__1");

    let dir = std::env::temp_dir().join(format!("printertui-nested-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pages = scan_pages("dummy", "Color", 150, "A4", "Feeder", true, |i| dir.join(format!("s-{i}")).to_string_lossy().into_owned()).unwrap();
    assert_eq!(pages.len(), 3);
    let nested_out = dir.join("sub/folder/scan").to_string_lossy().into_owned();
    let saved = save_scans(&pages, &nested_out, "PDF", &[150], "en").unwrap();
    assert_eq!(page_count(&saved[0]), Some(3));
    clean_scan_files(&pages);
    assert!(pages.iter().all(|p| !std::path::Path::new(p).exists()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn test_sixel_encode() {
    let px = vec![0u8; 12 * 12];
    let six = sixel_encode(12, 12, &px);
    assert!(six.starts_with("\x1bPq\"1;1;12;12"));
    assert!(six.ends_with("\x1b\\"));
    assert!(six.contains("#0"));
}

#[test]
fn pad_pdf_appends_blank_page() {
    assert_eq!(page_count("test/one-page.pdf"), Some(1));
    let padded = append_blank_page("test/one-page.pdf").unwrap();
    assert_eq!(page_count(&padded), Some(2));
    let doc = lopdf::Document::load(&padded).unwrap();
    assert_eq!(doc.get_pages().len(), 2);

    let count = page_count("test/Examen_practic.pdf").unwrap();
    let padded2 = append_blank_page("test/Examen_practic.pdf").unwrap();
    assert_eq!(page_count(&padded2), Some(count + 1));
}

#[test]
fn prepare_duplex_manages_odd_batches() {
    let dir = std::env::temp_dir().join(format!("printertui-duplex-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("p.png").to_string_lossy().into_owned();
    DynamicImage::ImageLuma8(GrayImage::from_pixel(100, 100, Luma([255]))).save_with_format(&img, ImageFormat::Png).unwrap();
    let pdf7 = dir.join("doc7.pdf");
    std::fs::write(&pdf7, images_to_pdf(&vec![img.clone(); 7], &[100], &[]).unwrap()).unwrap();
    let pdf7_str = pdf7.to_string_lossy().into_owned();

    // 7 pages: odd, should pad with 8th blank page so front and back both have 4 sheets
    let (padded, front, back) = prepare_duplex(&pdf7_str, 7, &[1, 2, 3, 4, 5, 6, 7], 1).unwrap();
    assert_eq!(front, vec![1, 3, 5, 7]);
    assert_eq!(back, vec![2, 4, 6, 8]);
    assert_eq!(page_count(&padded), Some(8));

    // 6 pages: even, should NOT pad
    let pdf6 = dir.join("doc6.pdf");
    std::fs::write(&pdf6, images_to_pdf(&vec![img.clone(); 6], &[100], &[]).unwrap()).unwrap();
    let (same, front6, back6) = prepare_duplex(&pdf6.to_string_lossy(), 6, &[1, 2, 3, 4, 5, 6], 1).unwrap();
    assert_eq!(front6, vec![1, 3, 5]);
    assert_eq!(back6, vec![2, 4, 6]);
    assert_eq!(same, pdf6.to_string_lossy());

    // 1 page: should not pad or create back side
    let (one, front1, back1) = prepare_duplex("test/one-page.pdf", 1, &[1], 1).unwrap();
    assert_eq!(front1, vec![1]);
    assert!(back1.is_empty());
    assert_eq!(one, "test/one-page.pdf");

    // 5 pages, 2 per sheet: 3 sides, odd -> should pad to 4 sides
    let pdf5 = dir.join("doc5.pdf");
    std::fs::write(&pdf5, images_to_pdf(&vec![img; 5], &[100], &[]).unwrap()).unwrap();
    let (padded5, front5, back5) = prepare_duplex(&pdf5.to_string_lossy(), 5, &[1, 2, 3, 4, 5], 2).unwrap();
    assert_eq!(front5, vec![1, 2, 5]);
    assert_eq!(back5, vec![3, 4, 6]);
    assert_eq!(page_count(&padded5), Some(6));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_preview_and_print_prep_never_collide() {
    // one tool at a time, as stop_all's test kills them; the previews need pdftoppm on Linux
    #[cfg(unix)]
    let _one = unix::SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(target_os = "linux")]
    if run("pdftoppm", &["-v"]).is_err() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("printertui-conc-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("notes with space.txt");
    std::fs::write(&txt, "Hello concurrent preview and print!\nLine 2\n").unwrap();
    let txt_str = txt.to_string_lossy().into_owned();

    std::thread::scope(|s| {
        for tid in 0..4 {
            let txt_ref = &txt_str;
            let dir_ref = &dir;
            s.spawn(move || {
                for step in 0..4 {
                    let scale = if (tid + step) % 2 == 0 { 100 } else { 85 };
                    let pdf = printable("test/fisica_3paginas.pdf", scale, "A4").unwrap();
                    assert_eq!(page_count(&pdf), Some(3));
                    let p1 = dir_ref
                        .join(format!("p1-{tid}-{step}.png"))
                        .to_string_lossy()
                        .into_owned();
                    let sheet = dir_ref
                        .join(format!("sheet-{tid}-{step}.png"))
                        .to_string_lossy()
                        .into_owned();
                    render_page(&pdf, 1, &p1).unwrap();
                    sheet_png(std::slice::from_ref(&p1), "A4", 2, &sheet).unwrap();
                    assert!(std::fs::metadata(&sheet).unwrap().len() > 64);

                    if tid % 2 == 0 {
                        let (padded, front, back) =
                            prepare_duplex(&pdf, 3, &[1, 2, 3], 1).unwrap();
                        assert_eq!(front, vec![1, 3]);
                        assert_eq!(back, vec![2, 4]);
                        assert_eq!(page_count(&padded), Some(4));
                    } else {
                        let tpdf = printable(txt_ref, 100, "A4").unwrap();
                        assert_eq!(page_count(&tpdf), Some(1));
                        let tpng = dir_ref
                            .join(format!("txt-{tid}-{step}.png"))
                            .to_string_lossy()
                            .into_owned();
                        render_page(&tpdf, 1, &tpng).unwrap();
                        assert!(std::fs::metadata(&tpng).unwrap().len() > 64);
                    }
                }
            });
        }
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scans_keep_their_own_size_and_transparency_is_paper() {
    let dir = std::env::temp_dir().join(format!("printertui-dpi-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    // a see-through page with a solid red bar
    image::RgbaImage::from_fn(300, 300, |x, _| image::Rgba(if x > 200 { [255, 0, 0, 255] } else { [0; 4] })).save(p("a.png")).unwrap();
    let jpg = image::load_from_memory(&jpeg(&p("a.png")).unwrap().3).unwrap().to_rgb8();
    assert!(jpg.get_pixel(50, 50).0.iter().all(|v| *v > 250), "{:?}", jpg.get_pixel(50, 50));
    assert!(jpg.get_pixel(260, 50)[0] > 240 && jpg.get_pixel(260, 50)[1] < 20);
    // the same pixels scanned at 150 and 300 dpi: two inches and one
    std::fs::write(p("out.pdf"), images_to_pdf(&[p("a.png"), p("a.png")], &[150, 300], &[]).unwrap()).unwrap();
    let doc = lopdf::Document::load(p("out.pdf")).unwrap();
    let widths: Vec<f64> = doc.page_iter().map(|id| page_box(&doc, id).unwrap()[2]).collect();
    assert_eq!(widths, [144.0, 72.0]);
    // CMYK has four components; a comment segment before the frame header is skipped
    assert_eq!(jpeg_components(&[0xFF, 0xD8, 0xFF, 0xFE, 0, 3, 9, 0xFF, 0xFF, 0xC2, 0, 20, 8, 0, 1, 0, 1, 4]), Some(4));
    assert_eq!(jpeg_components(&std::fs::read(p("a.png")).unwrap()), None);
    assert_eq!(jpeg_components(&[0xFF, 0xD8, 0xFF]), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn awkward_files() {
    #[cfg(unix)]
    let _one = unix::SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("printertui-awkward-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    // a damaged PDF that is all text says so instead of printing its source
    std::fs::write(p("bad.pdf"), "%PDF-1.4\nnothing here\n").unwrap();
    assert!(printable(&p("bad.pdf"), 100, "A4").unwrap_err().contains("damaged"));
    // AVIF is known by its first bytes but not decoded here: the system's tools get to try
    std::fs::write(p("p.avif"), b"\0\0\0\x20ftypavif\0\0\0\0").unwrap();
    assert!(printable(&p("p.avif"), 100, "A4").unwrap_err().contains("photo"));
    std::fs::write(p("bom.txt"), "\u{feff}hola").unwrap();
    assert_eq!(plain_text(&p("bom.txt")).as_deref(), Some("hola"));
    // the separator of the File field in a file's name
    std::fs::write(p("a;b.txt"), "x").unwrap();
    assert_eq!(split_files(&p("a;b.txt")), [p("a;b.txt")]);
    assert_eq!(split_files("a.pdf; b.pdf"), ["a.pdf", "b.pdf"]);
    // a page tree whose list of pages is an object of its own
    let mut doc = lopdf::Document::load("test/fisica_3paginas.pdf").unwrap();
    let root = doc.catalog().unwrap().get(b"Pages").unwrap().as_reference().unwrap();
    let kids = doc.get_dictionary(root).unwrap().get(b"Kids").unwrap().clone();
    let kids = doc.add_object(kids);
    doc.get_dictionary_mut(root).unwrap().set("Kids", kids);
    doc.save(p("tree.pdf")).unwrap();
    assert_eq!(page_count(&append_blank_page(&p("tree.pdf")).unwrap()), Some(4));
    // a document with dots in its name, when LibreOffice is there
    if run(&soffice(), &["--version"]).is_ok() {
        std::fs::write(p("Report v1.2.html"), "<p>hi</p>").unwrap();
        assert_eq!(page_count(&printable(&p("Report v1.2.html"), 100, "A4").unwrap()), Some(1));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn powershell_strings_end_where_they_should() {
    assert_eq!(ps_quote("HP Smart Tank"), "'HP Smart Tank'");
    assert_eq!(ps_quote("Ana's \u{2018}a\u{2019} \u{201A}b\u{201B}"), "'Ana''s \u{2018}\u{2018}a\u{2019}\u{2019} \u{201A}\u{201A}b\u{201B}\u{201B}'");
    // text in text, as for the window with administrator rights
    assert_eq!(ps_quote(&ps_quote("\u{2019}")), "'''\u{2019}\u{2019}\u{2019}\u{2019}'''");
}
