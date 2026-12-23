#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod i18n;
mod pet;
mod sound;

#[cfg(any(target_os = "windows", target_os = "macos", test))]
mod gui;

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn main() -> eframe::Result {
    gui::main()
}

#[cfg(target_os = "linux")]
mod tui {

use crate::i18n::{extra, fill, t};
use crate::pet::{theme, Act, Mood, Work, ACCENT, RED, WHITE, YELLOW};
use crate::sound::Sound;
use crate::{i18n, pet, sound};
use printertui::*;
use ratatui::{
    crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::{Alignment, Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use std::cell::Cell;
use std::io::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Result of a background task, applied to the app on the UI thread.
type Done = Box<dyn FnOnce(&mut App) + Send>;

/// Rows of the Print, Scan and Settings forms.
const ROWS: usize = 14;
const SCAN_ROWS: usize = 11;
const SETTINGS_ROWS: usize = 6;
/// The last files printed kept for the File row's h/l.
const RECENT: usize = 5;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Print,
    Scan,
    Settings,
}

const TABS: [Tab; 3] = [Tab::Print, Tab::Scan, Tab::Settings];

// Settings rows
const LANG: usize = 0;
const THEME: usize = 1;
const VOLUME: usize = 2;
const MASCOT: usize = 3;
const GRAPHICS: usize = 4;
const FOLDER: usize = 5;
/// Image preview choices as the settings file names them.
const GRAPHICS_PREFS: [&str; 4] = ["auto", "kitty", "sixel", "blocks"];
const DUMMY_QUEUE: &str = "printertui-demo";
const DUMMY_SCANNER: &str = "dummy";
const FILE: usize = 1;
const PAGES: usize = 5;
const SCALE: usize = 9;
const QUALITY: usize = 10;
const PRINT: usize = 11;
const ADD: usize = 12;
const QUEUE: usize = 13;

const SAVE_AS: usize = 5;
const SCAN: usize = 6;
const PAGE: usize = 7;
const SAVE: usize = 8;
const COPY: usize = 9;
const DISCARD: usize = 10;

/// A scanned page: edits are always applied to the original scan.
struct ScannedPage {
    orig: String,
    /// The original, or the edited copy once `rot` / `filter` are applied.
    file: String,
    /// What it was scanned at, whatever the Resolution row says by the time it is saved.
    dpi: u32,
    rot: u16,
    filter: usize,
    keep: bool,
    thumb: Thumb,
}

/// What the Print tab preview shows: the n-th sheet side of one of the files as it will print.
#[derive(Clone, PartialEq)]
struct ViewKey {
    file: String,
    pages: String,
    scale: u32,
    paper: &'static str,
    per_sheet: u32,
    idx: usize,
}

/// A rendered Print tab preview sheet side.
struct PrintView {
    png: String,
    thumb: Thumb,
    /// Which sheet side, and how many there are.
    idx: usize,
    count: usize,
    title: String,
}

/// A print job kept only in memory while `--dummy` is running.
struct DummyJob {
    id: String,
    description: String,
    sides: u32,
    started: Instant,
    cancelled: bool,
}

impl DummyJob {
    fn duration(&self) -> Duration {
        Duration::from_millis((2_000 + u64::from(self.sides) * 500).min(12_000))
    }

    fn progress(&self) -> u32 {
        (u128::from(self.sides) * self.started.elapsed().as_millis() / self.duration().as_millis()).min(u128::from(self.sides)) as u32
    }

    fn active(&self) -> bool {
        !self.cancelled && self.started.elapsed() < self.duration()
    }
}

enum Mode {
    Main,
    /// Editing the selected text field (vim-style, entered with `i`).
    Insert,
    Pick(Vec<(String, String)>, ListState),
    /// Typing a printer's address when none were found on the network.
    Address(String),
    /// Page selector: one checkbox per page of the first file, with optional visual-select anchor.
    Pages { on: Vec<bool>, state: ListState, visual: Option<usize> },
    /// Manual duplex: `job` is the front job while it is still printing, `steps` the flip
    /// instructions shown after it, `back` the back-side job and its page count, `files[next..]`
    /// the files still to print, `use_range` whether `app.pages` applies, and `auto_at` when
    /// Hit & Run mode should send the back side automatically.
    Flip { job: Option<String>, steps: String, back: (Job, usize), files: Vec<String>, next: usize, use_range: bool, auto_at: Option<Instant> },
    /// Print queue popup: (job number, description), refreshed every second.
    Queue(Vec<(String, String)>, ListState),
    /// Printer Doctor diagnostic popup (`?`).
    Doctor(String),
}

struct App {
    /// Uses only the in-memory fake printer and never calls a print or scan backend.
    dummy: bool,
    dummy_jobs: Vec<DummyJob>,
    dummy_next_job: u32,
    backend: Option<&'static str>,
    printers: Vec<String>,
    labels: Vec<String>,
    printer_pref: String,
    loading: Option<mpsc::Receiver<Done>>,
    /// The last known state of a printer (by queue), the check running, and when it started.
    state: Option<(String, PrinterState)>,
    checking: Option<mpsc::Receiver<Done>>,
    /// What the selected scanner can do, and the question while it is asked.
    scan_caps: Option<(String, ScannerCaps)>,
    asking_scanner: Option<mpsc::Receiver<Done>>,
    polling: Option<mpsc::Receiver<Done>>,
    checked: Instant,
    printer: usize,
    file: String,
    /// Files that printed, most recent first (the File row's h/l).
    recent: Vec<String>,
    color: bool,
    duplex: bool,
    hit_and_run: bool,
    reverse_back: bool,
    /// One-sided: last page (and file) first, for printers that stack the pages face up.
    reverse: bool,
    pages: String,
    paper: usize,
    copies: u32,
    per_sheet: usize,
    scale: usize,
    /// Index in QUALITIES.
    quality: usize,
    tab: Tab,
    /// Index in pet::THEMES.
    theme: usize,
    mascot: bool,
    /// Index in GRAPHICS_PREFS.
    graphics_pref: usize,
    /// Where scans are saved by default; empty for ~/Documents.
    scan_folder: String,
    /// Print tab preview for its key (or why there is none), the render running, and the file and page asked for.
    view: Option<(ViewKey, Result<PrintView, String>)>,
    viewing: Option<(ViewKey, mpsc::Receiver<Done>)>,
    view_file: usize,
    view_page: usize,
    /// None until the Scan tab is first opened (discovery takes a few seconds).
    scanners: Option<Vec<(String, String)>>,
    scanner: usize,
    scanner_pref: String,
    scan_source: usize,
    scan_mode: usize,
    scan_dpi: usize,
    scan_format: usize,
    save_as: String,
    scans: Vec<ScannedPage>,
    /// The pages of the last Discard, brought back with `u` while none are left.
    discarded: Vec<ScannedPage>,
    /// The last page deleted and where it was, for `u`; its files stay until the next delete.
    deleted: Option<(usize, ScannedPage)>,
    /// Page shown in the preview and edited by the Page row.
    cur: usize,
    /// Slow work (scanning, converting, discovery) runs in a thread so the UI keeps drawing.
    busy: Option<(String, mpsc::Receiver<Done>)>,
    /// A scan is running (the printer shows its scan light).
    scanning: bool,
    /// Redraw the whole screen: another language can leave letters of different widths behind.
    clear: bool,
    /// Language from the settings ("es"), empty to follow the system's.
    lang: String,
    /// Page rotate/filter re-render, apart from `busy` so pages can be edited while the next one scans.
    editing: Option<mpsc::Receiver<Done>>,
    /// Graphics protocol supported by the terminal: Kitty, Sixel, or None.
    graphics: Graphics,
    /// Size of the preview panel at the last draw, and the image sent to the terminal for it.
    preview_area: Cell<ratatui::layout::Rect>,
    /// Where the form and the open popup were drawn, to map mouse clicks to rows.
    form_area: Cell<ratatui::layout::Rect>,
    popup_area: Cell<ratatui::layout::Rect>,
    sent: Option<(String, u16, u16)>,
    started: Instant,
    last_poll: Instant,
    sel: usize,
    cursor: usize,
    status: String,
    /// The status the printer last reacted to (an error jams it).
    heard: String,
    /// What the printer is doing.
    act: Act,
    /// Jobs being printed, as (job id, sheet sides, sides printed so far).
    printing: Vec<(String, u32, u32)>,
    /// q or Esc was pressed once while printing: the next one quits.
    quit_armed: bool,
    mode: Mode,
}

pub fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("printertui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let dummy = args.iter().any(|a| a == "--dummy");
    if args.iter().any(|a| a == "--print") && !dummy {
        return print_files(&args);
    }
    // the files to print, `;`-separated like the File field
    let file = args.iter().filter(|a| !a.starts_with('-')).cloned().collect::<Vec<_>>().join("; ");
    let mut app = new_app(args.iter().any(|a| a == "--scan"), file, dummy);
    if args.iter().any(|a| a == "--hit-and-run") {
        app.duplex = true;
        app.hit_and_run = true;
    }
    app.save_as = default_scan_name(&app.scan_folder);
    if dummy {
        app.status = extra().demo_status.into();
    }
    sound::play(Sound::Boot);
    if !dummy {
        app.load_printers();
    }
    // Optional preview testing hook when PRINTERTUI_PRELOAD_SCAN is set
    if app.tab == Tab::Scan && !dummy && std::env::var_os("PRINTERTUI_PRELOAD_SCAN").is_some() {
        let dir = temp_base().join("scan");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut paths: Vec<_> = rd
                .flatten()
                .filter(|e| {
                    let n = e.file_name();
                    let s = n.to_string_lossy();
                    // scans have no extension; edited copies and previews are .png
                    s.starts_with("page-") && !s.contains('.')
                })
                .collect();
            paths.sort_by_key(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.file_name()));
            if let Some(entry) = paths.last() {
                let path = entry.path().to_string_lossy().into_owned();
                if let Ok(thumb) = thumbnail(&path) {
                    app.scans.push(ScannedPage { orig: path.clone(), file: path, dpi: SCAN_DPI[app.scan_dpi], rot: 0, filter: 0, keep: true, thumb });
                    app.status = t().loaded_last.into();
                }
            }
        }
    }

    run_app(&mut app)
}

fn run_app(app: &mut App) -> std::io::Result<()> {
    let mut term = init();
    let res = run(&mut term, app);
    if let (Graphics::Kitty(tmux), Some(_)) = (app.graphics, &app.sent) {
        emit(&kitty(&format!("a=d,d=I,i={},q=2", image_id()), "", tmux));
    }
    restore();
    stop_all();
    res
}

/// A fresh app with its saved settings read in; no terminal needed yet (the installer sets `lang`).
fn new_app(scan: bool, file: String, dummy: bool) -> App {
    let mut app = App {
        dummy,
        dummy_jobs: Vec::new(),
        dummy_next_job: 1,
        backend: None,
        printers: Vec::new(),
        labels: Vec::new(),
        printer_pref: String::new(),
        loading: None,
        state: None,
        checking: None,
        scan_caps: None,
        asking_scanner: None,
        polling: None,
        checked: Instant::now(),
        printer: 0,
        file,
        recent: Vec::new(),
        color: false,
        duplex: false,
        hit_and_run: false,
        reverse_back: false,
        reverse: false,
        pages: String::new(),
        paper: default_paper(),
        copies: 1,
        per_sheet: 0,
        scale: SCALES.iter().position(|s| *s == 100).unwrap_or(0),
        quality: 1,
        tab: if scan { Tab::Scan } else { Tab::Print },
        theme: 0,
        mascot: true,
        graphics_pref: 0,
        scan_folder: String::new(),
        view: None,
        viewing: None,
        view_file: 0,
        view_page: 0,
        scanners: None,
        scanner: 0,
        scanner_pref: String::new(),
        scan_source: 0,
        scan_mode: 0,
        scan_dpi: 1,
        scan_format: 0,
        save_as: String::new(),
        scans: Vec::new(),
        discarded: Vec::new(),
        deleted: None,
        cur: 0,
        busy: None,
        scanning: false,
        clear: false,
        lang: String::new(),
        editing: None,
        graphics: Graphics::None,
        preview_area: Cell::default(),
        form_area: Cell::default(),
        popup_area: Cell::default(),
        sent: None,
        started: Instant::now(),
        last_poll: Instant::now(),
        sel: 0,
        cursor: 0,
        status: String::new(),
        heard: String::new(),
        act: Act::Idle,
        printing: Vec::new(),
        quit_armed: false,
        mode: Mode::Main,
    };
    if dummy {
        app.printers = vec![DUMMY_QUEUE.into()];
        app.state = Some((DUMMY_QUEUE.into(), dummy_state()));
    }
    if !cfg!(test)
        && let Some(text) = config_path().and_then(|p| std::fs::read_to_string(p).ok())
    {
        for (k, v) in parse_config(&text) {
            app.apply(k, v);
        }
    }
    app.apply_settings();
    app
}

fn backend_text(problem: Option<&str>) -> Option<String> {
    let cmd = if cfg!(target_os = "macos") { "sudo launchctl start org.cups.cupsd" } else { "sudo systemctl enable --now cups" };
    match problem? {
        "cups-missing" => Some(extra().cups_missing.into()),
        "cups-stopped" => Some(fill(extra().cups_stopped, &[("cmd", &cmd)])),
        "spooler-stopped" => Some(extra().spooler_stopped.into()),
        _ => None,
    }
}

fn dummy_state() -> PrinterState {
    PrinterState {
        ink: vec![(0x00AEEF, 92, false), (0xE83E8C, 78, false), (0xFFC107, 66, false), (0x222222, 85, false)],
        ink_source: InkSource::Demo,
        problems: Vec::new(),
        papers: None,
        photo: true,
    }
}

fn dummy_queue(jobs: &[DummyJob]) -> Vec<(String, String)> {
    jobs.iter()
        .filter(|job| job.active())
        .map(|job| (job.id.clone(), format!("{}  ·  {} {}/{}", job.description, extra().simulated, job.progress(), job.sides)))
        .collect()
}

fn cancel_dummy_job(jobs: &mut [DummyJob], id: &str) -> Result<(), String> {
    let Some(job) = jobs.iter_mut().find(|job| job.id == id && job.active()) else {
        return Err(format!("Unknown demo job {id}"));
    };
    job.cancelled = true;
    Ok(())
}

fn dummy_job_active(jobs: &[DummyJob], id: &str) -> bool {
    jobs.iter().find(|job| job.id == id).is_some_and(DummyJob::active)
}

/// The command line, in English (the app's own texts follow the settings).
fn print_help() {
    println!(
        "\
PrinterTUI {}

usage: printertui [file...]          open, with these files loaded
       printertui --dummy [file...]   open with a simulated printer & scanner
       printertui --scan             open on the Scan tab
       printertui --print [file...]  print with the saved settings and exit
       printertui --hit-and-run      start in Hit & Run duplex mode (20s wait)
       printertui --version
       printertui --help

Files are PDFs, photos, text or documents (LibreOffice); several are printed in
order. In the app, Tab changes tab, j/k move, h/l change, Enter picks or prints,
i types, ? opens Printer Doctor, q quits.",
        env!("CARGO_PKG_VERSION")
    );
}

/// `--print`: prints with the saved settings, no UI; the exit code says how it went.
fn print_files(args: &[String]) -> std::io::Result<()> {
    let files: Vec<String> = args.iter().filter(|a| !a.starts_with('-')).map(|f| expand_home(f)).collect();
    let mut app = new_app(false, files.join("; "), false);
    if args.iter().any(|a| a == "--hit-and-run") {
        app.duplex = true;
        app.hit_and_run = true;
    }
    app.backend = backend_problem();
    if app.backend.is_none() {
        app.printers = printers();
        app.select_printer_pref();
    }
    match print_now(&mut app) {
        Ok(out) => {
            println!("{out}");
            Ok(())
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1)
        }
    }
}

fn print_now(app: &mut App) -> Result<String, String> {
    if app.printers.is_empty()
        && let Some(msg) = backend_text(app.backend)
    {
        return Err(msg);
    }
    let files = app.files()?;
    let (scale, paper) = (SCALES[app.scale], PAPERS[app.paper]);
    let auto = app.auto_duplex();
    if app.duplex && !auto {
        if !app.hit_and_run {
            return Err("Manual double-sided needs the app: run printertui and print there.".into());
        }
        let pdfs: Vec<String> = files.iter().map(|f| printable(f, scale, paper)).collect::<Result<_, _>>()?;
        let mut prepared = Vec::with_capacity(pdfs.len());
        let per_sheet = PER_SHEET[app.per_sheet] as usize;
        for pdf in pdfs {
            let total = page_count(&pdf).ok_or(t().unreadable_pdf)?;
            let pages = parse_ranges(&app.pages, total)?;
            prepared.push((total, pages, pdf));
        }
        let mut out = Vec::new();
        for (total, pages, pdf) in prepared {
            let (pdf, front, back) = prepare_duplex(&pdf, total, &pages, per_sheet)?;
            let front_id = submit(&app.job(&pdf, Some(join(&front)), false, true))?;
            out.push(front_id.clone());
            if back.is_empty() {
                continue;
            }
            if let Some(jid) = job_id(&front_id)
                && !wait_for_job(jid)
            {
                return Err(t().back_cancelled.into());
            }
            std::thread::sleep(HIT_AND_RUN_WAIT);
            out.push(submit(&app.job(&pdf, Some(join(&back)), app.reverse_back, true))?);
        }
        return Ok(out.join("\n"));
    }
    let pdfs: Vec<String> = files.iter().map(|f| printable(f, scale, paper)).collect::<Result<_, _>>()?;
    let jobs = app.prepare_batch(pdfs, auto, true)?;
    let mut out = Vec::new();
    for (job, _) in &jobs {
        out.push(submit(job)?);
    }
    Ok(out.join("\n"))
}

/// Mouse clicks on Windows, where people expect them; elsewhere the terminal keeps its own text selection.
const MOUSE: bool = cfg!(windows);

fn init() -> DefaultTerminal {
    let term = ratatui::init();
    let _ = ratatui::crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
    if MOUSE {
        let _ = ratatui::crossterm::execute!(std::io::stdout(), ratatui::crossterm::event::EnableMouseCapture);
    }
    term
}

