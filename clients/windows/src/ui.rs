//! Native task launcher. No capture or input backend is opened by this form.
use std::cell::RefCell;

use freefall_client_core::runner;
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, BS_AUTOCHECKBOX, ES_AUTOHSCROLL, ES_MULTILINE, ES_READONLY,
    GetDlgItem, GetMessageW, GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, LoadCursorW,
    IsDialogMessageW, KillTimer, SetTimer, MB_ICONERROR, MB_ICONINFORMATION, MB_OK,
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    MessageBoxW, MSG, PostQuitMessage, RegisterClassW, ShowWindow, SW_SHOW, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_TIMER, WNDCLASSW, WS_BORDER, WS_CHILD,
    WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

thread_local! {
    static CHOICE: RefCell<Option<runner::Args>> = const { RefCell::new(None) };
    static ANSWER: RefCell<Option<bool>> = const { RefCell::new(None) };
    static RECORD_ANSWER: RefCell<Option<bool>> = const { RefCell::new(None) };
    static RECORDING: RefCell<bool> = const { RefCell::new(false) };
    static PCM: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    static VOICE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SPEECH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn set_record_answer(value: bool) { RECORD_ANSWER.with(|a| *a.borrow_mut() = Some(value)); }
pub(super) fn reset_record_answer() { RECORD_ANSWER.with(|a| *a.borrow_mut() = None); }
pub(super) fn record_answer() -> Option<bool> { RECORD_ANSWER.with(|a| *a.borrow()) }

fn wide(s: &str) -> Vec<u16> {
    // Embedded NUL must not silently truncate a confirmation.
    s.replace('\0', "�").encode_utf16().chain(Some(0)).collect()
}

pub(super) fn scale(n: i32) -> i32 {
    let dpi = unsafe { GetDpiForSystem() }.max(96) as i64;
    ((n as i64 * dpi + 48) / 96) as i32
}

extern "system" fn confirm_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if (wp.0 & 0xffff) == 6 || (wp.0 & 0xffff) == 7 => {
                ANSWER.with(|a| *a.borrow_mut() = Some((wp.0 & 0xffff) == 6));
                LRESULT(0)
            }
            WM_CLOSE => { ANSWER.with(|a| *a.borrow_mut() = Some(false)); LRESULT(0) }
            WM_TIMER => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct DialogGuard(HWND);
impl Drop for DialogGuard {
    fn drop(&mut self) {
        crate::win::monitor::clear_dialog();
        unsafe { let _ = KillTimer(Some(self.0), 1); let _ = DestroyWindow(self.0); }
    }
}

/// A closed, expired or failed dialog denies the request.
pub fn ask(title: &str, message: &str) -> bool {
    ask_for(title, message, std::time::Duration::from_secs(60))
}

pub fn ask_for(title: &str, message: &str, timeout: std::time::Duration) -> bool {
    if message.encode_utf16().count() > 8192 || message.chars().any(|c|
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) { return false; }
    ANSWER.with(|a| *a.borrow_mut() = None);
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else { return false; };
        let class = w!("FreefallConfirmation");
        let wc = WNDCLASSW { lpfnWndProc: Some(confirm_proc), hInstance: instance.into(),
            lpszClassName: class, hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            ..Default::default() };
        RegisterClassW(&wc);
        let title = wide(title);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, PCWSTR(title.as_ptr()), WS_OVERLAPPEDWINDOW,
            140, 140, scale(620), scale(360), None, None, Some(instance.into()), None) else { return false; };
        let _guard = DialogGuard(hwnd);
        // Local action details may contain typed secrets. Never show the
        // dialog if Windows cannot exclude it from screen capture.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() { return false; }
        crate::win::monitor::dialog_window(hwnd);
        let message = wide(message);
        if child(hwnd, w!("EDIT"), PCWSTR(message.as_ptr()), WS_BORDER | WS_VSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_READONLY) as u32), 12, [16, 16, 575, 240]).is_err()
            || child(hwnd, w!("BUTTON"), w!("Yes"), WS_TABSTOP, 6, [365, 270, 100, 30]).is_err()
            || child(hwnd, w!("BUTTON"), w!("No"), WS_TABSTOP, 7, [480, 270, 100, 30]).is_err()
            || SetTimer(Some(hwnd), 1, 100, None) == 0 { return false; }
        let deadline = std::time::Instant::now() + timeout.min(std::time::Duration::from_secs(60));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        loop {
            if std::time::Instant::now() >= deadline || crate::win::monitor::stop_requested() { return false; }
            if let Some(answer) = ANSWER.with(|a| *a.borrow()) { return answer; }
            match crate::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                crate::hooks::Pumped::Message => {
                    if msg.message == 0x0100 && msg.wParam.0 == 0x1b { return false; }
                    if !IsDialogMessageW(hwnd, &msg).as_bool() { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
                }
                crate::hooks::Pumped::Quit => { PostQuitMessage(msg.wParam.0 as i32); return false; }
                crate::hooks::Pumped::Failed => return false,
            }
        }
    }
}

