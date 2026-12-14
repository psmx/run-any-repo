//! Native Windows launcher. Only the UI thread touches Win32 objects. Every
//! expensive operation runs on a worker, and setup is gated by user consent.

use super::wsl::ReadyState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Checking,
    ConfirmWsl,
    ConfirmTools,
    SettingUp,
    Previewing,
    Running,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done(String),
    Paused(String),
    Failed(String),
}

fn github_url(raw: &str) -> Result<String, &'static str> {
    const BAD: &str = "Paste a public repository URL in this format:\nhttps://github.com/owner/repo\n\nDo not include credentials, query parameters or a branch URL.";
    let raw = raw.trim();
    let path = raw.strip_prefix("https://github.com/").ok_or(BAD)?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let (owner, name) = path.split_once('/').ok_or(BAD)?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let ordinary = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
    if !(1..=39).contains(&owner.len())
        || !owner.as_bytes()[0].is_ascii_alphanumeric()
        || !owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
        || !owner.bytes().all(ordinary)
        || !(1..=100).contains(&name.len())
        || matches!(name, "." | "..")
        || !name.bytes().all(|b| ordinary(b) || b == b'.')
    {
        return Err(BAD);
    }
    Ok(raw.to_owned())
}

// Testable without WSL. A preview must never check, provision or start WSL.
// A single Run click may provision once; never re-prompt in a restart loop.
fn workflow(
    url: &str,
    preview: bool,
    mut proceed: impl FnMut(Stage) -> bool,
    mut check: impl FnMut() -> ReadyState,
    setup: impl FnOnce(ReadyState) -> Result<String, String>,
    run: impl FnOnce(&str, bool) -> Result<String, String>,
) -> Outcome {
    let skipped =
        || Outcome::Paused("No project was run. You can still use Preview without WSL.".into());
    if !preview {
        if !proceed(Stage::Checking) {
            return skipped();
        }
        match check() {
            ReadyState::Ready => {}
            ReadyState::Blocked(reason) => return Outcome::Failed(reason),
            state => {
                let consent = if matches!(state, ReadyState::NeedsWsl) {
                    Stage::ConfirmWsl
                } else {
                    Stage::ConfirmTools
                };
                if !proceed(consent) || !proceed(Stage::SettingUp) {
                    return skipped();
                }
                let note = match setup(state) {
                    Ok(message) => message,
                    Err(reason) => return Outcome::Failed(reason),
                };
                if !proceed(Stage::Checking) {
                    return skipped();
                }
                match check() {
                    ReadyState::Ready => {}
                    ReadyState::Blocked(reason) => return Outcome::Failed(reason),
                    _ => return Outcome::Paused(format!(
                        "{note}\n\nSetup is not ready yet. Finish any open setup prompts, restart Windows if requested, then choose Run again."
                    )),
                }
            }
        }
    }
    if !proceed(if preview {
        Stage::Previewing
    } else {
        Stage::Running
    }) {
        return skipped();
    }
    match run(url, preview) {
        Ok(output) => Outcome::Done(output),
        Err(error) => Outcome::Failed(error),
    }
}