fn restore() {
    let _ = ratatui::crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    if MOUSE {
        let _ = ratatui::crossterm::execute!(std::io::stdout(), ratatui::crossterm::event::DisableMouseCapture);
    }
    ratatui::restore();
}

fn run(term: &mut DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    // first key of vim `gg` / `dd`
    let mut pending: Option<char> = None;
    loop {
        if let Some(done) = app.loading.as_ref().and_then(finished) {
            app.loading = None;
            done(app);
        }
        if let Some(done) = app.busy.as_ref().and_then(|(_, rx)| finished(rx)) {
            app.busy = None;
            done(app);
        }
        if let Some(done) = app.editing.as_ref().and_then(finished) {
            app.editing = None;
            done(app);
        }
        if let Some(done) = app.viewing.as_ref().and_then(|(_, rx)| finished(rx)) {
            app.viewing = None;
            done(app);
        }
        if let Some(done) = app.checking.as_ref().and_then(finished) {
            app.checking = None;
            done(app);
        }
        if let Some(done) = app.polling.as_ref().and_then(finished) {
            app.polling = None;
            done(app);
        }
        if let Some(done) = app.asking_scanner.as_ref().and_then(finished) {
            app.asking_scanner = None;
            done(app);
        }
        app.check_printer();
        app.check_scanner();
        app.sync_view();
        if app.last_poll.elapsed() >= Duration::from_secs(1) {
            app.last_poll = Instant::now();
            if app.dummy {
                if let Mode::Flip { job: Some(id), .. } = &app.mode
                    && !dummy_job_active(&app.dummy_jobs, id)
                {
                    app.flip_front_done();
                }
                if let Mode::Queue(jobs, _) = &mut app.mode {
                    *jobs = dummy_queue(&app.dummy_jobs);
                }
                if !app.printing.is_empty() {
                    let states: Vec<(i32, u32)> = app.printing.iter().map(|(id, ..)| {
                        match app.dummy_jobs.iter().find(|job| job.id == *id) {
                            Some(job) if job.cancelled => (7, job.sides),
                            Some(job) if job.active() => (5, job.progress()),
                            Some(job) => (9, job.sides),
                            None => (7, 0),
                        }
                    }).collect();
                    app.apply_job_states(states);
                }
            } else if app.polling.is_none() {
                let flip_id = match &app.mode {
                    Mode::Flip { job: Some(id), .. } => Some(id.clone()),
                    _ => None,
                };
                let want_queue = matches!(app.mode, Mode::Queue(..));
                let ids: Vec<String> = app.printing.iter().map(|(id, ..)| id.clone()).collect();
                if flip_id.is_some() || want_queue || !ids.is_empty() {
                    app.polling = Some(task(move || {
                        let q = want_queue.then(queue);
                        let states: Vec<(String, (i32, u32))> = ids.into_iter().map(|id| {
                            let p = job_progress(&id);
                            (id, p)
                        }).collect();
                        let flip_state = flip_id.as_deref().map(|id| {
                            states.iter().find(|(sid, _)| sid == id).map_or_else(|| if job_active(id) { 5 } else { 9 }, |(_, (s, _))| *s)
                        });
                        Box::new(move |app: &mut App| {
                            if let Some(state) = flip_state
                                && matches!(app.mode, Mode::Flip { .. })
                            {
                                if state == 9 {
                                    app.flip_front_done();
                                } else if state >= 7 {
                                    app.mode = Mode::Main;
                                    app.status = t().back_cancelled.into();
                                }
                            }
                            if let (Some(q), Mode::Queue(jobs, _)) = (q, &mut app.mode) {
                                *jobs = q;
                            }
                            if !app.printing.is_empty() && !states.is_empty() {
                                let mapped: Vec<(i32, u32)> = app.printing.iter().map(|(id, _, done)| {
                                    states.iter().find(|(sid, _)| sid == id).map_or((5, *done), |(_, s)| *s)
                                }).collect();
                                app.apply_job_states(mapped);
                            }
                        })
                    }));
                }
            }
        }
        app.maybe_auto_back();
        // pages keep coming out while the jobs print, also after a hop or a jam
        if !app.printing.is_empty() && app.act.done() {
            app.act = Act::Print(Instant::now(), 0);
        }
        if app.status != app.heard {
            app.heard = app.status.clone();
            if app.status.starts_with(t().error) {
                app.act = Act::Jam(Instant::now());
                sound::play(Sound::Jam);
            }
        }
        POPUP.set(Default::default());
        if std::mem::take(&mut app.clear) {
            term.clear()?;
            app.sent = None;
        }
        term.draw(|f| draw(f, app))?;
        app.popup_area.set(POPUP.get());
        app.sync_image();
        // short timeout keeps the spinner and the duplex animation moving
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        // a mouse click becomes the keys it stands for
        let keys = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => vec![k],
            Event::Mouse(m) => app.mouse(m),
            Event::Paste(pasted) => {
                app.paste(&pasted);
                continue;
            }
            _ => continue,
        };
        if app.act.done() {
            app.act = Act::Idle;
        }
        for k in keys {
            if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                return Ok(());
            }
            // vim `gg`: a second `g` right after the first
            if app.busy.is_some() && k.code == KeyCode::Enter {
                continue;
            }
            let prev = pending.take();
            let (gg, dd) = (prev == Some('g') && k.code == KeyCode::Char('g'), prev == Some('d') && k.code == KeyCode::Char('d'));
            if let KeyCode::Char(c @ ('g' | 'd')) = k.code
                && prev != Some(c)
                && !matches!(app.mode, Mode::Insert | Mode::Address(_))
            {
                pending = Some(c);
            }
            let quit_armed = std::mem::take(&mut app.quit_armed);
            match &mut app.mode {
                Mode::Main => match k.code {
                    KeyCode::Char('?') => app.open_doctor(),
                    // H/L browse the scanned pages from any row
                    KeyCode::Char(c @ ('H' | 'L')) if app.tab == Tab::Scan && !app.scans.is_empty() => {
                        let n = app.scans.len();
                        app.cur = (app.cur + if c == 'L' { 1 } else { n - 1 }) % n;
                    }
                    // H/L browse the preview pages on the Print tab, on into the next or previous file
                    KeyCode::Char(c @ ('H' | 'L')) if app.tab == Tab::Print => {
                        // a file that cannot be shown counts as one page, so it can be left
                        let (idx, count) = match &app.view {
                            Some((_, Ok(v))) => (v.idx, v.count),
                            _ => (0, 1),
                        };
                        let files = split_files(&app.file).len().max(1);
                        match c {
                            'L' if idx + 1 < count => app.view_page = idx + 1,
                            'L' => (app.view_file, app.view_page) = ((app.view_file + 1) % files, 0),
                            _ if idx > 0 => app.view_page = idx - 1,
                            // render_view shows the last page for anything past it
                            _ => (app.view_file, app.view_page) = ((app.view_file + files - 1) % files, usize::MAX),
                        }
                    }
                    // bring back the pages the last Discard put away
                    KeyCode::Char('u') if app.tab == Tab::Scan && app.deleted.is_some() => app.undo_delete(),
                    KeyCode::Char('u') if app.tab == Tab::Scan && app.scans.is_empty() && !app.discarded.is_empty() => {
                        app.scans = std::mem::take(&mut app.discarded);
                        app.cur = app.scans.len() - 1;
                        app.status = t().loaded_last.into();
                    }
                    KeyCode::Char(c) if app.tab == Tab::Scan && app.sel == PAGE && !app.scans.is_empty() && app.page_key(c, dd) => {}
                    // quitting cancels the prints still running, so it takes a second press then
                    KeyCode::Esc | KeyCode::Char('q') if !app.printing.is_empty() && !quit_armed => {
                        app.quit_armed = true;
                        app.status = format!("{}  [q] {}", extra().quit_printing, t().k_quit);
                    }
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                    KeyCode::Up | KeyCode::Char('k') => app.sel = app.sel.checked_sub(1).unwrap_or(app.last()),
                    KeyCode::Down | KeyCode::Char('j') => app.sel = (app.sel + 1) % (app.last() + 1),
                    KeyCode::Char('g') if gg => app.sel = 0,
                    KeyCode::Char('G') => app.sel = app.last(),
                    KeyCode::Tab | KeyCode::BackTab => {
                        let i = TABS.iter().position(|t| *t == app.tab).unwrap_or(0);
                        app.tab = TABS[(i + if k.code == KeyCode::Tab { 1 } else { TABS.len() - 1 }) % TABS.len()];
                        app.sent = None;
                        app.sel = 0;
                        app.status = String::new();
                        if app.tab == Tab::Scan && app.scanners.is_none() {
                            app.find_scanners(false);
                        }
                    }
                    KeyCode::Left | KeyCode::Char('h') => app.cycle(false),
                    KeyCode::Right | KeyCode::Char('l') => app.cycle(true),
                    KeyCode::Char('i') | KeyCode::Char('a') if app.text().is_some() => app.enter_insert(),
                    KeyCode::Enter if app.tab == Tab::Scan => app.scan_enter(),
                    KeyCode::Enter if app.tab == Tab::Settings && app.sel == FOLDER => app.enter_insert(),
                    KeyCode::Enter if app.tab == Tab::Settings => app.cycle(true),
                    KeyCode::Enter if app.sel == ADD && app.dummy => {
                        app.status = extra().demo_no_add.into();
                    }
                    KeyCode::Enter if app.sel == ADD => app.spawn(t().searching_printers, || {
                        let found = discover();
                        Box::new(move |app: &mut App| {
                            if found.is_empty() {
                                app.status = t().no_net_printers.into();
                                app.cursor = 0;
                                app.mode = Mode::Address(String::new());
                            } else {
                                app.status = String::new();
                                app.mode = Mode::Pick(found, ListState::default().with_selected(Some(0)));
                            }
                        })
                    }),
                    KeyCode::Enter if app.sel == FILE => {
                        restore();
                        let picked = pick_files();
                        *term = init();
                        if picked.is_empty() {
                            app.status = fill(t().no_file_picked, &[("hint", &t().hints()[0])]);
                        } else {
                            app.file = picked.join("; ");
                        }
                    }
                    KeyCode::Enter if app.sel == PAGES => app.open_pages(),
                    KeyCode::Enter if app.sel == QUEUE => {
                        app.status = String::new();
                        let jobs = if app.dummy { dummy_queue(&app.dummy_jobs) } else { queue() };
                        app.mode = Mode::Queue(jobs, ListState::default().with_selected(Some(0)));
                    }
                    KeyCode::Enter => app.try_print(),
                    _ => {}
                },
                Mode::Insert => match k.code {
                    KeyCode::Esc | KeyCode::Enter => {
                        app.mode = Mode::Main;
                        if app.tab == Tab::Settings {
                            app.save_as = default_scan_name(&app.scan_folder);
                            app.save_settings();
                        }
                    }
                    _ => {
                        let mut cur = app.cursor;
                        if let Some(s) = app.text() {
                            edit_text(s, &mut cur, k);
                        }
                        app.cursor = cur;
                    }
                },
                Mode::Pick(found, state) => match k.code {
                    KeyCode::Esc => app.mode = Mode::Main,
                    KeyCode::Up | KeyCode::Char('k') => state.select_previous(),
                    KeyCode::Down | KeyCode::Char('j') => state.select_next(),
                    KeyCode::Char('g') if gg => state.select_first(),
                    KeyCode::Char('G') => state.select_last(),
                    KeyCode::Char('a') => {
                        app.cursor = 0;
                        app.mode = Mode::Address(String::new());
                    }
                    KeyCode::Enter => {
                        let (name, uri) = found[state.selected().unwrap_or(0)].clone();
                        app.add(term, &name, &uri);
                    }
                    _ => {}
                },
                Mode::Address(addr) => match k.code {
                    KeyCode::Esc => app.mode = Mode::Main,
                    KeyCode::Enter if !addr.trim().is_empty() => {
                        let addr = addr.trim().to_string();
                        // a bare IP or name gets the standard IPP Everywhere path; a full uri is used as is
                        let uri = if addr.contains("://") { addr.clone() } else { format!("ipp://{addr}/ipp/print") };
                        let host = uri_host(&uri).map_or(addr.clone(), |(_, h)| h.to_string());
                        app.add(term, &queue_name(&host), &uri);
                    }
                    _ => edit_text(addr, &mut app.cursor, k),
                },
                Mode::Pages { .. } => app.pages_key(k, gg),
                Mode::Queue(jobs, state) => match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Main,
                    KeyCode::Up | KeyCode::Char('k') => state.select_previous(),
                    KeyCode::Down | KeyCode::Char('j') => state.select_next(),
                    KeyCode::Char('g') if gg => state.select_first(),
                    KeyCode::Char('G') => state.select_last(),
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some((id, desc)) = state.selected().and_then(|i| jobs.get(i)).cloned() {
                            let result = if app.dummy { cancel_dummy_job(&mut app.dummy_jobs, &id) } else { cancel_job(&id) };
                            app.status = match result {
                                Ok(()) => fill(t().cancelled, &[("desc", &desc)]),
                                Err(e) => failed(e),
                            };
                            *jobs = if app.dummy { dummy_queue(&app.dummy_jobs) } else { queue() };
                        }
                    }
                    _ => {}
                },
                Mode::Flip { job, .. } => match k.code {
                    KeyCode::Esc => {
                        app.status = t().back_cancelled.into();
                        app.mode = Mode::Main;
                    }
                    KeyCode::Enter if job.is_none() => {
                        let res = app.back_side();
                        app.show(res);
                    }
                    _ => {}
                },
                Mode::Doctor(_) => match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter => app.mode = Mode::Main,
                    _ => {}
                },
            }
        }
    }
}

/// Edits a single-line text field with cursor movement and readline-style shortcuts.
fn edit_text(s: &mut String, cursor: &mut usize, k: KeyEvent) {
    *cursor = (*cursor).min(s.len());
    while *cursor > 0 && !s.is_char_boundary(*cursor) {
        *cursor -= 1;
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Left => *cursor = s[..*cursor].char_indices().next_back().map_or(0, |(i, _)| i),
        KeyCode::Right => *cursor = s[*cursor..].chars().next().map_or(s.len(), |c| *cursor + c.len_utf8()),
        KeyCode::Home => *cursor = 0,
        KeyCode::End => *cursor = s.len(),
        KeyCode::Char('b') if ctrl => *cursor = s[..*cursor].char_indices().next_back().map_or(0, |(i, _)| i),
        KeyCode::Char('f') if ctrl => *cursor = s[*cursor..].chars().next().map_or(s.len(), |c| *cursor + c.len_utf8()),
        KeyCode::Char('a') if ctrl => *cursor = 0,
        KeyCode::Char('e') if ctrl => *cursor = s.len(),
        KeyCode::Char('u') if ctrl => {
            s.drain(..*cursor);
            *cursor = 0;
        }
        KeyCode::Char('k') if ctrl => s.truncate(*cursor),
        KeyCode::Char('w') if ctrl => delete_word_back(s, cursor),
        KeyCode::Backspace if alt => delete_word_back(s, cursor),
        KeyCode::Backspace | KeyCode::Char('h') if k.code == KeyCode::Backspace || ctrl => {
            if let Some((i, _)) = s[..*cursor].char_indices().next_back() {
                s.remove(i);
                *cursor = i;
            }
        }
        KeyCode::Delete | KeyCode::Char('d') if k.code == KeyCode::Delete || ctrl => {
            if *cursor < s.len() {
                s.remove(*cursor);
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            s.insert(*cursor, c);
            *cursor += c.len_utf8();
        }
        _ => {}
    }
}

fn delete_word_back(s: &mut String, cursor: &mut usize) {
    let is_sep = |c: char| c.is_whitespace() || matches!(c, '/' | '\\' | ';');
    let trimmed = s[..*cursor].trim_end_matches(is_sep);
    let start = trimmed.rfind(is_sep).map_or(0, |i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8));
    s.drain(start..*cursor);
    *cursor = start;
}

/// Runs `work` in a thread; its returned closure updates the app when it finishes.
fn task(work: impl FnOnce() -> Done + Send + 'static) -> mpsc::Receiver<Done> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(work()));
    rx
}

/// A background task's result once it is done; a crashed task reports an error.
fn finished(rx: &mpsc::Receiver<Done>) -> Option<Done> {
    match rx.try_recv() {
        Ok(done) => Some(done),
        Err(mpsc::TryRecvError::Disconnected) => Some(Box::new(|app: &mut App| app.status = failed(t().task_crashed))),
        Err(mpsc::TryRecvError::Empty) => None,
    }
}

impl App {
    fn spawn(&mut self, msg: impl Into<String>, work: impl FnOnce() -> Done + Send + 'static) {
        self.busy = Some((msg.into(), task(work)));
    }

    fn enter_insert(&mut self) {
        self.cursor = self.text().map_or(0, |s| s.len());
        self.mode = Mode::Insert;
    }

    fn paste(&mut self, raw: &str) {
        let clean: String = raw.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
        if clean.is_empty() {
            return;
        }
        let mut cur = self.cursor;
        match &mut self.mode {
            Mode::Address(addr) => {
                cur = cur.min(addr.len());
                while cur > 0 && !addr.is_char_boundary(cur) {
                    cur -= 1;
                }
                addr.insert_str(cur, &clean);
                self.cursor = cur + clean.len();
            }
            Mode::Insert => {
                if let Some(s) = self.text() {
                    cur = cur.min(s.len());
                    while cur > 0 && !s.is_char_boundary(cur) {
                        cur -= 1;
                    }
                    s.insert_str(cur, &clean);
                    cur += clean.len();
                }
                self.cursor = cur;
            }
            _ => {}
        }
    }

