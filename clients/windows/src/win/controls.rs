//! Small session controls and legacy rectangle ink. Windows must exclude each
//! window from capture before it is shown. Private sessions do not receive ink.
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};
use std::cell::Cell;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FrameRect,
    Ellipse, GetStockObject, SelectObject, HBRUSH, NULL_BRUSH, PAINTSTRUCT, WHITE_BRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GetClientRect, GetMessageW, KillTimer, RegisterClassW, SetLayeredWindowAttributes,
    SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, LWA_COLORKEY, MSG, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WNDCLASSW, WM_CLOSE, WM_COMMAND, WM_PAINT, WM_TIMER,
    WS_CAPTION, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_OVERLAPPED};

thread_local! { static OVAL: Cell<bool> = const { Cell::new(false) }; }
enum Command { Ink(Option<([i32; 4], u32, bool)>), Close }
pub struct Controls { tx: SyncSender<Command> }

extern "system" fn stop_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLOSE || (msg == WM_COMMAND && wp.0 & 0xffff == 1) {
        super::monitor::request_stop();
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

extern "system" fn ink_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                if OVAL.with(|o| o.get()) {
                    let old = SelectObject(dc, GetStockObject(NULL_BRUSH));
                    for _ in 0..3 {
                        let _ = Ellipse(dc, rect.left, rect.top, rect.right, rect.bottom);
                        rect.left += 1; rect.top += 1; rect.right -= 1; rect.bottom -= 1;
                    }
                    let _ = SelectObject(dc, old);
                } else {
                    let brush = CreateSolidBrush(COLORREF(0x00ff_8500));
                    for _ in 0..3 {
                        FrameRect(dc, &rect, brush);
                        rect.left += 1; rect.top += 1; rect.right -= 1; rect.bottom -= 1;
                    }
                    let _ = DeleteObject(brush.into());
                }
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

unsafe fn ink_window(rect: [i32; 4]) -> Option<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let hwnd = CreateWindowExW(WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            w!("FreefallInk"), w!(""), WS_OVERLAPPED, rect[0], rect[1], rect[2], rect[3],
            None, None, Some(instance.into()), None).ok()?;
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err()
            || SetLayeredWindowAttributes(hwnd, COLORREF(0x00ff_ffff), 0, LWA_COLORKEY).is_err() {
            let _ = DestroyWindow(hwnd); return None;
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some(hwnd)
    }
}

impl Controls {
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel(16);
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new().name("freefall-controls".into()).spawn(move || unsafe {
            let setup = || -> Result<HWND, String> {
                let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
                let white = GetStockObject(WHITE_BRUSH);
                for (class, proc) in [(w!("FreefallStop"), stop_proc as unsafe extern "system" fn(HWND,u32,WPARAM,LPARAM)->LRESULT),
                    (w!("FreefallInk"), ink_proc)] {
                    let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: class,
                        hbrBackground: HBRUSH(white.0), ..Default::default() };
                    RegisterClassW(&wc);
                }
                let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                    w!("FreefallStop"), w!("Freefall session"), WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                    32, 32, crate::ui::scale(190), crate::ui::scale(100), None, None, Some(instance.into()), None).map_err(|e| e.to_string())?;
                let button = CreateWindowExW(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("Stop Freefall"), WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                    crate::ui::scale(12), crate::ui::scale(8), crate::ui::scale(145), crate::ui::scale(28), Some(hwnd), Some(windows::Win32::UI::WindowsAndMessaging::HMENU(1usize as *mut _)), None, None);
                if button.is_err() || SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err()
                    || SetTimer(Some(hwnd), 1, 100, None) == 0 {
                    let _ = DestroyWindow(hwnd); return Err("Cannot create a private stop control.".into());
                }
                Ok(hwnd)
            };
            let hwnd = match setup() { Ok(h) => h, Err(e) => { let _ = ready_tx.send(Err(e)); return; } };
            if ready_tx.send(Ok(())).is_err() { let _ = DestroyWindow(hwnd); return; }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let mut ink = None;
            let mut until: Option<Instant> = None;
            let mut msg = MSG::default();
            loop {
                if crate::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) != crate::hooks::Pumped::Message { break; }
                if msg.message == WM_TIMER && msg.hwnd == hwnd {
                    let mut close = false;
                    while let Ok(cmd) = rx.try_recv() {
                        if let Some(h) = ink.take() { let _ = DestroyWindow(h); }
                        match cmd {
                            Command::Close => { close = true; break; }
                            Command::Ink(Some((rect, ttl, oval))) => {
                                OVAL.with(|o| o.set(oval));
                                ink = ink_window(rect); until = Some(Instant::now() + Duration::from_millis(ttl as u64));
                            }
                            Command::Ink(None) => { until = None; }
                        }
                    }
                    if close { break; }
                    if until.is_some_and(|t| Instant::now() >= t) {
                        if let Some(h) = ink.take() { let _ = DestroyWindow(h); }
                        until = None;
                    }
                } else { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
            }
            if let Some(h) = ink { let _ = DestroyWindow(h); }
            let _ = KillTimer(Some(hwnd), 1); let _ = DestroyWindow(hwnd);
        }).map_err(|e| e.to_string())?;
        ready_rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "Stop control did not start")??;
        Ok(Self { tx })
    }
    pub fn ink_sink(&self) -> freefall_client_core::session::InkSink {
        let tx = self.tx.clone();
        Box::new(move |mark| { let _ = tx.try_send(Command::Ink(mark)); })
    }
}
impl Drop for Controls { fn drop(&mut self) { let _ = self.tx.send(Command::Close); } }