fn field(hwnd: HWND, id: i32) -> Option<String> {
    unsafe {
        let child = GetDlgItem(Some(hwnd), id).ok()?;
        let len = GetWindowTextLengthW(child);
        // Bound text copied from the controls.
        if !(0..=8192).contains(&len) { return None; }
        let mut buf = vec![0; len as usize + 1];
        let n = GetWindowTextW(child, &mut buf).max(0) as usize;
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

fn selection(mode: &str, task: &str, app: &str) -> Result<runner::Args, String> {
    if task.trim().is_empty() { return Err("Enter a task first.".into()); }
    let mut args = vec!["--text".into(), task.trim().into(), "--mode".into(), mode.into(),
        "--seconds".into(), "300".into()];
    if !app.trim().is_empty() { args.extend(["--private".into(), app.trim().into()]); }
    runner::parse_args(&args)
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                if RECORDING.with(|r| *r.borrow()) { return LRESULT(0); }
                if wp.0 & 0xffff == 9 {
                    VOICE.with(|v| v.set(!v.get()));
                    return LRESULT(0);
                }
                if wp.0 & 0xffff == 13 {
                    SPEECH.with(|v| v.set(!v.get()));
                    return LRESULT(0);
                }
                if wp.0 & 0xffff == 14 {
                    if PCM.with(|p| p.borrow().is_some()) { return LRESULT(0); }
                    if !ask("Live microphone consent", "Allow continuous microphone capture for up to five minutes? Audio will stream to the live model after the sharing confirmation. Stop Freefall or press Esc twice to stop. Live mode is dry-run only.") { return LRESULT(0); }
                    let app = field(hwnd, 2).unwrap_or_default();
                    if let Ok(args) = selection("dry-run", "Live voice session", &app) {
                        LIVE.with(|v| v.set(true));
                        CHOICE.with(|c| *c.borrow_mut() = Some(args));
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }
                if wp.0 & 0xffff == 8 {
                    RECORDING.with(|r| *r.borrow_mut() = true);
                    if ask("Microphone consent", "Record up to five seconds from the default microphone? Audio stays in memory until you approve sharing it for transcription.") {
                        let result = super::audio::record();
                        match result {
                            Ok(Some(pcm)) => {
                                PCM.with(|p| { if let Some(mut old) = p.borrow_mut().replace(pcm) { old.fill(0); } });
                                MessageBoxW(Some(hwnd), w!("Recording ready. Clear the task field to use the recording."), w!("Freefall"), MB_OK | MB_ICONINFORMATION);
                            }
                            Ok(None) => {},
                            Err(e) => { let msg = wide(&e); MessageBoxW(Some(hwnd), PCWSTR(msg.as_ptr()), w!("Freefall"), MB_OK | MB_ICONERROR); }
                        }
                    }
                    RECORDING.with(|r| *r.borrow_mut() = false);
                    return LRESULT(0);
                }
                let mode = match wp.0 & 0xffff {
                    3 => "dry-run", 4 => "background", 5 => "drive",
                    _ => return DefWindowProcW(hwnd, msg, wp, lp),
                };
                let result = field(hwnd, 1).zip(field(hwnd, 2))
                    .ok_or_else(|| "Cannot read the task fields.".to_string())
                    .and_then(|(task, app)| {
                        let recorded = PCM.with(|p| p.borrow().is_some());
                        if recorded && !task.trim().is_empty() { return Err("Clear the task field to use the recording.".into()); }
                        selection(mode, if recorded { "[spoken task]" } else { &task }, &app)
                    });
                match result {
                    Ok(args) => {
                        if mode == "drive" && !ask("Allow Drive mode?",
                            "Drive mode can move your pointer, type and press keys in the foreground. Press Esc twice to stop. Allow for this task?") {
                            return LRESULT(0);
                        }
                        CHOICE.with(|c| *c.borrow_mut() = Some(args));
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        let msg = wide(&e);
                        MessageBoxW(Some(hwnd), PCWSTR(msg.as_ptr()), w!("Freefall"), MB_OK | MB_ICONERROR);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

pub(super) unsafe fn child(hwnd: HWND, class: PCWSTR, title: PCWSTR, style: WINDOW_STYLE, id: i32, r: [i32; 4]) -> windows::core::Result<()> {
    unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), class, title, WS_CHILD | WS_VISIBLE | style,
            scale(r[0]), scale(r[1]), scale(r[2]), scale(r[3]), Some(hwnd), Some(HMENU(id as isize as *mut _)), None, None)?;
    }
    Ok(())
}

fn form() -> Result<Option<runner::Args>, String> {
    CHOICE.with(|c| *c.borrow_mut() = None);
    VOICE.with(|v| v.set(false));
    SPEECH.with(|v| v.set(false));
    LIVE.with(|v| v.set(false));
    PCM.with(|p| { if let Some(mut old) = p.borrow_mut().take() { old.fill(0); } });
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("FreefallTaskWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| e.to_string())?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _), ..Default::default()
        };
        // The class may already be registered when the form is reopened.
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("Freefall"), WS_OVERLAPPEDWINDOW,
            120, 120, scale(600), scale(280), None, None, Some(instance.into()), None).map_err(|e| e.to_string())?;
        let controls = || -> windows::core::Result<()> {
            child(hwnd, w!("STATIC"), w!("Task (screen sharing requires consent):"), WINDOW_STYLE(0), 10, [16, 14, 520, 22])?;
            child(hwnd, w!("EDIT"), w!(""), WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 1, [16, 40, 550, 26])?;
            child(hwnd, w!("STATIC"), w!("Private app executable (required for Background; optional otherwise):"), WINDOW_STYLE(0), 11, [16, 78, 550, 22])?;
            child(hwnd, w!("EDIT"), w!(""), WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 2, [16, 102, 550, 26])?;
            child(hwnd, w!("BUTTON"), w!("Dry run"), WS_TABSTOP, 3, [16, 150, 130, 32])?;
            child(hwnd, w!("BUTTON"), w!("Background"), WS_TABSTOP, 4, [156, 150, 130, 32])?;
            child(hwnd, w!("BUTTON"), w!("Drive..."), WS_TABSTOP, 5, [296, 150, 130, 32])?;
            child(hwnd, w!("BUTTON"), w!("Record..."), WS_TABSTOP, 8, [436, 150, 130, 32])?;
            child(hwnd, w!("BUTTON"), w!("Play voice replies"), WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), 9, [16, 193, 190, 25])?;
            child(hwnd, w!("BUTTON"), w!("Speak replies locally"), WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), 13, [220, 193, 210, 25])?;
            child(hwnd, w!("BUTTON"), w!("Live microphone..."), WS_TABSTOP, 14, [430, 193, 135, 28])?;
            Ok(())
        };
        if let Err(e) = controls() { let _ = DestroyWindow(hwnd); return Err(e.to_string()); }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        loop {
            match crate::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                crate::hooks::Pumped::Message => {
                    if !IsDialogMessageW(hwnd, &msg).as_bool() { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
                }
                crate::hooks::Pumped::Quit => break,
                crate::hooks::Pumped::Failed => { let _ = DestroyWindow(hwnd); return Err("Window message loop failed".into()); }
            }
        }
    }
    Ok(CHOICE.with(|c| c.borrow_mut().take()))
}

