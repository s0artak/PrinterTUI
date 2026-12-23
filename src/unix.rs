//! Linux and macOS: CUPS command line tools (lp, lpstat, lpinfo, lpadmin) and SANE.

use crate::*;
use std::process::Command;


/// The user's language from the locale: "es_ES.UTF-8", "C" when unset.
pub fn system_language() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|k| std::env::var(k).ok()).find(|v| !v.is_empty()).unwrap_or_default()
}

/// Printer URI schemes that point at a network printer.
const NETWORK: [&str; 6] = ["ipp", "ipps", "socket", "lpd", "http", "https"];

/// Configured printers, default printer first.
pub fn printers() -> Vec<String> {
    let mut list: Vec<String> = run("lpstat", &["-e"])
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    if let Some(def) = run("lpstat", &["-d"]).ok().and_then(|s| s.rsplit([':', '：']).next().map(|d| d.trim().to_string()))
        && let Some(i) = list.iter().position(|p| *p == def)
    {
        list.swap(0, i);
    }
    list
}

/// Checks whether CUPS itself is missing or stopped ("cups-missing", "cups-stopped").
pub fn backend_problem() -> Option<&'static str> {
    match Command::new("lpstat").arg("-r").env_remove("LC_ALL").env("LC_MESSAGES", "C").output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some("cups-missing"),
        Err(_) => Some("cups-stopped"),
        Ok(o) if !o.status.success() || String::from_utf8_lossy(&o.stdout).contains("not running") => Some("cups-stopped"),
        Ok(_) => None,
    }
}

/// Inspects local CUPS devices (`lpinfo -v` and `lpstat -v`) for the Printer Doctor popup:
/// returns `(service_problem, usb_devices, net_ipp, net_legacy)`.
pub fn doctor_scan() -> crate::DoctorScan {
    let prob = backend_problem();
    if prob.is_some() {
        return (prob, Vec::new(), Vec::new(), Vec::new());
    }
    let configured = run("lpstat", &["-v"]).unwrap_or_default();
    let raw = run(lpinfo(), &["-v"]).unwrap_or_default();
    let (mut usb, mut net_ipp, mut net_legacy) = (Vec::new(), Vec::new(), Vec::new());
    for uri in raw.lines().filter_map(|l| l.split_whitespace().nth(1)) {
        if !uri.contains("://") || configured.contains(uri) {
            continue;
        }
        if uri.starts_with("usb://") {
            usb.push(uri.trim_start_matches("usb://").replace("%20", " "));
        } else if matches!(uri_host(uri), Some(("ipp" | "ipps" | "dnssd", _))) {
            if let Some(pair) = to_ipp(uri) {
                net_ipp.push(pair);
            }
        } else if let Some((scheme, host)) = uri_host(uri)
            && matches!(scheme, "socket" | "lpd" | "smb")
        {
            net_legacy.push(format!("{scheme}://{host}"));
        }
    }
    net_ipp.sort();
    net_ipp.dedup_by(|a, b| a.0 == b.0);
    net_legacy.sort();
    net_legacy.dedup();
    (None, usb, net_ipp, net_legacy)
}

/// Display name for a queue from its `lpoptions -p` output: the description if the user set one
/// (`lpadmin -p QUEUE -D "Name"`), else the model, plus the network address.
pub fn printer_label(queue: &str, lpoptions: &str) -> String {
    let opt = |key| lpoption(lpoptions, key);
    format_printer_label(queue, opt("printer-info").as_deref(), opt("printer-make-and-model").as_deref(), opt("device-uri").as_deref())
}

fn format_printer_label(queue: &str, info: Option<&str>, model: Option<&str>, uri: Option<&str>) -> String {
    let info = info.filter(|i| !i.is_empty() && *i != queue);
    let model = model.filter(|m| !m.is_empty()).map(|m| m.trim_end_matches(" - IPP Everywhere"));
    let name = info.or(model).unwrap_or(queue);
    match uri.and_then(uri_host) {
        Some((scheme, host)) if NETWORK.contains(&scheme) => format!("{name} ({host})"),
        _ => name.to_string(),
    }
}

fn local_cups_attrs(queue: &str, names: &[&str]) -> Option<IppAttributes> {
    if std::env::var_os("CUPS_SERVER").is_some() {
        return None;
    }
    ipp_attributes(&format!("ipp://localhost/printers/{queue}"), None, names).ok()
}

fn ipp_text(attrs: &IppAttributes, key: &str) -> Option<String> {
    match attrs.get(key)?.first()? {
        IppValue::Text(s) => Some(s.clone()),
        IppValue::Int(_) => None,
    }
}

fn ipp_int(attrs: &IppAttributes, key: &str) -> Option<i32> {
    match attrs.get(key)?.first()? {
        IppValue::Int(v) => Some(*v),
        IppValue::Text(_) => None,
    }
}

fn resolve_ipp_uri(uri: &str) -> Option<String> {
    let uri = if uri.starts_with("dnssd://") { bonjour_uri(uri)? } else { uri.to_string() };
    matches!(uri_host(&uri), Some(("ipp" | "ipps" | "http" | "https", _))).then_some(uri)
}

fn printer_ipp_uri(queue: &str) -> Option<String> {
    let raw = local_cups_attrs(queue, &["device-uri"])
        .and_then(|a| ipp_text(&a, "device-uri"))
        .or_else(|| lpoption(&run("lpoptions", &["-p", queue]).ok()?, "device-uri"))?;
    resolve_ipp_uri(&raw)
}

/// One value from `lpoptions -p` output: key=value, key='quoted value' or key=escaped\ value.
fn lpoption(lpoptions: &str, key: &str) -> Option<String> {
    let v = lpoptions.split(&format!(" {key}=")).nth(1).or_else(|| lpoptions.strip_prefix(&format!("{key}=")))?;
    let v = match v.strip_prefix('\'') {
        Some(q) => q.split('\'').next()?,
        None => v.split(' ').next()?,
    };
    Some(v.replace("\\ ", " "))
}

