//! Short, explicitly requested microphone recordings using Windows' wave API.
//! The device is opened only after the launcher obtains consent. PCM stays in
//! memory until the separate sharing decision. No device settings are changed.
use std::ffi::c_void;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::{null_mut, addr_of_mut};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{self, SyncSender}};
use std::time::Duration;

use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GetMessageW, IsDialogMessageW, KillTimer, PostQuitMessage, RegisterClassW,
    SetTimer, ShowWindow, TranslateMessage, MSG, SW_SHOW, WINDOW_EX_STYLE, WNDCLASSW,
    WM_CLOSE, WM_COMMAND, WM_TIMER, WS_OVERLAPPEDWINDOW};

const SAMPLES: usize = 24_000 * 5;
const DONE: u32 = 1;

/// Optional local Windows speech synthesis. Text is passed on stdin only and
/// never interpolated into the fixed PowerShell command. No network voice is
/// configured. Stopping the session terminates any active synthesizer.
pub struct Speech { tx: SyncSender<String>, stop: Arc<AtomicBool>, thread: Option<std::thread::JoinHandle<()>> }
impl Speech {
    pub fn start() -> Result<Self, String> {
        let root = std::env::var_os("SystemRoot").ok_or("Windows SystemRoot is unavailable")?;
        let exe = std::path::PathBuf::from(root).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        if !exe.is_file() { return Err("Windows PowerShell is unavailable for local speech".into()); }
        let (tx, rx) = mpsc::sync_channel::<String>(4);
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let thread = std::thread::Builder::new().name("freefall-speech".into()).spawn(move || {
            const SCRIPT: &str = "[Console]::InputEncoding = New-Object System.Text.UTF8Encoding($false); $s = [Console]::In.ReadToEnd(); Add-Type -AssemblyName System.Speech; $v = New-Object System.Speech.Synthesis.SpeechSynthesizer; try { $v.Speak($s) } finally { $v.Dispose() }";
            while !cancel.load(Ordering::SeqCst) {
                let Ok(text) = rx.recv_timeout(Duration::from_millis(50)) else { continue; };
                let child = Command::new(&exe).args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
                    .creation_flags(0x08000000).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
                let Ok(mut child) = child else { continue; };
                if let Some(mut stdin) = child.stdin.take() { let _ = stdin.write_all(text.as_bytes()); }
                loop {
                    if cancel.load(Ordering::SeqCst) { let _ = child.kill(); let _ = child.wait(); break; }
                    match child.try_wait() {
                        Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                        _ => break,
                    }
                }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { tx, stop, thread: Some(thread) })
    }
    pub fn sink(&self) -> freefall_client_core::session::SaySink {
        let tx = self.tx.clone();
        Box::new(move |text| {
            if !text.is_empty() && text.len() <= 4096 { let _ = tx.try_send(text.to_owned()); }
        })
    }
}
impl Drop for Speech {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

#[repr(C, packed)]
struct WaveFormat { tag: u16, channels: u16, rate: u32, bytes_per_second: u32,
    block_align: u16, bits: u16, extra: u16 }
#[repr(C)]
struct WaveHeader { data: *mut u8, len: u32, recorded: u32, user: usize,
    flags: u32, loops: u32, next: *mut WaveHeader, reserved: usize }

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveInOpen(handle: *mut *mut c_void, device: u32, format: *const WaveFormat,
        callback: usize, instance: usize, flags: u32) -> u32;
    fn waveInPrepareHeader(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveInAddBuffer(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveInStart(handle: *mut c_void) -> u32;
    fn waveInReset(handle: *mut c_void) -> u32;
    fn waveInUnprepareHeader(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveInClose(handle: *mut c_void) -> u32;
    fn waveOutOpen(handle: *mut *mut c_void, device: u32, format: *const WaveFormat,
        callback: usize, instance: usize, flags: u32) -> u32;
    fn waveOutPrepareHeader(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutWrite(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutReset(handle: *mut c_void) -> u32;
    fn waveOutUnprepareHeader(handle: *mut c_void, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutClose(handle: *mut c_void) -> u32;
}

/// Optional playback for voice packets. No device opens until a packet arrives.
pub struct Playback { tx: SyncSender<Vec<u8>>, stop: Arc<AtomicBool>, thread: Option<std::thread::JoinHandle<()>> }
impl Playback {
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let thread = std::thread::Builder::new().name("freefall-voice".into()).spawn(move || {
            while !worker_stop.load(Ordering::SeqCst) {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(mut pcm) => { play(&mut pcm, &worker_stop); pcm.fill(0); }
                    Err(mpsc::RecvTimeoutError::Timeout) => {},
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { tx, stop, thread: Some(thread) })
    }
    pub fn sink(&self) -> freefall_client_core::session::VoiceSink {
        let tx = self.tx.clone();
        Box::new(move |pcm| { if pcm.len() <= 24_000 * 2 * 5 { let _ = tx.try_send(pcm.to_vec()); } })
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

fn play(pcm: &mut Vec<u8>, stop: &AtomicBool) {
    if pcm.is_empty() || (pcm.len() & 1) != 0 || stop.load(Ordering::SeqCst) { return; }
    let format = WaveFormat { tag: 1, channels: 1, rate: 24_000, bytes_per_second: 48_000,
        block_align: 2, bits: 16, extra: 0 };
    let mut header = Box::new(WaveHeader { data: pcm.as_mut_ptr(), len: pcm.len() as u32,
        recorded: 0, user: 0, flags: 0, loops: 0, next: null_mut(), reserved: 0 });
    unsafe {
        let mut handle = null_mut();
        if waveOutOpen(&mut handle, u32::MAX, &format, 0, 0, 0) != 0 { return; }
        let size = size_of::<WaveHeader>() as u32;
        if waveOutPrepareHeader(handle, &mut *header, size) != 0 { let _ = waveOutClose(handle); return; }
        if waveOutWrite(handle, &mut *header, size) == 0 {
            while !stop.load(Ordering::SeqCst) && std::ptr::read_volatile(addr_of_mut!(header.flags)) & DONE == 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let reset = waveOutReset(handle);
        let unprepare = waveOutUnprepareHeader(handle, &mut *header, size);
        if reset != 0 || unprepare != 0 {
            // Keep driver-owned memory alive if the device could not be reset.
            std::mem::forget(header);
            std::mem::forget(std::mem::take(pcm));
            return;
        }
        let _ = waveOutClose(handle);
    }
}

// The driver may retain pointers until reset and unprepare succeed. On a
// cleanup failure, retain the allocations rather than free driver-owned memory.
struct Recording { handle: *mut c_void, header: Box<WaveHeader>, bytes: Vec<u8>, prepared: bool }
impl Drop for Recording {
    fn drop(&mut self) {
        unsafe {
            if self.handle.is_null() { return; }
            let reset = waveInReset(self.handle);
            let unprepare = if self.prepared { waveInUnprepareHeader(self.handle, &mut *self.header, size_of::<WaveHeader>() as u32) } else { 0 };
            if reset != 0 || unprepare != 0 {
                let header = std::mem::replace(&mut self.header, Box::new(WaveHeader { data: null_mut(), len: 0,
                    recorded: 0, user: 0, flags: 0, loops: 0, next: null_mut(), reserved: 0 }));
                std::mem::forget(header);
                std::mem::forget(std::mem::take(&mut self.bytes));
                return;
            }
            let _ = waveInClose(self.handle);
            self.bytes.fill(0);
        }
    }
}

/// Streaming input owns its device on a worker thread. Construction does not
/// open the microphone. The runner calls start only after consent and the
/// matching live.state acknowledgement.
#[derive(Default)]
pub struct LiveCapture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    chunks: Option<mpsc::Receiver<Result<Vec<u8>, String>>>,
}

fn stream_microphone(stop: &AtomicBool, tx: &SyncSender<Result<Vec<u8>, String>>, ready: &mpsc::Sender<Result<(), String>>) -> Result<(), String> {
    let format = WaveFormat { tag: 1, channels: 1, rate: 24_000, bytes_per_second: 48_000,
        block_align: 2, bits: 16, extra: 0 };
    let mut bytes = vec![0u8; 4_800]; // 100 ms
    let header = Box::new(WaveHeader { data: bytes.as_mut_ptr(), len: bytes.len() as u32,
        recorded: 0, user: 0, flags: 0, loops: 0, next: null_mut(), reserved: 0 });
    let mut r = Recording { handle: null_mut(), header, bytes, prepared: false };
    unsafe {
        if waveInOpen(&mut r.handle, u32::MAX, &format, 0, 0, 0) != 0 {
            r.handle = null_mut(); return Err("Cannot open the default microphone at 24 kHz PCM.".into());
        }
        let size = size_of::<WaveHeader>() as u32;
        if waveInPrepareHeader(r.handle, &mut *r.header, size) != 0 { return Err("Cannot prepare live microphone.".into()); }
        r.prepared = true;
        if waveInAddBuffer(r.handle, &mut *r.header, size) != 0 || waveInStart(r.handle) != 0 {
            return Err("Cannot start live microphone.".into());
        }
        if ready.send(Ok(())).is_err() { return Ok(()); }
        while !stop.load(Ordering::SeqCst) {
            if std::ptr::read_volatile(addr_of_mut!(r.header.flags)) & DONE == 0 {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let count = (std::ptr::read_volatile(addr_of_mut!(r.header.recorded)) as usize).min(r.bytes.len()) & !1;
            if count > 0 {
                if let Err(
                    mpsc::TrySendError::Full(Ok(mut dropped))
                    | mpsc::TrySendError::Disconnected(Ok(mut dropped)),
                ) = tx.try_send(Ok(r.bytes[..count].to_vec()))
                {
                    dropped.fill(0);
                }
            }
            r.bytes.fill(0);
            if waveInAddBuffer(r.handle, &mut *r.header, size) != 0 { return Err("Cannot requeue live microphone buffer.".into()); }
        }
    }
    Ok(())
}

impl freefall_client_core::runner::LiveInput for LiveCapture {
    fn start(&mut self) -> Result<(), String> {
        if self.thread.is_some() { return Err("Live microphone already started.".into()); }
        self.stop.store(false, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(8);
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = self.stop.clone();
        self.thread = Some(std::thread::Builder::new().name("freefall-live-input".into()).spawn(move || {
            if let Err(e) = stream_microphone(&stop, &tx, &ready_tx) {
                let _ = ready_tx.send(Err(e.clone()));
                let _ = tx.try_send(Err(e));
            }
        }).map_err(|e| e.to_string())?);
        self.chunks = Some(rx);
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => Err("Live microphone did not start.".into()),
        }
    }
    fn chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        let rx = self.chunks.as_ref().ok_or("Live microphone is not started.")?;
        match rx.try_recv() {
            Ok(result) => result.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("Live microphone stopped.".into()),
        }
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
        if let Some(rx) = self.chunks.take() {
            for result in rx.try_iter() { if let Ok(mut pcm) = result { pcm.fill(0); } }
        }
    }
}
impl Drop for LiveCapture {
    fn drop(&mut self) { freefall_client_core::runner::LiveInput::stop(self); }
}

extern "system" fn record_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if (wp.0 & 0xffff) == 8 || (wp.0 & 0xffff) == 9 => {
                super::ui::set_record_answer((wp.0 & 0xffff) == 8); LRESULT(0)
            }
            WM_CLOSE => { super::ui::set_record_answer(false); LRESULT(0) }
            WM_TIMER => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Called only after an explicit microphone consent dialog. Stop keeps the
/// recorded portion, Cancel discards it, and the buffer ends after five seconds.
pub fn record() -> Result<Option<Vec<u8>>, String> {
    let format = WaveFormat { tag: 1, channels: 1, rate: 24_000, bytes_per_second: 48_000,
        block_align: 2, bits: 16, extra: 0 };
    let mut bytes = vec![0u8; SAMPLES * 2];
    let header = Box::new(WaveHeader { data: bytes.as_mut_ptr(), len: bytes.len() as u32,
        recorded: 0, user: 0, flags: 0, loops: 0, next: null_mut(), reserved: 0 });
    let mut r = Recording { handle: null_mut(), header, bytes, prepared: false };
    unsafe {
        if waveInOpen(&mut r.handle, u32::MAX, &format, 0, 0, 0) != 0 {
            r.handle = null_mut(); return Err("Cannot open the default microphone at 24 kHz PCM.".into());
        }
        let size = size_of::<WaveHeader>() as u32;
        if waveInPrepareHeader(r.handle, &mut *r.header, size) != 0 { return Err("Cannot prepare microphone buffer.".into()); }
        r.prepared = true;
        if waveInAddBuffer(r.handle, &mut *r.header, size) != 0 { return Err("Cannot queue microphone buffer.".into()); }
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("FreefallRecording");
        let wc = WNDCLASSW { lpfnWndProc: Some(record_proc), hInstance: instance.into(), lpszClassName: class,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _), ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("Recording microphone"), WS_OVERLAPPEDWINDOW,
            160, 160, super::ui::scale(440), super::ui::scale(190), None, None, Some(instance.into()), None).map_err(|e| e.to_string())?;
        let controls = || -> Result<(), String> {
            super::ui::child(hwnd, w!("STATIC"), w!("Recording for up to five seconds."), windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0), 10, [16, 18, 390, 25]).map_err(|e| e.to_string())?;
            super::ui::child(hwnd, w!("BUTTON"), w!("Stop and keep"), windows::Win32::UI::WindowsAndMessaging::WS_TABSTOP, 8, [120, 65, 130, 32]).map_err(|e| e.to_string())?;
            super::ui::child(hwnd, w!("BUTTON"), w!("Cancel"), windows::Win32::UI::WindowsAndMessaging::WS_TABSTOP, 9, [265, 65, 110, 32]).map_err(|e| e.to_string())?;
            Ok(())
        };
        if let Err(e) = controls() { let _ = DestroyWindow(hwnd); return Err(e); }
        if SetTimer(Some(hwnd), 1, 50, None) == 0 { let _ = DestroyWindow(hwnd); return Err("Cannot start recording timer.".into()); }
        super::ui::reset_record_answer();
        if waveInStart(r.handle) != 0 { let _ = KillTimer(Some(hwnd), 1); let _ = DestroyWindow(hwnd); return Err("Cannot start microphone.".into()); }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        let keep = loop {
            if let Some(answer) = super::ui::record_answer() { break answer; }
            if std::ptr::read_volatile(addr_of_mut!((*r.header).flags)) & DONE != 0 { break true; }
            match super::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                super::hooks::Pumped::Message => {
                    if msg.message == 0x0100 && msg.wParam.0 == 0x1b { break false; }
                    if !IsDialogMessageW(hwnd, &msg).as_bool() { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
                }
                super::hooks::Pumped::Quit => { PostQuitMessage(msg.wParam.0 as i32); break false; }
                super::hooks::Pumped::Failed => break false,
            }
        };
        let _ = KillTimer(Some(hwnd), 1);
        let _ = DestroyWindow(hwnd);
        if waveInReset(r.handle) != 0 { return Err("Cannot stop microphone safely.".into()); }
        let count = (std::ptr::read_volatile(addr_of_mut!((*r.header).recorded)) as usize).min(r.bytes.len()) & !1;
        if !keep || count == 0 { return Ok(None); }
        Ok(Some(r.bytes[..count].to_vec()))
    }
}