    fn open_doctor(&mut self) {
        if self.dummy {
            self.mode = Mode::Doctor(format!("{}\n\n{}", extra().demo_status, extra().doc_ok));
            return;
        }
        let current = self.printers.get(self.printer).cloned();
        let current_label = self.labels.get(self.printer).cloned();
        self.spawn(extra().checking_doctor, move || {
            let (backend, usb, net, legacy) = doctor_scan();
            let state = current.as_deref().map(printer_state);
            Box::new(move |app: &mut App| {
                app.backend = backend;
                let mut lines = Vec::new();
                if let Some(msg) = backend_text(backend) {
                    lines.push(format!("✗ {msg}"));
                } else {
                    lines.push(extra().doc_ok.to_string());
                }
                if let (Some(label), Some(st)) = (&current_label, &state) {
                    let src = match st.ink_source {
                        InkSource::Ipp => "IPP",
                        InkSource::CupsCache => "CUPS",
                        InkSource::Demo => "DEMO",
                        InkSource::Unknown => "?",
                    };
                    lines.push(format!("• {label} ({}: {src})", t().ink));
                    app.state = current.map(|q| (q, st.clone()));
                    if let Some(problem) = app.complaint() {
                        lines.push(format!("  ⚠ {problem}"));
                    }
                }
                if !usb.is_empty() {
                    lines.push(fill(extra().doc_usb, &[("list", &usb.join(", "))]));
                }
                if !net.is_empty() {
                    lines.push(fill(extra().doc_net, &[("n", &net.len())]));
                    for (n, u) in net.iter().take(4) {
                        lines.push(format!("  {n}  ({u})"));
                    }
                } else if app.printers.is_empty() && usb.is_empty() && backend.is_none() {
                    lines.push(extra().doc_no_net.to_string());
                }
                if !legacy.is_empty() {
                    lines.push(fill(extra().doc_legacy, &[("list", &legacy.join(", "))]));
                }
                app.mode = Mode::Doctor(lines.join("\n\n"));
            })
        });
    }

    /// The keys a mouse event stands for: a click selects a row (or popup item), a click on `<` / `>`
    /// changes the value, a click on a button, File or Pages (or on the selected popup item) opens it,
    /// and the wheel moves up and down.
    fn mouse(&mut self, m: MouseEvent) -> Vec<KeyEvent> {
        let key = |code| vec![KeyEvent::new(code, KeyModifiers::NONE)];
        match m.kind {
            MouseEventKind::ScrollUp => return key(KeyCode::Up),
            MouseEventKind::ScrollDown => return key(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return Vec::new(),
        }
        let (x, y) = (m.column, m.row);
        let popup = self.popup_area.get();
        let inner_row = (popup.contains((x, y).into()) && y > popup.y && y + 1 < popup.y + popup.height).then(|| (y - popup.y - 1) as usize);
        match &mut self.mode {
            Mode::Pick(list, state) | Mode::Queue(list, state) => {
                let Some(i) = inner_row.map(|r| state.offset() + r).filter(|i| *i < list.len()) else { return Vec::new() };
                let again = state.selected() == Some(i);
                state.select(Some(i));
                // a second click adds the printer; jobs are only cancelled with x
                return if again && matches!(self.mode, Mode::Pick(..)) { key(KeyCode::Enter) } else { Vec::new() };
            }
            Mode::Pages { on, state, visual } => {
                let Some(i) = inner_row.map(|r| state.offset() + r).filter(|i| *i < on.len()) else { return Vec::new() };
                if m.modifiers.contains(KeyModifiers::SHIFT) && visual.is_none() {
                    *visual = state.selected();
                }
                state.select(Some(i));
                return key(KeyCode::Char(' '));
            }
            Mode::Flip { .. } => return key(KeyCode::Enter),
            Mode::Doctor(_) => return key(KeyCode::Esc),
            Mode::Insert | Mode::Address(_) => return Vec::new(),
            Mode::Main => {}
        }
        let form = self.form_area.get();
        // the tabs in the title after " PrinterTUI  ": a click on one is as many Tab presses
        if y == form.y {
            let mut left = form.x + 14;
            for (i, name) in [t().tab_print, t().tab_scan, t().tab_settings].iter().enumerate() {
                let right = left + width(name) as u16 + 2;
                if (left..right).contains(&x) {
                    let now = TABS.iter().position(|t| *t == self.tab).unwrap_or(0);
                    return vec![KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE); (i + TABS.len() - now) % TABS.len()];
                }
                left = right;
            }
            return Vec::new();
        }
        let rows = self.rows();
        let Some(row) = y.checked_sub(form.y + 1).map(usize::from).filter(|r| *r < rows && form.contains((x, y).into())) else {
            return Vec::new();
        };
        self.sel = row;
        let value = self.value(row);
        let Some(c) = x.checked_sub(form.x + value_col()).and_then(|i| char_at(&value, i as usize)) else { return Vec::new() };
        match c {
            '<' => key(KeyCode::Left),
            '>' => key(KeyCode::Right),
            _ if value.starts_with('[') => key(KeyCode::Enter),
            _ if self.tab == Tab::Print && (row == FILE || row == PAGES) => key(KeyCode::Enter),
            _ if self.tab == Tab::Settings && row == FOLDER => key(KeyCode::Enter),
            '[' | 'x' | ']' if self.tab == Tab::Scan && row == PAGE => key(KeyCode::Char('x')),
            _ => Vec::new(),
        }
    }

    /// Adds a network printer; the terminal is in normal mode meanwhile, for the password / UAC prompt.
    fn add(&mut self, term: &mut DefaultTerminal, name: &str, uri: &str) {
        if self.dummy {
            self.status = extra().demo_no_add.into();
            self.mode = Mode::Main;
            return;
        }
        restore();
        println!("{}", fill(t().adding, &[("name", &name), ("uri", &uri), ("note", &t().hints()[2])]));
        let res = add_printer(name, uri);
        *term = init();
        self.loading = None;
        self.backend = backend_problem();
        self.status = match res {
            Ok(()) => fill(t().added, &[("name", &name)]),
            Err(e) => e,
        };
        self.set_printers(printers());
        self.printer = self.printers.iter().position(|p| p == name).unwrap_or(0);
        self.mode = Mode::Main;
    }

    fn load_printers(&mut self) {
        self.loading = Some(task(|| {
            let backend = backend_problem();
            let list = if backend.is_none() { printers() } else { Vec::new() };
            let labels = printer_labels(&list);
            Box::new(move |app: &mut App| {
                app.backend = backend;
                app.labels = labels;
                app.printers = list;
                app.select_printer_pref();
                if app.printers.is_empty() && app.status.is_empty() {
                    app.status = backend_text(app.backend).unwrap_or_else(|| t().no_printers.into());
                }
            })
        }));
    }

    fn select_printer_pref(&mut self) {
        if !self.printer_pref.is_empty() {
            self.printer = self.printers.iter().position(|p| p == &self.printer_pref).unwrap_or(0);
        }
    }