/// The printer's ink and problems: asked over IPP when CUPS reaches it that way (live, and
/// "offline" when it does not answer), else CUPS' copy from its last job.
pub fn printer_state(queue: &str) -> PrinterState {
    // the queue's papers and paper types are what lp can ask for
    let names = ["device-uri", "printer-state", "printer-state-reasons", "marker-colors", "marker-levels", "marker-low-levels", "media-supported", "media-type-supported"];
    let (uri, cached) = match local_cups_attrs(queue, &names) {
        Some(attrs) => (ipp_text(&attrs, "device-uri").unwrap_or_default(), PrinterState::from(&attrs)),
        None => {
            let opts = run("lpoptions", &["-p", queue]).unwrap_or_default();
            (lpoption(&opts, "device-uri").unwrap_or_default(), cups_state(&opts))
        }
    };
    let Some(uri) = resolve_ipp_uri(&uri) else {
        let mut state = cached;
        state.ink_source = InkSource::CupsCache;
        return state;
    };
    match ipp_attributes(&uri, None, &STATE_ATTRIBUTES) {
        Ok(attrs) => {
            let mut state = PrinterState::from(&attrs);
            state.ink_source = InkSource::Ipp;
            (state.papers, state.photo) = (cached.papers, cached.photo);
            state
        }
        Err(_) => {
            let mut state = cached;
            state.ink_source = InkSource::CupsCache;
            state.problems.push("offline".into());
            state
        }
    }
}

/// CUPS keeps the printer's state attributes as queue options: marker-levels=80,100.
fn cups_state(lpoptions: &str) -> PrinterState {
    let attrs = STATE_ATTRIBUTES
        .iter()
        .filter_map(|k| Some((k.to_string(), lpoption(lpoptions, k)?.split(',').map(|v| IppValue::Text(v.to_string())).collect())))
        .collect();
    PrinterState::from(&attrs)
}

pub fn printer_labels(queues: &[String]) -> Vec<String> {
    std::thread::scope(|s| {
        let handles: Vec<_> = queues
            .iter()
            .map(|q| {
                s.spawn(move || {
                    if let Some(attrs) = local_cups_attrs(q, &["printer-info", "printer-make-and-model", "device-uri"]) {
                        format_printer_label(
                            q,
                            ipp_text(&attrs, "printer-info").as_deref(),
                            ipp_text(&attrs, "printer-make-and-model").as_deref(),
                            ipp_text(&attrs, "device-uri").as_deref(),
                        )
                    } else {
                        printer_label(q, &run("lpoptions", &["-p", q]).unwrap_or_default())
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    })
}

/// Sends a job with `lp`, returns its "request id is ..." line.
pub fn submit(job: &Job) -> Result<String, String> {
    let args = lp_args(job);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run("lp", &args)?;
    if let Some(id) = job_id(&out) {
        JOBS.lock().unwrap().push(id.to_string());
    }
    Ok(out)
}

/// True when CUPS says the printer turns the sheet itself, so Double-sided needs no flipping.
pub fn supports_duplex(queue: &str) -> bool {
    run("lpoptions", &["-p", queue, "-l"]).is_ok_and(|list| listing_has_duplex(&list))
}

/// `lpoptions -l` lists a queue's options; a sides (or PPD "Duplex") choice that prints two sides
/// means the printer does it by itself.
fn listing_has_duplex(list: &str) -> bool {
    list.lines().any(|l| {
        let key = l.split(['/', ':']).next().unwrap_or_default().trim().to_ascii_lowercase();
        let l = l.to_ascii_lowercase();
        (key == "sides" || key == "duplex") && (l.contains("two-sided") || l.contains("duplexnotumble") || l.contains("duplextumble"))
    })
}

/// True while the job is still pending, held or printing.
pub fn job_active(id: &str) -> bool {
    run("lpstat", &["-W", "not-completed", "-o"])
        .is_ok_and(|s| s.lines().any(|l| l.split_whitespace().next() == Some(id)))
}

fn completed_pages(attrs: &IppAttributes) -> Option<u32> {
    let imp = ipp_int(attrs, "job-impressions-completed").filter(|&v| v > 0);
    let sheets = ipp_int(attrs, "job-media-sheets-completed");
    imp.or(sheets).map(|v| v.max(0) as u32)
}

fn pick_printer_job<'a>(jobs: &'a [IppAttributes], job_name: Option<&str>) -> Option<&'a IppAttributes> {
    if let Some(name) = job_name.filter(|s| !s.is_empty()) {
        if let Some(m) = jobs.iter().find(|j| ipp_text(j, "job-name").as_deref() == Some(name)) {
            return Some(m);
        }
        return (jobs.len() == 1 && ipp_text(&jobs[0], "job-name").is_none()).then(|| &jobs[0]);
    }
    (jobs.len() == 1).then(|| &jobs[0])
}

/// A job's IPP state (3 pending ... 5 printing, 7 canceled, 8 aborted, 9 completed) and the sheet
/// sides printed so far. Queries the network printer directly while CUPS is printing, because CUPS
/// often leaves `job-impressions-completed` at 0 until the job finishes.
pub fn job_progress(id: &str) -> (i32, u32) {
    let ask = || {
        if std::env::var_os("CUPS_SERVER").is_some() {
            return None;
        }
        let (queue, n) = id.rsplit_once('-')?;
        let attrs = ipp_attributes(
            &format!("ipp://localhost/printers/{queue}"),
            Some(n.parse().ok()?),
            &["job-state", "job-impressions-completed", "job-media-sheets-completed", "job-name"],
        )
        .ok()?;
        let state = ipp_int(&attrs, "job-state")?;
        let cups_done = completed_pages(&attrs).unwrap_or(0);
        if state >= 7 {
            return Some((state, cups_done));
        }
        let printer_done = printer_ipp_uri(queue)
            .and_then(|uri| ipp_jobs(&uri, "not-completed", &["job-state", "job-impressions-completed", "job-media-sheets-completed", "job-name"]).ok())
            .and_then(|jobs| pick_printer_job(&jobs, ipp_text(&attrs, "job-name").as_deref()).and_then(completed_pages));
        Some((state, printer_done.unwrap_or(cups_done)))
    };
    ask().unwrap_or_else(|| (if job_active(id) { 5 } else { 9 }, 0))
}

/// Unfinished jobs on all printers as (job number, "file  size  position") for the queue popup.
/// Falls back to `lpstat` on systems where `lpq` (`cups-bsd`) is not installed.
pub fn queue() -> Vec<(String, String)> {
    if let Ok(out) = run("lpq", &["-a"]) {
        return parse_lpq(&out);
    }
    run("lpstat", &["-W", "not-completed", "-o"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let id = w.next()?;
            let owner = w.next()?;
            let size: u64 = w.next()?.parse().ok()?;
            Some((id.to_string(), format!("{id}  ({owner}, {} KB)", size.div_ceil(1024))))
        })
        .collect()
}

/// `lpq -a` rows: "1st  spartak  8  my file.txt  1024 bytes" (the header and "no entries" are skipped,
/// and localized unit words like "octets", "Bytes" or "字节" are accepted).
pub fn parse_lpq(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let [rank, owner, job, ref file @ .., size, _unit] = w[..] else { return None };
            job.parse::<u32>().ok()?;
            let bytes: u64 = size.parse().ok()?;
            Some((job.to_string(), format!("{}  ({owner}, {} KB, {rank})", file.join(" "), bytes.div_ceil(1024))))
        })
        .collect()
}

pub fn cancel_job(id: &str) -> Result<(), String> {
    run("cancel", &[id]).map(drop)
}

/// lpinfo; Debian and Ubuntu keep it in /usr/sbin, outside a normal user's PATH.
fn lpinfo() -> &'static str {
    if std::path::Path::new("/usr/sbin/lpinfo").exists() { "/usr/sbin/lpinfo" } else { "lpinfo" }
}

