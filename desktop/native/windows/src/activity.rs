//! Native Windows activity inputs. This module observes event categories and
//! executable basenames only: it never stores key values, pointer positions,
//! process IDs, paths, titles, or command lines.

use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};

use proctoring_analysis_runtime::activity::{
    InputActivityAccumulator, InputActivityError, InputActivityObservation, InputActivityState,
    InputSignalKind, ProcessRiskError, ProcessRiskEvaluator, ProcessRiskObservation,
    ProcessRiskPolicy, ProcessRiskState,
};
use thiserror::Error;
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, LPARAM, WPARAM},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
        WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
        WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_XBUTTONDOWN,
    },
};

const MAX_PROCESSES: usize = 4096;
const INPUT_WINDOW_NS: u64 = 5_000_000_000;

static HOOK_COUNTS: HookCounts = HookCounts::new();
static HOOKS_ACTIVE: AtomicBool = AtomicBool::new(false);

struct HookCounts {
    key: AtomicU32,
    movement: AtomicU32,
    click: AtomicU32,
    scroll: AtomicU32,
}

impl HookCounts {
    const fn new() -> Self {
        Self {
            key: AtomicU32::new(0),
            movement: AtomicU32::new(0),
            click: AtomicU32::new(0),
            scroll: AtomicU32::new(0),
        }
    }

    fn clear(&self) {
        self.key.store(0, Ordering::Release);
        self.movement.store(0, Ordering::Release);
        self.click.store(0, Ordering::Release);
        self.scroll.store(0, Ordering::Release);
    }
}