    fn set_printers(&mut self, printers: Vec<String>) {
        self.labels = if self.dummy { vec![extra().demo_printer.into()] } else { printer_labels(&printers) };
        self.printers = printers;
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::Print => ROWS,
            Tab::Scan => SCAN_ROWS,
            Tab::Settings => SETTINGS_ROWS,
        }
    }

    fn last(&self) -> usize {
        self.rows() - 1
    }

    fn text(&mut self) -> Option<&mut String> {
        match self.tab {
            Tab::Scan => return (self.sel == SAVE_AS).then_some(&mut self.save_as),
            Tab::Settings => return (self.sel == FOLDER).then_some(&mut self.scan_folder),
            Tab::Print => {}
        }
        match self.sel {
            FILE => Some(&mut self.file),
            PAGES => Some(&mut self.pages),
            _ => None,
        }
    }

    /// Changes the selected row's value; the printer hops when it does.
    fn cycle(&mut self, fwd: bool) {
        let before = self.value(self.sel);
        self.step_value(fwd);
        if self.value(self.sel) != before {
            self.act = Act::Hop(Instant::now());
            sound::play(Sound::Blip);
            if self.tab == Tab::Settings {
                self.save_settings();
            }
        }
    }

    /// What the selected printer takes, as far as it is known.
    fn caps(&self) -> PrinterState {
        self.printer_state().cloned().unwrap_or_default()
    }

    fn step_value(&mut self, fwd: bool) {
        let step = |i: usize, n: usize| if n == 0 { 0 } else if fwd { (i + 1) % n } else { (i + n - 1) % n };
        if self.tab == Tab::Settings {
            match self.sel {
                LANG => {
                    // 0 follows the system, then the ten languages
                    let now = if self.lang.is_empty() { 0 } else { i18n::find(&self.lang).map_or(0, |i| i + 1) };
                    let next = step(now, i18n::ALL.len() + 1);
                    self.lang = if next == 0 { String::new() } else { i18n::ALL[next - 1].code.to_string() };
                }
                THEME => self.theme = step(self.theme, pet::THEMES.len()),
                VOLUME => sound::set_volume(if fwd { sound::volume().saturating_add(10).min(100) } else { sound::volume().saturating_sub(10) }),
                MASCOT => self.mascot = !self.mascot,
                GRAPHICS => self.graphics_pref = step(self.graphics_pref, GRAPHICS_PREFS.len()),
                _ => {}
            }
            return self.apply_settings();
        }
        if self.tab == Tab::Scan {
            match self.sel {
                0 => self.scanner = step(self.scanner, self.scanners.as_ref().map_or(0, Vec::len)),
                1 => {
                    let caps = self.scanner_caps();
                    self.scan_source = step_to(self.scan_source, SCAN_SOURCES.len(), fwd, |i| caps.offers_source(SCAN_SOURCES[i]));
                }
                2 => self.scan_mode = step(self.scan_mode, SCAN_MODES.len()),
                3 => {
                    let caps = self.scanner_caps();
                    self.scan_dpi = step_to(self.scan_dpi, SCAN_DPI.len(), fwd, |i| caps.offers_dpi(SCAN_DPI[i]));
                }
                4 => self.scan_format = step(self.scan_format, SCAN_FORMATS.len()),
                PAGE => self.cur = step(self.cur, self.scans.len()),
                _ => {}
            }
            return;
        }
        match self.sel {
            0 => self.printer = step(self.printer, self.printers.len()),
            FILE if !self.recent.is_empty() => {
                // h/l walk the files that printed
                let n = self.recent.len();
                let i = self.recent.iter().position(|f| *f == self.file).unwrap_or(if fwd { n - 1 } else { 0 });
                self.file = self.recent[step(i, n)].clone();
            }
            2 => self.color = !self.color,
            3 => {
                let cur = match (self.duplex, self.hit_and_run) {
                    (false, _) => 0,
                    (true, false) => 1,
                    (true, true) => 2,
                };
                (self.duplex, self.hit_and_run) = match step(cur, 3) {
                    1 => (true, false),
                    2 => (true, true),
                    _ => (false, false),
                };
            }
            4 if !self.duplex => self.reverse = !self.reverse,
            4 => self.reverse_back = !self.reverse_back,
            6 => {
                let caps = self.caps();
                self.paper = step_to(self.paper, PAPERS.len(), fwd, |i| caps.takes(PAPERS[i]));
            }
            7 => self.copies = if fwd { self.copies + 1 } else { (self.copies - 1).max(1) },
            8 => self.per_sheet = step(self.per_sheet, PER_SHEET.len()),
            SCALE => self.scale = step(self.scale, SCALES.len()),
            QUALITY => {
                let caps = self.caps();
                self.quality = step_to(self.quality, QUALITIES.len(), fwd, |i| caps.offers(i));
            }
            _ => {}
        }
    }

    fn value(&self, row: usize) -> String {
        let pick = |s: &str| format!("< {s} >");
        if self.tab == Tab::Settings {
            return match row {
                LANG if self.lang.is_empty() => {
                    let system = i18n::find(&system_language()).unwrap_or(0);
                    pick(&fill(t().system, &[("lang", &i18n::NAMES[system])]))
                }
                LANG => pick(i18n::find(&self.lang).map_or("?", |i| i18n::NAMES[i])),
                THEME => pick(t().themes[self.theme]),
                VOLUME if sound::volume() == 0 => pick(t().muted),
                VOLUME => pick(&format!("{}%", sound::volume())),
                MASCOT => pick(t().on_off[usize::from(!self.mascot)]),
                GRAPHICS => pick(t().graphics[self.graphics_pref]),
                FOLDER if self.scan_folder.is_empty() && !matches!(self.mode, Mode::Insert) => default_scan_folder(),
                _ => self.scan_folder.clone(),
            };
        }
        if self.tab == Tab::Scan {
            return match row {
                0 => pick(self.scanners.as_ref().and_then(|l| l.get(self.scanner)).map_or(t().none, |(_, d)| d.as_str())),
                1 => pick(t().scan_sources[self.scan_source]),
                2 => pick(t().scan_modes[self.scan_mode]),
                3 => pick(&format!("{} dpi", SCAN_DPI[self.scan_dpi])),
                4 => pick(match SCAN_FORMATS[self.scan_format] {
                    "PDF" => t().fmt_pdf,
                    "OCR" => t().fmt_ocr,
                    _ => t().fmt_png,
                }),
                SAVE_AS => self.save_as.clone(),
                SCAN => format!("[ {} ]", t().btn_scan),
                PAGE => match self.scans.get(self.cur) {
                    None => t().none_yet.into(),
                    Some(p) => {
                        let mut v = format!("< {} / {} >  [{}] {}", self.cur + 1, self.scans.len(), if p.keep { "x" } else { " " }, t().keep);
                        if p.rot != 0 {
                            v += &format!(" · {}", fill(t().rotated, &[("deg", &p.rot)]));
                        }
                        if p.filter != 0 {
                            v += &format!(" · {}", t().filters[p.filter]);
                        }
                        v
                    }
                },
                SAVE => {
                    let (kept, all) = (self.scans.iter().filter(|p| p.keep).count(), self.scans.len());
                    let text = match kept {
                        _ if kept < all => fill(t().save_some, &[("n", &kept), ("all", &all)]),
                        1 => t().save_one.into(),
                        n => fill(t().save_many, &[("n", &n)]),
                    };
                    format!("[ {text} ]")
                }
                COPY => match self.scans.iter().filter(|p| p.keep).count() {
                    0 if self.scans.is_empty() => format!("[ {} ]", t().copy_scan),
                    1 => format!("[ {} ]", t().copy_one),
                    n => format!("[ {} ]", fill(t().copy_many, &[("n", &n)])),
                },
                _ => format!("[ {} ]", t().btn_discard),
            };
        }
        match row {
            0 => pick(self.labels.get(self.printer).map(String::as_str).unwrap_or_else(|| {
                if self.loading.is_some() {
                    if self.printer_pref.is_empty() { "..." } else { self.printer_pref.as_str() }
                } else {
                    t().none
                }
            })),
            FILE if matches!(self.mode, Mode::Insert) => self.file.clone(),
            FILE => match split_files(&self.file)[..] {
                [] => String::new(),
                [ref one] => one.clone(),
                ref many => {
                    let names: Vec<&str> = many.iter().map(|f| name(f)).collect();
                    fill(t().files, &[("n", &many.len()), ("names", &names.join(", "))])
                }
            },
            2 => pick(if self.color { t().color } else { t().grayscale }),
            3 => pick(if self.hit_and_run {
                extra().hit_and_run
            } else if self.duplex {
                t().double_sided
            } else {
                t().single_sided
            }),
            4 if !self.duplex => pick(if self.reverse { t().reversed } else { t().normal }),
            4 => pick(if self.reverse_back { t().reversed } else { t().normal }),
            PAGES if self.pages.is_empty() && !matches!(self.mode, Mode::Insert) => t().all.into(),
            PAGES => self.pages.clone(),
            6 => pick(PAPERS[self.paper]),
            7 => pick(&self.copies.to_string()),
            8 => pick(&PER_SHEET[self.per_sheet].to_string()),
            SCALE => pick(&format!("{}%", SCALES[self.scale])),
            QUALITY => pick(t().qualities[self.quality]),
            PRINT => format!("[ {} ]", t().btn_print),
            ADD => format!("[ {} ]", t().btn_add),
            _ => format!("[ {} ]", t().btn_queue),
        }
    }

    /// Opens the page selector across the selected files, pre-checking the current range.
    fn open_pages(&mut self) {
        let files: Vec<String> = split_files(&self.file).iter().map(|f| expand_home(f)).collect();
        if files.is_empty() {
            return self.status = failed(t().pick_file_first);
        }
        let paper = PAPERS[self.paper];
        self.spawn(t().reading_pages, move || {
            let total = files
                .iter()
                .map(|f| printable(f, 100, paper).and_then(|p| page_count(&p).ok_or_else(|| t().unreadable_pdf.into())))
                .collect::<Result<Vec<_>, String>>()
                .map(|counts| counts.into_iter().min().unwrap_or(1));
            Box::new(move |app: &mut App| match total {
                Ok(total) => {
                    let current = parse_ranges(&app.pages, total).unwrap_or_default();
                    let on = (1..=total).map(|n| current.contains(&n)).collect();
                    app.status = String::new();
                    app.mode = Mode::Pages { on, state: ListState::default().with_selected(Some(0)), visual: None };
                }
                Err(e) => app.status = failed(e),
            })
        });
    }

    /// Handles key events in the page selector, including `v` / `Shift+Arrow` visual range selection.
    fn pages_key(&mut self, k: KeyEvent, gg: bool) {
        let Mode::Pages { on, state, visual } = &mut self.mode else { return };
        let last = on.len().saturating_sub(1);
        let cur = state.selected().unwrap_or(0).min(last);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let toggle_range = |on: &mut [bool], a: usize, b: usize| {
            let (lo, hi) = (a.min(b), a.max(b));
            let target = !on[lo..=hi].iter().all(|v| *v);
            on[lo..=hi].iter_mut().for_each(|v| *v = target);
        };
        match k.code {
            KeyCode::Esc => {
                if visual.take().is_none() {
                    self.mode = Mode::Main;
                }
            }
            KeyCode::Char('v' | 'V') if !on.is_empty() => {
                *visual = if visual.is_some() { None } else { Some(cur) };
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if shift && visual.is_none() && !on.is_empty() {
                    *visual = Some(cur);
                }
                state.select(Some(cur.saturating_sub(1)));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if shift && visual.is_none() && !on.is_empty() {
                    *visual = Some(cur);
                }
                state.select(Some((cur + 1).min(last)));
            }
            KeyCode::Char('g') if gg => state.select(Some(0)),
            KeyCode::Char('G') => state.select(Some(last)),
            KeyCode::Char(' ') | KeyCode::Char('x') if !on.is_empty() => {
                if let Some(anchor) = visual.take() {
                    toggle_range(on, anchor, cur);
                } else {
                    on[cur] = !on[cur];
                }
            }
            KeyCode::Char('a') => {
                *visual = None;
                let all = on.iter().all(|b| *b);
                on.iter_mut().for_each(|b| *b = !all);
            }
            KeyCode::Enter => {
                if let Some(anchor) = visual.take() {
                    toggle_range(on, anchor, cur);
                    return;
                }
                let picked: Vec<u32> = (1..).zip(on.iter()).filter(|(_, b)| **b).map(|(n, _)| n).collect();
                if picked.is_empty() {
                    self.status = t().select_a_page.into();
                } else {
                    self.pages = if picked.len() == on.len() { String::new() } else { join(&picked) };
                    self.mode = Mode::Main;
                }
            }
            _ => {}
        }
    }

    /// A print's result: pages come out of the printer until its jobs are done (the sound plays
    /// once), or the status says what went wrong.
    fn show(&mut self, res: Result<String, String>) {
        if res.is_ok() {
            self.act = Act::Print(Instant::now(), if self.printing.is_empty() { 1 } else { 0 });
            sound::play(Sound::Print);
        }
        self.status = match res {
            Ok(s) if self.dummy => s,
            Ok(s) => match self.save() {
                Ok(()) => s,
                Err(e) => format!("{s}\n\n{}", fill(t().settings_not_saved, &[("e", &e)])).trim_start().into(),
            },
            Err(e) => failed(e),
        }
    }

    /// Remembers the settings: the Print and Scan ones after a print or scan (not the file or
    /// page range, but the files that printed stay as recents), the Settings tab's as they change.
    fn save(&self) -> std::io::Result<()> {
        let path = config_path().ok_or(std::io::Error::other("HOME is not set"))?;
        std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
        let mut text = format!(
            "printer={}\ncolor={}\nduplex={}\nhit_and_run={}\nreverse_back={}\nreverse={}\npaper={}\ncopies={}\nper_sheet={}\nscale={}\nquality={}\n\
             scanner={}\nscan_source={}\nscan_mode={}\nscan_dpi={}\nscan_format={}\n\
             lang={}\ntheme={}\nvolume={}\nmascot={}\ngraphics={}\nscan_folder={}\n",
            self.printers.get(self.printer).map_or(self.printer_pref.as_str(), String::as_str),
            self.color, self.duplex, self.hit_and_run, self.reverse_back, self.reverse, PAPERS[self.paper], self.copies, PER_SHEET[self.per_sheet], SCALES[self.scale], QUALITIES[self.quality],
            self.scanners.as_ref().and_then(|l| l.get(self.scanner)).map_or(self.scanner_pref.as_str(), |(d, _)| d.as_str()),
            SCAN_SOURCES[self.scan_source], SCAN_MODES[self.scan_mode], SCAN_DPI[self.scan_dpi], SCAN_FORMATS[self.scan_format],
            // an empty language follows the system's
            self.lang, pet::THEMES[self.theme].0, sound::volume(), self.mascot, GRAPHICS_PREFS[self.graphics_pref], self.scan_folder,
        );
        for f in &self.recent {
            text.push_str(&format!("recent={f}\n"));
        }
        std::fs::write(path, text)
    }

    /// Applies one saved setting; unknown keys and invalid values are ignored.
    fn apply(&mut self, key: &str, v: &str) {
        let b = v.parse().ok();
        match key {
            "printer" => {
                self.printer_pref = v.to_string();
                self.printer = self.printers.iter().position(|p| p == v).unwrap_or(self.printer);
            }
            "color" => self.color = b.unwrap_or(self.color),
            "duplex" => {
                self.duplex = b.unwrap_or(self.duplex);
                if !self.duplex {
                    self.hit_and_run = false;
                }
            }
            "hit_and_run" => {
                self.hit_and_run = b.unwrap_or(self.hit_and_run);
                if self.hit_and_run {
                    self.duplex = true;
                }
            }
            "reverse_back" => self.reverse_back = b.unwrap_or(self.reverse_back),
            "reverse" => self.reverse = b.unwrap_or(self.reverse),
            "paper" => self.paper = PAPERS.iter().position(|p| *p == v).unwrap_or(self.paper),
            "copies" => self.copies = v.parse().ok().filter(|n| *n > 0).unwrap_or(self.copies),
            "per_sheet" => self.per_sheet = PER_SHEET.iter().position(|n| n.to_string() == v).unwrap_or(self.per_sheet),
            "lang" => self.lang = v.to_string(),
            "theme" => self.theme = pet::THEMES.iter().position(|(name, _)| *name == v).unwrap_or(self.theme),
            "volume" => sound::set_volume(v.parse().unwrap_or(sound::volume())),
            "mascot" => self.mascot = b.unwrap_or(self.mascot),
            "graphics" => self.graphics_pref = GRAPHICS_PREFS.iter().position(|g| *g == v).unwrap_or(self.graphics_pref),
            "scan_folder" => self.scan_folder = v.to_string(),
            "scale" => self.scale = SCALES.iter().position(|n| n.to_string() == v).unwrap_or(self.scale),
            "quality" => self.quality = QUALITIES.iter().position(|q| *q == v).unwrap_or(self.quality),
            "scanner" => self.scanner_pref = v.to_string(),
            "scan_source" => self.scan_source = SCAN_SOURCES.iter().position(|s| *s == v).unwrap_or(self.scan_source),
            "scan_mode" => self.scan_mode = SCAN_MODES.iter().position(|m| *m == v).unwrap_or(self.scan_mode),
            "scan_dpi" => self.scan_dpi = SCAN_DPI.iter().position(|d| d.to_string() == v).unwrap_or(self.scan_dpi),
            "scan_format" => self.scan_format = SCAN_FORMATS.iter().position(|f| *f == v).unwrap_or(self.scan_format),
            // the files that printed, as the config lists them (most recent first)
            "recent" if !self.recent.iter().any(|f| f == v) && self.recent.len() < RECENT => self.recent.push(v.to_string()),
            _ => {}
        }
    }


    fn job(&self, file: &str, pages: Option<String>, reverse: bool, collate: bool) -> Job {
        Job {
            printer: self.printers[self.printer].clone(), file: file.into(), color: self.color, sides: false, paper: PAPERS[self.paper], pages, reverse,
            copies: self.copies, collate, per_sheet: PER_SHEET[self.per_sheet], quality: 3 + self.quality as u32,
        }
    }

    fn files(&self) -> Result<Vec<String>, String> {
        self.printers.get(self.printer).ok_or(t().no_printer_selected)?;
        let files: Vec<String> = split_files(&self.file).iter().map(|f| expand_home(f)).collect();
        if files.is_empty() {
            return Err(t().no_file_selected.into());
        }
        if let Some(f) = files.iter().find(|f| !std::path::Path::new(f).is_file()) {
            return Err(fill(t().file_not_found, &[("file", f)]));
        }
        Ok(files)
    }

    /// Converts the files to PDF in the background, then sends the jobs.
    fn try_print(&mut self) {
        let files = match self.files() {
            Ok(f) => f,
            Err(e) => return self.show(Err(e)),
        };
        let (scale, paper) = (SCALES[self.scale], PAPERS[self.paper]);
        self.spawn(t().preparing, move || {
            let pdfs: Result<Vec<String>, String> = files.iter().map(|f| printable(f, scale, paper)).collect();
            Box::new(move |app: &mut App| {
                let res = pdfs.and_then(|p| app.print_pdfs(p));
                if res.is_ok() {
                    app.remember(&files);
                }
                app.show(res)
            })
        });
    }

    /// The files that printed, most recent first, for the File row's h/l.
    fn remember(&mut self, files: &[String]) {
        for f in files.iter().rev() {
            // the full path, so it is found again when the app starts in another folder
            let f = std::path::absolute(f).map_or_else(|_| f.clone(), |p| p.to_string_lossy().into_owned());
            self.recent.retain(|r| *r != f);
            self.recent.insert(0, f);
        }
        self.recent.truncate(RECENT);
    }

    /// True when the selected printer prints both sides by itself, so Double-sided needs no flipping.
    fn auto_duplex(&self) -> bool {
        !self.dummy && !self.hit_and_run && self.duplex && self.printers.get(self.printer).is_some_and(|q| supports_duplex(q))
    }

    /// Sends a job and follows it in the bubble; `pages` is how many it prints, before number-up and copies.
    fn send(&mut self, job: &Job, pages: usize) -> Result<String, String> {
        let out = self.submit_job(job, pages)?;
        self.follow(&out, job, pages);
        Ok(out)
    }

    fn submit_job(&mut self, job: &Job, pages: usize) -> Result<String, String> {
        if !self.dummy {
            return submit(job);
        }
        let id = format!("{DUMMY_QUEUE}-{}", self.dummy_next_job);
        self.dummy_next_job += 1;
        let sides = pages.div_ceil(job.per_sheet as usize).max(1) as u32 * job.copies;
        self.dummy_jobs.push(DummyJob {
            id: id.clone(),
            description: format!("{} · {}", name(&job.file), extra().simulated),
            sides,
            started: Instant::now(),
            cancelled: false,
        });
        Ok(format!("request id is {id} ({})", job.printer))
    }

    fn follow(&mut self, lp_out: &str, job: &Job, pages: usize) {
        if let Some(id) = job_id(lp_out) {
            self.printing.push((id.into(), pages.div_ceil(job.per_sheet as usize) as u32 * job.copies, 0));
        }
    }

    /// Updates active print progress from polled `(state, printed_sides)` pairs.
    fn apply_job_states(&mut self, states: Vec<(i32, u32)>) {
        // 7 canceled, 8 aborted, 9 completed
        if states.iter().all(|(state, _)| *state >= 7) {
            let ok = states.iter().all(|(state, _)| *state == 9);
            if self.dummy {
                let done: Vec<String> = self.printing.iter().map(|(id, ..)| id.clone()).collect();
                self.dummy_jobs.retain(|job| !done.contains(&job.id));
            }
            self.printing.clear();
            self.act = if ok { Act::Print(Instant::now(), 1) } else { Act::Idle };
            if ok {
                // Ink levels may have changed; don't leave the pre-print values cached for 20s.
                self.checked = Instant::now() - Duration::from_secs(20);
                if !matches!(self.mode, Mode::Flip { .. }) && !self.status.starts_with(t().error) {
                    self.status = if self.dummy { extra().demo_done.into() } else { t().printed.into() };
                }
            } else if matches!(self.mode, Mode::Flip { .. }) {
                self.mode = Mode::Main;
            }
            return;
        }
        for ((_, sides, done), (state, n)) in self.printing.iter_mut().zip(states) {
            *done = match state {
                9 => *sides,
                7 | 8 => *done,
                _ => (*done).max(n).min(*sides),
            };
        }
    }

    /// The bubble while printing: the page coming out of all that were sent, a bar, and any news.
    fn progress(&self) -> String {
        let (done, total) = self.printing.iter().fold((0, 0), |(d, t), (_, sides, n)| (d + n, t + sides));
        let total = total.max(1);
        let bar = (10 * done / total) as usize;
        let page = fill(t().printing_page, &[("i", &(done + 1).min(total)), ("n", &total)]);
        let mut text = format!("{page}\n{}{}", "█".repeat(bar), "░".repeat(10 - bar));
        // While the front side prints, keep progress and status in the printer bubble.
        // The flip popup is reserved for the moment when the user must turn the stack.
        let news = Some(self.status.clone()).filter(|s| !s.is_empty() && !matches!(self.mode, Mode::Flip { job: None, .. }));
        for s in [news, self.complaint()].into_iter().flatten() {
            text += &format!("\n\n{s}");
        }
        text
    }

    /// Validates page counts and ranges for every PDF in the batch before any job is submitted.
    fn prepare_batch(&self, pdfs: Vec<String>, auto: bool, use_range: bool) -> Result<Vec<(Job, usize)>, String> {
        let pages = if use_range { self.pages.trim() } else { "" };
        let all = pages.is_empty() || pages == "all";
        // the last file first too, so the whole stack comes out in order
        let pdfs: Vec<String> = if self.reverse && !auto { pdfs.into_iter().rev().collect() } else { pdfs };
        let mut jobs = Vec::with_capacity(pdfs.len());
        for p in &pdfs {
            let total = page_count(p);
            // checked against each PDF before sending any job
            let range = if all { None } else { Some(parse_ranges(pages, total.ok_or(t().unreadable_pdf)?)?) };
            let n = range.as_ref().map_or(total.unwrap_or(1) as usize, Vec::len);
            let mut job = self.job(p, range.map(|r| join(&r)), self.reverse && !auto, true);
            job.sides = auto;
            jobs.push((job, n));
        }
        Ok(jobs)
    }

    fn print_pdfs(&mut self, pdfs: Vec<String>) -> Result<String, String> {
        self.send_pdfs(pdfs, true)
    }

    fn send_pdfs(&mut self, pdfs: Vec<String>, use_range: bool) -> Result<String, String> {
        // a printer with its own duplexer gets one job printing both sides; the rest flip by hand
        let auto = self.auto_duplex();
        if self.duplex && !auto {
            // validate every PDF in the batch upfront before printing file 1's front side
            let range_str = if use_range { self.pages.as_str() } else { "" };
            for f in &pdfs {
                let total = page_count(f).ok_or(t().unreadable_pdf)?;
                parse_ranges(range_str, total)?;
            }
            return self.duplex(pdfs, 0, String::new(), use_range);
        }
        for (job, n) in self.prepare_batch(pdfs, auto, use_range)? {
            self.send(&job, n)?;
        }
        Ok(String::new())
    }

    /// Prints the front of files[i..] until one needs flipping, then waits in Mode::Flip.
    fn duplex(&mut self, files: Vec<String>, mut i: usize, mut done: String, use_range: bool) -> Result<String, String> {
        self.mode = Mode::Main;
        while let Some(file) = files.get(i) {
            i += 1;
            let head = if files.len() > 1 { fill(t().file_of, &[("i", &i), ("n", &files.len()), ("name", &name(file))]) + "\n" } else { String::new() };
            let pdf = file.clone();
            let total = page_count(&pdf).ok_or(t().unreadable_pdf)?;
            // page-ranges picks pages before number-up groups them, so split whole sheet sides
            let pages = parse_ranges(if use_range { &self.pages } else { "" }, total)?;
            let per_sheet = PER_SHEET[self.per_sheet] as usize;
            let (pdf, front, back) = prepare_duplex(&pdf, total, &pages, per_sheet)?;
            let id = self.send(&self.job(&pdf, Some(join(&front)), false, true), front.len())?;
            if back.is_empty() {
                done += &format!("{head}{}\n\n", fill(t().one_page, &[("id", &job_no(&id))]));
                continue;
            }
            let sent = fill(t().front_sent, &[("id", &job_no(&id))]);
            let steps = format!("{done}{head}{sent}\n\n{}", t().flip_steps);
            let wait = format!("{done}{head}{sent}\n\n{}", t().printing_front);
            // unparsable lp output: "" is never listed as active, so the steps show right away
            let job = Some(job_id(&id).unwrap_or_default().to_string());
            let back = (self.job(&pdf, Some(join(&back)), self.reverse_back, true), back.len());
            self.mode = Mode::Flip { job, steps, back, files, next: i, use_range, auto_at: None };
            return Ok(wait);
        }
        Ok(done.trim_end().to_string())
    }

    fn flip_front_done(&mut self) {
        if let Mode::Flip { job, steps, auto_at, .. } = &mut self.mode {
            *job = None;
            self.status = std::mem::take(steps);
            *auto_at = self.hit_and_run.then(|| Instant::now() + HIT_AND_RUN_WAIT);
        }
    }

    fn maybe_auto_back(&mut self) {
        if let Mode::Flip { job: None, auto_at: Some(deadline), .. } = self.mode
            && Instant::now() >= deadline
        {
            let res = self.back_side();
            self.show(res);
        }
    }

    fn back_side(&mut self) -> Result<String, String> {
        let Mode::Flip { back, files, next, use_range, .. } = std::mem::replace(&mut self.mode, Mode::Main) else {
            return Ok(String::new());
        };
        let id = self.send(&back.0, back.1)?;
        self.duplex(files, next, fill(t().back_sent, &[("id", &job_no(&id))]) + "\n\n", use_range)
    }
}

impl App {
    /// Sends the scanned page preview to the terminal using Kitty graphics or Sixel protocol.
    fn sync_image(&mut self) {
        match self.graphics {
            Graphics::Kitty(tmux) => {
                let area = self.preview_area.get();
                let want = self.preview_png().map(|p| (p, area.width, area.height));
                if want.is_none() {
                    if self.sent.take().is_some() {
                        emit(&kitty(&format!("a=d,d=I,i={},q=2", image_id()), "", tmux));
                    }
                } else if want != self.sent && area.width > 0 {
                    let (png, c, r) = want.clone().unwrap_or_default();
                    kitty_send(&png, c, r, tmux);
                    self.sent = want;
                }
            }
            Graphics::Sixel => {
                let area = self.preview_area.get();
                let clear = |buf: &mut String| {
                    for r in 0..area.height {
                        buf.push_str(&format!("\x1b[{};{}H{:w$}", area.y + 1 + r, area.x + 1, " ", w = area.width as usize));
                    }
                };
                let shown = if self.popup_open() { None } else { self.shown() };
                let Some((png, (w, h, px))) = shown else {
                    // wipe the last image, ratatui does not know it is there
                    if self.sent.take().is_some() {
                        let mut buf = String::new();
                        clear(&mut buf);
                        emit(&buf);
                    }
                    return;
                };
                let want = Some((png, area.width, area.height));
                if want != self.sent && area.width > 0 && area.height > 0 {
                    let max_w = (area.width as usize).saturating_sub(1) * 10;
                    let max_h = (area.height as usize) * 18;
                    if max_w > 0 && max_h > 0 && *w > 0 && *h > 0 {
                        let scale = (max_w as f32 / *w as f32).min(max_h as f32 / *h as f32);
                        let ow = ((*w as f32 * scale) as usize).clamp(10, max_w);
                        let oh = (((*h as f32 * scale) as usize).div_ceil(6).max(1) * 6).min(max_h / 6 * 6);
                        if ow > 0 && oh > 0 {
                            let small = downscale(*w, *h, px, ow, oh);
                            let sixel = sixel_encode(ow, oh, &small);
                            let mut buf = String::new();
                            clear(&mut buf);
                            let cols_used = ((ow as f32 / 10.0).ceil() as u16).min(area.width);
                            let offset_x = (area.width.saturating_sub(cols_used)) / 2;
                            let x = area.x + 1 + offset_x;
                            let y = area.y + 1;
                            buf.push_str(&format!("\x1b[{y};{x}H{sixel}\x1b[?25l"));
                            emit(&buf);
                        }
                    }
                    self.sent = want;
                }
            }
            Graphics::None => {}
        }
    }