pub fn launch() -> i32 {
    crate::win::init_dpi();
    loop {
        let args = match form() {
            Ok(Some(a)) => a,
            Ok(None) => return 0,
            Err(e) => { eprintln!("Freefall UI: {e}"); return 1; }
        };
        let drive = args.mode == freefall_client_core::protocol::Mode::Drive;
        let mut pcm = PCM.with(|p| p.borrow_mut().take());
        let voice = VOICE.with(|v| v.get());
        let speech = SPEECH.with(|v| v.get());
        let live = LIVE.with(|v| v.get());
        let mut replies = Vec::new();
        let result = crate::run_real(&args, |line| {
            if line.starts_with("say: ") || line.starts_with("plan ") || line.contains(" ok=false ")
                || line.starts_with("log: ") || line.starts_with("stopped:") { replies.push(line.clone()); }
            println!("{line}");
        }, crate::LaunchOptions {
            interactive: true,
            drive_consent: drive,
            audio: pcm.as_deref(),
            voice,
            say: speech,
            live,
        });
        if let Some(bytes) = &mut pcm { bytes.fill(0); }
        let (message, flags) = match result {
            Ok(()) => (if replies.is_empty() { "Task finished. See the console for results.".into() }
                else { replies.join("\n").chars().take(4000).collect() }, MB_OK | MB_ICONINFORMATION),
            Err(e) => (freefall_client_core::typed::without_typed_text(&e), MB_OK | MB_ICONERROR),
        };
        let message = wide(&message);
        unsafe { MessageBoxW(None, PCWSTR(message.as_ptr()), w!("Freefall"), flags); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn form_validates_scope_and_task() {
        assert!(selection("dry-run", " ", "").is_err());
        assert!(selection("background", "click", "").is_err());
        assert_eq!(selection("drive", "click", "notepad").unwrap().mode,
            freefall_client_core::protocol::Mode::Drive);
        assert_eq!(wide("a\0b").last(), Some(&0));
        assert_eq!(wide("a\0b").len(), 4);
    }
}