#[derive(Debug, Error)]
pub enum WindowsActivityError {
    #[error("Windows input hooks are already active")]
    AlreadyActive,
    #[error("Windows input hook installation failed: {0}")]
    HookInstall(String),
    #[error("Windows input hook thread did not initialize")]
    HookThreadUnavailable,
    #[error("Windows input hook thread could not be stopped")]
    HookStop,
    #[error("Windows process snapshot failed: {0}")]
    ProcessSnapshot(String),
    #[error("Windows process snapshot iteration failed: {0}")]
    ProcessIteration(String),
    #[error(transparent)]
    Input(#[from] InputActivityError),
    #[error(transparent)]
    Process(#[from] ProcessRiskError),
}

/// A bounded process snapshot. It contains at most 4096 executable basenames;
/// process IDs, executable paths, and arguments are discarded at acquisition.
#[derive(Clone, Debug, Default)]
pub struct ProcessBasenameSnapshot {
    pub executable_names: Vec<String>,
    pub truncated: bool,
}

/// Enumerate the current process table. The caller supplies policy separately;
/// this function makes no classification decisions.
pub fn enumerate_process_basenames() -> Result<ProcessBasenameSnapshot, WindowsActivityError> {
    // SAFETY: Toolhelp owns the snapshot handle and the initialized entry is
    // passed only to the documented Process32 APIs.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| WindowsActivityError::ProcessSnapshot(error.to_string()))?;
    let _snapshot_guard = HandleGuard(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry` has the required size and remains valid for the call.
    unsafe { Process32FirstW(snapshot, &mut entry) }
        .map_err(|error| WindowsActivityError::ProcessIteration(error.to_string()))?;

    let mut result = ProcessBasenameSnapshot::default();
    loop {
        if result.executable_names.len() == MAX_PROCESSES {
            result.truncated = true;
            break;
        }
        result
            .executable_names
            .push(wide_basename(&entry.szExeFile));
        // SAFETY: same initialized entry reused as required by Toolhelp.
        match unsafe { Process32NextW(snapshot, &mut entry) } {
            Ok(()) => {}
            Err(error) if error.code().0 as u32 & 0xFFFF == 18 => break, // ERROR_NO_MORE_FILES
            Err(error) => {
                return Err(WindowsActivityError::ProcessIteration(error.to_string()));
            }
        }
    }
    Ok(result)
}

/// Apply an explicitly supplied host policy to one bounded native snapshot.
pub fn evaluate_process_snapshot(
    evaluator: &mut ProcessRiskEvaluator,
    captured_at_ns: u64,
    policy: &ProcessRiskPolicy,
) -> Result<ProcessRiskObservation, WindowsActivityError> {
    let snapshot = enumerate_process_basenames()?;
    let mut observation = evaluator.observe(captured_at_ns, &snapshot.executable_names, policy)?;
    if snapshot.truncated {
        observation.state = ProcessRiskState::Partial;
        observation.truncated_count = observation.truncated_count.saturating_add(1);
        observation.reason =
            Some("Windows process snapshot exceeded the native entry bound".into());
    }
    Ok(observation)
}

/// Pull-based sampler. Call `poll` at least once per second while capturing;
/// observations are five-second count-only windows from the shared runtime.
pub struct WindowsInputSampler {
    accumulator: InputActivityAccumulator,
    worker_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl WindowsInputSampler {
    /// Install low-level hooks on a dedicated thread. Failure is returned
    /// explicitly so the caller can persist an unavailable activity interval.
    pub fn start(window_start_ns: u64) -> Result<Self, WindowsActivityError> {
        let accumulator =
            InputActivityAccumulator::new("input:windows", window_start_ns, INPUT_WINDOW_NS)?;
        if HOOKS_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(WindowsActivityError::AlreadyActive);
        }
        HOOK_COUNTS.clear();
        let (thread_id_tx, thread_id_rx) = std::sync::mpsc::sync_channel(1);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("proctoring-windows-input-hooks".into())
            .spawn(move || hook_thread(thread_id_tx, ready_tx))
            .map_err(|error| {
                HOOKS_ACTIVE.store(false, Ordering::Release);
                WindowsActivityError::HookInstall(error.to_string())
            })?;
        let worker_id = thread_id_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| {
                HOOKS_ACTIVE.store(false, Ordering::Release);
                WindowsActivityError::HookThreadUnavailable
            })?;
        let ready_result = match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(result) => result,
            Err(_) => {
                // The message queue exists before its thread ID is published,
                // so this posts a shutdown even if native hook setup is slow.
                if unsafe { PostThreadMessageW(worker_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok() {
                    let _ = worker.join();
                }
                HOOKS_ACTIVE.store(false, Ordering::Release);
                return Err(WindowsActivityError::HookThreadUnavailable);
            }
        };
        if let Err(reason) = ready_result {
            let _ = worker.join();
            HOOKS_ACTIVE.store(false, Ordering::Release);
            return Err(WindowsActivityError::HookInstall(reason));
        }
        Ok(Self {
            accumulator,
            worker_id,
            worker: Some(worker),
        })
    }

    /// Drain only category counters, timestamping sampled batches at `now_ns`.
    pub fn poll(
        &mut self,
        now_ns: u64,
    ) -> Result<Vec<InputActivityObservation>, WindowsActivityError> {
        let output = self.accumulator.advance(now_ns)?;
        if output
            .iter()
            .any(|observation| observation.state == InputActivityState::Unavailable)
        {
            // Native counters have no per-event timestamps. If the sampling
            // heartbeat missed one or more windows, discard counts spanning
            // that gap instead of attributing them to the current window.
            HOOK_COUNTS.clear();
            return Ok(output);
        }
        for (counter, kind) in [
            (&HOOK_COUNTS.key, InputSignalKind::KeyPress),
            (&HOOK_COUNTS.movement, InputSignalKind::PointerMove),
            (&HOOK_COUNTS.click, InputSignalKind::PointerClick),
            (&HOOK_COUNTS.scroll, InputSignalKind::Scroll),
        ] {
            let count = counter.swap(0, Ordering::AcqRel).min(100_001);
            for _ in 0..count {
                self.accumulator.record_signal(kind, now_ns)?;
            }
        }
        Ok(output)
    }

    /// Mark loss of hook coverage and stop sampling. The caller should persist
    /// the returned unavailable observation before releasing session state.
    pub fn stop(
        mut self,
        ended_at_ns: u64,
        reason: &str,
    ) -> Result<InputActivityObservation, WindowsActivityError> {
        self.shutdown()?;
        Ok(self.accumulator.mark_unavailable(ended_at_ns, reason)?)
    }

    fn shutdown(&mut self) -> Result<(), WindowsActivityError> {
        if let Some(worker) = self.worker.take() {
            // SAFETY: thread ID belongs to our hook thread and WM_QUIT ends its
            // message loop without touching process-global app message queues.
            unsafe { PostThreadMessageW(self.worker_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
                .map_err(|_| WindowsActivityError::HookStop)?;
            worker.join().map_err(|_| WindowsActivityError::HookStop)?;
        }
        Ok(())
    }
}

impl Drop for WindowsInputSampler {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn hook_thread(
    thread_id_ready: std::sync::mpsc::SyncSender<u32>,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let thread_id = unsafe { GetCurrentThreadId() };
    let mut message = MSG::default();
    // Force creation of this thread's message queue before the parent can post WM_QUIT.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    let _ = thread_id_ready.send(thread_id);
    // SAFETY: low-level hooks run on this message-pumping thread. The callbacks
    // inspect only event type/flags and never retain raw hook structures.
    let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0) };
    let keyboard = match keyboard {
        Ok(hook) => hook,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            HOOKS_ACTIVE.store(false, Ordering::Release);
            return;
        }
    };
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) };
    let mouse = match mouse {
        Ok(hook) => hook,
        Err(error) => {
            let _ = unsafe { UnhookWindowsHookEx(keyboard) };
            let _ = ready.send(Err(error.to_string()));
            HOOKS_ACTIVE.store(false, Ordering::Release);
            return;
        }
    };
    let _ = ready.send(Ok(()));
    loop {
        let status = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    let _ = unsafe { UnhookWindowsHookEx(keyboard) };
    let _ = unsafe { UnhookWindowsHookEx(mouse) };
    HOOKS_ACTIVE.store(false, Ordering::Release);
}

unsafe extern "system" fn keyboard_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    if code == HC_ACTION as i32 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
        // SAFETY: Windows provides a KBDLLHOOKSTRUCT for HC_ACTION. Only the
        // injected-event flag is read; vkCode/scanCode are deliberately ignored.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if !event.flags.contains(LLKHF_INJECTED) {
            saturating_increment(&HOOK_COUNTS.key);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    if code == HC_ACTION as i32 {
        let message = wparam.0 as u32;
        // SAFETY: Windows provides an MSLLHOOKSTRUCT for HC_ACTION. Only flags
        // are read; screen coordinates and mouseData are deliberately ignored.
        let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if event.flags & LLMHF_INJECTED == 0 {
            match message {
                WM_MOUSEMOVE => saturating_increment(&HOOK_COUNTS.movement),
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                    saturating_increment(&HOOK_COUNTS.click)
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => saturating_increment(&HOOK_COUNTS.scroll),
                _ => {}
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn saturating_increment(counter: &AtomicU32) {
    let mut current = counter.load(Ordering::Relaxed);
    while current != u32::MAX {
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn wide_basename(value: &[u16]) -> String {
    let length = value
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..length])
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_conversion_stops_at_null_and_retains_only_basename() {
        let mut value = [0u16; 260];
        for (slot, character) in value.iter_mut().zip("sample.exe".encode_utf16()) {
            *slot = character;
        }
        assert_eq!(wide_basename(&value), "sample.exe");
    }

    #[test]
    fn counters_are_saturating_and_categories_are_independent() {
        let counts = HookCounts::new();
        saturating_increment(&counts.key);
        saturating_increment(&counts.movement);
        assert_eq!(counts.key.load(Ordering::Relaxed), 1);
        assert_eq!(counts.movement.load(Ordering::Relaxed), 1);
        assert_eq!(counts.click.load(Ordering::Relaxed), 0);
    }
}