    /// What the printer says about the selected row when there is no news.
    fn chat(&self) -> String {
        let n = |template: &str, n: &dyn std::fmt::Display| fill(template, &[("n", n)]);
        if self.tab == Tab::Settings {
            return match self.sel {
                LANG => t().lang_chat.into(),
                THEME => t().theme_chat.into(),
                VOLUME if sound::volume() == 0 => t().muted_chat.into(),
                VOLUME => t().volume_chat.into(),
                MASCOT => t().mascot_chat.into(),
                GRAPHICS => t().graphics_chat.into(),
                _ => t().folder_chat.into(),
            };
        }
        if self.tab == Tab::Scan {
            let kept = self.scans.iter().filter(|p| p.keep).count();
            let feeder = self.scan_source != 0;
            return match self.sel {
                0 if self.scanners.as_ref().is_some_and(Vec::is_empty) => t().no_scanner_yet.into(),
                0 => t().search_again.into(),
                1 if feeder => t().source_chat.into(),
                1 => t().scan_chat.into(),
                2 => fill(t().mode_chat, &[("mode", &t().scan_modes[self.scan_mode])]),
                3 if SCAN_DPI[self.scan_dpi] >= 600 => n(t().dpi_high, &SCAN_DPI[self.scan_dpi]),
                3 => n(t().dpi_chat, &SCAN_DPI[self.scan_dpi]),
                4 if SCAN_FORMATS[self.scan_format] == "OCR" => t().ocr_chat.into(),
                4 => t().format_chat.into(),
                SAVE_AS => t().save_as_chat.into(),
                SCAN if feeder => t().source_chat.into(),
                SCAN => t().scan_chat.into(),
                PAGE if self.scans.is_empty() => t().pages_here.into(),
                PAGE => t().page_keys.into(),
                SAVE if kept == 0 => t().nothing_to_save.into(),
                SAVE if kept == 1 => t().ready_one.into(),
                SAVE => n(t().ready_many, &kept),
                COPY if self.scans.is_empty() => t().copy_chat.into(),
                COPY if kept == 1 => t().copy_one_chat.into(),
                COPY => n(t().copy_many_chat, &kept),
                _ => t().discard_chat.into(),
            };
        }
        match self.sel {
            0 if self.printers.is_empty() => t().no_printer_yet.into(),
            0 if self.printer_state().is_some_and(|s| s.ink.iter().any(|i| i.2)) => t().ink_low.into(),
            0 => fill(t().at_service, &[("name", &self.labels.get(self.printer).map_or(t().your_printer, String::as_str))]),
            FILE if self.file.is_empty() => t().feed_me.into(),
            FILE => t().other_files.into(),
            2 if self.color => t().colors.into(),
            2 => t().grayscale_chat.into(),
            3 if self.hit_and_run => extra().hit_and_run_chat.into(),
            3 if self.duplex => t().duplex_chat.into(),
            3 => t().one_side.into(),
            4 if !self.duplex => t().order_chat.into(),
            4 => t().back_order_chat.into(),
            PAGES => t().pages_chat.into(),
            6 => fill(t().paper_chat, &[("paper", &PAPERS[self.paper])]),
            7 if self.copies >= 10 => n(t().copies_lots, &self.copies),
            7 if self.copies == 1 => t().copies_one.into(),
            7 => n(t().copies_many, &self.copies),
            8 if PER_SHEET[self.per_sheet] > 1 => n(t().per_sheet_many, &PER_SHEET[self.per_sheet]),
            8 => t().per_sheet_one.into(),
            SCALE => match SCALES[self.scale] {
                100 => t().scale_same.into(),
                s if s > 100 => n(t().scale_big, &s),
                s => n(t().scale_small, &s),
            },
            QUALITY => t().quality_chat[self.quality].into(),
            PRINT => t().print_chat.into(),
            ADD => t().add_chat.into(),
            _ => t().queue_chat.into(),
        }
    }

    fn preview_png(&self) -> Option<String> {
        self.shown().map(|(png, _)| png)
    }

    /// Popups cover Sixel image cells, so temporarily hide the full-size preview.
    fn popup_open(&self) -> bool {
        !matches!(self.mode, Mode::Main | Mode::Insert | Mode::Flip { job: Some(_), .. })
    }

    /// Asks the selected printer how it is doing: when it changes, and every 20 seconds.
    fn check_printer(&mut self) {
        if self.dummy {
            return;
        }
        let Some(queue) = self.printers.get(self.printer).cloned() else { return };
        let known = self.state.as_ref().is_some_and(|(q, _)| *q == queue);
        if self.checking.is_some() || (known && self.checked.elapsed() < Duration::from_secs(20)) {
            return;
        }
        self.checked = Instant::now();
        self.checking = Some(task(move || {
            let state = printer_state(&queue);
            Box::new(move |app: &mut App| app.state = Some((queue, state)))
        }));
    }

    /// Asks the selected scanner what it can do, once for each scanner.
    fn check_scanner(&mut self) {
        let Some(device) = self.scanners.as_ref().and_then(|s| s.get(self.scanner)).map(|(d, _)| d.clone()) else { return };
        if self.asking_scanner.is_some() || self.scan_caps.as_ref().is_some_and(|(d, _)| *d == device) {
            return;
        }
        self.asking_scanner = Some(task(move || {
            let caps = scanner_caps(&device).unwrap_or_else(ScannerCaps::unknown);
            Box::new(move |app: &mut App| app.scan_caps = Some((device, caps)))
        }));
    }

    /// What the selected scanner can do, as far as it is known.
    fn scanner_caps(&self) -> ScannerCaps {
        let device = self.scanners.as_ref().and_then(|s| s.get(self.scanner)).map(|(d, _)| d);
        self.scan_caps.as_ref().filter(|(d, _)| Some(d) == device).map_or_else(ScannerCaps::unknown, |(_, c)| c.clone())
    }

    /// The selected printer's last known state.
    fn printer_state(&self) -> Option<&PrinterState> {
        self.state.as_ref().filter(|(q, _)| self.printers.get(self.printer) == Some(q)).map(|(_, s)| s)
    }

    /// How the printer looks while nothing else happens, from its worst problem.
    fn mood(&self) -> Mood {
        if self.printers.is_empty() && self.backend.is_some() {
            return Mood::Off;
        }
        let problems = self.printer_state().map_or(&[][..], |s| s.problems.as_slice());
        let has = |names: &[&str]| problems.iter().any(|p| names.contains(&p.as_str()));
        if has(&["offline", "shutdown", "connecting-to-device", "timed-out", "stopped", "paused"]) {
            Mood::Off
        } else if has(&["media-empty", "media-needed"]) {
            Mood::NoPaper
        } else if problems.is_empty() {
            Mood::Fine
        } else {
            Mood::Trouble
        }
    }

    /// What the printer says about its worst problem, if it has one.
    fn complaint(&self) -> Option<String> {
        if self.printers.is_empty() {
            return backend_text(self.backend);
        }
        let problem = self.printer_state()?.problems.first()?;
        Some(match problem.as_str() {
            "media-empty" | "media-needed" => t().no_paper.into(),
            "media-jam" => t().jam.into(),
            "door-open" | "cover-open" | "interlock-open" => t().door_open.into(),
            "marker-supply-empty" | "toner-empty" => t().no_ink.into(),
            "offline" | "shutdown" | "connecting-to-device" | "timed-out" => t().offline.into(),
            "stopped" | "paused" => t().paused.into(),
            "output-area-full" => t().tray_full.into(),
            "input-tray-missing" => t().tray_missing.into(),
            other => fill(t().problem, &[("reason", &other)]),
        })
    }

    /// The image in the preview panel: its full-quality PNG and its thumbnail.
    fn shown(&self) -> Option<(String, &Thumb)> {
        match (self.tab, &self.view) {
            (Tab::Scan, _) => self.scans.get(self.cur).map(|p| (format!("{}.preview.png", p.file), &p.thumb)),
            (Tab::Print, Some((_, Ok(v)))) => Some((format!("{}.preview.png", v.png), &v.thumb)),
            _ => None,
        }
    }

    /// Puts the language, theme, volume and image preview settings into effect.
    fn apply_settings(&mut self) {
        let before = t().code;
        i18n::set(if self.lang.is_empty() { system_language() } else { self.lang.clone() }.as_str());
        self.clear |= t().code != before;
        if self.dummy {
            self.labels = vec![extra().demo_printer.into()];
            self.scanners = Some(vec![(DUMMY_SCANNER.into(), extra().demo_scanner.into())]);
        }
        pet::set_theme(self.theme);
        let graphics = match GRAPHICS_PREFS[self.graphics_pref] {
            "kitty" => Graphics::Kitty(std::env::var_os("TMUX").is_some()),
            "sixel" => Graphics::Sixel,
            "blocks" => Graphics::None,
            _ => detect_graphics(),
        };
        if graphics != self.graphics {
            // the old image stays on screen otherwise
            if let (Graphics::Kitty(tmux), Some(_)) = (self.graphics, &self.sent) {
                emit(&kitty(&format!("a=d,d=I,i={},q=2", image_id()), "", tmux));
            }
            self.graphics = graphics;
            self.sent = None;
        }
    }

    /// Saves the settings right away, as the Settings tab changes them.
    fn save_settings(&mut self) {
        if self.dummy {
            return;
        }
        if let Err(e) = self.save() {
            self.status = fill(t().settings_not_saved, &[("e", &e)]);
        }
    }

    /// Renders the Print tab preview in the background whenever what it should show changes.
    fn sync_view(&mut self) {
        if self.tab != Tab::Print || matches!(self.mode, Mode::Insert) {
            return;
        }
        let files = split_files(&self.file);
        self.view_file = self.view_file.min(files.len().saturating_sub(1));
        let Some(file) = files.get(self.view_file).map(|f| expand_home(f)) else {
            self.view = None;
            return;
        };
        let key = ViewKey {
            file,
            pages: self.pages.clone(),
            scale: SCALES[self.scale],
            paper: PAPERS[self.paper],
            per_sheet: PER_SHEET[self.per_sheet],
            idx: self.view_page,
        };
        if self.view.as_ref().is_some_and(|(k, _)| *k == key) || self.viewing.is_some() {
            return;
        }
        let k = key.clone();
        // one render at a time: a running one is left to finish (it writes a shared PDF), and the
        // next loop pass starts the render for the page wanted by then, so keypresses coalesce
        self.viewing = Some((key, task(move || {
            let res = render_view(&k);
            Box::new(move |app: &mut App| app.view = Some((k, res)))
        })));
    }

    /// Page row keys; returns false for keys it does not use.
    fn page_key(&mut self, c: char, dd: bool) -> bool {
        let i = self.cur;
        match c {
            'r' => self.scans[i].rot = (self.scans[i].rot + 90) % 360,
            'R' => self.scans[i].rot = (self.scans[i].rot + 270) % 360,
            'f' => self.scans[i].filter = (self.scans[i].filter + 1) % FILTERS.len(),
            'x' | ' ' => {
                self.scans[i].keep = !self.scans[i].keep;
                return true;
            }
            '<' | '>' => {
                let j = if c == '<' { i.checked_sub(1) } else { Some(i + 1).filter(|j| *j < self.scans.len()) };
                if let Some(j) = j {
                    self.scans.swap(i, j);
                    self.cur = j;
                }
                return true;
            }
            'd' if dd => {
                self.forget_deleted();
                self.deleted = Some((i, self.scans.remove(i)));
                self.cur = i.min(self.scans.len().saturating_sub(1));
                self.status = format!("{}  [u] {}", fill(t().page_deleted, &[("n", &(i + 1))]), extra().k_undo);
                return true;
            }
            'd' => return true, // wait for the second d
            's' => {
                if self.busy.is_none() {
                    self.scan_page(false, Some(self.scans[i].orig.clone()));
                }
                return true;
            }
            _ => return false,
        }
        self.edit_page();
        true
    }

    /// Re-renders the current page from its original with its rotation and filter.
    fn edit_page(&mut self) {
        let p = &self.scans[self.cur];
        let (orig, rot, filter) = (p.orig.clone(), p.rot, p.filter);
        // a newer edit replaces a running one: dropping the old receiver discards its result
        self.editing = Some(task(move || {
            let res = edit_page(&orig, rot, filter);
            Box::new(move |app: &mut App| match res {
                // the page may have moved meanwhile, and only the latest edit counts
                Ok((file, thumb)) => {
                    if let Some(p) = app.scans.iter_mut().find(|p| p.orig == orig && (p.rot, p.filter) == (rot, filter)) {
                        p.file = file;
                        p.thumb = thumb;
                    }
                }
                Err(e) => app.status = failed(e),
            })
        }));
    }

    fn find_scanners(&mut self, full: bool) {
        if self.dummy {
            self.scanners = Some(vec![(DUMMY_SCANNER.into(), extra().demo_scanner.into())]);
            self.scanner = 0;
            self.status = String::new();
            return;
        }
        self.spawn(t().searching_scanners, move || {
            let list = scanners(full);
            Box::new(move |app: &mut App| {
                app.scanner = list.iter().position(|(d, _)| *d == app.scanner_pref).unwrap_or(0);
                app.status = if list.is_empty() {
                    fill(t().no_scanners, &[("hint", &t().hints()[1])])
                } else {
                    String::new()
                };
                app.scanners = Some(list);
            })
        });
    }

    /// Drops the page kept for undo, and its files unless it is among the discarded ones.
    fn forget_deleted(&mut self) {
        if let Some((_, page)) = self.deleted.take()
            && !self.discarded.iter().any(|p| p.orig == page.orig)
        {
            clean_scan_files(&[page.orig]);
        }
    }

    /// Puts the last deleted page back where it was.
    fn undo_delete(&mut self) {
        if let Some((i, page)) = self.deleted.take() {
            let i = i.min(self.scans.len());
            self.scans.insert(i, page);
            self.cur = i;
            self.status = fill(extra().page_restored, &[("n", &(i + 1))]);
        }
    }

    fn scan_enter(&mut self) {
        match self.sel {
            0 => self.find_scanners(true),
            SCAN => self.scan_page(false, None),
            SAVE => self.save_scans(),
            COPY => self.copy(),
            DISCARD => {
                self.forget_deleted();
                // kept, not dropped: `u` brings them back while none are left; any older discarded batch is cleaned
                let old: Vec<String> = self
                    .discarded
                    .drain(..)
                    .map(|p| p.orig)
                    .filter(|o| !self.scans.iter().any(|p| p.orig == *o))
                    .collect();
                clean_scan_files(&old);
                self.discarded = std::mem::take(&mut self.scans);
                self.cur = 0;
                self.status = t().discarded.into();
            }
            _ => {}
        }
    }

    /// Scans a page; `then_copy` prints it right away (Copy with nothing scanned yet),
    /// `retake` replaces the page scanned from that original instead of adding one. With the
    /// document feeder, scanning goes to the end of the stack, one page after another.
    fn scan_page(&mut self, then_copy: bool, retake: Option<String>) {
        let Some((device, _)) = self.scanners.as_ref().and_then(|l| l.get(self.scanner)).cloned() else {
            return self.status = failed(t().no_scanner_selected);
        };
        let dir = temp_base().join("scan");
        let n = retake.as_ref().and_then(|o| self.scans.iter().position(|p| p.orig == *o)).unwrap_or(self.scans.len()) + 1;
        // unique name: pages can be deleted and reordered, and old edits must not be reused
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let (mode, dpi, paper) = (SCAN_MODES[self.scan_mode], SCAN_DPI[self.scan_dpi], PAPERS[self.paper]);
        let source = SCAN_SOURCES[self.scan_source];
        // the feeder is read to the end of the stack; a retake is one page
        let stack = source != "Flatbed" && retake.is_none();
        self.scanning = true;
        sound::play(Sound::Scan);
        self.spawn(fill(t().scanning, &[("n", &n)]), move || {
            // the pages of one feeder run share the stamp: page-<stamp>, page-<stamp>-1, ...
            let res = std::fs::create_dir_all(&dir)
                .map_err(|e| e.to_string())
                .and_then(|_| {
                    scan_pages(&device, mode, dpi, paper, source, stack, |i| {
                        let name = if i == 0 { format!("page-{stamp}") } else { format!("page-{stamp}-{i}") };
                        dir.join(name).to_string_lossy().into_owned()
                    })
                })
                .and_then(|paths| {
                    paths
                        .into_iter()
                        .map(|path| thumbnail(&path).map(|thumb| (path, thumb)))
                        .collect::<Result<Vec<_>, _>>()
                });
            Box::new(move |app: &mut App| {
                app.scanning = false;
                app.status = match res {
                    Ok(pages) => {
                        sound::play(Sound::Done);
                        let m = pages.len();
                        let mut pages = pages
                            .into_iter()
                            .map(|(path, thumb)| ScannedPage { orig: path.clone(), file: path, dpi, rot: 0, filter: 0, keep: true, thumb });
                        // the page to retake may have been moved or deleted meanwhile
                        if let Some(i) = retake.and_then(|o| app.scans.iter().position(|p| p.orig == o)) {
                            if let Some(page) = pages.next() {
                                let old_orig = std::mem::replace(&mut app.scans[i], page).orig;
                                if !app.discarded.iter().any(|p| p.orig == old_orig) {
                                    clean_scan_files(&[old_orig]);
                                }
                                app.cur = i;
                            }
                            return app.status = fill(t().page_rescanned, &[("n", &(i + 1))]);
                        }
                        app.scans.extend(pages);
                        app.cur = app.scans.len() - 1;
                        if then_copy {
                            return app.copy();
                        }
                        if stack {
                            // the whole stack: what is ready on the Page row, not one page at a time
                            match m {
                                1 => t().ready_one.into(),
                                m => fill(t().ready_many, &[("n", &m)]),
                            }
                        } else {
                            fill(t().scanned, &[("n", &n)])
                        }
                    }
                    Err(e) => failed(e),
                }
            })
        });
    }