// The log is a read-only, plain Win32 EDIT control, never a web view or terminal.
fn log_text(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if out.len() >= 192 * 1024 {
            out.push_str("\r\n[Display truncated.]");
            break;
        }
        match ch {
            '\n' => out.push_str("\r\n"),
            '\r' => (),
            '\t' => out.push(ch),
            c if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') =>
            {
                out.extend(c.escape_default());
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
pub use native::launch;

#[cfg(windows)]
mod native {
    use super::{github_url, log_text, workflow, Outcome, Stage};
    use crate::wsl;
    use std::cell::Cell;
    use std::ptr::{null, null_mut};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use std::time::Instant;
    use windows_sys::core::w;
    use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Controls::{
        DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETSEL, ODS_DISABLED, ODS_FOCUS,
        ODS_SELECTED,
    };
    use windows_sys::Win32::UI::HiDpi::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const URL: usize = 101;
    const PREVIEW: usize = 102;
    const RUN: usize = 103;
    const LOG: usize = 104;
    const POLL: usize = 1;
    const HELP: &str = "Paste a GitHub URL above and choose Run.\n\nFirst run: Windows may need WSL 2, Ubuntu and Podman.\nYou will be asked before setup starts.\n\nPreview inspects a GitHub snapshot without running code or starting WSL.";
    const SETUP_GUIDE: &str = "Complete the prompts in the separate setup window.\n\nIf Ubuntu asks you to create a Linux user, choose a username and password there. Passwords are not shown as you type.\n\nOnce the Ubuntu shell opens, type exit and press Enter to continue.\nIf you are asked to restart Windows, reopen this app and choose Run again.";
    const INSTALL_WSL: &str = "Set up the local runner?\n\nWindows will install or enable WSL 2 and download a dedicated RunAnyRepo Ubuntu distribution. Ubuntu will install Podman, curl and rootless container support using apt. This needs internet access, disk space and may require administrator approval or a Windows restart.\n\nComplete any Linux account or sudo prompts in the separate terminal, not here. Once setup is ready, this project will run automatically.\n\nContinue?";
    const INSTALL_TOOLS: &str = "Finish setting up the local runner?\n\nThis may finish Ubuntu account setup and use apt with sudo to install Podman, curl and rootless container support in the dedicated RunAnyRepo distribution. It needs internet access and disk space.\n\nEnter any Ubuntu password only in the separate terminal. Once setup is ready, this project will run automatically.\n\nContinue?";

    const fn rgb(hex: u32) -> u32 {
        ((hex & 255) << 16) | (hex & 0xff00) | (hex >> 16)
    }
    const BG: u32 = rgb(0xf2f6f9);
    const INK: u32 = rgb(0x152838);
    const SUBTLE: u32 = rgb(0x506578);
    const LINE: u32 = rgb(0xcbd8e1);
    const WHITE: u32 = rgb(0xffffff);
    const GREEN: u32 = rgb(0x006b58);
    const CONSOLE: u32 = rgb(0x10232e);
    const ERROR: u32 = rgb(0xa43422);

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn scale(value: i32, dpi: i32) -> i32 {
        (value * dpi + 48) / 96
    }

    // SaveDC/RestoreDC surrounds each paint operation. All brushes and pens used
    // here are stock objects; the window owns only its four fonts.
    unsafe fn panel(dc: HDC, bounds: RECT, fill: u32, line: u32, radius: i32) {
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, fill);
        SetDCPenColor(dc, line);
        RoundRect(
            dc,
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            radius,
            radius,
        );
    }

    unsafe fn label(dc: HDC, mut bounds: RECT, value: &str, font: HFONT, color: u32, align: u32) {
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        SelectObject(dc, font);
        DrawTextW(
            dc,
            wide(value).as_ptr(),
            -1,
            &mut bounds,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    unsafe fn text(hwnd: HWND) -> String {
        let count = GetWindowTextLengthW(hwnd).clamp(0, 4096);
        let mut buffer = vec![0u16; count as usize + 1];
        let got = GetWindowTextW(hwnd, buffer.as_mut_ptr(), count + 1).max(0) as usize;
        String::from_utf16_lossy(&buffer[..got])
    }

    unsafe fn font(size: i32, weight: u32, family: *const u16) -> HFONT {
        CreateFontW(
            -size,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            family,
        )
    }

    enum Event {
        Step(Stage, Sender<bool>),
        End(Outcome),
    }

    struct Ui {
        window: HWND,
        url: HWND,
        preview: HWND,
        run: HWND,
        log: HWND,
        dpi: i32,
        title: HFONT,
        normal: HFONT,
        bold: HFONT,
        mono: HFONT,
        status: Cell<(&'static str, u32)>,
        active: Cell<Option<Instant>>,
        closing: Cell<bool>,
        prompting: Cell<bool>,
        is_preview: Cell<bool>,
        last_second: Cell<u64>,
        tx: Sender<Event>,
        rx: Receiver<Event>,
        smoke: bool,
    }

    impl Drop for Ui {
        fn drop(&mut self) {
            // SAFETY: Drop occurs on the creating thread, after DestroyWindow.
            for object in [self.title, self.normal, self.bold, self.mono] {
                if !object.is_null() {
                    unsafe {
                        DeleteObject(object);
                    }
                }
            }
        }
    }

    impl Ui {
        unsafe fn new(window: HWND, instance: HINSTANCE, dpi: i32, smoke: bool) -> Box<Self> {
            let control = |class, id: usize, name, style: u32| {
                CreateWindowExW(
                    0,
                    class,
                    name,
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | style,
                    0,
                    0,
                    1,
                    1,
                    window,
                    id as HMENU,
                    instance,
                    null(),
                )
            };
            let (tx, rx) = mpsc::channel();
            Box::new(Self {
                window,
                url: control(w!("EDIT"), URL, w!(""), ES_AUTOHSCROLL as u32),
                preview: control(w!("BUTTON"), PREVIEW, w!("Preview"), BS_OWNERDRAW as u32),
                run: control(w!("BUTTON"), RUN, w!("Run"), BS_OWNERDRAW as u32),
                log: control(
                    w!("EDIT"),
                    LOG,
                    w!(""),
                    WS_VSCROLL | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32,
                ),
                dpi,
                title: font(scale(27, dpi), FW_BOLD, w!("Segoe UI")),
                normal: font(scale(15, dpi), FW_NORMAL, w!("Segoe UI")),
                bold: font(scale(15, dpi), FW_SEMIBOLD, w!("Segoe UI")),
                mono: font(scale(15, dpi), FW_NORMAL, w!("Consolas")),
                status: Cell::new(("Ready", SUBTLE)),
                active: Cell::new(None),
                closing: Cell::new(false),
                prompting: Cell::new(false),
                is_preview: Cell::new(false),
                last_second: Cell::new(0),
                tx,
                rx,
                smoke,
            })
        }

        unsafe fn init(&self) -> bool {
            if [
                self.url,
                self.preview,
                self.run,
                self.log,
                self.title,
                self.normal,
                self.bold,
                self.mono,
            ]
            .iter()
            .any(|h| h.is_null())
            {
                return false;
            }
            for (handle, f) in [
                (self.url, self.normal),
                (self.preview, self.bold),
                (self.run, self.bold),
                (self.log, self.mono),
            ] {
                SendMessageW(handle, WM_SETFONT, f as usize, 0);
            }
            SendMessageW(
                self.url,
                EM_SETCUEBANNER,
                1,
                w!("https://github.com/owner/repo") as isize,
            );
            SendMessageW(self.url, EM_SETLIMITTEXT, 2048, 0);
            SendMessageW(self.log, EM_SETLIMITTEXT, 256 * 1024, 0);
            self.show_log(HELP);
            self.layout();
            true
        }

        unsafe fn layout(&self) {
            let mut r = RECT::default();
            GetClientRect(self.window, &mut r);
            let px = |n| scale(n, self.dpi);
            let width = r.right;
            let preview_x = width - px(270);
            MoveWindow(
                self.url,
                px(58),
                px(151),
                (preview_x - px(80)).max(1),
                px(23),
                1,
            );
            MoveWindow(self.preview, preview_x, px(141), px(110), px(42), 1);
            MoveWindow(self.run, width - px(148), px(141), px(100), px(42), 1);
            MoveWindow(
                self.log,
                px(46),
                px(290),
                (width - px(92)).max(1),
                (r.bottom - px(336)).max(1),
                1,
            );
            InvalidateRect(self.window, null(), 0);
        }

        unsafe fn paint(&self, dc: HDC) {
            let saved = SaveDC(dc);
            let mut r = RECT::default();
            GetClientRect(self.window, &mut r);
            let px = |n| scale(n, self.dpi);
            let right = r.right - px(28);
            SetDCBrushColor(dc, BG);
            FillRect(dc, &r, GetStockObject(DC_BRUSH));
            panel(
                dc,
                rect(px(28), px(24), px(78), px(74)),
                GREEN,
                GREEN,
                px(18),
            );
            label(
                dc,
                rect(px(28), px(22), px(78), px(72)),
                ">_",
                self.title,
                WHITE,
                DT_CENTER,
            );
            label(
                dc,
                rect(px(94), px(17), right, px(53)),
                "Run Any Repo",
                self.title,
                INK,
                DT_LEFT,
            );
            label(
                dc,
                rect(px(95), px(53), right, px(77)),
                "Run a public GitHub project in a local, offline container.",
                self.normal,
                SUBTLE,
                DT_LEFT,
            );
            panel(
                dc,
                rect(px(28), px(96), right, px(226)),
                WHITE,
                LINE,
                px(18),
            );
            label(
                dc,
                rect(px(48), px(107), right, px(135)),
                "GitHub repository",
                self.bold,
                INK,
                DT_LEFT,
            );
            let edge = if GetFocus() == self.url { GREEN } else { LINE };
            panel(
                dc,
                rect(px(48), px(141), r.right - px(282), px(183)),
                WHITE,
                edge,
                px(12),
            );
            label(
                dc,
                rect(px(48), px(188), right - px(20), px(216)),
                "Run may fetch runtime images and pinned Python packages from PyPI.",
                self.normal,
                SUBTLE,
                DT_LEFT,
            );
            label(
                dc,
                rect(px(29), px(236), px(151), px(268)),
                "Output",
                self.bold,
                INK,
                DT_LEFT,
            );
            let (status, color) = self.status.get();
            let caption = match self.active.get() {
                Some(start) => format!("{status}  ·  {} s", start.elapsed().as_secs()),
                None => status.to_owned(),
            };
            label(
                dc,
                rect(px(155), px(236), right, px(268)),
                &caption,
                self.bold,
                color,
                DT_RIGHT,
            );
            panel(
                dc,
                rect(px(28), px(272), right, r.bottom - px(28)),
                CONSOLE,
                CONSOLE,
                px(18),
            );
            RestoreDC(dc, saved);
        }

        unsafe fn button(&self, item: &DRAWITEMSTRUCT) {
            let dc = item.hDC;
            let saved = SaveDC(dc);
            let run = item.CtlID as usize == RUN;
            let down = item.itemState & ODS_SELECTED != 0;
            let disabled = item.itemState & ODS_DISABLED != 0;
            let (fill, border, fg) = if disabled {
                (rgb(0xe6edf0), rgb(0xe6edf0), SUBTLE)
            } else if run {
                let c = if down { rgb(0x004f41) } else { GREEN };
                (c, c, WHITE)
            } else {
                (if down { rgb(0xdbe7ed) } else { BG }, LINE, INK)
            };
            let mut area = item.rcItem;
            SetDCBrushColor(dc, WHITE);
            FillRect(dc, &area, GetStockObject(DC_BRUSH));
            panel(dc, area, fill, border, scale(12, self.dpi));
            label(
                dc,
                area,
                if run { "Run" } else { "Preview" },
                self.bold,
                fg,
                DT_CENTER,
            );
            if item.itemState & ODS_FOCUS != 0 {
                InflateRect(&mut area, -4, -4);
                DrawFocusRect(dc, &area);
            }
            RestoreDC(dc, saved);
        }

        unsafe fn show_log(&self, value: &str) {
            SetWindowTextW(self.log, wide(&log_text(value)).as_ptr());
            SendMessageW(self.log, EM_SETSEL, 0, 0);
        }

        unsafe fn display(&self, status: &'static str, color: u32, body: &str) {
            self.status.set((status, color));
            self.show_log(body);
            InvalidateRect(self.window, null(), 0);
        }

        unsafe fn enable(&self, on: bool) {
            for widget in [self.url, self.run, self.preview] {
                EnableWindow(widget, i32::from(on));
            }
        }

        unsafe fn start(&self, preview: bool) {
            if self.active.get().is_some() || self.smoke {
                return;
            }
            let url = match github_url(&text(self.url)) {
                Ok(source) => source,
                Err(reason) => {
                    self.display("Check the URL", ERROR, reason);
                    SetFocus(self.url);
                    return;
                }
            };
            if SetTimer(self.window, POLL, 100, None) == 0 {
                self.display(
                    "Could not start",
                    ERROR,
                    "The desktop timer is unavailable. Reopen the app.",
                );
                return;
            }
            self.active.set(Some(Instant::now()));
            self.is_preview.set(preview);
            self.enable(false);
            self.display("Starting", GREEN, "Preparing the request…");
            let tx = self.tx.clone();
            let result = thread::Builder::new()
                .name("repository".into())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(|| {
                        workflow(
                            &url,
                            preview,
                            |stage| {
                                // Acknowledge each transition. Closing during setup can
                                // never silently authorize a subsequent installation/run.
                                let (reply, answer) = mpsc::channel();
                                tx.send(Event::Step(stage, reply)).is_ok()
                                    && answer.recv().unwrap_or(false)
                            },
                            wsl::check,
                            wsl::setup,
                            wsl::run,
                        )
                    })
                    .unwrap_or_else(|_| {
                        Outcome::Failed(
                            "The local runner stopped unexpectedly. Please retry.".into(),
                        )
                    });
                    let _ = tx.send(Event::End(outcome));
                });
            if let Err(error) = result {
                self.finish(Outcome::Failed(format!(
                    "Could not start the worker: {error}"
                )));
            }
        }

        unsafe fn step(&self, stage: Stage) -> bool {
            if self.closing.get() {
                return false;
            }
            match stage {
                Stage::Checking => self.display("Checking setup", GREEN, "Checking local WSL 2 and Podman readiness…"),
                Stage::Previewing => self.display("Previewing", GREEN, "Downloading a snapshot from GitHub and inspecting its entry point.\nNo project code will run."),
                Stage::Running => self.display("Running", GREEN, "Preparing the repository and runtime image. Supported pinned Python packages may be downloaded separately from PyPI. The project runs offline in rootless Podman.\n\nOutput will appear here when it finishes."),
                Stage::SettingUp => self.display("Setting up", GREEN, SETUP_GUIDE),
                Stage::ConfirmWsl | Stage::ConfirmTools => {
                    self.display("Setup needs your approval", SUBTLE, SETUP_GUIDE);
                    let prompt = if stage == Stage::ConfirmWsl { INSTALL_WSL } else { INSTALL_TOOLS };
                    return self.confirm(prompt);
                }
            }
            true
        }

        unsafe fn poll(&self) {
            if let Ok(event) = self.rx.try_recv() {
                match event {
                    Event::Step(stage, reply) => {
                        let _ = reply.send(self.step(stage));
                    }
                    Event::End(outcome) => {
                        self.finish(outcome);
                        return;
                    }
                }
            }
            if let Some(start) = self.active.get() {
                let seconds = start.elapsed().as_secs();
                if seconds != self.last_second.replace(seconds) {
                    InvalidateRect(self.window, null(), 0);
                }
            }
        }

        unsafe fn finish(&self, result: Outcome) {
            KillTimer(self.window, POLL);
            self.active.set(None);
            if self.closing.get() {
                DestroyWindow(self.window);
                return;
            }
            self.enable(true);
            match result {
                Outcome::Done(output) => {
                    let status = if self.is_preview.get() {
                        "Plan ready · no code run"
                    } else {
                        "Completed"
                    };
                    self.display(
                        status,
                        GREEN,
                        if output.is_empty() {
                            "No output."
                        } else {
                            &output
                        },
                    );
                }
                Outcome::Paused(note) => self.display("Not run", SUBTLE, &note),
                Outcome::Failed(reason) => self.display("Could not finish", ERROR, &reason),
            }
            SetFocus(self.url);
        }

        unsafe fn confirm(&self, prompt: &str) -> bool {
            // MessageBoxW runs a nested message loop. Do not process a worker
            // transition while the user is deciding whether to close/setup.
            self.prompting.set(true);
            let yes = MessageBoxW(
                self.window,
                wide(prompt).as_ptr(),
                w!("Run Any Repo"),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
            ) == IDYES;
            self.prompting.set(false);
            yes
        }

        unsafe fn close(&self) {
            if self.active.get().is_none() {
                DestroyWindow(self.window);
            } else if !self.closing.get() && !self.prompting.get() &&
                self.confirm("Close when the current step finishes?\n\nThe current step must finish safely. No further setup or project steps will start.") {
                self.closing.set(true);
                self.status.set(("Closing after this step", SUBTLE));
                InvalidateRect(self.window, null(), 0);
            }
        }

        unsafe fn smoke_test(&self) -> bool {
            // No worker, shell, modal prompt, network access, or WSL invocation.
            let sample = "https://github.com/example/project";
            SetWindowTextW(self.url, wide(sample).as_ptr());
            self.show_log("Desktop ready.\nPreview does not install WSL.");
            self.enable(false);
            let disabled = IsWindowEnabled(self.run) == 0;
            self.enable(true);
            let dc = GetDC(self.window);
            if dc.is_null() {
                return false;
            }
            self.paint(dc);
            ReleaseDC(self.window, dc);
            disabled
                && IsWindowEnabled(self.run) != 0
                && text(self.url) == sample
                && text(self.log).contains("Desktop ready.")
                && text(self.run) == "Run"
                && text(self.preview) == "Preview"
                && [self.url, self.preview, self.run, self.log]
                    .iter()
                    .all(|h| {
                        let mut r = RECT::default();
                        GetClientRect(*h, &mut r) != 0 && r.right > 0 && r.bottom > 0
                    })
        }
    }

    // SAFETY: GWLP_USERDATA points to a stable, boxed Ui on this thread for
    // exactly the life of the window. No mutable borrow crosses a Win32 call:
    // nested callbacks see immutable state plus Cell fields.
    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Ui;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let ui = &*ptr;
        match msg {
            WM_COMMAND => {
                let id = wp & 0xffff;
                let action = (wp >> 16) as u32;
                if action == BN_CLICKED
                    && ((id == PREVIEW && lp as HWND == ui.preview)
                        || (id == RUN && lp as HWND == ui.run))
                {
                    ui.start(id == PREVIEW);
                } else if id == URL && matches!(action, EN_SETFOCUS | EN_KILLFOCUS) {
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let dc = wp as HDC;
                let log = lp as HWND == ui.log;
                let bg = if log { CONSOLE } else { WHITE };
                SetTextColor(dc, if log { rgb(0xe0f1f3) } else { INK });
                SetBkColor(dc, bg);
                SetDCBrushColor(dc, bg);
                return GetStockObject(DC_BRUSH) as LRESULT;
            }
            WM_DRAWITEM if matches!(wp, PREVIEW | RUN) && lp != 0 => {
                ui.button(&*(lp as *const DRAWITEMSTRUCT));
                return 1;
            }
            WM_SIZE if wp != SIZE_MINIMIZED as usize => ui.layout(),
            WM_GETMINMAXINFO if lp != 0 => {
                let limits = &mut *(lp as *mut MINMAXINFO);
                limits.ptMinTrackSize.x = scale(660, ui.dpi);
                limits.ptMinTrackSize.y = scale(490, ui.dpi);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                if !dc.is_null() {
                    ui.paint(dc);
                }
                EndPaint(hwnd, &ps);
            }
            WM_ERASEBKGND => return 1,
            WM_TIMER if wp == POLL && !ui.prompting.get() => ui.poll(),
            WM_CLOSE => ui.close(),
            WM_DESTROY => {
                KillTimer(hwnd, POLL);
                PostQuitMessage(0);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }

    unsafe fn main_window(smoke: bool) -> Result<i32, &'static str> {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        let dpi = GetDpiForSystem().clamp(96, 480) as i32;
        let instance = GetModuleHandleW(null());
        let class_name = w!("RunAnyRepo.Desktop.1");
        // MAKEINTRESOURCEW(1): this is a numeric resource ID, not a string pointer.
        let icon = LoadIconW(instance, std::ptr::without_provenance::<u16>(1));
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            hIcon: if icon.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                icon
            },
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class_name,
            ..Default::default()
        };
        if instance.is_null() || RegisterClassW(&class) == 0 {
            return Err("Could not register the desktop window.");
        }
        let mut work = RECT::default();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0) == 0 {
            work = rect(
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
            );
        }
        let width = scale(880, dpi).min(work.right - work.left);
        let height = scale(640, dpi).min(work.bottom - work.top);
        let window = CreateWindowExW(
            0,
            class_name,
            w!("Run Any Repo"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            work.left + (work.right - work.left - width) / 2,
            work.top + (work.bottom - work.top - height) / 2,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return Err("Could not create the desktop window.");
        }
        let app = Ui::new(window, instance, dpi, smoke);
        SetWindowLongPtrW(window, GWLP_USERDATA, (&*app as *const Ui) as isize);
        if GetWindowLongPtrW(window, GWLP_USERDATA) == 0 || !app.init() {
            DestroyWindow(window);
            return Err("Could not initialize the desktop controls.");
        }
        if smoke {
            let ok = app.smoke_test();
            DestroyWindow(window);
            return if ok {
                Ok(0)
            } else {
                Err("Desktop control check failed.")
            };
        }
        ShowWindow(window, SW_SHOW);
        SetFocus(app.url);
        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => {
                    DestroyWindow(window);
                    return Err("The desktop message loop failed.");
                }
                0 => break,
                _ => {}
            }
            if msg.message == WM_KEYDOWN {
                let focused = GetFocus();
                let key = msg.wParam as u16;
                if key == VK_RETURN && [app.url, app.preview, app.run].contains(&focused) {
                    app.start(focused == app.preview);
                    continue;
                }
                if key == VK_A
                    && GetKeyState(VK_CONTROL as i32) < 0
                    && (focused == app.url || focused == app.log)
                {
                    SendMessageW(focused, EM_SETSEL, 0, -1);
                    continue;
                }
            }
            if IsDialogMessageW(window, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if IsWindow(window) != 0 {
            DestroyWindow(window);
        }
        Ok(0)
    }

    pub fn launch() -> i32 {
        let smoke = std::env::args_os().any(|arg| arg == "--ui-smoke");
        // SAFETY: This is the sole GUI thread. The boxed Ui outlives all
        // dispatched window messages, including synchronous destruction.
        match unsafe { main_window(smoke) } {
            Ok(code) => code,
            Err(message) => {
                eprintln!("{message}");
                if !smoke {
                    unsafe {
                        MessageBoxW(
                            null_mut(),
                            wide(message).as_ptr(),
                            w!("Run Any Repo"),
                            MB_ICONERROR,
                        );
                    }
                }
                2
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://github.com/example/project";

    #[test]
    fn accepts_only_plain_public_repository_urls() {
        assert_eq!(github_url(URL).unwrap(), URL);
        assert!(github_url(" https://github.com/Team-1/a.repo.git/ ").is_ok());
        for invalid in [
            "",
            "C:\\projects",
            "http://github.com/example/project",
            "https://github.com/",
            "https://github.com/x/p/tree/main",
            "https://github.com/example/project?extra",
            "https://github.com/example/project#branch",
            "https://github.com/../demo",
            "https://github.com/example/p\nroject",
        ] {
            assert!(github_url(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn preview_skips_wsl_and_setup() {
        let result = workflow(
            URL,
            true,
            |s| {
                assert_eq!(s, Stage::Previewing);
                true
            },
            || panic!("preview must not inspect WSL"),
            |_| panic!("preview must not provision anything"),
            |source, plan| {
                assert_eq!(source, URL);
                assert!(plan);
                Ok("plan".into())
            },
        );
        assert_eq!(result, Outcome::Done("plan".into()));
    }

    #[test]
    fn setup_runs_once_and_rechecks_before_launching() {
        let mut checks = [ReadyState::NeedsWsl, ReadyState::Ready].into_iter();
        let mut steps = Vec::new();
        let result = workflow(
            URL,
            false,
            |s| {
                steps.push(s);
                true
            },
            || checks.next().unwrap(),
            |state| {
                assert!(matches!(state, ReadyState::NeedsWsl));
                Ok("installed".into())
            },
            |source, plan| {
                assert_eq!(source, URL);
                assert!(!plan);
                Ok("ran".into())
            },
        );
        assert_eq!(result, Outcome::Done("ran".into()));
        assert_eq!(
            steps,
            [
                Stage::Checking,
                Stage::ConfirmWsl,
                Stage::SettingUp,
                Stage::Checking,
                Stage::Running
            ]
        );
    }

    #[test]
    fn declining_the_tools_prompt_never_calls_setup_or_run() {
        let result = workflow(
            URL,
            false,
            |s| s != Stage::ConfirmTools,
            || ReadyState::NeedsSetup,
            |_| panic!("declined"),
            |_, _| panic!("not ready"),
        );
        assert!(matches!(result, Outcome::Paused(_)));
    }

    #[test]
    fn closing_during_setup_does_not_start_the_project() {
        let mut checks = 0;
        let result = workflow(
            URL,
            false,
            |s| {
                if s == Stage::Checking {
                    checks += 1;
                }
                checks < 2
            },
            || ReadyState::NeedsSetup,
            |_| Ok("setup".into()),
            |_, _| panic!("closing"),
        );
        assert!(matches!(result, Outcome::Paused(_)));
    }

    #[test]
    fn reboot_or_blocked_state_never_launches_a_project() {
        let paused = workflow(
            URL,
            false,
            |_| true,
            || ReadyState::NeedsWsl,
            |_| Ok("restart".into()),
            |_, _| panic!("reboot pending"),
        );
        assert!(matches!(paused, Outcome::Paused(_)));
        let blocked = workflow(
            URL,
            false,
            |_| true,
            || ReadyState::Blocked("blocked".into()),
            |_| panic!("blocked"),
            |_, _| panic!("blocked"),
        );
        assert_eq!(blocked, Outcome::Failed("blocked".into()));
    }

    #[test]
    fn setup_failure_preserves_instructions_and_does_not_run() {
        let failed = workflow(
            URL,
            false,
            |_| true,
            || ReadyState::NeedsSetup,
            |_| Err("restart Windows".into()),
            |_, _| panic!("not ready"),
        );
        assert_eq!(failed, Outcome::Failed("restart Windows".into()));
    }

    #[test]
    fn literal_log_preserves_unicode_and_limits_large_results() {
        assert_eq!(
            log_text("One\r\nمرحبا\x00\u{202e}"),
            "One\r\nمرحبا\\u{0}\\u{202e}"
        );
        let output = log_text(&"x".repeat(400_000));
        assert!(output.len() < 200_000 && output.ends_with("[Display truncated.]"));
    }
}