/// Network printers found by `lpinfo -v`, as (queue name, IPP uri) ready for `lpadmin -m everywhere`.
pub fn discover() -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = run(lpinfo(), &["-v"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter_map(to_ipp)
        .collect();
    found.sort();
    found.dedup_by(|a, b| a.0 == b.0);
    found
}

fn to_ipp(uri: &str) -> Option<(String, String)> {
    let (scheme, host) = uri_host(uri)?;
    let name = queue_name(host);
    match scheme {
        "ipp" | "ipps" | "dnssd" => Some((name, uri.to_string())),
        // ponytail: assumes the standard IPP Everywhere path; edit the queue with lpadmin if a printer differs
        "socket" | "lpd" => Some((name, format!("ipp://{host}/ipp/print"))),
        _ => None,
    }
}

/// Interactive: sudo may ask for a password, so the terminal must be in normal mode (macOS asks in a dialog).
pub fn add_printer(name: &str, uri: &str) -> Result<(), String> {
    let args = ["lpadmin", "-p", name, "-E", "-v", uri, "-m", "everywhere"];
    // macOS: the app has no terminal for sudo, so the system asks for the password in its own dialog
    #[cfg(target_os = "macos")]
    let status = Command::new("osascript").args(["-e", &admin_script(&args)]).status();
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("sudo").args(args).status();
    if status.map_err(|e| e.to_string())?.success() { Ok(()) } else { Err(format!("lpadmin failed for {uri}")) }
}

/// AppleScript that runs a command as root after the password dialog, each argument quoted for the shell.
#[cfg(any(target_os = "macos", test))]
fn admin_script(args: &[&str]) -> String {
    let quoted: Vec<String> = args.iter().map(|a| format!("quoted form of \"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))).collect();
    format!("do shell script {} with administrator privileges", quoted.join(" & \" \" & "))
}

/// macOS: the system's file dialog (cancelling it picks nothing).
#[cfg(target_os = "macos")]
pub fn pick_files() -> Vec<String> {
    let script = [
        "activate",
        "set picked to choose file with prompt \"PrinterTUI\" with multiple selections allowed",
        "set out to \"\"",
        "repeat with f in picked",
        "set out to out & POSIX path of f & linefeed",
        "end repeat",
        "return out",
    ];
    let args: Vec<&str> = script.iter().flat_map(|l| ["-e", *l]).collect();
    run("osascript", &args).map_or(Vec::new(), |out| lines(&out))
}

/// Opens the first installed terminal file manager as a picker, returns the selected files.
/// Needs the terminal in normal mode.
#[cfg(not(target_os = "macos"))]
pub fn pick_files() -> Vec<String> {
    let out = temp_base().join(format!("pick-{}", std::process::id()));
    let o = out.to_str().unwrap_or_default();
    let pickers: [(&str, Vec<String>); 4] = [
        ("yazi", vec![format!("--chooser-file={o}")]),
        ("lf", vec!["-selection-path".into(), o.into()]),
        ("ranger", vec![format!("--choosefiles={o}")]),
        ("nnn", vec!["-p".into(), o.into()]),
    ];
    for (cmd, args) in pickers {
        if Command::new(cmd).args(&args).status().is_ok() {
            let picked = std::fs::read_to_string(&out).unwrap_or_default();
            let _ = std::fs::remove_file(&out);
            return lines(&picked);
        }
    }
    // fzf draws on the tty and prints the choices on stdout
    Command::new("fzf").arg("-m").stdout(std::process::Stdio::piped()).output()
        .map_or(Vec::new(), |out| lines(&String::from_utf8_lossy(&out.stdout)))
}

/// One path per line (nnn may separate them with NUL).
fn lines(s: &str) -> Vec<String> {
    s.split(['\n', '\0']).filter(|l| !l.is_empty()).map(String::from).collect()
}


pub fn lp_args(job: &Job) -> Vec<String> {
    let mut a = vec![
        "-d".into(), job.printer.clone(),
        "-o".into(), format!("media={}", job.paper),
        "-o".into(), format!("print-color-mode={}", if job.color { "color" } else { "monochrome" }),
    ];
    if job.sides {
        // the paper is always upright here, so the sheet turns over its long edge
        a.extend(["-o".into(), "sides=two-sided-long-edge".into()]);
    }
    if let Some(p) = &job.pages {
        a.extend(["-o".into(), format!("page-ranges={p}")]);
    }
    if job.reverse {
        a.extend(["-o".into(), "outputorder=reverse".into()]);
    }
    if job.copies > 1 {
        a.extend(["-n".into(), job.copies.to_string(), "-o".into(), format!("collate={}", job.collate)]);
    }
    if job.per_sheet > 1 {
        a.extend(["-o".into(), format!("number-up={}", job.per_sheet)]);
    }
    if job.quality != 4 {
        a.extend(["-o".into(), format!("print-quality={}", job.quality.min(5))]);
    }
    if job.quality == PHOTO {
        a.extend(["-o".into(), "media-type=photographic-glossy".into()]);
    }
    a.extend(["--".into(), job.file.clone()]);
    a
}

/// macOS: JavaScript for Automation, which reaches the system's own frameworks (PDFKit, Vision)
/// with nothing to install. `run(argv)` gets `args`; what it returns is the output.
#[cfg(target_os = "macos")]
fn jxa(script: &str, args: &[&str]) -> Result<String, String> {
    let mut all = vec!["-l", "JavaScript", "-e", script];
    all.extend(args);
    run("osascript", &all)
}

/// PDFKit draws page argv[1] of argv[0] at 100 dpi into the PNG argv[2].
#[cfg(target_os = "macos")]
const RENDER_JS: &str = r#"
ObjC.import('PDFKit'); ObjC.import('AppKit');
function run(argv) {
  const doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  if (doc.isNil()) throw new Error('cannot open ' + argv[0]);
  const page = doc.pageAtIndex(Number(argv[1]) - 1);
  if (page.isNil()) throw new Error('no page ' + argv[1]);
  const box = page.boundsForBox(0);
  let w = box.size.width * 100 / 72, h = box.size.height * 100 / 72;
  if (page.rotation % 180 != 0) [w, h] = [h, w];
  const img = page.thumbnailOfSizeForBox($.NSMakeSize(Math.round(w), Math.round(h)), 0);
  const png = $.NSBitmapImageRep.imageRepWithData(img.TIFFRepresentation).representationUsingTypeProperties(4, $({}));
  if (!png.writeToFileAtomically(argv[2], true)) throw new Error('cannot write ' + argv[2]);
}"#;

/// Vision reads the text of each image in argv: one line per text line found, as
/// "image index, x, y, width, height, text" separated by tabs, the box in 0..1 from the bottom left.
#[cfg(target_os = "macos")]
const OCR_JS: &str = r#"
ObjC.import('Vision'); ObjC.import('Foundation');
function run(argv) {
  const out = [];
  argv.forEach((path, n) => {
    const req = $.VNRecognizeTextRequest.alloc.init;
    req.recognitionLevel = 0;
    req.usesLanguageCorrection = true;
    if (req.respondsToSelector('setAutomaticallyDetectsLanguage:')) req.automaticallyDetectsLanguage = true;
    const handler = $.VNImageRequestHandler.alloc.initWithURLOptions($.NSURL.fileURLWithPath(path), $({}));
    if (!handler.performRequestsError($([req]), null)) throw new Error('Vision could not read ' + path);
    const res = req.results;
    for (let i = 0; i < res.count; i++) {
      const obs = res.objectAtIndex(i);
      const top = obs.topCandidates(1);
      if (top.count == 0) continue;
      const b = obs.boundingBox;
      out.push([n, b.origin.x, b.origin.y, b.size.width, b.size.height, top.objectAtIndex(0).string.js.replace(/[\t\n]/g, ' ')].join('\t'));
    }
  });
  return out.join('\n');
}"#;

/// A photo in a format the built-in decoder cannot read (iPhone's HEIC, HEIF, AVIF...) as a JPEG:
/// converted by sips on macOS, and on Linux by libheif, ImageMagick or libvips, whichever is there;
/// None for other files.
pub fn photo_to_jpeg(file: &str) -> Option<Result<String, String>> {
    let ext = std::path::Path::new(file).extension()?.to_string_lossy().to_lowercase();
    if !matches!(ext.as_str(), "heic" | "heif" | "hif" | "avif" | "webp" | "tif" | "tiff" | "gif" | "bmp") {
        return None;
    }
    if !cfg!(target_os = "macos") {
        return Some(work_dir(file).and_then(|dir| {
            let done = dir.join("photo.jpg");
            if done.is_file() {
                return Ok(done.to_string_lossy().into_owned());
            }
            // written aside, so the preview and a print converting it together never read half a photo
            let tmp = unique_tmp(&done, "jpg");
            let out = tmp.to_string_lossy().into_owned();
            let tools: [(&str, &[&str]); 5] = [
                ("heif-dec", &[file, &out]),
                ("heif-convert", &[file, &out]),
                ("magick", &[file, &out]),
                ("convert", &[file, &out]),
                ("vips", &["copy", file, &out]),
            ];
            if tools.into_iter().any(|(tool, args)| run(tool, args).and_then(|_| image_size(&out)).is_ok()) {
                std::fs::rename(&tmp, &done).map_err(|e| format!("{}: {e}", done.display()))?;
                Ok(done.to_string_lossy().into_owned())
            } else {
                let _ = std::fs::remove_file(&tmp);
                Err(format!("{file}: to print this photo, install libheif (heif-dec) or ImageMagick"))
            }
        }));
    }
    Some(work_dir(file).and_then(|dir| {
        // sips can leave an empty file behind (seen on virtual Macs), so the result is checked,
        // and made again as a PNG if it cannot be read
        // under Rosetta (an Intel build on Apple silicon) sips would run as Intel code too, and
        // then cannot decode HEIC: run the native one
        let rosetta = run("sysctl", &["-n", "sysctl.proc_translated"]).is_ok_and(|v| v == "1");
        let sips: &[&str] = if rosetta { &["arch", "-arm64", "sips"] } else { &["sips"] };
        let mut last = String::new();
        for (format, name) in [("jpeg", "photo.jpg"), ("png", "photo.png")] {
            let out = dir.join(name).to_string_lossy().into_owned();
            let args: Vec<&str> = sips[1..].iter().copied().chain(["-s", "format", format, file, "--out", &out]).collect();
            match run(sips[0], &args).and_then(|_| image_size(&out)) {
                Ok(_) => return Ok(out),
                Err(e) => last = e,
            }
        }
        Err(format!("{file}: macOS could not convert the photo ({last})"))
    }))
}

/// One page of a PDF as a PNG for the preview: macOS draws it itself (PDFKit), elsewhere
/// poppler's pdftoppm, which comes with CUPS.
pub fn render_page(pdf: &str, page: u32, png: &str) -> Result<(), String> {
    let tmp = crate::unique_tmp(std::path::Path::new(png), "png");
    let tmp_str = tmp.to_string_lossy();
    #[cfg(target_os = "macos")]
    let res = jxa(RENDER_JS, &[pdf, &page.to_string(), &tmp_str]).map(drop).map_err(|e| format!("Preview: {e}"));
    #[cfg(not(target_os = "macos"))]
    let res = {
        let n = page.to_string();
        let prefix = tmp_str.trim_end_matches(".png");
        run("pdftoppm", &["-f", &n, "-l", &n, "-r", "100", "-png", "-singlefile", pdf, prefix])
            .map(drop)
            .map_err(|e| format!("Preview needs pdftoppm (poppler): {e}"))
    };
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if std::fs::rename(&tmp, png).is_err() {
        let bytes = std::fs::read(&tmp).map_err(|e| format!("{png}: {e}"))?;
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(png, bytes).map_err(|e| format!("{png}: {e}"))?;
    }
    Ok(())
}

/// Hosts of the network printers in CUPS, to try as eSCL scanners.
pub fn printer_hosts() -> Vec<String> {
    let mut hosts: Vec<String> = run("lpstat", &["-v"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let uri = l.rsplit(' ').next()?;
            // printers macOS adds itself have a Bonjour name instead of an address
            let uri = if uri.starts_with("dnssd://") { bonjour_uri(uri)? } else { uri.to_string() };
            let (scheme, host) = uri_host(&uri)?;
            NETWORK.contains(&scheme).then(|| host.to_string())
        })
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// Bonjour names already looked up, and the printer address each has.
static BONJOUR: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The printer address (ipp://HP4A8B2C.local:631/ipp/print) of a Bonjour one
/// (dnssd://Name._ipps._tcp.local./?uuid=...), as macOS adds printers: CUPS' ippfind looks up
/// every printer on the network at once, and the answers are kept.
fn bonjour_uri(uri: &str) -> Option<String> {
    let name = dnssd_name(uri)?;
    let known = |list: &[(String, String)]| list.iter().find(|(n, _)| *n == name).map(|(_, u)| u.clone());
    if let Some(found) = known(&BONJOUR.lock().unwrap()) {
        return Some(found);
    }
    // only the uri's own type: ippfind reads "_ipp._tcp,local." as a subtype that nothing has,
    // and with two types on Linux it often finds nothing within the timeout
    let kind = if uri.contains("._ipps._tcp") { "_ipps._tcp" } else { "_ipp._tcp" };
    let answer = run("ippfind", &["-T", "3", kind, "--exec", "echo", "{service_name}|||{service_uri}", ";"]);
    let mut list = BONJOUR.lock().unwrap();
    list.extend(bonjour_answers(&answer.unwrap_or_default()));
    known(&list)
}

/// The Bonjour service name in a dnssd:// printer address, with its %20-style escapes decoded.
fn dnssd_name(uri: &str) -> Option<String> {
    let service = uri.strip_prefix("dnssd://")?.split(['/', '?']).next()?;
    let name = &service[..service.find("._ipp")?];
    let bytes = name.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], name.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// ippfind's "name|||uri" lines as (name, uri).
fn bonjour_answers(found: &str) -> Vec<(String, String)> {
    found
        .lines()
        .filter_map(|l| l.split_once("|||"))
        .filter(|(_, uri)| uri.contains("://"))
        .map(|(name, uri)| (name.to_string(), uri.trim().to_string()))
        .collect()
}

/// SANE devices as (device, "vendor model").
pub fn local_scanners() -> Vec<(String, String)> {
    let sane = run("scanimage", &["-f", "%d\t%v %m%n"]).unwrap_or_default();
    sane.lines().filter_map(|l| l.split_once('\t')).map(|(d, v)| (d.to_string(), v.to_string())).collect()
}

pub fn scan_local(device: &str, mode: &str, dpi: u32, out: &str, source: &str) -> Result<(), String> {
    scanimage(device, mode, dpi, source, &["-o", out])
}

/// Scans the whole stack in the feeder, both sides with "Duplex"; `out_for(i)` is each page's path.
pub fn scan_stack(device: &str, mode: &str, dpi: u32, source: &str, mut out_for: impl FnMut(usize) -> String) -> Result<Vec<String>, String> {
    let first = out_for(0);
    // scanimage numbers the files itself, from a printf pattern
    let res = scanimage(device, mode, dpi, source, &[&format!("--batch={}.batch%d", first.replace('%', "%%"))]);
    let mut pages = Vec::new();
    while std::fs::exists(format!("{first}.batch{}", pages.len() + 1)).unwrap_or(false) {
        let path = out_for(pages.len());
        std::fs::rename(format!("{first}.batch{}", pages.len() + 1), &path).map_err(|e| format!("{path}: {e}"))?;
        pages.push(path);
    }
    // pages read before a jam are kept
    if pages.is_empty() { Err(res.err().unwrap_or_else(|| "The document feeder is empty".into())) } else { Ok(pages) }
}

fn scanimage(device: &str, mode: &str, dpi: u32, source: &str, output: &[&str]) -> Result<(), String> {
    let dpi = dpi.to_string();
    let mut args: Vec<String> =
        vec!["-d".into(), device.into(), "--mode".into(), mode.into(), "--resolution".into(), dpi];
    // the feeder has a name of its own ("ADF", "ADF Duplex", "Automatic Document Feeder"...);
    // the glass is what scanimage uses when no source is given
    if source != "Flatbed" {
        let help = run("scanimage", &["-d", device, "--help"])?;
        let adf = adf_source(&help, source == "Duplex").ok_or("This scanner has no document feeder")?;
        args.extend(["--source".into(), adf]);
    }
    args.push("--format=png".into());
    let args: Vec<&str> = args.iter().map(String::as_str).chain(output.iter().copied()).collect();
    run("scanimage", &args).map(drop)
}

/// The values of an option in `scanimage --help`: "75|150|300dpi" in "    --resolution 75|150|300dpi [150]".
fn sane_option<'a>(help: &'a str, name: &str) -> Option<&'a str> {
    let rest = help.lines().map(str::trim_start).find_map(|l| l.strip_prefix(name)?.strip_prefix([' ', '=']))?;
    Some(rest.split(" [").next().unwrap_or(rest).trim())
}

/// The first feeder source in `scanimage --help`, e.g. "ADF Front" in
/// "    --source Auto|ADF Front|ADF Back|Flatbed [Auto]"; backends name it "ADF", "ADF Duplex"
/// or "Automatic Document Feeder". `duplex` asks for the one that reads both sides.
fn adf_source(help: &str, duplex: bool) -> Option<String> {
    sane_option(help, "--source")?.split('|').map(str::trim).find(|c| {
        let c = c.to_ascii_uppercase();
        (c.contains("ADF") || c.contains("FEEDER")) && c.contains("DUPLEX") == duplex
    }).map(String::from)
}

/// What a SANE scanner can do, from `scanimage --help`.
pub fn local_scanner_caps(device: &str) -> Option<ScannerCaps> {
    Some(sane_caps(&run("scanimage", &["-d", device, "--help"]).ok()?))
}

fn sane_caps(help: &str) -> ScannerCaps {
    // "75|150|300|600dpi" or "50..1200dpi (in steps of 1)"
    let res = sane_option(help, "--resolution").unwrap_or_default();
    let res = res.split("dpi").next().unwrap_or_default();
    let dpi = match res.split_once("..") {
        Some((min, max)) => dpi_between(min.trim().parse().unwrap_or(0), max.trim().parse().unwrap_or(0)),
        None => res.split('|').filter_map(|d| d.trim().parse().ok()).filter(|d| SCAN_DPI.contains(d)).collect(),
    };
    ScannerCaps { dpi, feeder: adf_source(help, false).is_some(), duplex: adf_source(help, true).is_some() }
}

/// Stops running tools, their children first (e.g. LibreOffice's soffice.bin) so none are left orphaned.
pub fn kill_tree(pids: &[u32]) {
    let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
    let _ = Command::new("pkill").args(["-TERM", "-P", &pids.join(",")]).status();
    let _ = Command::new("kill").arg("-TERM").args(&pids).status();
}

/// LibreOffice; macOS does not put it on the PATH.
pub fn soffice() -> String {
    if cfg!(target_os = "macos") { "/Applications/LibreOffice.app/Contents/MacOS/soffice" } else { "libreoffice" }.into()
}

/// Local time for file names: 2026-09-26_154200.
pub fn timestamp() -> String {
    run("date", &["+%Y-%m-%d_%H%M%S"]).unwrap_or_default()
}

/// Searchable PDF: on macOS the system's text recognition (Vision), else tesseract, lays the
/// recognised text invisibly over each page image. `lang` is the app's language.
pub fn ocr_pdf(pages: &[String], out: &str, dpi: &[u32], lang: &str) -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    if let Ok(words) = vision_words(pages) {
        let path = format!("{out}.pdf");
        std::fs::write(&path, images_to_pdf(pages, dpi, &words)?).map_err(|e| format!("{path}: {e}"))?;
        return Ok(vec![path]);
    }
    tesseract_pdf(pages, out, dpi, lang)
}

/// The text lines Vision finds on each page, with their boxes in the image's pixels.
#[cfg(target_os = "macos")]
fn vision_words(pages: &[String]) -> Result<Vec<Vec<Word>>, String> {
    let args: Vec<&str> = pages.iter().map(String::as_str).collect();
    let found = jxa(OCR_JS, &args)?;
    let sizes = pages.iter().map(|p| image_size(p)).collect::<Result<Vec<_>, _>>()?;
    let mut words: Vec<Vec<Word>> = pages.iter().map(|_| Vec::new()).collect();
    for line in found.lines() {
        let f: Vec<&str> = line.splitn(6, '\t').collect();
        let [n, x, y, w, h, text] = f[..] else { continue };
        let (Ok(n), Ok(x), Ok(y), Ok(w), Ok(h)) = (n.parse::<usize>(), x.parse::<f32>(), y.parse::<f32>(), w.parse::<f32>(), h.parse::<f32>()) else { continue };
        let Some(&(iw, ih)) = sizes.get(n) else { continue };
        let (iw, ih) = (iw as f32, ih as f32);
        // Vision's boxes start at the bottom left; images at the top left
        words[n].push(Word { text: text.to_string(), x: x * iw, y: (1.0 - y - h) * ih, w: w * iw, h: h * ih });
    }
    Ok(words)
}

// ponytail: tesseract takes one resolution, so pages scanned at another come out larger or smaller; one run per page if it matters
fn tesseract_pdf(pages: &[String], out: &str, dpi: &[u32], lang: &str) -> Result<Vec<String>, String> {
    let langs = run("tesseract", &["--list-langs"]).map_err(|_| "Searchable PDF needs tesseract (and tesseract-data-<language>)")?;
    let installed: Vec<&str> = langs.lines().skip(1).filter(|l| *l != "osd").collect();
    let langs = ocr_langs(&installed, lang);
    let tmp = temp_base().join(format!("ocr-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    // JPEG copies keep the PDF small (tesseract embeds the images as they are), and a list file
    // with one image per line makes tesseract write all pages into one PDF
    let res = pages
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let jpg = tmp.join(format!("{i}.jpg")).to_string_lossy().into_owned();
            std::fs::write(&jpg, jpeg(p)?.3).map_err(|e| e.to_string()).map(|_| jpg)
        })
        .collect::<Result<Vec<_>, _>>()
        .and_then(|jpgs| {
            let list = tmp.join("pages.txt");
            std::fs::write(&list, jpgs.join("\n")).map_err(|e| e.to_string())?;
            run("tesseract", &[&list.to_string_lossy(), out, "--dpi", &dpi.first().unwrap_or(&300).to_string(), "-l", &langs.join("+"), "pdf"])
        });
    let _ = std::fs::remove_dir_all(&tmp);
    res.map(|_| vec![format!("{out}.pdf")])
}

/// Tesseract's name for the app's language, or None for languages it has no code for.
fn tesseract_code(lang: &str) -> Option<&'static str> {
    let code = lang.get(..2)?.to_ascii_lowercase();
    Some(match code.as_str() {
        "en" => "eng",
        "zh" => "chi_sim",
        "hi" => "hin",
        "es" => "spa",
        "ar" => "ara",
        "fr" => "fra",
        "bn" => "ben",
        "pt" => "por",
        "ru" => "rus",
        "id" => "ind",
        _ => return None,
    })
}

/// The languages to read: the app's own when it is installed, every installed one otherwise.
fn ocr_langs<'a>(installed: &'a [&'a str], lang: &str) -> Vec<&'a str> {
    match tesseract_code(lang).filter(|c| installed.contains(c)) {
        Some(code) => vec![code],
        None => installed.to_vec(),
    }
}

#[test]
fn cups_copy_of_the_state() {
    let out = "device-uri=usb://x marker-colors=#00FFFF,#000000 marker-levels=80,-1 marker-low-levels=2,2 \
               marker-names='cyan\\ ink,black\\ ink' printer-info=Tank printer-state=5 printer-state-reasons=media-jam-error";
    let state = cups_state(out);
    assert_eq!(state.ink, [(0x00FFFF, 80, false), (0, -1, false)]);
    assert_eq!(state.problems, ["media-jam", "stopped"]);
    assert_eq!(printer_label("q", out), "Tank");
    assert_eq!(format_printer_label("q", Some(""), Some(""), None), "q");
    assert_eq!(format_printer_label("q", Some("q"), Some("HP - IPP Everywhere"), Some("ipp://10.0.0.2/ipp/print")), "HP (10.0.0.2)");
    assert_eq!(cups_state("printer-info=x"), PrinterState::default());
}

#[test]
fn duplex_is_read_from_the_queue_options() {
    // CUPS' listing for a driverless printer, and one with a plain PPD
    assert!(listing_has_duplex("PageSize/Media Size: A4\nsides/Sides: one-sided *two-sided-long-edge\n"));
    assert!(listing_has_duplex("Duplex/2-Sided Printing: None *DuplexNoTumble DuplexTumble"));
    assert!(!listing_has_duplex("sides/Sides: one-sided"));
    assert!(!listing_has_duplex("PageSize/Media Size: A4"));
    let job = Job {
        printer: "q".into(), file: "f".into(), color: false, sides: true, paper: "A4",
        pages: None, reverse: false, copies: 1, collate: true, per_sheet: 1, quality: 5,
    };
    assert!(lp_args(&job).contains(&"sides=two-sided-long-edge".to_string()));
    assert!(lp_args(&job).contains(&"print-quality=5".to_string()));
    assert!(!lp_args(&Job { quality: 4, ..job.clone() }).iter().any(|a| a.starts_with("print-quality")));
    let photo = lp_args(&Job { quality: PHOTO, paper: "4x6", ..job });
    assert!(photo.contains(&"print-quality=5".to_string()) && photo.contains(&"media-type=photographic-glossy".to_string()));
    assert!(photo.contains(&"media=4x6".to_string()));
}

#[test]
fn the_feeder_source_comes_from_scanimage() {
    let help = "Options:\n    --mode Color|Gray [Color]\n    --source Auto|ADF Front|ADF Back|Flatbed [Auto]\n";
    assert_eq!(adf_source(help, false).as_deref(), Some("ADF Front"));
    // other names backends use, and scanners with no feeder
    assert_eq!(adf_source("    --source Flatbed|Automatic Document Feeder [Flatbed]", false).as_deref(), Some("Automatic Document Feeder"));
    assert_eq!(adf_source("    --source=Flatbed|Transparency Adapter [Flatbed]", false), None);
    assert_eq!(adf_source("Options:\n    --mode Color|Gray", false), None);
    // a feeder that reads both sides, and what scanimage says of resolutions
    let caps = sane_caps("    --resolution 75|150|300|600|1200dpi [150]\n    --source Flatbed|ADF|ADF Duplex [Flatbed]\n");
    assert_eq!(caps, ScannerCaps { dpi: vec![150, 300, 600], feeder: true, duplex: true });
    assert_eq!(adf_source("    --source Flatbed|ADF|ADF Duplex [Flatbed]", true).as_deref(), Some("ADF Duplex"));
    let caps = sane_caps("    --resolution 1..300dpi (in steps of 1) [50]\n    --source Flatbed [Flatbed]\n");
    assert_eq!(caps, ScannerCaps { dpi: vec![150, 300], feeder: false, duplex: false });
}

#[test]
fn job_progress_picks_matching_printer_job_and_sheet_fallback() {
    let job_a: IppAttributes = [
        ("job-name".into(), vec![IppValue::Text("a.pdf".into())]),
        ("job-impressions-completed".into(), vec![IppValue::Int(0)]),
        ("job-media-sheets-completed".into(), vec![IppValue::Int(3)]),
    ]
    .into();
    let job_b: IppAttributes = [
        ("job-name".into(), vec![IppValue::Text("b.pdf".into())]),
        ("job-impressions-completed".into(), vec![IppValue::Int(2)]),
    ]
    .into();
    let jobs = [job_a.clone(), job_b.clone()];
    let matched = pick_printer_job(&jobs, Some("b.pdf")).unwrap();
    assert_eq!(completed_pages(matched), Some(2));
    assert_eq!(completed_pages(&job_a), Some(3));
    assert!(pick_printer_job(&[job_b], Some("other.pdf")).is_none());
}

#[test]
fn ocr_reads_in_the_apps_language() {
    assert_eq!(tesseract_code("es"), Some("spa"));
    assert_eq!(tesseract_code("zh"), Some("chi_sim"));
    assert_eq!(tesseract_code("de"), None);
    let installed = ["eng", "spa", "deu"];
    // the app's language when tesseract has it; all of them when it has not
    assert_eq!(ocr_langs(&installed, "es"), ["spa"]);
    assert_eq!(ocr_langs(&installed, "fr"), installed);
    assert_eq!(ocr_langs(&installed, "de"), installed);
}

/// PDFKit draws a page, and Vision reads back the text on it.
#[cfg(target_os = "macos")]
#[test]
fn macos_draws_and_reads_pages() {
    let _one = SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("printertui-macos-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("hello.txt").to_string_lossy().into_owned();
    std::fs::write(&txt, "HELLO PRINTER\n\nsecond page follows\n").unwrap();
    let pdf = printable(&txt, 100, "A4").unwrap();
    let png = dir.join("page.png").to_string_lossy().into_owned();
    render_page(&pdf, 1, &png).unwrap();
    let (w, h) = image_size(&png).unwrap();
    // A4 at 100 dpi
    assert!((820..=830).contains(&w) && (1165..=1175).contains(&h), "{w}x{h}");
    let words = vision_words(std::slice::from_ref(&png)).unwrap();
    let text: Vec<&str> = words[0].iter().map(|w| w.text.as_str()).collect();
    assert!(text.iter().any(|t| t.contains("HELLO PRINTER")), "{text:?}");
    // the box is near the top left of the page, where the text is
    let first = words[0].iter().find(|w| w.text.contains("HELLO")).unwrap();
    assert!(first.x < w as f32 / 3.0 && first.y < h as f32 / 5.0, "{} {}", first.x, first.y);
    let searchable = ocr_pdf(&[png], &dir.join("out").to_string_lossy(), &[100], "en").unwrap().remove(0);
    assert_eq!(page_count(&searchable), Some(1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An iPhone photo (HEIC) prints as a photo.
#[cfg(target_os = "macos")]
#[test]
fn macos_prints_heic_photos() {
    let _one = SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("printertui-heic-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("photo.png").to_string_lossy().into_owned();
    image::RgbImage::from_fn(400, 300, |x, _| image::Rgb([(x % 256) as u8, 90, 200])).save(&png).unwrap();
    let heic = dir.join("IMG_0001.HEIC").to_string_lossy().into_owned();
    run("sips", &["-s", "format", "heic", &png, "--out", &heic]).unwrap();
    let pdf = printable(&heic, 100, "A4").unwrap();
    assert_eq!(page_count(&pdf), Some(1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Printers macOS adds itself: their Bonjour name, and the address ippfind finds for it.
#[test]
fn bonjour_printers() {
    let uri = "dnssd://HP%20Smart%20Tank%205100%20series%20%5B4A8B2C%5D._ipps._tcp.local./?uuid=1234";
    assert_eq!(dnssd_name(uri).as_deref(), Some("HP Smart Tank 5100 series [4A8B2C]"));
    assert_eq!(dnssd_name("ipp://192.168.1.46/ipp/print"), None);
    let found = "HP Smart Tank 5100 series [4A8B2C]|||ipps://HP4A8B2C.local:631/ipp/print\nbroken line\nx|||nothing";
    let answers = bonjour_answers(found);
    assert_eq!(answers, [("HP Smart Tank 5100 series [4A8B2C]".to_string(), "ipps://HP4A8B2C.local:631/ipp/print".to_string())]);
    assert_eq!(uri_host(&answers[0].1), Some(("ipps", "HP4A8B2C.local")));
}

#[test]
fn lpq_rows() {
    let out = "Rank    Owner   Job     File(s)                         Total Size\n\
               active  ana     12      my report.pdf                   20480 bytes\n\
               1er     jean    13      facture.pdf                     4096 octets\n\
               no entries";
    assert_eq!(
        parse_lpq(out),
        [
            ("12".to_string(), "my report.pdf  (ana, 20 KB, active)".to_string()),
            ("13".to_string(), "facture.pdf  (jean, 4 KB, 1er)".to_string()),
        ]
    );
}

/// Tests that spawn tools run one at a time, since `stop_all` kills every running tool.
#[cfg(test)]
pub(crate) static SPAWNS: Mutex<()> = Mutex::new(());

#[test]
fn stop_all_kills_tools_and_their_children() {
    let _one = SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    // a sleep of its own, so one left by another run is not mistaken for it
    let secs = format!("30.{}", std::process::id());
    let script = format!("sleep {secs} & wait");
    let t = std::thread::spawn(move || run("sh", &["-c", &script]));
    // until the shell is running and has started its sleep (slow machines take a while)
    let pattern = format!("^sleep {secs}$");
    let sleeping = || !Command::new("pgrep").args(["-f", &pattern]).output().unwrap().stdout.is_empty();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while (crate::CHILDREN.lock().unwrap().is_empty() || !sleeping()) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let start = std::time::Instant::now();
    stop_all();
    let _ = t.join();
    assert!(start.elapsed().as_secs() < 5);
    assert!(!sleeping());
}

#[test]
fn ocr_pdf_has_text() {
    let _one = SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    // the test page is drawn with ImageMagick, which the app itself no longer needs
    if run("tesseract", &["--version"]).is_err() || run("magick", &["--version"]).is_err() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("printertui-ocr-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (img, out) = (dir.join("p.png").to_string_lossy().into_owned(), dir.join("out").to_string_lossy().into_owned());
    run("magick", &["-size", "1200x300", "xc:white", "-pointsize", "72", "-annotate", "+50+180", "Hello printer", &img]).unwrap();
    let pdf = save_scans(&[img], &out, "OCR", &[150], "en").unwrap().remove(0);
    let text = run("pdftotext", &[&pdf, "-"]).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(text.contains("Hello printer"), "{text}");
}

#[test]
fn the_password_dialog_gets_every_argument_quoted() {
    let script = admin_script(&["lpadmin", "-p", "a\"b\\c"]);
    assert_eq!(
        script,
        r#"do shell script quoted form of "lpadmin" & " " & quoted form of "-p" & " " & quoted form of "a\"b\\c" with administrator privileges"#
    );
}

/// SANE's own test scanner has a feeder with ten pages.
#[test]
fn the_feeder_is_read_in_one_go() {
    let _one = SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("printertui-feeder-%d-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    if std::env::var_os("SANE_CONFIG_DIR").is_none() {
        // again in a process where SANE has only that scanner: looking for real ones takes seconds
        std::fs::write(dir.join("dll.conf"), "test\n").unwrap();
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "unix::the_feeder_is_read_in_one_go"]).env("SANE_CONFIG_DIR", &dir).output().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    if run("scanimage", &["-d", "test", "--help"]).is_err() {
        return;
    }
    let pages = scan_pages("test", "Gray", 150, "A4", "Feeder", true, |i| dir.join(format!("page-{i}")).to_string_lossy().into_owned()).unwrap();
    assert_eq!(pages.len(), 10);
    assert!(pages.iter().all(|p| image_size(p).is_ok()));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 10);
    std::fs::remove_dir_all(&dir).unwrap();
}