    /// Photocopy: prints the kept pages at their real size with the Print tab's printer, color,
    /// sides, order, paper, copies and scale; with nothing scanned yet it scans a page first.
    fn copy(&mut self) {
        if self.printers.is_empty() {
            return self.status = failed(t().no_printer_for_copy);
        }
        if self.scans.is_empty() {
            return self.scan_page(true, None);
        }
        let (files, dpi): (Vec<String>, Vec<u32>) = self.scans.iter().filter(|p| p.keep).map(|p| (p.file.clone(), p.dpi)).unzip();
        if files.is_empty() {
            return self.status = failed(t().no_pages_copy);
        }
        if self.editing.is_some() {
            return self.status = t().edit_running.into();
        }
        let pdf = temp_base().join("scan").join("copy.pdf");
        let (scale, paper) = (SCALES[self.scale], PAPERS[self.paper]);
        self.spawn(t().printing_copy, move || {
            let res = images_to_pdf(&files, &dpi, &[])
                .and_then(|data| {
                    if let Some(parent) = pdf.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    std::fs::write(&pdf, data).map_err(|e| format!("{}: {e}", pdf.display()))
                })
                .and_then(|_| printable(&pdf.to_string_lossy(), scale, paper));
            Box::new(move |app: &mut App| {
                let res = res.and_then(|file| app.send_pdfs(vec![file], false));
                app.show(res)
            })
        });
    }

    fn save_scans(&mut self) {
        let (files, dpi): (Vec<String>, Vec<u32>) = self.scans.iter().filter(|p| p.keep).map(|p| (p.file.clone(), p.dpi)).unzip();
        if files.is_empty() {
            return self.status = failed(t().no_pages_save);
        }
        if self.editing.is_some() {
            return self.status = t().edit_running.into();
        }
        let origs: Vec<String> = self.scans.iter().map(|p| p.orig.clone()).collect();
        let out = expand_home(self.save_as.trim());
        let out = out.trim_end_matches(".pdf").trim_end_matches(".png").to_string();
        let format = SCAN_FORMATS[self.scan_format];
        // the searchable PDF reads in the app's language
        let lang = t().code;
        self.spawn(t().saving, move || {
            let res = save_scans(&files, &out, format, &dpi, lang);
            Box::new(move |app: &mut App| {
                app.status = match res {
                    Ok(written) => {
                        let clean: Vec<String> = origs.into_iter().filter(|o| !app.discarded.iter().any(|p| p.orig == *o)).collect();
                        clean_scan_files(&clean);
                        app.scans.clear();
                        app.cur = 0;
                        app.save_as = default_scan_name(&app.scan_folder);
                        if !app.dummy {
                            let _ = app.save();
                        }
                        sound::play(Sound::Done);
                        let written: Vec<String> = written.iter().map(|p| tilde(p)).collect();
                        fill(t().saved, &[("files", &written.join(", "))])
                    }
                    Err(e) => failed(e),
                }
            })
        });
    }
}

fn emit(s: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(s.as_bytes()).and_then(|_| stdout.flush());
}

/// Sends a PNG to a Kitty/Ghostty terminal: by file path locally, or chunked inline over SSH.
fn kitty_send(png: &str, c: u16, r: u16, tmux: bool) {
    let id = image_id();
    if std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none() {
        emit(&kitty(&format!("a=T,U=1,f=100,t=f,i={id},q=2,c={c},r={r}"), &base64(png.as_bytes()), tmux));
        return;
    }
    let Ok(bytes) = std::fs::read(png) else { return };
    let b64 = base64(&bytes);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = usize::from(i + 1 < chunks.len());
        let ctrl = if i == 0 {
            format!("a=T,U=1,f=100,t=d,i={id},q=2,c={c},r={r},m={more}")
        } else {
            format!("m={more}")
        };
        out.push_str(&kitty(&ctrl, &String::from_utf8_lossy(chunk), tmux));
    }
    emit(&out);
}

/// Image ids are global to the terminal, so derive ours from the pid (24 bits, sent as the placeholder's RGB color).
fn image_id() -> u32 {
    std::process::id() & 0xFF_FFFF | 1
}

/// Row/column numbers for kitty Unicode placeholders (kitty's rowcolumn-diacritics.txt).
const DIACRITICS: &str = "\u{0305}\u{030D}\u{030E}\u{0310}\u{0312}\u{033D}\u{033E}\u{033F}\u{0346}\u{034A}\u{034B}\u{034C}\u{0350}\u{0351}\u{0352}\u{0357}\u{035B}\u{0363}\u{0364}\u{0365}\u{0366}\u{0367}\u{0368}\u{0369}\u{036A}\u{036B}\u{036C}\u{036D}\u{036E}\u{036F}\u{0483}\u{0484}\u{0485}\u{0486}\u{0487}\u{0592}\u{0593}\u{0594}\u{0595}\u{0597}\u{0598}\u{0599}\u{059C}\u{059D}\u{059E}\u{059F}\u{05A0}\u{05A1}\u{05A8}\u{05A9}\u{05AB}\u{05AC}\u{05AF}\u{05C4}\u{0610}\u{0611}\u{0612}\u{0613}\u{0614}\u{0615}\u{0616}\u{0617}\u{0657}\u{0658}\u{0659}\u{065A}\u{065B}\u{065D}\u{065E}\u{06D6}\u{06D7}\u{06D8}\u{06D9}\u{06DA}\u{06DB}\u{06DC}\u{06DF}\u{06E0}\u{06E1}\u{06E2}\u{06E4}\u{06E7}\u{06E8}\u{06EB}\u{06EC}\u{0730}\u{0732}\u{0733}\u{0735}\u{0736}\u{073A}\u{073D}\u{073F}\u{0740}\u{0741}\u{0743}\u{0745}\u{0747}\u{0749}\u{074A}\u{07EB}\u{07EC}\u{07ED}\u{07EE}\u{07EF}\u{07F0}\u{07F1}\u{07F3}\u{0816}\u{0817}\u{0818}\u{0819}\u{081B}\u{081C}\u{081D}\u{081E}\u{081F}\u{0820}\u{0821}\u{0822}\u{0823}\u{0825}\u{0826}\u{0827}\u{0829}\u{082A}\u{082B}\u{082C}\u{082D}\u{0951}\u{0953}\u{0954}\u{0F82}\u{0F83}\u{0F86}\u{0F87}\u{135D}\u{135E}\u{135F}\u{17DD}\u{193A}\u{1A17}\u{1A75}\u{1A76}\u{1A77}\u{1A78}\u{1A79}\u{1A7A}\u{1A7B}\u{1A7C}\u{1B6B}\u{1B6D}\u{1B6E}\u{1B6F}\u{1B70}\u{1B71}\u{1B72}\u{1B73}\u{1CD0}\u{1CD1}\u{1CD2}\u{1CDA}\u{1CDB}\u{1CE0}\u{1DC0}\u{1DC1}\u{1DC3}\u{1DC4}\u{1DC5}\u{1DC6}\u{1DC7}\u{1DC8}\u{1DC9}\u{1DCB}\u{1DCC}\u{1DD1}\u{1DD2}\u{1DD3}\u{1DD4}\u{1DD5}\u{1DD6}\u{1DD7}\u{1DD8}\u{1DD9}\u{1DDA}\u{1DDB}\u{1DDC}\u{1DDD}\u{1DDE}\u{1DDF}\u{1DE0}\u{1DE1}\u{1DE2}\u{1DE3}\u{1DE4}\u{1DE5}\u{1DE6}\u{1DFE}\u{20D0}\u{20D1}\u{20D4}\u{20D5}\u{20D6}\u{20D7}\u{20DB}\u{20DC}\u{20E1}\u{20E7}\u{20E9}\u{20F0}\u{2CEF}\u{2CF0}\u{2CF1}\u{2DE0}\u{2DE1}\u{2DE2}\u{2DE3}\u{2DE4}\u{2DE5}\u{2DE6}\u{2DE7}\u{2DE8}\u{2DE9}\u{2DEA}\u{2DEB}\u{2DEC}\u{2DED}\u{2DEE}\u{2DEF}\u{2DF0}\u{2DF1}\u{2DF2}\u{2DF3}\u{2DF4}\u{2DF5}\u{2DF6}\u{2DF7}\u{2DF8}\u{2DF9}\u{2DFA}\u{2DFB}\u{2DFC}\u{2DFD}\u{2DFE}\u{2DFF}\u{A66F}\u{A67C}\u{A67D}\u{A6F0}\u{A6F1}\u{A8E0}\u{A8E1}\u{A8E2}\u{A8E3}\u{A8E4}\u{A8E5}\u{A8E6}\u{A8E7}\u{A8E8}\u{A8E9}\u{A8EA}\u{A8EB}\u{A8EC}\u{A8ED}\u{A8EE}\u{A8EF}\u{A8F0}\u{A8F1}\u{AAB0}\u{AAB2}\u{AAB3}\u{AAB7}\u{AAB8}\u{AABE}\u{AABF}\u{AAC1}\u{FE20}\u{FE21}\u{FE22}\u{FE23}\u{FE24}\u{FE25}\u{FE26}\u{10A0F}\u{10A38}\u{1D185}\u{1D186}\u{1D187}\u{1D188}\u{1D189}\u{1D1AA}\u{1D1AB}\u{1D1AC}\u{1D1AD}\u{1D242}\u{1D243}\u{1D244}";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Graphics {
    None,
    Kitty(bool),
    Sixel,
}

/// Kitty graphics protocol support: kitty and Ghostty, directly or through tmux when
/// `allow-passthrough` is on. Returns Some(inside tmux).
fn kitty_graphics() -> Option<bool> {
    let var = |k| std::env::var(k).unwrap_or_default();
    let known = |term: &str| {
        let t = term.to_ascii_lowercase();
        t.contains("kitty") || t.contains("ghostty")
    };
    if std::env::var_os("TMUX").is_some() {
        let tmux = |args: &[&str]| std::process::Command::new("tmux").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let outer = tmux(&["display", "-p", "#{client_termname}"]).unwrap_or_default();
        let passthrough = tmux(&["show", "-gv", "allow-passthrough"]).unwrap_or_default();
        return (known(&outer) && (passthrough == "on" || passthrough == "all")).then_some(true);
    }
    (known(&var("TERM")) || known(&var("TERM_PROGRAM")) || !var("KITTY_WINDOW_ID").is_empty()).then_some(false)
}

fn detect_graphics() -> Graphics {
    let var = |k| std::env::var(k).unwrap_or_default().to_ascii_lowercase();
    let pref = var("PRINTERTUI_GRAPHICS");
    if pref == "sixel" {
        return Graphics::Sixel;
    }
    if pref == "kitty" {
        return Graphics::Kitty(std::env::var_os("TMUX").is_some());
    }
    if pref == "none" {
        return Graphics::None;
    }
    if let Some(tmux) = kitty_graphics() {
        return Graphics::Kitty(tmux);
    }
    let term = var("TERM");
    let prog = var("TERM_PROGRAM");
    if std::env::var_os("WT_SESSION").is_some()
        || std::env::var_os("WT_PROFILE_ID").is_some()
        || term.contains("sixel")
        || term.contains("foot")
        || prog.contains("mintty")
        || prog.contains("contour")
        || prog.contains("wezterm")
    {
        return Graphics::Sixel;
    }
    Graphics::None
}

/// Where scans go unless the settings say otherwise: XDG Documents, ~/Documents, or ~ without one.
fn default_scan_folder() -> String {
    if let Some(dir) = std::env::var_os("XDG_DOCUMENTS_DIR").map(std::path::PathBuf::from).filter(|p| p.is_dir()) {
        return tilde(&dir.to_string_lossy());
    }
    if let Some(home) = std::env::home_dir() {
        let cfg = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("user-dirs.dirs");
        if let Ok(text) = std::fs::read_to_string(cfg)
            && let Some(dir) = parse_xdg_documents(&text, &home).filter(|p| p.is_dir())
        {
            return tilde(&dir.to_string_lossy());
        }
        if home.join("Documents").is_dir() {
            return "~/Documents".into();
        }
    }
    "~".into()
}

fn parse_xdg_documents(text: &str, home: &std::path::Path) -> Option<std::path::PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(val) = line.strip_prefix("XDG_DOCUMENTS_DIR=") {
            let val = val.trim().trim_matches('"');
            if let Some(rest) = val.strip_prefix("$HOME/").or_else(|| val.strip_prefix("${HOME}/")) {
                return Some(home.join(rest));
            }
            if !val.is_empty() && !val.starts_with('$') {
                return Some(val.into());
            }
        }
    }
    None
}

/// `~/Documents/scan-2026-09-26_154200`, in the folder from the settings when there is one.
fn default_scan_name(folder: &str) -> String {
    let folder = if folder.trim().is_empty() { default_scan_folder() } else { folder.trim().trim_end_matches(['/', '\\']).to_string() };
    format!("{folder}/scan-{}", timestamp())
}

/// A4 unless the computer's locale says a country that uses Letter.
fn default_paper() -> usize {
    let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
    let locale = var("LC_PAPER").or_else(|| var("LC_ALL")).or_else(|| var("LANG")).unwrap_or_else(system_language);
    paper_for(&region(&locale))
}

/// The country in a locale: "es_ES.UTF-8" and "en-US" both give "ES"/"US"; empty when there is none.
fn region(locale: &str) -> String {
    locale.split(['_', '-']).nth(1).map(|r| r.split('.').next().unwrap_or(r).to_ascii_uppercase()).unwrap_or_default()
}

/// The paper most people use there: Letter in the handful of countries that do, A4 elsewhere.
fn paper_for(country: &str) -> usize {
    let letter = ["US", "CA", "MX", "PH", "CL", "CO", "VE", "BO"].contains(&country);
    if letter { PAPERS.iter().position(|p| *p == "Letter").unwrap_or(0) } else { 0 }
}

/// The preview for a key: the file as it will print (a PDF, scaled), one sheet side of its range.
fn render_view(k: &ViewKey) -> Result<PrintView, String> {
    if !std::path::Path::new(&k.file).is_file() {
        return Err(fill(t().file_not_found, &[("file", &k.file)]));
    }
    let pdf = printable(&k.file, k.scale, k.paper)?;
    let total = page_count(&pdf).ok_or(t().unreadable_pdf)?;
    let pages = parse_ranges(&k.pages, total)?;
    let sheets: Vec<&[u32]> = pages.chunks(k.per_sheet as usize).collect();
    let idx = k.idx.min(sheets.len() - 1);
    let dir = work_dir(&pdf)?;
    let pngs = sheets[idx]
        .iter()
        .map(|n| {
            let png = dir.join(format!("page-{n}.png")).to_string_lossy().into_owned();
            if !fresh(&pdf, std::path::Path::new(&png)) {
                render_page(&pdf, *n, &png)?;
            }
            Ok(png)
        })
        .collect::<Result<Vec<String>, String>>()?;
    let (png, title) = if k.per_sheet == 1 {
        let title = fill(t().preview_page, &[("n", &sheets[idx][0]), ("i", &(idx + 1)), ("count", &sheets.len()), ("scale", &k.scale)]);
        (pngs[0].clone(), title)
    } else {
        // named by its pages, so the terminal is sent the new image when they change
        let png = dir.join(format!("sheet-{}-{}-{}.png", k.paper, k.per_sheet, join(sheets[idx]))).to_string_lossy().into_owned();
        if !fresh(&pdf, std::path::Path::new(&png)) {
            sheet_png(&pngs, k.paper, k.per_sheet, &png)?;
        }
        let title = fill(t().preview_sheet, &[("i", &(idx + 1)), ("count", &sheets.len()), ("pages", &join(sheets[idx])), ("scale", &k.scale)]);
        (png, title)
    };
    Ok(PrintView { thumb: thumbnail(&png)?, png, idx, count: sheets.len(), title })
}

fn name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Inverse of expand_home, for showing paths.
fn tilde(p: &str) -> String {
    let home = std::env::home_dir().map(|h| h.to_string_lossy().into_owned());
    match home.and_then(|h| p.strip_prefix(&h).map(str::to_string)) {
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => p.to_string(),
    }
}

/// `~/x` (or `~\x`) to the full path in the home folder.
fn expand_home(p: &str) -> String {
    match (p.strip_prefix("~/").or(p.strip_prefix("~\\")), std::env::home_dir()) {
        // one kind of separator on Windows: ~/Documents/x -> C:\\Users\\me\\Documents\\x
        (Some(rest), Some(home)) => home.join(rest.replace('/', std::path::MAIN_SEPARATOR_STR)).to_string_lossy().into_owned(),
        _ => p.to_string(),
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    if let (Some(bg), Some(fg)) = (theme().bg, theme().fg) {
        f.render_widget(Block::default().style(Style::new().bg(bg).fg(fg)), f.area());
    }
    let rows = app.rows();
    let [main, help] = Layout::vertical([Constraint::Min(5), Constraint::Length(1)]).areas(f.area());
    let [left, preview] = Layout::horizontal([Constraint::Min(40), Constraint::Percentage(45)]).areas(main);
    let [form, status] =
        Layout::vertical([Constraint::Length(rows as u16 + 2), Constraint::Min(3)]).areas(left);

    let lines: Vec<Line> = (0..rows).map(|i| form_row(app, label(app, i), i)).collect();
    let tab = |name: &'static str, on: bool| {
        Span::styled(format!(" {name} "), if on { Style::new().fg(WHITE).bg(ACCENT).bold() } else { Style::new().fg(theme().dim) })
    };
    let demo = if app.dummy {
        Span::styled(format!("  {}", extra().demo_banner), Style::new().fg(YELLOW).bold())
    } else {
        Span::raw("")
    };
    // same widths as the mouse expects: " PrinterTUI  " then " Print " and " Scan "
    let title = Line::from(vec![Span::styled(" PrinterTUI  ", Style::new().bold()), tab(t().tab_print, app.tab == Tab::Print), tab(t().tab_scan, app.tab == Tab::Scan), tab(t().tab_settings, app.tab == Tab::Settings), demo, Span::raw(" ")]);
    f.render_widget(Paragraph::new(lines).block(panel(title)), form);
    app.form_area.set(form);
    draw_preview(f, app, preview);
    draw_stage(f, app, status);

    let t = t();
    let ex = extra();
    let keys: &[(&str, &str)] = match app.mode {
        Mode::Insert => &[("Esc", t.k_done), ("Enter", t.k_done)],
        Mode::Address(_) => &[("Enter", t.k_add), ("Esc", t.k_cancel)],
        Mode::Doctor(_) => &[("Esc", t.k_done)],
        _ if app.tab == Tab::Settings && app.sel == FOLDER => &[("j/k", t.k_move), ("i", t.k_edit_text), ("Tab", t.k_print_scan), ("q", t.k_quit)],
        _ if app.tab == Tab::Settings => &[("j/k", t.k_move), ("h/l", t.k_change), ("Tab", t.k_print_scan), ("q", t.k_quit)],
        _ if app.sel == PAGE && app.tab == Tab::Scan => &[("H/L", t.k_page), ("</>", t.k_move), ("r/R", t.k_rotate), ("f", t.k_filter), ("x", t.k_keep), ("s", t.k_retake), ("dd", t.k_delete)],
        _ if app.tab == Tab::Scan && !app.scans.is_empty() => &[("j/k", t.k_move), ("h/l", t.k_change), ("H/L", t.k_page), ("Enter", t.k_select), ("Tab", t.k_print_scan), ("q", t.k_quit)],
        _ if app.sel == PAGES && app.tab == Tab::Print => &[("j/k", t.k_move), ("Enter", t.k_pick_pages), ("i", t.k_type_range), ("?", ex.k_doctor), ("q", t.k_quit)],
        _ if app.tab == Tab::Print => &[("j/k", t.k_move), ("h/l", t.k_change), ("H/L", t.k_preview_page), ("i", t.k_edit_text), ("Enter", t.k_select), ("?", ex.k_doctor), ("Tab", t.k_print_scan), ("q", t.k_quit)],
        _ => &[("j/k", t.k_move), ("h/l", t.k_change), ("i", t.k_edit_text), ("Enter", t.k_select), ("Tab", t.k_print_scan), ("q", t.k_quit)],
    };
    let chips: Vec<Span> = keys
        .iter()
        .flat_map(|(k, what)| [Span::styled(format!(" {k} "), Style::new().fg(theme().chip.0).bg(theme().chip.1)), Span::styled(format!(" {what}  "), Style::new().fg(theme().dim))])
        .collect();
    let build_number = env!("PRINTERTUI_BUILD_NUMBER");
    let build_date = env!("PRINTERTUI_BUILD_DATE");
    let build_label = format!("Build #{build_number} · {build_date}");
    // the keys first: the build only shows where it fits beside them
    let keys_width: usize = chips.iter().map(|c| width(&c.content)).sum();
    let build_width = if keys_width + 1 + width(&build_label) <= help.width as usize { width(&build_label) as u16 } else { 0 };
    let [keys_area, build_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(build_width)]).areas(help);
    f.render_widget(Line::from(chips), keys_area);
    let build_info = Line::from(vec![
        Span::styled(format!("Build #{build_number}"), Style::new().fg(ACCENT).bold()),
        Span::styled(format!(" · {build_date}"), Style::new().fg(theme().dim)),
    ]);
    f.render_widget(Paragraph::new(build_info).alignment(Alignment::Right), build_area);
    let tick = app.started.elapsed().as_millis() as usize;
    let status_text = app.status.clone();
    let cursor = app.cursor;

    match &mut app.mode {
        Mode::Main | Mode::Insert => {}
        Mode::Address(addr) => {
            let area = popup(f, 76, 4);
            let mut line = vec![Span::raw(format!(" {}: ", t.address))];
            line.extend(cursor_spans(addr, cursor, Style::new()));
            let text = vec![Line::from(line), Line::from(format!(" {}", t.address_eg)).style(Style::new().add_modifier(Modifier::DIM))];
            f.render_widget(Paragraph::new(text).block(panel(format!(" {} ", t.add_by_address)).border_style(Style::new().fg(ACCENT))), area);
        }
        Mode::Pick(found, state) => {
            let area = popup(f, 76, found.len() as u16 + 2);
            let items: Vec<ListItem> = found.iter().map(|(n, u)| ListItem::new(format!("{n}  {u}"))).collect();
            let list = List::new(items)
                .block(panel(format!(" {} ", t.add_title)).border_style(Style::new().fg(ACCENT)))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            f.render_stateful_widget(list, area, state);
        }
        Mode::Pages { on, state, visual } => {
            let area = popup(f, 86, on.len() as u16 + 2);
            let cur = state.selected().unwrap_or(0).min(on.len().saturating_sub(1));
            let range = visual.map(|a| (a.min(cur), a.max(cur)));
            let items: Vec<ListItem> = on
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    let in_vis = range.is_some_and(|(lo, hi)| (lo..=hi).contains(&i));
                    let mark = if in_vis { "▸" } else { " " };
                    let item = ListItem::new(format!("{mark}[{}] {}", if *b { "x" } else { " " }, fill(t.page_item, &[("n", &(i + 1))])));
                    if in_vis { item.style(Style::new().fg(WHITE).bg(ACCENT)) } else { item }
                })
                .collect();
            let n = on.iter().filter(|b| **b).count();
            let mut block = panel(format!(" {} ", fill(t.pages_title, &[("n", &n), ("all", &on.len())]))).border_style(Style::new().fg(ACCENT));
            if let Some((lo, hi)) = range {
                block = block.title_bottom(format!(" VISUAL {}–{} ", lo + 1, hi + 1));
            }
            let list = List::new(items)
                .block(block)
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            f.render_stateful_widget(list, area, state);
        }
        Mode::Queue(jobs, state) => {
            let area = popup(f, 90, jobs.len().max(1) as u16 + 2);
            let items: Vec<ListItem> = if jobs.is_empty() {
                vec![ListItem::new(format!(" {}", t.no_jobs))]
            } else {
                jobs.iter().map(|(id, desc)| ListItem::new(format!(" #{id}  {desc}"))).collect()
            };
            let list = List::new(items)
                .block(panel(format!(" {} ", t.queue_title)).border_style(Style::new().fg(ACCENT)).title_bottom(format!(" {status_text} ")))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            // the list shrinks as jobs finish, keep the cursor on a row
            if state.selected().is_some_and(|i| i >= jobs.len()) {
                state.select(jobs.len().checked_sub(1));
            }
            f.render_stateful_widget(list, area, state);
        }
        Mode::Flip { job, auto_at, .. } => {
            if job.is_none() {
                let area = popup(f, 100, 18);
                let countdown = auto_at.map(|deadline| {
                    let secs = deadline.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64;
                    fill(ex.hit_and_run_wait, &[("s", &secs)])
                });
                let title = match &countdown {
                    Some(msg) => format!(" {} · {msg} ", t.duplex_title),
                    None => format!(" {} ", t.duplex_title),
                };
                let block = panel(title).border_style(Style::new().fg(ACCENT));
                let [text, anim] = Layout::horizontal([Constraint::Min(30), Constraint::Length(31)]).areas(block.inner(area));
                f.render_widget(block, area);
                let mut body: Vec<Line> = status_text.lines().map(|l| Line::from(l.to_string())).collect();
                if let Some(msg) = countdown {
                    body.push(Line::default());
                    body.push(Line::styled(format!("{} · {msg}", ex.hit_and_run), Style::new().fg(ACCENT).bold()));
                }
                f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), text);
                let (art, caption) = pet::flip(tick / 350);
                let mut lines: Vec<Line> = art.into_iter().map(|l| l.centered()).collect();
                lines.push(Line::default());
                lines.extend(t.flip[caption].lines().map(|c| Line::from(c).centered()));
                f.render_widget(Paragraph::new(lines), anim);
            }
        }
        Mode::Doctor(report) => {
            let cols = f.area().width.saturating_sub(4).min(80).saturating_sub(4).max(1) as usize;
            let rows = wrapped_rows(report, cols).max(3) as u16 + 2;
            let area = popup(f, 80, rows);
            let block = panel(format!(" {} ", ex.doctor_title)).border_style(Style::new().fg(ACCENT)).padding(Padding::horizontal(1));
            f.render_widget(Paragraph::new(report.as_str()).wrap(Wrap { trim: false }).block(block), area);
        }
    }
}

/// "#16" from lp's "request id is Smart_Tank-16 (1 file(s))", as the print queue lists it.
fn job_no(lp_out: &str) -> String {
    format!("#{}", job_id(lp_out).and_then(|id| id.rsplit('-').next()).unwrap_or("?"))
}

/// "Error: ..." in the current language; the printer jams on it.
fn failed(e: impl std::fmt::Display) -> String {
    format!("{}: {e}", t().error)
}

/// Columns a text takes on screen (Chinese characters take two).
fn width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// Lines `text` takes wrapped at word boundaries into `cols` columns, as the bubble's paragraph wraps it.
fn wrapped_rows(text: &str, cols: usize) -> usize {
    text.lines()
        .map(|line| {
            let (mut rows, mut x) = (1, 0);
            for word in line.split(' ') {
                let w = width(word);
                if x > 0 && x + 1 + w > cols {
                    (rows, x) = (rows + 1, 0);
                }
                // a word longer than the line is cut into pieces
                rows += w.saturating_sub(1) / cols;
                x = if x == 0 { w % cols.max(1) } else { x + 1 + w };
            }
            rows
        })
        .sum()
}

#[test]
fn bubble_wrapping() {
    assert_eq!(wrapped_rows("request id is Smart_Tank-73 (1 file(s))", 23), 3);
    assert_eq!(wrapped_rows("aaaa bbbb", 9), 1);
    assert_eq!(wrapped_rows("aaaa bbbbb", 9), 2);
    assert_eq!(wrapped_rows("one\ntwo", 20), 2);
    assert_eq!(wrapped_rows(&"x".repeat(25), 10), 3);
}

#[test]
fn paper_follows_the_locale() {
    assert_eq!(region("es_ES.UTF-8"), "ES");
    assert_eq!(region("en-US"), "US");
    assert_eq!(region("C"), "");
    assert_eq!(PAPERS[paper_for("US")], "Letter");
    assert_eq!(PAPERS[paper_for("ES")], "A4");
}

#[test]
fn duplex_pads_odd_pages_so_all_sheets_reinsert() {
    let dir = std::env::temp_dir().join(format!("printertui-main-duplex-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("p.png").to_string_lossy().into_owned();
    image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(100, 100, image::Luma([255]))).save_with_format(&img, image::ImageFormat::Png).unwrap();
    let pdf7 = dir.join("doc7.pdf");
    std::fs::write(&pdf7, images_to_pdf(&vec![img; 7], &[100], &[]).unwrap()).unwrap();
    let pdf7_str = pdf7.to_string_lossy().into_owned();

    let mut app = new_app(false, pdf7_str.clone(), true);
    app.printers = vec!["dummy-printer".into()];
    app.duplex = true;
    let res = app.duplex(vec![pdf7_str], 0, String::new(), true);
    assert!(res.is_ok());

    // Front job sent 4 sides
    assert_eq!(app.dummy_jobs.len(), 1);
    assert_eq!(app.dummy_jobs[0].sides, 4);

    let (back_job, back_pages, steps) = match &app.mode {
        Mode::Flip { back, steps, .. } => (back.0.clone(), back.1, steps.clone()),
        _ => panic!("Expected Mode::Flip"),
    };

    // Back job has 4 pages: [2, 4, 6, 8] (including blank page 8)
    assert_eq!(back_pages, 4);
    assert_eq!(back_job.pages.as_deref(), Some("2,4,6,8"));
    assert!(back_job.collate, "Copies should remain collated since sheet count is balanced");
    assert!(!steps.contains("aside"), "Flip steps should not ask to put sheets aside: {steps}");
    assert!(!steps.contains("Aparta"), "Flip steps should not ask to put sheets aside: {steps}");

    // Completing the back side sends the back job
    let res_back = app.back_side();
    assert!(res_back.is_ok());
    assert_eq!(app.dummy_jobs.len(), 2);
    assert_eq!(app.dummy_jobs[1].sides, 4);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn duplex_physics_3_pages() {
    let pdf = "test/fisica_3paginas.pdf";
    let mut app = new_app(false, pdf.into(), true);
    app.printers = vec!["dummy-printer".into()];
    app.duplex = true;
    let res = app.duplex(vec![pdf.into()], 0, String::new(), true);
    assert!(res.is_ok());

    // Front job sent 2 sides (pages 1 and 3 on 2 sheets)
    assert_eq!(app.dummy_jobs.len(), 1);
    assert_eq!(app.dummy_jobs[0].sides, 2);

    let (back_job, back_pages, steps) = match &app.mode {
        Mode::Flip { back, steps, .. } => (back.0.clone(), back.1, steps.clone()),
        _ => panic!("Expected Mode::Flip"),
    };

    // Back job has 2 pages: [2, 4] (page 4 is the generated blank page on sheet 2)
    assert_eq!(back_pages, 2);
    assert_eq!(back_job.pages.as_deref(), Some("2,4"));
    assert!(back_job.collate);
    assert!(!steps.contains("aside"));
    assert!(!steps.contains("Aparta"));

    // Completing the back side sends the back job (page 2 on sheet 1, blank on sheet 2)
    let res_back = app.back_side();
    assert!(res_back.is_ok());
    assert_eq!(app.dummy_jobs.len(), 2);
    assert_eq!(app.dummy_jobs[1].sides, 2);
}

#[test]
fn multi_file_range_validated_before_any_job_sends() {
    let dir = std::env::temp_dir().join(format!("printertui-batch-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("p.png").to_string_lossy().into_owned();
    image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(50, 50, image::Luma([255])))
        .save_with_format(&img, image::ImageFormat::Png)
        .unwrap();
    let pdf5 = dir.join("five.pdf");
    let pdf2 = dir.join("two.pdf");
    std::fs::write(&pdf5, images_to_pdf(&vec![img.clone(); 5], &[100], &[]).unwrap()).unwrap();
    std::fs::write(&pdf2, images_to_pdf(&vec![img; 2], &[100], &[]).unwrap()).unwrap();

    let mut app = new_app(false, String::new(), true);
    app.pages = "1-4".into();
    let res = app.print_pdfs(vec![pdf5.to_string_lossy().into_owned(), pdf2.to_string_lossy().into_owned()]);
    assert!(res.is_err(), "Range 1-4 must fail because second PDF has only 2 pages");
    assert!(app.dummy_jobs.is_empty(), "No job should be sent when a later file in the batch fails validation");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cursor_editing_and_xdg_documents() {
    let mut s = "hola/mundo.pdf".to_string();
    let mut cur = s.len();
    edit_text(&mut s, &mut cur, KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(s, "hola/");
    assert_eq!(cur, 5);
    edit_text(&mut s, &mut cur, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    edit_text(&mut s, &mut cur, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert_eq!(s, "holas/");
    // Ctrl+C or Alt+X must not insert characters
    edit_text(&mut s, &mut cur, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    edit_text(&mut s, &mut cur, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
    assert_eq!(s, "holas/");

    let home = std::path::Path::new("/home/ana");
    let cfg = "# user-dirs\nXDG_DOCUMENTS_DIR=\"$HOME/Documentos\"\n";
    assert_eq!(parse_xdg_documents(cfg, home).unwrap(), home.join("Documentos"));
}

#[test]
fn dummy_scan_and_copy_end_to_end() {
    let dir = std::env::temp_dir().join(format!("printertui-dummy-scan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let flat = scan_pages("dummy", "Color", 150, "A4", "Flatbed", false, |i| dir.join(format!("flat-{i}")).to_string_lossy().into_owned()).unwrap();
    assert_eq!(flat.len(), 1);
    let adf = scan_pages("dummy", "Gray", 150, "Letter", "Feeder", true, |i| dir.join(format!("adf-{i}")).to_string_lossy().into_owned()).unwrap();
    assert_eq!(adf.len(), 3);

    let mut app = new_app(true, String::new(), true);
    assert_eq!(app.scanners.as_ref().map(Vec::len), Some(1));
    for p in &adf {
        let thumb = thumbnail(p).unwrap();
        app.scans.push(ScannedPage { orig: p.clone(), file: p.clone(), dpi: 150, rot: 0, filter: 0, keep: true, thumb });
    }
    app.pages = "1".into(); // Print tab range must not truncate Scan tab photocopy
    let copy_pdf = dir.join("copy.pdf");
    std::fs::write(&copy_pdf, images_to_pdf(&adf, &[150], &[]).unwrap()).unwrap();
    app.send_pdfs(vec![copy_pdf.to_string_lossy().into_owned()], false).unwrap();
    assert_eq!(app.dummy_jobs.len(), 1);
    assert_eq!(app.dummy_jobs[0].sides, 3);

    clean_scan_files(&flat);
    clean_scan_files(&adf);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn startup_does_not_block_and_restores_saved_printer() {
    let start = Instant::now();
    let mut app = new_app(false, String::new(), false);
    assert!(start.elapsed() < Duration::from_millis(500), "new_app blocked for {:?}", start.elapsed());
    app.apply("printer", "second");
    let (_tx, rx) = mpsc::channel();
    app.loading = Some(rx);
    assert_eq!(app.value(0), "< second >");
    app.loading = None;
    app.printers = vec!["first".into(), "second".into()];
    app.labels = vec!["First".into(), "Second".into()];
    app.select_printer_pref();
    assert_eq!(app.printer, 1);
    assert_eq!(app.value(0), "< Second >");
}

#[test]
fn kitty_placeholders_stay_intact_around_flip_popup() {
    let mut app = new_app(false, "doc.pdf".into(), true);
    app.graphics = Graphics::Kitty(false);
    app.view = Some((
        ViewKey { file: "doc.pdf".into(), pages: String::new(), scale: 100, paper: "A4", per_sheet: 1, idx: 0 },
        Ok(PrintView { png: "page-1.png".into(), thumb: (2, 2, vec![255; 4]), idx: 0, count: 2, title: "p1".into() }),
    ));
    app.mode = Mode::Flip {
        job: None,
        steps: "flip".into(),
        back: (app.job("doc.pdf", Some("2".into()), false, true), 1),
        files: vec![],
        next: 0,
        use_range: false,
        auto_at: None,
    };

    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    app.popup_area.set(POPUP.get());
    let buf = term.backend().buffer();
    let preview = app.preview_area.get();
    let popup = app.popup_area.get();
    let dias: Vec<char> = DIACRITICS.chars().collect();
    assert_eq!(dias.len(), 297);
    assert!(popup.width > 0 && popup.height > 0);

    // Every preview cell outside the centered popup must keep U+10EEEE with explicit row + col
    // diacritics, while cells inside the popup are cleared/covered by it.
    for row in 0..preview.height {
        for col in 0..preview.width {
            let (x, y) = (preview.x + col, preview.y + row);
            if popup.contains((x, y).into()) {
                assert!(!buf[(x, y)].symbol().contains('\u{10EEEE}'));
            } else {
                assert_eq!(buf[(x, y)].symbol(), format!("\u{10EEEE}{}{}", dias[row as usize], dias[col as usize]));
            }
        }
    }
}

#[test]
fn narrow_footer_keeps_the_keys_over_the_build() {
    let mut app = new_app(false, String::new(), true);
    for (cols, build) in [(125, false), (220, true)] {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(cols, 30)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let footer: String = (0..cols).map(|x| buf[(x, 29)].symbol()).collect();
        assert!(footer.contains(t().k_quit), "{footer}");
        assert_eq!(footer.contains("Build #"), build, "{footer}");
    }
}

#[test]
fn pages_visual_select() {
    let mut app = new_app(false, String::new(), true);
    app.mode = Mode::Pages { on: vec![false; 6], state: ListState::default().with_selected(Some(1)), visual: None };
    let k = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // `v` + `j` + `j` highlights 2..=4 (1-based) and renders VISUAL indicator; `Space` checks them
    app.pages_key(k(KeyCode::Char('v')), false);
    app.pages_key(k(KeyCode::Char('j')), false);
    app.pages_key(k(KeyCode::Char('j')), false);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let screen: String = term.backend().buffer().content.iter().map(|c| c.symbol()).collect();
    assert!(screen.contains("VISUAL 2–4"));
    app.pages_key(k(KeyCode::Char(' ')), false);

    // `Shift+Up` from row 5 (page 6) backward to 4 (page 5) enters visual mode; `Esc` cancels without closing
    app.pages_key(k(KeyCode::Char('G')), false);
    app.pages_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT), false);
    app.pages_key(k(KeyCode::Esc), false);
    assert!(matches!(app.mode, Mode::Pages { visual: None, .. }));

    // Re-enter `v` upward on 5..=6, confirm range with `Enter`, then second `Enter` applies `app.pages`
    app.pages_key(k(KeyCode::Char('v')), false);
    app.pages_key(k(KeyCode::Char('G')), false);
    app.pages_key(k(KeyCode::Enter), false);
    app.pages_key(k(KeyCode::Enter), false);
    assert!(matches!(app.mode, Mode::Main));
    assert_eq!(app.pages, "2-6");
}

#[test]
fn print_progress_stays_monotonic_and_exits_flip_on_cancel() {
    let mut app = new_app(false, String::new(), true);
    app.printing = vec![("q-1".into(), 6, 0)];
    app.apply_job_states(vec![(5, 3)]);
    assert_eq!(app.printing[0].2, 3);
    // Transient 0 while CUPS wraps up must not rewind the displayed page
    app.apply_job_states(vec![(5, 0)]);
    assert_eq!(app.printing[0].2, 3);
    assert!(app.progress().contains("4"));

    // Cancelling the front job closes Mode::Flip instead of prompting to flip
    app.mode = Mode::Flip {
        job: Some("q-1".into()),
        steps: "flip".into(),
        back: (Job {
            printer: "q".into(), file: String::new(), color: false, sides: false,
            paper: "A4", pages: None, reverse: false, copies: 1, collate: true, per_sheet: 1, quality: 4,
        }, 1),
        files: vec![],
        next: 0,
        use_range: false,
        auto_at: None,
    };
    app.apply_job_states(vec![(7, 3)]);
    assert!(app.printing.is_empty());
    assert!(matches!(app.mode, Mode::Main));
}

#[test]
fn hit_and_run_cycles_persists_and_auto_prints_back_after_wait() {
    let mut app = new_app(false, String::new(), true);
    app.printers = vec!["dummy-printer".into()];
    assert_eq!(app.value(3), format!("< {} >", t().single_sided));

    app.sel = 3;
    app.step_value(true);
    assert!(app.duplex && !app.hit_and_run);
    assert_eq!(app.value(3), format!("< {} >", t().double_sided));

    app.step_value(true);
    assert!(app.duplex && app.hit_and_run);
    assert_eq!(app.value(3), format!("< {} >", extra().hit_and_run));

    app.step_value(true);
    assert!(!app.duplex && !app.hit_and_run);
    app.step_value(false);
    assert!(app.duplex && app.hit_and_run);

    app.apply("duplex", "false");
    assert!(!app.duplex && !app.hit_and_run);
    app.apply("hit_and_run", "true");
    assert!(app.duplex && app.hit_and_run);
    assert!(!app.auto_duplex());

    let pdf = "test/fisica_3paginas.pdf";
    app.duplex(vec![pdf.into()], 0, String::new(), true).unwrap();
    assert_eq!(app.dummy_jobs.len(), 1);

    // Before the front job finishes, maybe_auto_back does not send the back side
    app.maybe_auto_back();
    assert_eq!(app.dummy_jobs.len(), 1);

    // Once the front finishes, Hit & Run starts the 20s countdown and renders it in the popup
    app.flip_front_done();
    assert!(matches!(app.mode, Mode::Flip { job: None, auto_at: Some(_), .. }));
    app.maybe_auto_back();
    assert_eq!(app.dummy_jobs.len(), 1);

    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let screen: String = term.backend().buffer().content.iter().map(|c| c.symbol()).collect();
    assert!(screen.contains(extra().hit_and_run));

    // Once the 20s deadline arrives, maybe_auto_back sends the second side automatically
    if let Mode::Flip { auto_at, .. } = &mut app.mode {
        *auto_at = Some(Instant::now() - Duration::from_secs(1));
    }
    app.maybe_auto_back();
    assert_eq!(app.dummy_jobs.len(), 2);
    assert!(matches!(app.mode, Mode::Main));
}

/// The character at a screen column of `s`, for mouse clicks.
fn char_at(s: &str, col: usize) -> Option<char> {
    let mut x = 0;
    s.chars().find(|c| {
        x += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
        x > col
    })
}

/// A form row's label: Print tab rows past Scale and Scan tab buttons have none.
fn label(app: &App, row: usize) -> &'static str {
    match (app.tab, row) {
        (Tab::Print, 4) if !app.duplex => t().order,
        (Tab::Print, 0..=QUALITY) => t().labels[row],
        (Tab::Scan, 0..=5) => t().scan_labels[row],
        (Tab::Scan, PAGE) => t().scan_labels[6],
        (Tab::Settings, 0..SETTINGS_ROWS) => t().settings_labels[row],
        _ => "",
    }
}

/// Columns for the labels: the widest in this language, and a space.
fn label_width() -> usize {
    t().labels.iter().chain(&t().scan_labels).chain(&t().settings_labels).map(|l| width(l)).max().unwrap_or(0).max(11) + 1
}

/// The Settings tab's right panel: the settings file as it is on disk, updated as it changes.
fn draw_config(f: &mut Frame, _app: &App, area: ratatui::layout::Rect) {
    let path = config_path().map(|p| tilde(&p.to_string_lossy())).unwrap_or_default();
    let block = panel(format!(" {path} "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let text = config_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mut lines = vec![Line::styled(fill(t().saved_to, &[("path", &path)]), Style::new().fg(theme().dim)), Line::default()];
    lines.extend(parse_config(&text).into_iter().map(|(k, v)| {
        Line::from(vec![Span::styled(k.to_string(), Style::new().fg(ACCENT)), Span::styled("=", Style::new().fg(theme().dim)), Span::raw(v.to_string())])
    }));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Column of the values in a form row: after the border, " ▶ " and the labels.
fn value_col() -> u16 {
    1 + 3 + label_width() as u16
}

/// A rounded panel with a title in the accent color.
fn panel<'a>(title: impl Into<Line<'a>>) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme().dim))
        .title(title.into().style(Style::new().fg(ACCENT).bold()))
}

/// A form row: " ▶ " on the selected one, the label, then the value: `< x >` as ‹ x ›, a
/// `[ button ]` as a pill. Both keep their width, so mouse clicks land on the same characters.
fn form_row<'a>(app: &App, label: &'a str, i: usize) -> Line<'a> {
    let on = i == app.sel;
    let value = app.value(i);
    let marker = if on { Span::styled(" ▶ ", Style::new().fg(ACCENT).bold()) } else { Span::raw("   ") };
    let pad = " ".repeat(label_width().saturating_sub(width(label)));
    let label = Span::styled(format!("{label}{pad}"), if on { Style::new().bold() } else { Style::new().fg(theme().dim) });
    let mut spans = vec![marker, label];
    if let Some(name) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        let style = if on { Style::new().fg(WHITE).bg(ACCENT).bold() } else { Style::new().fg(ACCENT).bold() };
        spans.push(Span::styled(format!(" {name} "), style));
    } else if let Some(inner) = value.strip_prefix("< ").and_then(|v| v.strip_suffix(" >")) {
        let arrows = Style::new().fg(if on { ACCENT } else { theme().dim });
        let hop = on && matches!(app.act, Act::Hop(_)) && !app.act.done();
        let v = if hop { Style::new().fg(theme().hop).bold() } else if on { Style::new().bold() } else { Style::new() };
        spans.extend([Span::styled("‹ ", arrows), Span::styled(inner.to_string(), v), Span::styled(" ›", arrows)]);
    } else if on && matches!(app.mode, Mode::Insert) {
        spans.extend(cursor_spans(&value, app.cursor, Style::new().bold()));
    } else {
        spans.push(Span::styled(value, if on { Style::new().bold() } else { Style::new() }));
    }
    Line::from(spans)
}

fn cursor_spans(s: &str, cursor: usize, base: Style) -> Vec<Span<'static>> {
    let mut idx = cursor.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    let (before, rest) = s.split_at(idx);
    let mut spans = Vec::new();
    if !before.is_empty() {
        spans.push(Span::styled(before.to_string(), base));
    }
    let mut chars = rest.chars();
    if let Some(c) = chars.next() {
        spans.push(Span::styled(c.to_string(), base.add_modifier(Modifier::REVERSED)));
        let after = chars.as_str();
        if !after.is_empty() {
            spans.push(Span::styled(after.to_string(), base));
        }
    } else {
        spans.push(Span::styled("_", base));
    }
    spans
}

/// The printer and what it says (the status, or a word about the selected row), and the ink tanks.
fn draw_stage(f: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let printer_state = if app.tab == Tab::Print { app.printer_state() } else { None };
    let inks = printer_state.map_or(&[][..], |s| s.ink.as_slice());
    // the printer needs 22 columns and goes last on a narrow screen, after the ink tanks
    let pet_w = if app.mascot && area.width >= 22 + 24 { 22 } else { 0 };
    let tanks_w = if inks.is_empty() || area.width < pet_w + 24 + inks.len() as u16 * 4 + 1 { 0 } else { inks.len() as u16 * 4 + 1 };
    let [pet, bubble, tanks] =
        Layout::horizontal([Constraint::Length(pet_w), Constraint::Min(10), Constraint::Length(tanks_w)]).areas(area);
    let tick = app.started.elapsed().as_millis();
    let (text, work) = match &app.busy {
        Some((msg, _)) => (format!("{msg}..."), if app.scanning { Work::Scan } else { Work::Busy }),
        None if app.loading.is_some() && app.printers.is_empty() && app.tab == Tab::Print && app.status.is_empty() => (format!("{}...", t().searching_printers), Work::Busy),
        None if app.editing.is_some() => (format!("{}...", t().editing_page), Work::Busy),
        None if app.viewing.is_some() && app.tab == Tab::Print && app.status.is_empty() => (format!("{}...", t().drawing_preview), Work::Busy),
        None if !app.printing.is_empty() && !matches!(app.mode, Mode::Flip { job: None, .. }) => (app.progress(), Work::None),
        None if matches!(app.mode, Mode::Flip { job: Some(_), .. }) => (app.status.clone(), Work::None),
        None if matches!(app.mode, Mode::Flip { job: None, .. }) => match app.mode {
            Mode::Flip { auto_at: Some(deadline), .. } => {
                let secs = deadline.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64;
                (format!("{}...", fill(extra().hit_and_run_wait, &[("s", &secs)])), Work::None)
            }
            _ => (t().flip_time.into(), Work::None),
        },
        None if app.status.is_empty() => (app.complaint().unwrap_or_else(|| app.chat()), Work::None),
        None => (app.status.clone(), Work::None),
    };
    if pet_w > 0 {
        f.render_widget(Paragraph::new(pet::printer(app.act, work, app.mood(), tick)), pet);
    }
    let error = text.starts_with(t().error);
    let worried = !error && app.complaint().is_some_and(|c| c == text);
    let style = if error { Style::new().fg(RED) } else { Style::new() };
    let edge = if error { RED } else if worried { YELLOW } else { ACCENT };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(edge))
        .padding(ratatui::widgets::Padding::horizontal(1));
    // as tall as its text
    let rows = wrapped_rows(&text, bubble.width.saturating_sub(4).max(1) as usize);
    let bubble = ratatui::layout::Rect { height: (rows as u16 + 2).clamp(3, bubble.height), ..bubble };
    f.render_widget(Paragraph::new(text).style(style).wrap(Wrap { trim: false }).block(block), bubble);
    if pet_w > 0 && bubble.height > 3 {
        // the bubble's tail points at the printer
        f.buffer_mut()[(bubble.x, bubble.y + 2)].set_symbol("◀").set_fg(edge);
    }
    if tanks_w > 0 {
        let source = match printer_state.map_or(InkSource::Unknown, |s| s.ink_source) {
            InkSource::Ipp => "IPP",
            InkSource::CupsCache => "CUPS",
            InkSource::Demo => "DEMO",
            InkSource::Unknown => "?",
        };
        let mut lines = vec![Line::styled(format!(" {} · {source}", t().ink), Style::new().fg(theme().dim))];
        lines.extend(pet::tanks(inks).into_iter().map(|l| {
            let mut l = l;
            l.spans.insert(0, Span::raw(" "));
            l
        }));
        f.render_widget(Paragraph::new(lines), tanks);
    }
}

/// The scanned page or the page to print: as an image, or grayscale half-blocks (two pixels per cell).
fn draw_preview(f: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    if app.tab == Tab::Settings {
        return draw_config(f, app, area);
    }
    let title = match (app.tab == Tab::Scan, app.scans.get(app.cur), &app.view) {
        (true, Some(p), _) => format!(" {}{} ", fill(t().preview_scan, &[("n", &(app.cur + 1)), ("all", &app.scans.len())]), if p.keep { "" } else { t().not_saved }),
        (false, _, Some((k, Ok(v)))) if split_files(&app.file).len() > 1 => format!(" {}: {} · {} ", t().preview, name(&k.file), v.title),
        (false, _, Some((_, Ok(v)))) => format!(" {}: {} ", t().preview, v.title),
        _ => format!(" {} ", t().preview),
    };
    let block = panel(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.preview_area.set(inner);
    if app.tab == Tab::Print {
        let note = match &app.view {
            _ if app.viewing.is_some() => Some(t().rendering),
            Some((_, Err(e))) => Some(e.as_str()),
            _ => None,
        };
        if let Some(note) = note {
            f.render_widget(Paragraph::new(note).wrap(Wrap { trim: false }).style(Style::new().add_modifier(Modifier::DIM)), inner);
            return;
        }
    }
    if app.shown().is_none() {
        return;
    }
    match app.graphics {
        Graphics::Kitty(_) => {
            // Placeholder cells: U+10EEEE with explicit row + column diacritics on every cell
            // so a centered popup covering the left side leaves exposed cells intact. Drawn
            // before sync_image() flushes the transfer so there is no blank flicker frame.
            if app.preview_png().is_some() && inner.width > 0 && inner.height > 0 {
                let id = image_id();
                let color = Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8);
                let dias: Vec<char> = DIACRITICS.chars().collect();
                for (row, &r_dia) in (0..inner.height).zip(&dias) {
                    for (col, &c_dia) in (0..inner.width).zip(&dias) {
                        let symbol = format!("\u{10EEEE}{r_dia}{c_dia}");
                        f.buffer_mut()[(inner.x + col, inner.y + row)].set_symbol(&symbol).set_fg(color);
                    }
                }
            }
            return;
        }
        Graphics::Sixel => {
            // Sixel images are drawn directly by sync_image() at the preview coordinates.
            // Leaving the inner cells empty in Ratatui's buffer ensures Ratatui diffing
            // never overwrites them on subsequent redraws.
            return;
        }
        Graphics::None => {}
    }
    let Some((_, (w, h, px))) = app.shown() else { return };
    let (cols, rows) = (inner.width as usize, inner.height as usize * 2);
    let scale = (cols as f32 / *w as f32).min(rows as f32 / *h as f32);
    let (ow, oh) = (((*w as f32 * scale) as usize).max(1), ((*h as f32 * scale) as usize).max(2) & !1);
    let small = downscale(*w, *h, px, ow, oh);
    // contrast stretch (30%..97%) so text blocks stand out from the paper
    let gray = |v: u8| {
        let v = ((v as i32 - 77) * 255 / 170).clamp(0, 255) as u8;
        pet::rgb(v, v, v)
    };
    let lines: Vec<Line> = (0..oh / 2)
        .map(|y| {
            let spans: Vec<Span> = (0..ow)
                .map(|x| Span::styled("▀", Style::new().fg(gray(small[2 * y * ow + x])).bg(gray(small[(2 * y + 1) * ow + x]))))
                .collect();
            Line::from(spans).centered()
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

thread_local! {
    /// The last popup drawn, copied into App::popup_area after each draw.
    static POPUP: Cell<ratatui::layout::Rect> = Cell::default();
}

fn popup(f: &mut Frame, width: u16, height: u16) -> ratatui::layout::Rect {
    let a = f.area();
    let w = a.width.saturating_sub(4).min(width);
    let h = height.min(a.height);
    let area = ratatui::layout::Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    f.render_widget(Clear, area);
    if let (Some(bg), Some(fg)) = (theme().bg, theme().fg) {
        f.render_widget(Block::default().style(Style::new().bg(bg).fg(fg)), area);
    }
    POPUP.set(area);
    area
}

}

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    tui::main()
}
