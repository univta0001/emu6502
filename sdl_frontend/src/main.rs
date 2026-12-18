//#![windows_subsystem = "windows"]

use emu6502::bus::Bus;
use emu6502::bus::Dongle;
use emu6502::bus::IODevice;
use emu6502::mmu::AuxType;

#[cfg(feature = "pcap")]
use emu6502::network::Uthernet2;

use emu6502::video::{DisplayMode, Video};
//use emu6502::bus::Mem;
//use emu6502::trace::trace;
//use emu6502::cpu::CpuStats;
use emu6502::cpu::{CPU, CpuSpeed};
use emu6502::mockingboard::Mockingboard;
use emu6502::trace::{adjust_disassemble_addr, disassemble_addr};
use image::ColorType;
use image::ImageEncoder;
use image::codecs::png::PngEncoder;
use rfd::FileDialog;
use sdl3::GamepadSubsystem;
use sdl3::VideoSubsystem;
use sdl3::audio::AudioFormat;
use sdl3::audio::AudioSpec;
use sdl3::audio::AudioStreamOwner;
use sdl3::event::Event;
use sdl3::gamepad::Axis;
use sdl3::gamepad::Button;
use sdl3::gamepad::Gamepad;
use sdl3::joystick::JoystickId;
use sdl3::keyboard::Keycode;
use sdl3::keyboard::Mod;
use sdl3::video::Window;
use std::collections::HashMap;
use std::error::Error;
use std::ffi::OsStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use strum::IntoEnumIterator;

use chrono::Local;

mod midi;
use midi::{MidiBridge, MidiCommand};

use imgui::{SliderFlags, StyleVar};
use imgui_sdl3::ImGuiSdl3;
use sdl3::gpu::*;
use sdl3_main::{AppResult, AppResultWithState, MainThreadData, app_impl};

use std::fs;

use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard};

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

trait MutexExt<T: ?Sized> {
    type Guard<'a>: DerefMut<Target = T>
    where
        Self: 'a;

    fn lock_unpoisoned(&self) -> Self::Guard<'_>;
}

impl<T: ?Sized> MutexExt<T> for Mutex<T> {
    type Guard<'a>
        = MutexGuard<'a, T>
    where
        Self: 'a;

    #[inline]
    fn lock_unpoisoned(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ---------------------------------------------------------------------------
// CPU lock hand-off
//
// The emulator thread holds `cpu` for a whole video frame and then re-acquires
// it immediately. `std::sync::Mutex` is not fair (SRWLOCK on Windows, futex on
// Linux), so the still-running emulator thread wins the re-acquisition race
// before the OS can schedule a UI or MCP thread that is already queued on the
// lock. In Fastest mode that starves keyboard/mouse input.
//
// The gate makes the hand-off explicit instead of leaving it to the scheduler:
// a UI/MCP thread announces that it is waiting for the lock, and the emulator
// thread does not take the lock while such a waiter exists - it spins briefly
// for the waiter to get in, and parks if the waiter is still not scheduled.
//
// The gate counts threads that are *waiting*, not threads that hold the lock:
// a thread stops being a waiter the moment it acquires `cpu`. The emulator
// therefore only ever waits for a waiter to get in, never for it to finish its
// work - once the lock changes hands, the emulator blocks on the mutex exactly
// as it would without the gate. That keeps the hand-off cost at "one scheduler
// wake" and makes it cheaper than the fixed sleep it replaces: with nobody
// queued it is a single atomic load per frame, and UI acquisitions that would
// have slipped between frames still cost the emulator nothing.
//
// `HANDOFF_SPIN` covers the normal case (the waiter is runnable and takes the
// lock within microseconds, so no kernel wait happens). `HANDOFF_TIMEOUT`
// bounds the parked fallback, so a thread that is somehow never scheduled
// cannot stall emulation.
// ---------------------------------------------------------------------------

/// How long the emulator thread spins (yielding the CPU) for a waiting UI/MCP
/// thread before parking on the condvar. Covers the scheduler wake-up of a
/// waiter that was just unblocked by the release of `cpu`.
const HANDOFF_SPIN: std::time::Duration = std::time::Duration::from_micros(25);

/// Upper bound on how long the emulator thread parks for a waiter that the
/// spin above did not see acquire the lock. Only bridges a slow scheduler
/// wake-up; if the waiter is not being scheduled at all, waiting longer does
/// not help it and only costs emulation. The waiter stays announced, so it is
/// retried at the next frame boundary.
const HANDOFF_TIMEOUT: std::time::Duration = std::time::Duration::from_micros(500);

struct Handoff {
    /// UI/MCP threads currently *waiting* for `cpu`: incremented before the
    /// lock attempt and decremented as soon as the lock is acquired.
    waiters: AtomicUsize,
    /// Serialises the wait/notify pair. Never held by the emulator while it
    /// holds `cpu`, and taken by a UI/MCP thread only while it holds `cpu`
    /// (the `cpu -> handoff` order), so the emulator must park only after it
    /// has released `cpu`.
    gate: Mutex<()>,
    cv: Condvar,
    /// True only while the emulator thread is parked in the condvar wait in
    /// `wait_for_waiters`. `acquired` only takes `gate` and signals the
    /// condvar while this is set, so the common hand-off - a waiter that takes
    /// the lock while the emulator is still running and has not parked - does
    /// not touch a second lock or a condvar. The store here and the load in
    /// `acquired` are sequentially consistent with the `waiters` accesses, so
    /// at least one side always observes the other (no lost wake-up).
    parked: AtomicBool,
}

impl Handoff {
    fn new() -> Self {
        Self {
            waiters: AtomicUsize::new(0),
            gate: Mutex::new(()),
            cv: Condvar::new(),
            parked: AtomicBool::new(false),
        }
    }

    /// A UI/MCP thread took the lock: stop being a waiter and wake the
    /// emulator if this was the last one and it is parked.
    fn acquired(&self) {
        if self.waiters.fetch_sub(1, Ordering::SeqCst) == 1 && self.parked.load(Ordering::SeqCst) {
            // Holding `gate` across the notify is what closes the wait/notify
            // race in `wait_for_waiters`. `SeqCst` on the pair above is what
            // guarantees that either this load of `parked` or that function's
            // load of `waiters` observes the other side, so a wake-up cannot
            // be missed even when the two run at the same instant.
            let _gate = self.gate.lock_unpoisoned();
            self.cv.notify_all();
        }
    }

    /// Emulator thread: do not take `cpu` while a UI/MCP thread is waiting for
    /// it. Returns once the waiting threads have acquired the lock (or after
    /// `HANDOFF_TIMEOUT`, for a waiter that is not being scheduled). Must be
    /// called with `cpu` released (see the struct comment).
    fn wait_for_waiters(&self) {
        // Common case (nobody waiting): a single atomic load.
        if self.waiters.load(Ordering::Acquire) == 0 {
            return;
        }

        // The waiter is normally runnable - the lock was just released - so it
        // acquires within a few microseconds and no kernel wait is needed.
        // `yield_now` hands the CPU over on a single-core machine instead of
        // starving the waiter.
        let spin_until = Instant::now() + HANDOFF_SPIN;
        while self.waiters.load(Ordering::Acquire) > 0 {
            if Instant::now() >= spin_until {
                break;
            }
            std::thread::yield_now();
        }
        if self.waiters.load(Ordering::Acquire) == 0 {
            return;
        }

        // Still waiting (not scheduled): park instead of spinning. Re-check
        // the counter under `gate`: `acquired` notifies while holding it, so a
        // waiter that is served between the load above and this point is still
        // observed here and a wake-up cannot be missed.
        let mut gate = self.gate.lock_unpoisoned();
        // Publish the park before the re-read of `waiters` below (the seq-cst
        // pair with `acquired`), so a waiter that acquires right now either
        // clears `waiters` before this load or sees `parked` and signals.
        self.parked.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + HANDOFF_TIMEOUT;
        while self.waiters.load(Ordering::Acquire) > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            gate = self
                .cv
                .wait_timeout(gate, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        self.parked.store(false, Ordering::SeqCst);
    }
}

/// `CPU` behind a fair, hand-off aware lock. UI and MCP code keeps calling
/// `lock_unpoisoned()` and gets the armed guard; the emulator thread must use
/// `lock_emulator()` (it would otherwise wait for itself) and call
/// `yield_to_waiters()` after releasing the lock each frame.
struct CpuMutex {
    cpu: Mutex<CPU>,
    handoff: Handoff,
}

impl CpuMutex {
    fn new(cpu: CPU) -> Self {
        Self {
            cpu: Mutex::new(cpu),
            handoff: Handoff::new(),
        }
    }

    /// UI / MCP path: announce the wait, then lock. The gate is released as
    /// soon as the lock is acquired, so the emulator never waits for the
    /// critical section itself.
    fn lock_unpoisoned(&self) -> CpuGuard<'_> {
        self.handoff.waiters.fetch_add(1, Ordering::AcqRel);
        let cpu = self.cpu.lock_unpoisoned();
        self.handoff.acquired();
        CpuGuard { cpu }
    }

    /// Emulator path: no arming - the emulator is the thread the gate yields
    /// *to*, so announcing itself would make it wait for itself.
    fn lock_emulator(&self) -> MutexGuard<'_, CPU> {
        self.cpu.lock_unpoisoned()
    }

    /// Emulator thread, called with `cpu` released: give waiting UI/MCP
    /// threads a chance to take the lock before barging back onto it.
    fn yield_to_waiters(&self) {
        self.handoff.wait_for_waiters();
    }
}

/// Guard returned by `CpuMutex::lock_unpoisoned`.
struct CpuGuard<'a> {
    cpu: MutexGuard<'a, CPU>,
}

impl Deref for CpuGuard<'_> {
    type Target = CPU;

    fn deref(&self) -> &CPU {
        &self.cpu
    }
}

impl DerefMut for CpuGuard<'_> {
    fn deref_mut(&mut self) -> &mut CPU {
        &mut self.cpu
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn cpu_mutex() -> CpuMutex {
        CpuMutex::new(CPU::new(Bus::new()))
    }

    // Nobody queued: the emulator thread must not park (the Fastest-mode
    // path is one atomic load per frame).
    #[test]
    fn yield_without_waiters_does_not_block() {
        let cpu = cpu_mutex();
        let started = Instant::now();
        cpu.yield_to_waiters();
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    // Acquiring the lock ends the wait: the emulator only waits for a waiter
    // to get in, never for it to finish.
    #[test]
    fn acquiring_the_lock_clears_the_waiter_count() {
        let cpu = cpu_mutex();
        let guard = cpu.lock_unpoisoned();
        assert_eq!(cpu.handoff.waiters.load(Ordering::Acquire), 0);

        // A holder is not a waiter: the hand-off has nothing to wait for even
        // though the lock is busy (the emulator then blocks on the mutex, as
        // it would without the gate).
        let started = Instant::now();
        cpu.yield_to_waiters();
        assert!(started.elapsed() < Duration::from_millis(50));
        drop(guard);
    }

    // A UI thread blocked on the lock is served before the emulator resumes;
    // the emulator does not wait for that thread to release the lock.
    #[test]
    fn emulator_yields_to_a_blocked_ui_thread() {
        let cpu = Arc::new(cpu_mutex());
        let first = cpu.lock_unpoisoned();

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let ui_cpu = Arc::clone(&cpu);
        let ui = thread::spawn(move || {
            waiting_tx.send(()).unwrap();
            let guard = ui_cpu.lock_unpoisoned();
            acquired_tx.send(()).unwrap();
            // Hold well past `HANDOFF_TIMEOUT`: the emulator must return as
            // soon as the lock changes hands, not when this thread releases.
            thread::sleep(Duration::from_millis(50));
            drop(guard);
        });

        // The UI thread is now blocked on the lock.
        waiting_rx.recv().unwrap();
        let arm_deadline = Instant::now() + Duration::from_secs(5);
        while cpu.handoff.waiters.load(Ordering::Acquire) == 0 {
            assert!(
                Instant::now() < arm_deadline,
                "UI thread never announced its wait"
            );
            thread::yield_now();
        }

        // Hand the lock over from a helper thread so the test can watch the
        // emulator's hand-off in parallel.
        let emu_cpu = Arc::clone(&cpu);
        let emulator = thread::spawn(move || {
            let started = Instant::now();
            emu_cpu.yield_to_waiters();
            started.elapsed()
        });

        drop(first);
        acquired_rx.recv().unwrap();

        let waited = emulator.join().unwrap();
        assert!(
            waited < HANDOFF_TIMEOUT,
            "emulator waited for the UI thread's critical section instead of \
             just its acquisition ({waited:?})"
        );
        ui.join().unwrap();
        assert_eq!(cpu.handoff.waiters.load(Ordering::Acquire), 0);
    }
}

#[cfg(feature = "mcp")]
mod mcp;

//use sdl2::surface::Surface;
//use sdl2::image::LoadSurface;

static APPLE2_ROM: &[u8] = include_bytes!("../../resource/Apple2.rom");
static APPLE2P_ROM: &[u8] = include_bytes!("../../resource/Apple2_Plus.rom");
static APPLE2E_ROM: &[u8] = include_bytes!("../../resource/Apple2e.rom");
static APPLE2EE_ROM: &[u8] = include_bytes!("../../resource/Apple2e_Enhanced.rom");
static APPLE2C_ROM: &[u8] = include_bytes!("../../resource/Apple2c_RomFF.rom");
static APPLE2C0_ROM: &[u8] = include_bytes!("../../resource/Apple2c_Rom00.rom");
static APPLE2C3_ROM: &[u8] = include_bytes!("../../resource/Apple2c_Rom03.rom");
static APPLE2C4_ROM: &[u8] = include_bytes!("../../resource/Apple2c_Rom04.rom");
static APPLE2CP_ROM: &[u8] = include_bytes!("../../resource/Apple2c_plus.rom");

// Number of cpu cycles in one frame for Apple 2 60 HZ
// In NTSC, there are 262 lines, each line takes 65 cpu cycles
const CPU_CYCLES_PER_FRAME_60HZ: usize = 17030;

// Number of cpu cycles in one frame for Apple 2 50 HZ
// In PAL, there are 312 lines, each line takes 65 cpu cycles
const CPU_CYCLES_PER_FRAME_50HZ: usize = 20280;

const AUDIO_SAMPLE_RATE: u32 = emu6502::audio::AUDIO_SAMPLE_RATE as u32;
const AUDIO_SAMPLE_SIZE: u32 = AUDIO_SAMPLE_RATE / 60;
const AUDIO_SAMPLE_SIZE_50HZ: u32 = AUDIO_SAMPLE_RATE / 50;

const PADDLE_MAX_VALUE: u16 = 288;

//const CPU_6502_MHZ: usize = 157500 * 1000 / 11 * 65 / 912;
const NTSC_LUMA_BANDWIDTH: f32 = 2300000.0;
const NTSC_CHROMA_BANDWIDTH: f32 = 600000.0;

const DSK_PO_SIZE: u64 = 143360;

const SPEED_FACTOR: u64 = 10;
const SPEED: [u64; 5] = [10, 28, 40, 80, 10];
const SPEED_RATIO: [f32; 5] = [1.0, 2.8, 4.0, 8.0, 1.0];

const VERSION: &str = env!("CARGO_PKG_VERSION");

static STATUS_VERSION_TEXT: OnceLock<String> = OnceLock::new();

// Display modes array
const DISPLAY_MODES: [DisplayMode; 7] = [
    DisplayMode::DEFAULT,
    DisplayMode::NTSC,
    DisplayMode::RGB,
    DisplayMode::MONO_WHITE,
    DisplayMode::MONO_NTSC,
    DisplayMode::MONO_GREEN,
    DisplayMode::MONO_AMBER,
];

const DISPLAY_MODE_NAMES: [&str; 7] = [
    "Idealized Composite (Default)",
    "NTSC Composite",
    "RGB Monitor",
    "Monochrome",
    "Monochrome (NTSC)",
    "Monochrome (Green)",
    "Monochrome (Amber)",
];

// Speed values
const SPEED_MODES: [CpuSpeed; 5] = [
    CpuSpeed::SPEED_DEFAULT,
    CpuSpeed::SPEED_2_8MHZ,
    CpuSpeed::SPEED_4MHZ,
    CpuSpeed::SPEED_8MHZ,
    CpuSpeed::SPEED_FASTEST,
];

const SPEED_NAMES: [&str; 5] = ["1.0 MHz", "2.8 MHz", "4.0 MHz", "8.0 MHz", "Fastest MHz"];

// Supported dongle models
type StrToDongle<'a> = (&'a str, fn() -> Dongle);
const SUPPORTED_DONGLES: &[StrToDongle] = &[
    ("speedstar", || Dongle::SpeedStar),
    ("hayden", || Dongle::Hayden),
    ("codewriter", || Dongle::CodeWriter(0x6b)),
    ("robocom500", || Dongle::Robocom(500)),
    ("robocom1000", || Dongle::Robocom(1000)),
    ("robocom1500", || Dongle::Robocom(1500)),
];

const MENUBAR_HEIGHT: u32 = 19;

// A file dialog requested by a menu item or a hotkey. The request itself never
// opens a dialog: it is picked up by `spawn_dialog` (called from `app_iterate`)
// which shows it on a worker thread, so the UI loop keeps rendering while the
// dialog is on screen.
//
// `Clone` rather than `Copy`: the SaveState variant carries the state snapshot.
#[derive(Clone)]
enum OpenFileDialog {
    None,
    Disk(u8),
    HardDisk(u8),
    Tape,
    // Pick a state file, deserialize it on the worker thread and hand it to the
    // reload path in the main loop; the emulator is halted only once the new
    // state is ready (see `apply_dialog_outcome`).
    #[cfg(feature = "serialization")]
    LoadState,
    // Show a save dialog and write this snapshot on the worker thread. The YAML
    // is serialized at request time (by the hotkey / menu handler, with a short
    // `cpu` lock) so `spawn_dialog` never has to touch the emulator.
    #[cfg(feature = "serialization")]
    SaveState(String),
}

// What a file dialog running on a worker thread sends back to the UI thread.
// The worker only ever talks to this channel: no SDL, GPU or imgui call may
// happen off the main thread.
enum DialogOutcome {
    // The dialog was dismissed (or the worker exited without an answer)
    Cancelled,
    // A path was picked; apply it with a short `cpu` lock
    Picked(PathBuf),
    // The state file was read and deserialized on the worker thread. The CPU
    // is boxed so the enum stays small (clippy large_enum_variant); the path
    // is kept so the next dialog can open in the same directory.
    #[cfg(feature = "serialization")]
    StateLoaded(PathBuf, Result<Box<CPU>, String>),
    // The state file was written on the worker thread
    #[cfg(feature = "serialization")]
    StateSaved(PathBuf, Result<(), String>),
}

#[derive(Default)]
struct VideoState {
    display_index: usize,
    barrel_distortion: bool,
    vertical_blend: bool,
    scale: f32,
    prev_scale: f32,
    menu_bar_height: f32,
    current_full_screen: bool,
    full_screen: bool,
}

#[derive(Default)]
struct SpeedState {
    disk_mode_index: usize,
}

#[derive(Default)]
struct InputState {
    key_caps: bool,
    shift_mod: bool,
    want_capture_keyboard: bool,
    prev_x: i32,
    prev_y: i32,
}

// Timing state shared between the UI thread and the emulator thread.
// Written by update_video_state (UI thread), read by the emulator thread.
// Fields are plain scalars accessed via atomics: they are written only
// while the `cpu` lock is held, and read either while it is held or as
// lock-free fast-path loads, so `Relaxed` ordering is sufficient.
#[derive(Default)]
struct Pacing {
    cpu_cycles: AtomicUsize,
    cpu_period: AtomicU64,
    adj_cpu_ms_us: AtomicU64,
    // f32 stored as bits; convert with f32::from_bits / f32::to_bits
    cpu_mhz: AtomicU32,
    audio_sample_size: AtomicU32,
    speed_index: AtomicUsize,
}

// Performance stats published by the emulator thread for the status bar.
#[derive(Default)]
struct Stats {
    estimated_mhz: AtomicU32,
    fps: AtomicU32,
    track_info: AtomicU8,
    /// Drive activity for the status LED: 0 = idle, 1 = disk motor on,
    /// 2 = hard disk busy. Published by the emulator thread with the stats so
    /// the render path never has to take the CPU lock just to draw the LED.
    disk_activity: AtomicU8,
}

// State shared between the UI thread and the emulator thread.
//
// Lock order: `cpu` first, then `stats` / `clipboard_text`, and `cpu` before
// `handoff.gate` (taken only in `Handoff::acquired`, by a thread that holds
// `cpu`).
// `pacing` uses atomics instead of a lock; its writes happen while the
// `cpu` lock is held.
//
// Invariants for `cpu`:
//
// - `cpu` is a `CpuMutex`. UI and MCP code locks it with `lock_unpoisoned()`,
//   which announces the wait to the hand-off gate so the emulator thread
//   cannot barge past a waiting UI thread (see `Handoff`). The emulator thread
//   is the only caller of `lock_emulator()` and must call `yield_to_waiters()`
//   with the lock released, once per frame, so waiting threads get a turn.
// - Never hold it across a blocking or OS-modal call (an rfd file dialog,
//   unbounded file I/O). A modal dialog blocks the UI thread for as long as
//   it stays open, while the emulator thread needs `cpu` once per video
//   period to keep feeding the SDL audio stream; a lock held that long
//   drains the stream and stalls audio.
// - Keep the render path off the lock. The frame is copied out of the
//   emulator under `cpu` (a memcpy) and blended / barrel-distorted after the
//   guard is released (see `prepare_video_frame`), and status-only reads for
//   the UI (the drive LED) go through the `stats` atomics. A per-pixel pass,
//   or a lock taken only to read a flag, stalls the emulator every frame.
// - `Mutex` is not reentrant, so a function that locks `cpu`
//   itself (the dialog helpers, `serialize_state`, the menu helpers)
//   must only be called from a scope that does not already hold the guard.
//   Keep guards scoped to a single helper call, and defer anything that
//   might block through `EmulatorState::file_dialog`: `spawn_dialog` shows
//   the dialog on a worker thread from `app_iterate` (before any guard is
//   taken) and `poll_dialog` applies the answer from the main loop.
// ---------------------------------------------------------------------------
// MCP control plane (feature = "mcp")
//
// Shared between the MCP server thread and the emulator / UI threads. `paused`
// gates the emulator run loop; the step budget, run-until target and breakpoint
// list are polled by the step loop. The screenshot channel hands work to the UI
// thread, which is the only thread allowed to touch SDL / the GPU.
// ---------------------------------------------------------------------------

#[cfg(feature = "mcp")]
const MCP_NO_BUDGET: usize = usize::MAX;
#[cfg(feature = "mcp")]
const MCP_NO_PC: u32 = u32::MAX;
#[cfg(feature = "mcp")]
const MCP_NO_CYCLE: u64 = u64::MAX;

#[cfg(feature = "mcp")]
struct ScreenshotChannel {
    requested: AtomicBool,
    result: Mutex<Option<Vec<u8>>>,
    ready: Condvar,
}

#[cfg(feature = "mcp")]
impl ScreenshotChannel {
    fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    // MCP thread: ask the UI thread for a frame and block until it arrives.
    fn request(&self) -> Option<Vec<u8>> {
        self.requested.store(true, Ordering::Release);
        let mut guard = self.result.lock_unpoisoned();
        loop {
            if let Some(bytes) = guard.take() {
                return Some(bytes);
            }
            let (g, timed_out) = self
                .ready
                .wait_timeout(guard, std::time::Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if timed_out.timed_out() {
                return None;
            }
        }
    }

    // UI thread: returns true once per request.
    fn take_request(&self) -> bool {
        self.requested.swap(false, Ordering::AcqRel)
    }

    fn serve(&self, bytes: Vec<u8>) {
        *self.result.lock_unpoisoned() = Some(bytes);
        self.ready.notify_all();
    }
}

#[cfg(feature = "mcp")]
struct McpControl {
    /// The pause state of the emulator thread.
    ///
    /// The mutex guards the condvar, the atomic is the lock-free view the
    /// emulator thread polls between steps: a `pause` request has to take
    /// effect while the machine is running, and the frame boundary is up to
    /// 17k cycles away.
    paused: Mutex<bool>,
    pause_requested: AtomicBool,
    /// Bumped by every `resume`, so the emulator thread can tell that a
    /// resume raced with its decision to park.
    resume_epoch: AtomicU64,
    resume_cv: Condvar,
    step_budget: AtomicUsize,
    run_until_pc: AtomicU32,
    /// Absolute CPU cycle count (`cpu.bus.get_cycles()`) at which the run loop
    /// parks. `MCP_NO_CYCLE` when no cycle target is pending. This is the
    /// cycle-level counterpart of `run_until_pc`: the pause and run_until
    /// tools use it to stop at a cycle instead of at the next frame boundary.
    run_until_cycle: AtomicU64,
    breakpoints: Mutex<Vec<u16>>,
    has_breakpoints: AtomicBool,
    /// True while the run loop has to inspect the control plane after every
    /// instruction: a pause request, a step budget, a run-until target or a
    /// breakpoint is armed. False in normal operation, where the loop pays a
    /// single relaxed load per instruction instead of reading every control
    /// field.
    armed: AtomicBool,
    screenshot: ScreenshotChannel,
}

#[cfg(feature = "mcp")]
impl McpControl {
    fn new() -> Self {
        Self {
            paused: Mutex::new(false),
            pause_requested: AtomicBool::new(false),
            resume_epoch: AtomicU64::new(0),
            resume_cv: Condvar::new(),
            step_budget: AtomicUsize::new(MCP_NO_BUDGET),
            run_until_pc: AtomicU32::new(MCP_NO_PC),
            run_until_cycle: AtomicU64::new(MCP_NO_CYCLE),
            breakpoints: Mutex::new(Vec::new()),
            has_breakpoints: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            screenshot: ScreenshotChannel::new(),
        }
    }

    fn pause(&self) {
        self.pause_requested.store(true, Ordering::Release);
        self.armed.store(true, Ordering::Release);
        *self.paused.lock_unpoisoned() = true;
    }

    fn resume(&self) {
        self.step_budget.store(MCP_NO_BUDGET, Ordering::Release);
        self.run_until_pc.store(MCP_NO_PC, Ordering::Release);
        self.run_until_cycle.store(MCP_NO_CYCLE, Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.resume_epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(
            self.has_breakpoints.load(Ordering::Acquire),
            Ordering::Release,
        );
        *self.paused.lock_unpoisoned() = false;
        self.resume_cv.notify_all();
    }

    fn is_paused(&self) -> bool {
        *self.paused.lock_unpoisoned()
    }

    /// True while the emulator run loop has to inspect the control plane after
    /// every instruction (see `armed`). `Acquire` pairs with the `Release`
    /// store that arms it, so the control fields written just before the arm
    /// are visible to the reader (on x86 the load is the same instruction).
    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Recomputes `armed` from the control fields. Used when a breakpoint is
    /// removed or cleared; every other transition sets the flag directly.
    fn refresh_armed(&self) {
        self.armed.store(
            self.has_breakpoints.load(Ordering::Acquire)
                || self.pause_requested.load(Ordering::Acquire)
                || self.step_budget.load(Ordering::Acquire) != MCP_NO_BUDGET
                || self.run_until_pc.load(Ordering::Acquire) != MCP_NO_PC
                || self.run_until_cycle.load(Ordering::Acquire) != MCP_NO_CYCLE,
            Ordering::Release,
        );
    }

    /// True while a `pause` request is waiting to be picked up by the
    /// emulator thread.
    fn pause_requested(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    /// The current resume epoch, see `resume_epoch`.
    fn epoch(&self) -> u64 {
        self.resume_epoch.load(Ordering::Acquire)
    }

    fn step(&self, instructions: usize) {
        self.run_until_pc.store(MCP_NO_PC, Ordering::Release);
        self.run_until_cycle.store(MCP_NO_CYCLE, Ordering::Release);
        self.step_budget
            .store(instructions.max(1), Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.resume_epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(true, Ordering::Release);
        *self.paused.lock_unpoisoned() = false;
        self.resume_cv.notify_all();
    }

    fn run_until(&self, pc: u16) {
        self.step_budget.store(MCP_NO_BUDGET, Ordering::Release);
        self.run_until_cycle.store(MCP_NO_CYCLE, Ordering::Release);
        self.run_until_pc.store(pc as u32, Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.resume_epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(true, Ordering::Release);
        *self.paused.lock_unpoisoned() = false;
        self.resume_cv.notify_all();
    }

    /// Run until the CPU's cycle counter reaches `cycle`, then park.
    ///
    /// The run loop compares the target after every emulated instruction, so
    /// the machine stops at the first instruction boundary at or after
    /// `cycle` - not at the next video-frame boundary. Because an instruction
    /// is the smallest unit the interpreter can stop at, the parked cycle
    /// count can exceed the target by at most one instruction's cycles.
    fn run_until_cycle(&self, cycle: u64) {
        self.step_budget.store(MCP_NO_BUDGET, Ordering::Release);
        self.run_until_pc.store(MCP_NO_PC, Ordering::Release);
        self.run_until_cycle.store(cycle, Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.resume_epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(true, Ordering::Release);
        *self.paused.lock_unpoisoned() = false;
        self.resume_cv.notify_all();
    }

    // Emulator thread: park while paused.
    fn wait_if_paused(&self) {
        let mut guard = self.paused.lock_unpoisoned();
        while *guard {
            guard = self
                .resume_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    // Emulator thread: re-park after a step budget / breakpoint hit.
    fn park(&self) {
        *self.paused.lock_unpoisoned() = true;
    }

    fn bp_add(&self, addr: u16) {
        let mut list = self.breakpoints.lock_unpoisoned();
        if !list.contains(&addr) {
            list.push(addr);
        }
        self.has_breakpoints.store(true, Ordering::Release);
        self.armed.store(true, Ordering::Release);
    }

    fn bp_remove(&self, addr: u16) {
        let mut list = self.breakpoints.lock_unpoisoned();
        list.retain(|&value| value != addr);
        let empty = list.is_empty();
        self.has_breakpoints.store(!empty, Ordering::Release);
        if empty {
            self.refresh_armed();
        }
    }

    fn bp_list(&self) -> Vec<u16> {
        self.breakpoints.lock_unpoisoned().clone()
    }

    fn bp_clear(&self) {
        self.breakpoints.lock_unpoisoned().clear();
        self.has_breakpoints.store(false, Ordering::Release);
        self.refresh_armed();
    }
}

struct EmuShared {
    cpu: CpuMutex,
    pacing: Pacing,
    stats: Stats,
    #[cfg(feature = "mcp")]
    mcp: McpControl,
    // MIDI: the `MidiBridge` itself lives on the emulator thread (it is
    // passed to `emulator_thread` below), so nothing here locks it. The UI
    // asks for connections with `midi_cmd` and reads back the status the
    // emulator publishes after applying a command.
    midi_cmd: Sender<MidiCommand>,
    midi_in_connected: AtomicBool,
    midi_out_connected: AtomicBool,
    // Ports the emulator actually connected (`usize::MAX` = disconnected).
    // Settings -> Cancel restores the combos from these, so Cancel always
    // falls back to what is really connected rather than to a stale request.
    midi_connected_input: AtomicUsize,
    midi_connected_output: AtomicUsize,
    clipboard_text: Mutex<String>,
    // Set by the UI thread when new clipboard text is available, so the
    // emulator thread only takes the clipboard_text lock when needed.
    clipboard_pending: AtomicBool,
    reload_cpu: AtomicBool,
    model_changed: AtomicBool,
    // Set by the UI thread when it has consumed the reload flags; the
    // emulator thread waits on reload_cv instead of polling
    reload_done: Mutex<bool>,
    reload_cv: Condvar,
    // Set by the emulator thread when the CPU halted and it waits for the
    // UI thread to reload the state, or when the emulator exits
    halted: AtomicBool,
    // Set by `app_quit` on the main thread just before it joins the emulator
    // thread. The emulator checks it at the top of its run loop and inside the
    // reload wait, so a thread parked on a pending reload (or an MCP pause) can
    // never outlive the request and block the join forever - even if the UI
    // loop stopped pumping `app_iterate`, which is what normally services the
    // reload.
    shutdown: AtomicBool,
    // Seed for the emulator thread's `fastrand` stream (`--seed`). `fastrand`
    // keeps its state per thread, so the main thread's seeding does not reach
    // the disk noise generator that runs on the emulator thread.
    seed: Option<u64>,
}

// Wrapper to move the SDL audio stream into the emulator thread.
//
// Safety: after the move the stream is used exclusively by the emulator
// thread. SDL3 audio stream functions are thread-safe and the AudioSubsystem
// held by AudioStreamOwner is a marker whose Drop only decrements an atomic
// reference count.
struct SendAudioStream(Option<AudioStreamOwner>);
unsafe impl Send for SendAudioStream {}

struct EmulatorState {
    video_subsystem: VideoSubsystem,
    game_controller: GamepadSubsystem,
    gamepads: HashMap<JoystickId, (u16, Gamepad)>,
    video: VideoState,
    speed: SpeedState,
    input: InputState,
    save_screenshot: bool,
    // Request for a file dialog, set by a menu item or a hotkey. Consumed by
    // `spawn_dialog` in `app_iterate`.
    file_dialog: OpenFileDialog,
    // The dialog spawned for `file_dialog`, running on a worker thread until
    // the user answers. Polling it (never waiting) keeps rendering and audio
    // alive while the dialog is on screen, so at most one dialog is open.
    active_dialog: Option<(OpenFileDialog, Receiver<DialogOutcome>)>,
    // Directory of the last file picked or written by a dialog, so the next
    // one opens there instead of in the process working directory.
    last_dialog_dir: Option<PathBuf>,
    // State picked and deserialized by the LoadState dialog worker before the
    // emulator is halted. Consumed by the reload branch of the main loop, so
    // the emulator thread never parks on `reload_cv` while a dialog is open
    // (which would stop audio for the duration of the dialog).
    #[cfg(feature = "serialization")]
    pending_state: Option<CPU>,
    show_settings: bool,
    prev_settings: Vec<usize>,
    current_settings: Vec<usize>,
    midi: MidiState,
    #[cfg(feature = "pcap")]
    network: NetworkState,
}

/// MIDI port selection state for the Passport MIDI card (global: only one
/// Passport card is supported).
#[derive(Default)]
struct MidiState {
    /// Selected input port index, or None for "Disconnected".
    input_port: Option<usize>,
    /// Selected output port index, or None for "Disconnected".
    output_port: Option<usize>,
    /// Port names captured from the bridge while it is built on the main
    /// thread, before the emulator thread starts. The bridge then belongs to
    /// that thread and is never locked by the UI, so the combos read these
    /// instead of re-enumerating ports every frame.
    input_ports_cached: Vec<String>,
    output_ports_cached: Vec<String>,
}

/// Network interface selection state for the Uthernet2 card (global: only
/// one Uthernet2 card is supported).
#[cfg(feature = "pcap")]
#[derive(Default)]
struct NetworkState {
    /// Interface names cached from the card so the combo renders without
    /// re-enumerating interfaces every frame.
    interfaces_cached: Vec<String>,
    /// Selected index into `interfaces_cached`, or None for "Default"
    /// (let pcap pick the interface).
    selected: Option<usize>,
}

impl EmulatorState {
    fn new(video_subsystem: VideoSubsystem, game_controller: GamepadSubsystem) -> Self {
        Self {
            video_subsystem,
            game_controller,
            gamepads: HashMap::new(),
            video: VideoState::default(),
            speed: SpeedState::default(),
            input: InputState::default(),
            save_screenshot: false,
            file_dialog: OpenFileDialog::None,
            active_dialog: None,
            last_dialog_dir: None,
            #[cfg(feature = "serialization")]
            pending_state: None,
            show_settings: false,
            prev_settings: Vec::new(),
            current_settings: Vec::new(),
            midi: MidiState::default(),
            #[cfg(feature = "pcap")]
            network: NetworkState::default(),
        }
    }
}

struct NumpadMapping {
    keycode: Keycode,
    paddle0: Option<u16>,
    paddle1: Option<u16>,
}

const NUMPAD_MAPPINGS: &[NumpadMapping] = &[
    NumpadMapping {
        keycode: Keycode::Kp1,
        paddle0: Some(0),
        paddle1: Some(PADDLE_MAX_VALUE),
    },
    NumpadMapping {
        keycode: Keycode::Kp2,
        paddle0: None,
        paddle1: Some(PADDLE_MAX_VALUE),
    },
    NumpadMapping {
        keycode: Keycode::Kp3,
        paddle0: Some(PADDLE_MAX_VALUE),
        paddle1: Some(PADDLE_MAX_VALUE),
    },
    NumpadMapping {
        keycode: Keycode::Kp4,
        paddle0: Some(0),
        paddle1: None,
    },
    NumpadMapping {
        keycode: Keycode::Kp6,
        paddle0: Some(PADDLE_MAX_VALUE),
        paddle1: None,
    },
    NumpadMapping {
        keycode: Keycode::Kp7,
        paddle0: Some(0),
        paddle1: Some(0),
    },
    NumpadMapping {
        keycode: Keycode::Kp8,
        paddle0: None,
        paddle1: Some(0),
    },
    NumpadMapping {
        keycode: Keycode::Kp9,
        paddle0: Some(PADDLE_MAX_VALUE),
        paddle1: Some(0),
    },
];

fn translate_key_to_apple_key(
    apple2e: bool,
    key_caps: &mut bool,
    keycode: Keycode,
    keymod: Mod,
) -> (bool, i16) {
    if keycode == Keycode::Left {
        return (true, 8);
    }

    if keycode == Keycode::Right {
        return (true, 21);
    }

    if apple2e && keycode == Keycode::Up {
        return (true, 11);
    }

    if apple2e && keycode == Keycode::Down {
        return (true, 10);
    }

    if !apple2e && keycode == Keycode::Grave {
        return (false, 0);
    }

    if keycode as u16 >= 0x100 {
        return (false, 0);
    }

    let mut value = keycode as i16 & 0x7f;
    let shift_mode = keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD);
    let ctrl_mode = keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD);

    if keycode == Keycode::CapsLock {
        *key_caps = keymod.contains(Mod::CAPSMOD);
    }

    // The Apple ][+ hardware keyboard only generates upper-case
    if 'a' as i16 <= value
        && value <= 'z' as i16
        && (!apple2e || shift_mode || *key_caps || ctrl_mode)
    {
        value -= 32;
    }

    if shift_mode {
        match keycode {
            Keycode::Grave => value = '~' as i16,
            Keycode::_1 => value = '!' as i16,
            Keycode::_2 => value = '@' as i16,
            Keycode::_3 => value = '#' as i16,
            Keycode::_4 => value = '$' as i16,
            Keycode::_5 => value = '%' as i16,
            Keycode::_6 => value = '^' as i16,
            Keycode::_7 => value = '&' as i16,
            Keycode::_8 => value = '*' as i16,
            Keycode::_9 => value = '(' as i16,
            Keycode::_0 => value = ')' as i16,
            Keycode::Minus => value = '_' as i16,
            Keycode::Equals => value = '+' as i16,
            Keycode::Semicolon => value = ':' as i16,
            Keycode::Apostrophe => value = '"' as i16,
            Keycode::Comma => value = '<' as i16,
            Keycode::Period => value = '>' as i16,
            Keycode::Slash => value = '?' as i16,
            _ => {}
        }

        if !apple2e {
            match keycode {
                Keycode::M => value = ']' as i16,
                Keycode::N => value = '^' as i16,
                Keycode::P => value = '@' as i16,
                _ => {}
            }
        } else {
            match keycode {
                Keycode::Backslash => value = '|' as i16,
                Keycode::LeftBracket => value = '{' as i16,
                Keycode::RightBracket => value = '}' as i16,
                _ => {}
            }
        }
    }

    if ctrl_mode
        && (('A' as i16 <= value && value <= 'Z' as i16)
            || (value == ']' as i16)
            || (value == '^' as i16)
            || (value == '@' as i16))
    {
        value -= 64;
    }

    if shift_mode && ctrl_mode && keycode == Keycode::Space {
        value = ' ' as i16;
    } else if keycode == Keycode::RightBracket {
        if shift_mode {
            return (true, value);
        }
        if ctrl_mode {
            value = 29;
        }
    } else if keycode == Keycode::LShift
        || keycode == Keycode::RShift
        || keycode == Keycode::LCtrl
        || keycode == Keycode::RCtrl
        || keycode == Keycode::CapsLock
    {
        return (false, value);
    }
    (true, value)
}

fn requires_cpu(event: &Event) -> bool {
    matches!(
        event,
        Event::Quit { .. }
            | Event::KeyDown { .. }
            | Event::KeyUp { .. }
            | Event::DropFile { .. }
            | Event::MouseButtonDown { .. }
            | Event::GamepadAxisMotion { .. }
            | Event::GamepadButtonDown { .. }
            | Event::GamepadButtonUp { .. }
            | Event::GamepadAdded { .. }
            | Event::GamepadRemoved { .. }
    )
}

// Handles the two clipboard-paste gestures: Shift-Insert and middle-click.
// Reading the system clipboard is a potentially blocking OS call (on Windows
// it can block if another process holds the clipboard open), so this runs
// before the `cpu` lock is taken in `handle_event`. It only takes the
// `clipboard_text` lock, which is never held while acquiring `cpu` anywhere,
// so the lock ordering is preserved. Returns true if the event was a paste
// gesture and was consumed.
fn handle_clipboard_paste(event: &Event, state: &EmulatorState, shared: &EmuShared) -> bool {
    let is_paste = match event {
        Event::KeyDown {
            keycode: Some(Keycode::Insert),
            keymod,
            ..
        } => keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD),
        Event::KeyDown {
            keycode: Some(Keycode::Kp0),
            keymod,
            ..
        } => {
            !keymod.contains(Mod::NUMMOD)
                && (keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD))
        }
        Event::MouseButtonDown {
            mouse_btn: sdl3::mouse::MouseButton::Middle,
            ..
        } => true,
        _ => false,
    };
    if !is_paste {
        return false;
    }

    let mut clipboard_text = shared.clipboard_text.lock_unpoisoned();
    if clipboard_text.is_empty() {
        let clipboard = state.video_subsystem.clipboard();
        if let Ok(text) = clipboard.clipboard_text() {
            *clipboard_text = text.replace('\n', "");
            shared.clipboard_pending.store(true, Ordering::Release);
        }
    }
    true
}

fn handle_event(event: Event, state: &mut EmulatorState, shared: &EmuShared) {
    if function_key_processed(&event, state, shared) {
        return;
    }

    // Clipboard paste (Shift-Insert / middle-click) reads the system clipboard,
    // a potentially blocking OS call, so it runs before the `cpu` lock is taken
    // (see the EmuShared invariants: never hold `cpu` across a blocking call).
    if handle_clipboard_paste(&event, state, shared) {
        return;
    }

    let cpu = &mut shared.cpu.lock_unpoisoned();
    if numpad_key_processed(cpu, &event) {
        return;
    }

    match event {
        Event::Quit { .. } => {
            cpu.halt_cpu();
            // If the emulator is parked on an MCP pause, a halt alone is not
            // observed (it only takes effect once the CPU steps). Resume the
            // pause so the thread wakes, sees the halt, exits the run loop and
            // can be joined by `app_quit`; otherwise the app would spin (or
            // hang on the join) after the window closes. Mirrors the MCP
            // `quit` tool. `mcp.resume()` only locks `mcp.paused`, so taking
            // it under the held `cpu` guard keeps the existing `cpu -> paused`
            // ordering (see `status` in mcp/tools.rs).
            #[cfg(feature = "mcp")]
            shared.mcp.resume();
        }

        // Gamepad
        Event::GamepadAxisMotion { .. }
        | Event::GamepadButtonDown { .. }
        | Event::GamepadButtonUp { .. }
        | Event::GamepadAdded { .. }
        | Event::GamepadRemoved { .. } => {
            handle_gamepad_event(cpu, event, state);
        }

        Event::KeyDown {
            keycode: Some(Keycode::PrintScreen),
            keymod,
            ..
        } if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) => {
            state.save_screenshot = true
        }

        Event::KeyDown {
            keycode: Some(Keycode::LAlt),
            ..
        } => {
            cpu.bus.pushbutton_latch[0] = 0x80;
        }

        Event::KeyDown {
            keycode: Some(Keycode::RAlt),
            ..
        } => {
            cpu.bus.pushbutton_latch[1] = 0x80;
        }

        Event::KeyUp {
            keycode: Some(Keycode::LAlt),
            ..
        } => {
            cpu.bus.pushbutton_latch[0] = 0x0;
        }

        Event::KeyUp {
            keycode: Some(Keycode::RAlt),
            ..
        } => {
            cpu.bus.pushbutton_latch[1] = 0x0;
        }

        Event::KeyUp {
            keycode: Some(Keycode::LShift),
            ..
        } => cpu.bus.pushbutton_latch[2] = 0x0,

        Event::KeyUp {
            keycode: Some(Keycode::RShift),
            ..
        } => cpu.bus.pushbutton_latch[2] = 0x0,

        Event::KeyDown {
            keycode: Some(value),
            keymod,
            ..
        } => {
            if value == Keycode::Return && keymod.intersects(Mod::LALTMOD | Mod::RALTMOD) {
                state.video.full_screen = !state.video.full_screen;
                return;
            }

            let (status, value) = translate_key_to_apple_key(
                cpu.is_apple2e(),
                &mut state.input.key_caps,
                value,
                keymod,
            );
            if status {
                cpu.bus.set_keyboard_latch((value + 128) as u8);
            }

            if (cpu.is_apple2e() && state.input.shift_mod) || !cpu.is_apple2e() {
                let shift_mode = keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD);
                if shift_mode {
                    cpu.bus.pushbutton_latch[2] = 0x80;
                } else {
                    cpu.bus.pushbutton_latch[2] = 0x0;
                }
            }
        }

        Event::DropFile { filename, .. } => handle_file_drop(cpu, &filename),

        _ => { /* do nothing */ }
    }
}

fn print_version() {
    let git_hash = env!("GIT_HASH");
    if !git_hash.is_empty() {
        eprintln!("emu6502 {VERSION} ({})", git_hash);
    } else {
        eprintln!("emu6502 {VERSION}");
    }
}

fn print_help() {
    print_version();
    print_usage();
}

fn print_usage() {
    eprintln!(
        r#"
USAGE:
    emu6502 [FLAGS] [disk 1] [disk 2]

FLAGS:
    -h, --help         Prints help information
    -V, --version      Prints version information
    --50hz             Enable 50 Hz emulation
    --headless         Disable video and audio output (SDL runs on the dummy
                       video and audio drivers, no window is shown and no
                       sound is played). Intended for automation, e.g. with
                       --mcp
    --mcp              Start the MCP (Model Context Protocol) stdio server
    --nojoystick       Disable joystick
    --xtrim            Set joystick x-trim value
    --ytrim            Set joystick y-trim value
    --swapbuttons      Swap the paddle 0 and paddle 1 buttons
    -r no of pages     Emulate RAMworks III card with 1 to 256 pages
    --rf size          Ramfactor memory size in KB
    -m, --model MODEL  Set apple 2 model.
                       Valid value: apple2p,apple2e,apple2ee,apple2ep,apple2c,
                                    apple2c0,apple2c3,apple2c4,apple2cp
    --d1 PATH          Set the file path for disk 1 drive at Slot 6 Drive 1
    --d2 PATH          Set the file path for disk 2 drive at Slot 6 Drive 2
    --h1 PATH          Set the file path for hard disk 1
    --h2 PATH          Set the file path for hard disk 2
    --s1 device        Device slot 1
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --s2 device        Device slot 2
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --s3 device        Device slot 3
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,videoterm,passport
    --s4 device        Device slot 4
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --s5 device        Device slot 5
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --s6 device        Device slot 6
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --s7 device        Device slot 7
                       Value: none,harddisk,mboard,z80,mouse,parallel,ramfactor,
                              diskii,diskii13,saturn,vidhd,passport
    --weakbit rate     Set the random weakbit error rate (Default is 0.3)
    --opt_timing rate  Override the optimal timing (Default is 32)
    --rgb              Enable RGB mode (Default: RGB mode disabled)
    --mboard 0|1|2     Number of mockingboards in Slot 4 and/or Slot 5
    --luma bandwidth   NTSC Luma B/W (Valid value: 0-7159090, Default: 2300000)
    --chroma bandwidth NTSC Chroma B/W (Valid value: 0-7159090, Default: 600000)
    --capslock off     Turns off default capslock
    --mac_lc_dlgr      Turns on Mac LC DLGR emulation
    --scale ratio      Scale the graphics by ratio (Default is 1.5)
    --z80_cirtech      Enable Z80 Cirtech address translation
    --saturn           Enable Saturn memory (Only available in Apple 2+)
    --dongle model     Enable dongle
                       Value: speedstar, hayden, codewriter, robocom500,
                              robocom1000, robocom1500
    --list_interfaces  List all the network interfaces
    --interface name   Set the interface name for Uthernet2
                       Default is None. For e.g. eth0
    --videoterm        Enable Videx Videoterm at slot 3
    --vidhd            Enable VidHD at slot 3
    --aux aux_type     Auxiliary Slot type. 
                       Supported values (ext80, std80, rw3, none)
    --exact_write      Enable exact track writing (No write to neighbor tracks)
    --noslot_clock off Disable noslot clock 
    --disable_jitter   Disable disk jitter
    --disksound off    Disable disk sound
    --seed <n>         Seed cold-RAM/disk randomness (reproducible runs)

ARGS:
    [disk 1]           Disk 1 file (woz, dsk, do, po file). Can be in gz format
    [disk 2]           Disk 2 file (woz, dsk, do, po file). Can be in gz format

Function Keys:
    Ctrl-Shift-F1      Display emulation speed
    Ctrl-Shift-F2      Disassemble current instructions
    Ctrl-Shift-F3      Dump track sector information
    Ctrl-Shift-F4      Dump disk WOZ information
    Ctrl-F1            Eject Disk 1
    Ctrl-F2            Eject Disk 2
    Ctrl-F3            Save state in YAML file
    Ctrl-F4            Load state from YAML file
    Ctrl-F5            Disable / Enable video scanline mode
    Ctrl-F6            Disable / Enable audio filter
    Ctrl-F7            Toggle text color burst for 60Hz display
    Ctrl-F8            Mount Tape
    Ctrl-F9            Eject Tape
    Ctrl-F10           Eject Hard Disk 1
    Ctrl-F11           Eject Hard Disk 2
    Ctrl-PrintScreen   Save screenshot as screenshot.png
    Shift-Insert       Paste clipboard text to the emulator
    F1                 Load Disk 1 file
    F2                 Load Disk 2 file
    F3                 Swap Disk 1 and Disk 2
    F4                 Disable / Enable Joystick
    F5                 Toggle Disk Mode (Disk Sound, Fast Disk, Normal Disk)
    F6 / Shift-F6      Toggle Display Mode (Default, NTSC, RGB, Mono)
    F7                 Disable / Enable 50/60 Hz video
    F8                 Disable / Enable Joystick jitter
    F9 / Shift-F9      Toggle speed (1 MHz, 2.8 MHz, 4 MHz, 8 MHz, Fastest)
    F10                Load Hard Disk 1 file
    F11                Load Hard Disk 2 file
    F12 / Break        Reset"#
    );
}

fn get_drive_number(loaded_device: &[IODevice], device: IODevice) -> usize {
    loaded_device.iter().filter(|&item| *item == device).count()
}

fn load_image<P>(
    cpu: &mut CPU,
    path: P,
    loaded_device: &mut Vec<IODevice>,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    P: AsRef<Path>,
{
    let path_ref = path.as_ref();

    if let Some(ext) = path_ref.extension() {
        if ext.eq_ignore_ascii_case(OsStr::new("2mg"))
            || ext.eq_ignore_ascii_case(OsStr::new("hdv"))
        {
            let drive = get_drive_number(loaded_device, IODevice::HardDisk);
            load_harddisk(cpu, path_ref, drive)?;
            loaded_device.push(IODevice::HardDisk);
        } else if ext.eq_ignore_ascii_case(OsStr::new("po")) {
            let size = std::fs::metadata(path_ref)?.len();
            if size > DSK_PO_SIZE {
                let drive = get_drive_number(loaded_device, IODevice::HardDisk);
                load_harddisk(cpu, path_ref, drive)?;
                loaded_device.push(IODevice::HardDisk);
            } else {
                let drive = get_drive_number(loaded_device, IODevice::Disk);
                load_disk(cpu, path_ref, drive)?;
                loaded_device.push(IODevice::Disk);
            }
        } else {
            let drive = get_drive_number(loaded_device, IODevice::Disk);
            load_disk(cpu, path_ref, drive)?;
            loaded_device.push(IODevice::Disk);
        }
    } else {
        return Err(format!("Unable to load image {}", path_ref.display()).into());
    }
    Ok(())
}

fn load_disk<P>(cpu: &mut CPU, path: P, drive: usize) -> Result<(), Box<dyn Error + Send + Sync>>
where
    P: AsRef<Path>,
{
    let drv = &mut cpu.bus.disk;
    let path_ref = path.as_ref();
    let drive_selected = drv.drive_selected();
    drv.drive_select(drive);
    drv.load_disk_image(path_ref)?;
    drv.set_disk_filename(path_ref);
    drv.set_loaded(true);
    drv.drive_select(drive_selected);
    Ok(())
}

// Builds the rfd dialog for a pending request: a title saying what is being
// opened, the directory of the last file picked or written, and (for SaveState)
// a timestamped default file name. `OpenFileDialog::None` never reaches here:
// `spawn_dialog` returns before building the dialog when nothing is pending.
fn dialog_builder(kind: &OpenFileDialog, last_dir: Option<&Path>) -> FileDialog {
    let dialog = match kind {
        OpenFileDialog::None => FileDialog::new(),
        OpenFileDialog::Disk(drive) => FileDialog::new()
            .add_filter(
                "Disk image",
                &[
                    "dsk", "do", "po", "nib", "woz", "nib.gz", "dsk.gz", "do.gz", "po.gz",
                    "woz.gz", "zip",
                ],
            )
            .set_title(format!("Open Disk Image - Drive {}", drive + 1)),
        OpenFileDialog::HardDisk(drive) => FileDialog::new()
            .add_filter("Disk image", &["hdv", "2mg", "po"])
            .set_title(format!("Open Hard Drive Image - Drive {}", drive + 1)),
        OpenFileDialog::Tape => FileDialog::new()
            .add_filter("Tape image", &["wav"])
            .set_title("Mount Tape Image"),
        #[cfg(feature = "serialization")]
        OpenFileDialog::LoadState => FileDialog::new()
            .add_filter("Load state", &["yaml"])
            .set_title("Load State"),
        #[cfg(feature = "serialization")]
        OpenFileDialog::SaveState(_) => FileDialog::new()
            .add_filter("Save state", &["yaml"])
            .set_title("Save State")
            .set_file_name(format!(
                "state-{}.yaml",
                Local::now().format("%Y%m%d-%H%M%S")
            )),
    };

    match last_dir {
        Some(dir) if dir.is_dir() => dialog.set_directory(dir),
        _ => dialog,
    }
}

// Shows the requested file dialog on a worker thread and remembers it in
// `state.active_dialog`. Never blocks: the native dialog runs its own modal
// loop on that thread while the main thread keeps rendering and the emulator
// thread keeps feeding audio. (`rfd::FileDialog` is `Send`; on Windows it
// initializes COM inside `pick_file`, exactly like rfd's own async API does.)
//
// Called from `app_iterate`, next to `poll_dialog`, before any `cpu` guard is
// taken and before GPU resources are acquired, so a request is picked up even
// while the window is minimized or a texture upload is failing.
//
// `window` is `None` in headless mode, where there is no window to parent a
// dialog to (and nothing that could have requested one); the dialog is then
// shown unparented.
fn spawn_dialog(state: &mut EmulatorState, window: Option<&Window>) {
    // At most one dialog is ever open. Input is gated while one is on screen
    // (see `app_event`), so a request made behind it is defensive: drop it
    // instead of queueing a surprise second dialog after this one closes.
    if state.active_dialog.is_some() {
        state.file_dialog = OpenFileDialog::None;
        return;
    }

    let kind = std::mem::replace(&mut state.file_dialog, OpenFileDialog::None);
    if matches!(kind, OpenFileDialog::None) {
        return;
    }

    // Parent the dialog to the emulator window so it stays above it, is
    // centered on it and disables it (no input to the emulator while it is
    // open). The window handles are read here, on the main thread, before the
    // dialog is handed to `run_dialog`.
    let dialog = dialog_builder(&kind, state.last_dialog_dir.as_deref());
    let dialog = match window {
        Some(window) => dialog.set_parent(window),
        None => dialog,
    };

    // macOS: NSOpenPanel must be shown from the main thread, so run the
    // blocking dialog here (video pauses while it is open, as before) and
    // queue the answer for `poll_dialog`, which applies it on the next
    // iteration of the main loop.
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(run_dialog(kind.clone(), dialog));
        state.active_dialog = Some((kind, rx));
    }

    // Windows / Linux: the dialog gets its own thread (it runs its own modal
    // loop there) and the answer is applied later by `poll_dialog`, so this
    // loop keeps rendering while the dialog is open.
    #[cfg(not(target_os = "macos"))]
    {
        let active_kind = kind.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(run_dialog(kind, dialog));
        });
        state.active_dialog = Some((active_kind, rx));
    }
}

// Shows the dialog and performs the heavy follow-up work (state
// deserialization, state file write). On Windows / Linux this runs on the
// worker thread, on macOS inline on the main thread; either way it must not
// touch SDL, the GPU or imgui.
fn run_dialog(kind: OpenFileDialog, dialog: FileDialog) -> DialogOutcome {
    match kind {
        OpenFileDialog::Disk(_) | OpenFileDialog::HardDisk(_) => dialog
            .pick_file()
            .map(DialogOutcome::Picked)
            .unwrap_or(DialogOutcome::Cancelled),
        // Mounting a tape uses a save dialog, as before
        OpenFileDialog::Tape => dialog
            .save_file()
            .map(DialogOutcome::Picked)
            .unwrap_or(DialogOutcome::Cancelled),
        OpenFileDialog::None => DialogOutcome::Cancelled,
        #[cfg(feature = "serialization")]
        OpenFileDialog::LoadState => {
            let Some(path) = dialog.pick_file() else {
                return DialogOutcome::Cancelled;
            };
            let result = load_state_file(&path).map(Box::new);
            DialogOutcome::StateLoaded(path, result)
        }
        #[cfg(feature = "serialization")]
        OpenFileDialog::SaveState(state_yaml) => {
            let Some(path) = dialog.save_file() else {
                return DialogOutcome::Cancelled;
            };
            let result = fs::write(&path, state_yaml).map_err(|e| e.to_string());
            DialogOutcome::StateSaved(path, result)
        }
    }
}

// Applies the answer of a dialog on the UI thread. Only this step touches the
// emulator, and only for as long as the work takes (a short `cpu` lock).
fn apply_dialog_outcome(
    state: &mut EmulatorState,
    shared: &EmuShared,
    kind: OpenFileDialog,
    outcome: DialogOutcome,
) {
    // Remember where the user picked or wrote the file so the next dialog
    // opens there instead of in the process working directory.
    let picked = match &outcome {
        DialogOutcome::Picked(path) => Some(path),
        #[cfg(feature = "serialization")]
        DialogOutcome::StateLoaded(path, _) => Some(path),
        #[cfg(feature = "serialization")]
        DialogOutcome::StateSaved(path, _) => Some(path),
        DialogOutcome::Cancelled => None,
    };
    if let Some(dir) = picked
        .and_then(|path| path.parent())
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_dir())
    {
        state.last_dialog_dir = Some(dir.to_path_buf());
    }

    match outcome {
        DialogOutcome::Cancelled => {}
        DialogOutcome::Picked(path) => {
            let what = match kind {
                OpenFileDialog::Disk(_) => "load disk",
                OpenFileDialog::HardDisk(_) => "load hard disk",
                OpenFileDialog::Tape => "mount tape",
                _ => return,
            };
            let result = {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                match kind {
                    OpenFileDialog::Disk(drive) => {
                        load_disk(cpu, &path, drive.into()).map_err(|e| e.to_string())
                    }
                    OpenFileDialog::HardDisk(drive) => {
                        load_harddisk(cpu, &path, drive.into()).map_err(|e| e.to_string())
                    }
                    OpenFileDialog::Tape => {
                        cpu.bus.audio.load_tape(&path).map_err(|e| e.to_string())
                    }
                    _ => Ok(()),
                }
            };
            if let Err(e) = result {
                eprintln!("Unable to {what} {} : {e}", path.display());
            }
        }
        #[cfg(feature = "serialization")]
        DialogOutcome::StateLoaded(_, result) => match result {
            Ok(new_cpu) => {
                state.pending_state = Some(*new_cpu);
                shared.reload_cpu.store(true, Ordering::Release);
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.halt_cpu();
            }
            // Cancelled (empty message) or failed: report and keep running
            Err(message) => {
                if !message.is_empty() {
                    eprintln!("{message}");
                }
            }
        },
        #[cfg(feature = "serialization")]
        DialogOutcome::StateSaved(path, result) => {
            if let Err(e) = result {
                eprintln!("Unable to write to file {} : {e}", path.display());
            }
        }
    }
}

// Applies the answer of a dialog spawned by `spawn_dialog`. `try_recv` never
// blocks: as long as it returns Empty the dialog is still open and this loop
// keeps rendering, so the video does not freeze behind the dialog.
fn poll_dialog(state: &mut EmulatorState, shared: &EmuShared) {
    let Some((kind, rx)) = state.active_dialog.take() else {
        return;
    };
    match rx.try_recv() {
        Ok(outcome) => apply_dialog_outcome(state, shared, kind, outcome),
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            // Still open: put it back and try again on the next iteration
            state.active_dialog = Some((kind, rx));
        }
        // The worker panicked or exited without answering: drop the dialog
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
    }
}

fn load_harddisk<P>(
    cpu: &mut CPU,
    path: P,
    drive: usize,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    P: AsRef<Path>,
{
    let path_ref = path.as_ref();
    let drv = &mut cpu.bus.harddisk;
    let drive_selected = drv.drive_selected();
    drv.drive_select(drive);
    drv.load_hdv_2mg_file(path_ref)?;
    drv.set_disk_filename(path_ref);
    drv.set_loaded(true);
    drv.drive_select(drive_selected);
    Ok(())
}

fn eject_harddisk(cpu: &mut CPU, drive: usize) {
    cpu.bus.harddisk.eject(drive);
}

fn eject_disk(cpu: &mut CPU, drive: usize) {
    cpu.bus.disk.eject(drive);
}

#[cfg(feature = "serialization")]
fn is_disk_loaded(cpu: &CPU, drive: usize) -> bool {
    cpu.bus.disk.is_loaded(drive)
}

#[cfg(feature = "serialization")]
fn is_harddisk_loaded(cpu: &CPU, drive: usize) -> bool {
    cpu.bus.harddisk.is_loaded(drive)
}

#[cfg(feature = "serialization")]
fn get_disk_filename(cpu: &CPU, drive: usize) -> Option<String> {
    cpu.bus.disk.get_disk_filename(drive)
}

#[cfg(feature = "serialization")]
fn get_harddisk_filename(cpu: &CPU, drive: usize) -> Option<String> {
    cpu.bus.harddisk.get_disk_filename(drive)
}

fn register_device(cpu: &mut CPU, device: &str, slot: usize, mboard: &mut usize, saturn: &mut u8) {
    match device {
        "none" => cpu.bus.register_device(IODevice::None, slot),
        "harddisk" => cpu.bus.register_device(IODevice::HardDisk, slot),
        "mboard" => {
            if *mboard == 0 {
                cpu.bus.clear_device(IODevice::Mockingboard(0));
            }
            cpu.bus
                .register_device(IODevice::Mockingboard(*mboard), slot);
            *mboard += 1;
        }
        "mouse" => cpu.bus.register_device(IODevice::Mouse, slot),
        "parallel" => cpu.bus.register_device(IODevice::Printer, slot),
        "ramfactor" => cpu.bus.register_device(IODevice::RamFactor, slot),
        #[cfg(feature = "z80")]
        "z80" => cpu.bus.register_device(IODevice::Z80, slot),
        "vidhd" => cpu.bus.register_device(IODevice::VidHD, slot),
        "videoterm" => cpu.bus.register_device(IODevice::Videoterm, slot),
        "diskii" => cpu.bus.register_device(IODevice::Disk, slot),
        "diskii13" => cpu.bus.register_device(IODevice::Disk13, slot),
        "saturn" => {
            *saturn += 1;
            cpu.bus.register_device(IODevice::Saturn(*saturn), slot);
            cpu.bus.mem.init_saturn_memory(*saturn as usize + 1);
        }
        "passport" => cpu.bus.register_device(IODevice::Passport, slot),
        "midi" => cpu.bus.register_device(IODevice::Passport, slot), // deprecated alias
        _ => {}
    }
}

#[cfg(feature = "serialization")]
fn replace_quoted_hex_values(string: &str) -> String {
    let mut result = String::new();
    let chars: Vec<_> = string.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        result.push(chars[i]);
        if chars[i] == '\'' {
            let mut hex_string = String::new();

            i += 1;
            while i < chars.len() {
                hex_string.push(chars[i]);

                if chars[i] == '\'' && (hex_string.len() == 5 || hex_string.len() == 7) {
                    result.pop();
                    result.push_str(&hex_string[..hex_string.len() - 1]);
                    hex_string.clear();
                    break;
                }

                if !chars[i].is_ascii_hexdigit() {
                    result.push_str(&hex_string);
                    hex_string.clear();
                    break;
                }

                i += 1;
            }

            if !hex_string.is_empty() {
                result.push_str(&hex_string);
            }
        }

        i += 1;
    }
    result
}

// Serializes the current emulator state. Runs on the UI thread with a short
// `cpu` lock, at the moment the save request is made (a hotkey or a menu
// click), so the dialog request carries its snapshot and `spawn_dialog` never
// has to touch the emulator.
#[cfg(feature = "serialization")]
fn serialize_state(shared: &EmuShared) -> Option<String> {
    #[cfg(not(feature = "serde_support"))]
    {
        let _ = shared;
        return None;
    }

    #[cfg(feature = "serde_support")]
    {
        use serde_saphyr::ser_options;
        let options = ser_options! { prefer_block_scalars: false };
        let serialized_result = {
            let cpu: &CPU = &shared.cpu.lock_unpoisoned();
            serde_saphyr::to_string_with_options(cpu, options)
        };
        match serialized_result {
            Err(err) => {
                eprintln!("Unable to serialize the data : {err}");
                None
            }

            Ok(output) => {
                let output = output.replace("\"\"", "''").replace(['"', '\''], "");

                /*
                #[cfg(feature = "regex")]
                let re = regex::Regex::new(r"'([0-9A-F]{4,6})'").unwrap();
                #[cfg(feature = "regex")]
                let yaml_output = re
                    .replace_all(&yaml_output, |caps: &regex::Captures| (caps[1]).to_string())
                    .to_string();
                */

                Some(replace_quoted_hex_values(&output))
            }
        }
    }
}

// Reads and deserializes a state file, then re-loads the disks it references.
// Runs on the dialog worker thread, so the UI loop keeps rendering while the
// file is processed. An empty error message means "the user cancelled".
#[cfg(feature = "serialization")]
#[cfg(feature = "serde_support")]
fn load_state_file(file_path: &Path) -> Result<CPU, String> {
    let result = fs::read_to_string(file_path);
    let Ok(input) = result else {
        return Err(format!("Unable to restore the image : {result:?}"));
    };

    let deserialized_result = serde_saphyr::from_str::<CPU>(&input);
    let Ok(mut new_cpu) = deserialized_result else {
        return Err(format!(
            "Unable to restore the image : {deserialized_result:?}"
        ));
    };

    // Load the loaded disk into the new cpu
    for drive in 0..2 {
        if is_disk_loaded(&new_cpu, drive)
            && let Some(disk_filename) = get_disk_filename(&new_cpu, drive)
        {
            let result = load_disk(&mut new_cpu, &disk_filename, drive);
            if let Err(e) = result {
                eprintln!("Unable to load disk {} : {e}", disk_filename);
            }
        }
        if is_harddisk_loaded(&new_cpu, drive)
            && let Some(disk_filename) = get_harddisk_filename(&new_cpu, drive)
        {
            let result = load_harddisk(&mut new_cpu, &disk_filename, drive);
            if let Err(e) = result {
                eprintln!("Unable to load disk {} : {e}", disk_filename);
            }
        }
    }

    Ok(new_cpu)
}

fn dump_disk_info(cpu: &CPU) {
    let mut slot = 0;
    for (i, item) in cpu.bus.io_slot.iter().enumerate().take(8).skip(1) {
        if *item == IODevice::Disk {
            slot = i as u8;
            break;
        }
    }

    if slot == 0 {
        return;
    }

    let disk = &cpu.bus.disk;
    let disk_info = disk.get_disk_info();

    for item in disk_info {
        eprintln!(
            "{:?}:  Track {:.2}\t\tTRKS {}\tBITS {} BYTES {}",
            item.0, item.1, item.2, item.3, item.4
        );
    }
}

fn dump_track_sector_info(cpu: &CPU) {
    let mut slot = 0;
    for (i, item) in cpu.bus.io_slot.iter().enumerate().take(8).skip(1) {
        if *item == IODevice::Disk {
            slot = i as u8;
            break;
        }
    }

    if slot == 0 {
        return;
    }

    let disk = &cpu.bus.disk;
    let track_info = disk.get_track_info();
    eprintln!(
        "Track Information: T:0x{:02x}.{:02} (0x{:02x}) S:0x{:02x}",
        track_info.0 / 4,
        track_info.0 % 4 * 25,
        track_info.1,
        track_info.2
    );

    /*
    let is_prodos = cpu.bus.mem.unclocked_addr_read(0xbf00) == 0x4c;
    if !is_prodos {
        let dos33_slot = cpu.bus.mem.unclocked_addr_read(0xb7e9) / 16;
        let dos33_track = cpu.bus.mem.unclocked_addr_read(0xb7ec);
        let dos33_sector = cpu.bus.mem.unclocked_addr_read(0xb7ed);

        if dos33_slot == slot && dos33_track < 40 && dos33_sector < 16 {
            eprintln!("Dos 3.3 Track: {dos33_track:02x} Sector: {dos33_sector:02x}");
        }
    } else {
        // Prodos Track, Sector, Slot information is at $D356, $D357 and $D359 in LC1
        let prodos_slot = cpu.bus.mem.mem_bank1_read(0x0359) / 16;
        let prodos_track = cpu.bus.mem.mem_bank1_read(0x0356);
        let prodos_sector = cpu.bus.mem.mem_bank1_read(0x0357);

        if prodos_slot == slot && prodos_track < 40 && prodos_sector < 16 {
            eprintln!("Prodos Track: {prodos_track:02x} Sector: {prodos_sector:02x}");
        }
    }
    */
}

/*
pub fn set_stream_frequency_ratio(
    stream: &mut sdl3::audio::AudioStream,
    ratio: f32,
) -> Result<(), sdl3::Error> {
    let result =
        unsafe { sdl3_sys::audio::SDL_SetAudioStreamFrequencyRatio(stream.stream(), ratio) };
    if result {
        Ok(())
    } else {
        Err(sdl3::get_error())
    }
}
*/

fn update_audio(
    cpu: &mut CPU,
    audio_stream: &mut SendAudioStream,
    audio_accumulator: &mut u64,
    audio_sample_size: u32,
    speed_index: usize,
) {
    let snd = &mut cpu.bus.audio;

    if audio_sample_size == 0 {
        return;
    }

    let Some(ref mut stream) = audio_stream.0 else {
        return;
    };

    if speed_index + 1 >= SPEED_RATIO.len() {
        return;
    }

    let snd_buffer = snd.get_buffer();
    if snd_buffer.is_empty() {
        return;
    }

    let threshold = SPEED[speed_index];

    let output = if speed_index != 0 {
        let mut temp = Vec::with_capacity(snd_buffer.len());
        for chunk in snd_buffer.as_chunks::<2>().0 {
            *audio_accumulator += SPEED_FACTOR;
            if *audio_accumulator >= threshold {
                *audio_accumulator -= threshold;
                temp.extend_from_slice(chunk);
            }
        }
        std::borrow::Cow::Owned(temp)
    } else {
        std::borrow::Cow::Borrowed(snd_buffer)
    };

    if let Ok(queued_bytes) = stream.queued_bytes()
        && queued_bytes < audio_sample_size as i32 * 2 * 8
    {
        let _ = stream.put_data_i16(&output);
    }

    /*
    // Implement Dynamic Rate Control for audio
    if let Ok(queued_bytes) = stream.queued_bytes() {
        // Audio sample size * Number of Channels * Number of Buffers
        let target_bytes = audio_sample_size as f32 * 2.0 * 4.0;
        let error = (queued_bytes as f32 - target_bytes) / target_bytes;
        let deadband = 0.05;
        let kp = 0.005;
        let ki = 0.0001;
        let adjusted_error = if error.abs() < deadband { 0.0 } else { error };
        state.audio_integral = (state.audio_integral * (1.0 - ki)) + (adjusted_error * ki);
        let adjust = (adjusted_error * kp + state.audio_integral).clamp(-0.1, 0.1);
        let ratio = 1.0 + adjust;
        let ratio = ratio * SPEED_RATIO[state.speed.speed_index];
        let _ = set_stream_frequency_ratio(stream, ratio);
        let _ = stream.put_data_i16(snd_buffer);
    }
    */
}

fn save_emulator_screenshot(frame: &[u8]) {
    /*
    // Get current time using only the standard library
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(std::time::Duration::ZERO);

    let secs = now.as_secs();
    let millis = now.subsec_millis();
    */
    let now = Local::now();
    let timestamp = now.format("%Y-%m-%d_%H-%M-%S%.3f").to_string();

    // Format: Screenshot_<unix_seconds>_<milliseconds>.png
    //let filename = format!("screenshot_{}_{:03}.png", secs, millis);
    let filename = format!("screenshot_{}.png", timestamp);

    if let Ok(output) = File::create(&filename) {
        let encoder = PngEncoder::new(output);
        let result = encoder.write_image(
            frame,
            Video::WIDTH as u32,
            Video::HEIGHT as u32,
            ColorType::Rgba8.into(),
        );
        if result.is_err() {
            eprintln!("Unable to create {filename}");
        } else {
            eprintln!("Screenshot saved as {filename}");
        }
    } else {
        eprintln!("Unable to create {filename}");
    }
}

// Encodes a prepared RGBA frame as PNG in memory (used by the MCP screenshot
// tool, which returns the bytes to the caller instead of writing a file).
#[cfg(feature = "mcp")]
fn encode_png_bytes(frame: &[u8]) -> Option<Vec<u8>> {
    let mut buffer = Vec::new();
    let encoder = PngEncoder::new(&mut buffer);
    match encoder.write_image(
        frame,
        Video::WIDTH as u32,
        Video::HEIGHT as u32,
        ColorType::Rgba8.into(),
    ) {
        Ok(()) => Some(buffer),
        Err(err) => {
            eprintln!("Unable to encode screenshot: {err}");
            None
        }
    }
}

// Copies the emulated frame out of the video state and returns the scanline
// flag that belongs to it. This is the only frame work done while holding the
// CPU lock: a memcpy instead of the per-pixel vertical blend / barrel
// distortion, which `prepare_video_frame` runs after the lock is released.
fn capture_video_frame(cpu: &mut CPU, scratch: &mut [u8]) -> bool {
    // Check if 80 column enabled, if enabled, refresh the video
    if cpu.bus.is_80_column_enabled() {
        cpu.bus.videoterm.refresh(&mut cpu.bus.video);
    }

    scratch.copy_from_slice(&cpu.bus.video.frame);
    cpu.bus.video.get_scanline()
}

// Prepares the frame to upload from the snapshot taken by
// `capture_video_frame`.
//
// Must be called with the CPU lock released: the blend and the distortion are
// per-pixel passes, and holding the lock across them stalls the emulator
// thread for milliseconds on every frame. With both options off the snapshot
// is the frame, so nothing else is copied here.
fn prepare_video_frame<'a>(
    state: &EmulatorState,
    scratch: &'a [u8],
    scanline: bool,
    blend_buffer: &'a mut [u8],
    barrel_buffer: &'a mut [u8],
) -> &'a [u8] {
    let frame: &[u8] = if state.video.vertical_blend {
        Video::blend_vertical_frame(scratch, scanline, blend_buffer);
        blend_buffer
    } else {
        scratch
    };

    if state.video.barrel_distortion {
        Video::barrel_distort_frame(frame, 0.015, barrel_buffer);
        barrel_buffer
    } else {
        frame
    }
}

// Captures the emulator frame under a short CPU lock and returns it prepared
// for the GPU / the PNG encoder. Used by the screenshot paths, which need a
// frame of their own instead of the one the render path captures.
fn capture_prepared_frame<'a>(
    shared: &EmuShared,
    scratch: &'a mut [u8],
    state: &EmulatorState,
    blend_buffer: &'a mut [u8],
    barrel_buffer: &'a mut [u8],
) -> &'a [u8] {
    let scanline = {
        let mut cpu = shared.cpu.lock_unpoisoned();
        capture_video_frame(&mut cpu, scratch)
    };
    prepare_video_frame(state, scratch, scanline, blend_buffer, barrel_buffer)
}

// Uploads the prepared frame to the GPU as an imgui texture.
// Must not be called while holding the CPU lock.
fn upload_gpu_texture(
    imgui: &mut imgui_sdl3::ImGuiSdl3,
    device: &Device,
    sampler: &Sampler,
    processed_frame: &[u8],
) -> Result<imgui::TextureId, Box<dyn Error>> {
    let upload_command_buffer = device.acquire_command_buffer()?;
    let copy_pass = device.begin_copy_pass(&upload_command_buffer)?;
    let texture = imgui_sdl3::utils::create_texture(
        device,
        &copy_pass,
        processed_frame,
        Video::WIDTH as u32,
        Video::HEIGHT as u32,
    )?;
    device.end_copy_pass(copy_pass);
    upload_command_buffer.submit()?;
    let image_texture_id = imgui.push_texture(texture, sampler.clone());
    Ok(image_texture_id)
}

fn update_gpu_harddisk_status(
    disk_activity: u8,
    drawlist: &imgui::DrawListMut<'_>,
    window: &Window,
    state: &EmulatorState,
) {
    // 0 = idle, 1 = floppy motor on, 2 = hard disk busy - read from the value
    // the emulator thread publishes with the stats, so drawing the LED needs
    // no CPU lock.
    if disk_activity != 0 {
        let color: [f32; 4] = if disk_activity == 2 {
            [0.0, 1.0, 0.0, 0.5]
        } else {
            [1.0, 0.0, 0.0, 0.5]
        };

        let window_size = window.size();
        let screen = [window_size.0 as f32, window_size.1 as f32];

        drawlist
            .add_circle(
                [
                    screen[0] - 4.0 * state.video.scale,
                    state.video.menu_bar_height + 4.0 * state.video.scale,
                ],
                2.0 * state.video.scale,
                color,
            )
            .filled(true)
            .build();
    }
}

#[cfg(feature = "serialization")]
fn initialize_new_cpu(cpu: &mut CPU, state: &mut EmulatorState, pacing: &Pacing) {
    let mmu = &mut cpu.bus.mem;
    let disp = &mut cpu.bus.video;
    disp.video_main[0x400..0xc00].clone_from_slice(&mmu.cpu_memory[0x400..0xc00]);
    disp.video_aux[0x400..0xc00].clone_from_slice(&mmu.aux_memory[0x400..0xc00]);
    disp.video_main[0x2000..0x6000].clone_from_slice(&mmu.cpu_memory[0x2000..0x6000]);
    disp.video_aux[0x2000..0x6000].clone_from_slice(&mmu.aux_memory[0x2000..0x6000]);

    // Restore the display mode
    match disp.get_display_mode() {
        DisplayMode::NTSC => state.video.display_index = 1,
        DisplayMode::RGB => state.video.display_index = 2,
        DisplayMode::MONO_WHITE => state.video.display_index = 3,
        DisplayMode::MONO_NTSC => state.video.display_index = 4,
        DisplayMode::MONO_GREEN => state.video.display_index = 5,
        DisplayMode::MONO_AMBER => state.video.display_index = 6,
        _ => state.video.display_index = 0,
    }

    // Restore speed
    match cpu.full_speed {
        CpuSpeed::SPEED_FASTEST => pacing.speed_index.store(4, Ordering::Relaxed),
        CpuSpeed::SPEED_2_8MHZ => pacing.speed_index.store(1, Ordering::Relaxed),
        CpuSpeed::SPEED_4MHZ => pacing.speed_index.store(2, Ordering::Relaxed),
        CpuSpeed::SPEED_8MHZ => pacing.speed_index.store(3, Ordering::Relaxed),
        _ => pacing.speed_index.store(0, Ordering::Relaxed),
    }

    // Restore disk mode
    if cpu.bus.disk.is_disk_sound_enabled() {
        state.speed.disk_mode_index = 0;
    } else if !cpu.bus.disk.get_disable_fast_disk() {
        state.speed.disk_mode_index = 1;
    } else {
        state.speed.disk_mode_index = 2;
    }

    // Update NTSC details
    let luma_bandwidth = disp.luma_bandwidth;
    let chroma_bandwidth = disp.chroma_bandwidth;
    disp.update_ntsc_matrix(luma_bandwidth, chroma_bandwidth);

    // Invalidate video cache
    disp.invalidate_video_cache()
}

fn numpad_key_processed(cpu: &mut CPU, event: &Event) -> bool {
    let keycode = match event {
        Event::KeyDown {
            keycode: Some(k), ..
        }
        | Event::KeyUp {
            keycode: Some(k), ..
        } => k,
        _ => return false,
    };

    let is_key_down = matches!(event, Event::KeyDown { .. });

    for mapping in NUMPAD_MAPPINGS {
        if mapping.keycode == *keycode {
            if is_key_down {
                if let Some(v) = mapping.paddle0 {
                    cpu.bus.paddle_latch[0] = v;
                }
                if let Some(v) = mapping.paddle1 {
                    cpu.bus.paddle_latch[1] = v;
                }
            } else {
                if mapping.paddle0.is_some() {
                    cpu.bus.reset_paddle_latch(0);
                }
                if mapping.paddle1.is_some() {
                    cpu.bus.reset_paddle_latch(1);
                }
            }
            return true;
        }
    }

    false
}

/// Handles pasting text into the emulator keyboard latch.
fn process_clipboard(cpu: &mut CPU, clipboard_text: &mut String) {
    if clipboard_text.is_empty() {
        return;
    }

    let latch = cpu.bus.get_keyboard_latch();
    if latch < 0x80
        && let Some(ch) = clipboard_text.chars().next()
    {
        if ch.is_ascii() {
            cpu.bus.set_keyboard_latch((ch as u8) | 0x80);
        }
        let char_len = ch.len_utf8();
        clipboard_text.drain(..char_len);
    }
}

fn function_key_processed(event: &Event, state: &mut EmulatorState, shared: &EmuShared) -> bool {
    match event {
        Event::KeyDown {
            keycode: Some(Keycode::F1),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                    let cpu = &shared.cpu.lock_unpoisoned();
                    let estimated_mhz =
                        f32::from_bits(shared.stats.estimated_mhz.load(Ordering::Relaxed));
                    let fps = f32::from_bits(shared.stats.fps.load(Ordering::Relaxed));
                    eprintln!(
                        "MHz: {:.3} FPS: {:.2} Cycles: {}",
                        estimated_mhz,
                        fps,
                        cpu.bus.get_cycles()
                    );
                } else {
                    let cpu = &mut shared.cpu.lock_unpoisoned();
                    eject_disk(cpu, 0);
                }
                return true;
            } else {
                // Deferred: spawned by `app_iterate` on a worker thread, so
                // the video keeps rendering while the dialog is open.
                state.file_dialog = OpenFileDialog::Disk(0);
                return true;
            }
        }

        Event::KeyDown {
            keycode: Some(Keycode::F2),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                    let cpu = &mut shared.cpu.lock_unpoisoned();
                    let mut output = String::new();
                    let program_counter = cpu.program_counter;
                    let addr = adjust_disassemble_addr(&mut cpu.bus, program_counter, -10);
                    disassemble_addr(&mut output, cpu, addr, 20);
                    let track_info = cpu.bus.disk.get_track_info();
                    eprintln!(
                        "PC:{:04X} A:{:02X} X:{:02X} Y:{:02X} P:{:02X} S:{:02X} T:0x{:02x}.{:02} (0x{:02x}) S:{:02x}\n\n{}\n",
                        cpu.program_counter,
                        cpu.register_a,
                        cpu.register_x,
                        cpu.register_y,
                        cpu.status,
                        cpu.stack_pointer,
                        track_info.0 / 4,
                        track_info.0 % 4 * 25,
                        track_info.1,
                        track_info.2,
                        output
                    );
                } else {
                    let cpu = &mut shared.cpu.lock_unpoisoned();
                    eject_disk(cpu, 1);
                }
                return true;
            } else {
                // Deferred: see the F1 comment
                state.file_dialog = OpenFileDialog::Disk(1);
                return true;
            }
        }

        Event::KeyDown {
            keycode: Some(Keycode::F3),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                    let cpu = &shared.cpu.lock_unpoisoned();
                    dump_track_sector_info(cpu);
                } else {
                    // Snapshot the state now (short `cpu` lock) and hand it to
                    // the dialog request: the worker only shows the dialog and
                    // writes the file, so no dialog ever blocks this thread.
                    #[cfg(feature = "serialization")]
                    {
                        if let Some(state_yaml) = serialize_state(shared) {
                            state.file_dialog = OpenFileDialog::SaveState(state_yaml);
                        }
                    }
                }
                return true;
            } else {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus.disk.swap_drive();
                return true;
            }
        }
        Event::KeyDown {
            keycode: Some(Keycode::F4),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                    let cpu = &shared.cpu.lock_unpoisoned();
                    dump_disk_info(cpu);
                } else {
                    // Load state: the file is picked and deserialized on the
                    // dialog worker thread *before* the emulator is halted
                    // (`apply_dialog_outcome` stores it in `pending_state`),
                    // so video and audio keep running while the dialog is
                    // open, and the main loop swaps it in from its reload
                    // branch without showing a second dialog.
                    // Without the `serialization` feature there is nothing to
                    // load, so Ctrl-F4 becomes a no-op.
                    #[cfg(feature = "serialization")]
                    {
                        state.file_dialog = OpenFileDialog::LoadState;
                    }
                }
                return true;
            } else {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus.toggle_joystick();
                return true;
            }
        }
        Event::KeyDown {
            keycode: Some(Keycode::F5),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                let mode = !cpu.bus.video.get_scanline();
                cpu.bus.video.set_scanline(mode);
                return true;
            } else {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                state.speed.disk_mode_index = (state.speed.disk_mode_index + 1) % 3;
                match state.speed.disk_mode_index {
                    0 => {
                        cpu.bus.disk.set_disk_sound_enable(true);
                        cpu.bus.disk.set_disable_fast_disk(false);
                    }
                    1 => {
                        cpu.bus.disk.set_disk_sound_enable(false);
                        cpu.bus.disk.set_disable_fast_disk(false);
                    }
                    2 => {
                        cpu.bus.disk.set_disk_sound_enable(false);
                        cpu.bus.disk.set_disable_fast_disk(true);
                    }
                    _ => {}
                }
                return true;
            }
        }

        Event::KeyDown {
            keycode: Some(Keycode::F6),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                let mode = !cpu.bus.audio.get_filter_enabled();
                cpu.bus.audio.set_filter_enabled(mode);
                return true;
            } else {
                if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                    state.video.display_index =
                        (state.video.display_index + DISPLAY_MODES.len() - 1) % DISPLAY_MODES.len();
                } else {
                    state.video.display_index =
                        (state.video.display_index + 1) % DISPLAY_MODES.len();
                }
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus
                    .video
                    .set_display_mode(DISPLAY_MODES[state.video.display_index]);
                return true;
            }
        }
        Event::KeyDown {
            keycode: Some(Keycode::F7),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                let color_burst = cpu.bus.video.get_text_color_burst();
                cpu.bus.video.set_text_color_burst(!color_burst);
            } else {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus.toggle_video_freq();
                update_video_state(cpu, &shared.pacing);
            }
            return true;
        }
        Event::KeyDown {
            keycode: Some(Keycode::F8),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                // Deferred: shown by `spawn_dialog` on a worker thread
                state.file_dialog = OpenFileDialog::Tape;
            } else {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus.toggle_joystick_jitter();
            }
            return true;
        }

        Event::KeyDown {
            keycode: Some(Keycode::F9),
            keymod,
            ..
        } => {
            let mut speed_index = shared.pacing.speed_index.load(Ordering::Relaxed);
            if keymod.contains(Mod::LSHIFTMOD) || keymod.contains(Mod::RSHIFTMOD) {
                speed_index = (speed_index + SPEED_MODES.len() - 1) % SPEED_MODES.len();
            } else if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.bus.audio.eject_tape();
            } else {
                speed_index = (speed_index + 1) % SPEED_MODES.len();
            }
            shared
                .pacing
                .speed_index
                .store(speed_index, Ordering::Relaxed);
            let cpu = &mut shared.cpu.lock_unpoisoned();
            cpu.set_speed(SPEED_MODES[speed_index]);
            update_video_state(cpu, &shared.pacing);
            return true;
        }

        Event::KeyDown {
            keycode: Some(Keycode::F10),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                eject_harddisk(cpu, 0);
            } else {
                // Deferred: shown by `spawn_dialog` on a worker thread
                state.file_dialog = OpenFileDialog::HardDisk(0);
            }
            return true;
        }

        Event::KeyDown {
            keycode: Some(Keycode::F11),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                eject_harddisk(cpu, 1);
            } else {
                // Deferred: shown by `spawn_dialog` on a worker thread
                state.file_dialog = OpenFileDialog::HardDisk(1);
            }
            return true;
        }

        Event::KeyDown {
            keycode: Some(Keycode::ScrollLock) | Some(Keycode::F12),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                cpu.set_reset(true);
                return true;
            }
            return true;
        }

        Event::KeyUp {
            keycode: Some(Keycode::ScrollLock) | Some(Keycode::F12),
            keymod,
            ..
        } => {
            if keymod.contains(Mod::LCTRLMOD) || keymod.contains(Mod::RCTRLMOD) {
                let cpu = &mut shared.cpu.lock_unpoisoned();
                if cpu.is_apple2e() && keymod.intersects(Mod::LALTMOD | Mod::RALTMOD) {
                    cpu.reset();
                } else {
                    cpu.interrupt_reset();
                }
                return true;
            }
            return true;
        }

        _ => {}
    }

    false
}

fn handle_file_drop(cpu: &mut CPU, filename: &str) {
    let path = Path::new(filename);
    if let Some(path_ext) = path.extension() {
        let po_hd = if let Ok(metadata) = fs::metadata(path) {
            path_ext.eq_ignore_ascii_case(OsStr::new("po")) && metadata.len() > DSK_PO_SIZE
        } else {
            false
        };

        let is_hard_disk = path_ext.eq_ignore_ascii_case(OsStr::new("2mg"))
            || path_ext.eq_ignore_ascii_case(OsStr::new("hdv"))
            || po_hd;

        let result = if is_hard_disk {
            load_harddisk(cpu, path, 0)
        } else {
            load_disk(cpu, path, 0)
        };

        if let Err(e) = result {
            eprintln!("Unable to load disk {filename} : {e}");
        }
    } else {
        eprintln!("Unable to load invalid image : {}", path.display());
    }
}

fn handle_gamepad_event(cpu: &mut CPU, event: Event, state: &mut EmulatorState) {
    match event {
        Event::GamepadAxisMotion {
            which, axis, value, ..
        } => {
            if let Some(entry) = state.gamepads.get(&which) {
                let joystick_id = entry.0;
                // Axis motion is an absolute value in the range
                // [-32768, 32767]. Let's simulate a very rough dead
                // zone to ignore spurious events.
                if joystick_id < 2 {
                    match axis {
                        Axis::LeftX | Axis::RightX => {
                            if value.saturating_abs() < 128 {
                                cpu.bus.reset_paddle_latch(2 * joystick_id as usize);
                            } else {
                                let u = entry.1.axis(axis) as f32 / 32768.0;
                                let v = if axis == Axis::LeftX {
                                    entry.1.axis(Axis::LeftY) as f32 / 32768.0
                                } else {
                                    entry.1.axis(Axis::RightY) as f32 / 32768.0
                                };
                                let pvalue = adjust_gamepad_value(u, u, v);
                                cpu.bus.paddle_latch[2 * joystick_id as usize] = pvalue
                            }
                        }
                        Axis::LeftY | Axis::RightY => {
                            if value.saturating_abs() < 128 {
                                cpu.bus.reset_paddle_latch(2 * joystick_id as usize + 1);
                            } else {
                                let v = entry.1.axis(axis) as f32 / 32768.0;
                                let u = if axis == Axis::LeftY {
                                    entry.1.axis(Axis::LeftX) as f32 / 32768.0
                                } else {
                                    entry.1.axis(Axis::RightX) as f32 / 32768.0
                                };
                                let pvalue = adjust_gamepad_value(v, u, v);
                                cpu.bus.paddle_latch[2 * joystick_id as usize + 1] = pvalue
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        Event::GamepadButtonDown { which, button, .. } => {
            if let Some(entry) = state.gamepads.get(&which) {
                let joystick_id = entry.0;
                if joystick_id < 2 {
                    match button {
                        Button::South => {
                            cpu.bus.pushbutton_latch[2 * joystick_id as usize] = 0x80;
                        }
                        Button::East => {
                            cpu.bus.pushbutton_latch[2 * joystick_id as usize + 1] = 0x80;
                        }
                        Button::DPadUp => {
                            cpu.bus.paddle_latch[2 * joystick_id as usize + 1] = 0x0;
                        }
                        Button::DPadDown => {
                            cpu.bus.paddle_latch[2 * joystick_id as usize + 1] = PADDLE_MAX_VALUE;
                        }
                        Button::DPadLeft => {
                            cpu.bus.paddle_latch[2 * joystick_id as usize] = 0x0;
                        }
                        Button::DPadRight => {
                            cpu.bus.paddle_latch[2 * joystick_id as usize] = PADDLE_MAX_VALUE;
                        }
                        _ => {}
                    }
                }
            }
        }

        Event::GamepadButtonUp { which, button, .. } => {
            if let Some(entry) = state.gamepads.get(&which) {
                let joystick_id = entry.0;
                if joystick_id < 2 {
                    match button {
                        Button::South => {
                            cpu.bus.pushbutton_latch[2 * joystick_id as usize] = 0x00;
                        }
                        Button::East => {
                            cpu.bus.pushbutton_latch[2 * joystick_id as usize + 1] = 0x00;
                        }
                        Button::DPadUp | Button::DPadDown => {
                            cpu.bus.reset_paddle_latch(2 * joystick_id as usize + 1);
                        }
                        Button::DPadLeft | Button::DPadRight => {
                            cpu.bus.reset_paddle_latch(2 * joystick_id as usize);
                        }
                        _ => {}
                    }
                }
            }
        }

        Event::GamepadAdded { which, .. } => {
            // Which refers to joystick device index and is u32
            // Game controller accepts JoystickId
            let joy_id = sdl3::joystick::JoystickId::new(which.into());
            if let Ok(controller) = state.game_controller.open(joy_id)
                && let Some(player_index) = controller.player_index()
            {
                state.gamepads.insert(which, (player_index, controller));
            }
            cpu.bus.update_joystick_count(state.gamepads.len());
        }

        Event::GamepadRemoved { which, .. } => {
            // Which refers to instance id
            state.gamepads.remove(&which);
            cpu.bus.update_joystick_count(state.gamepads.len());
        }

        _ => {}
    }
}

// Squaring a circle algorithm for the gamepad value
fn adjust_gamepad_value(input: f32, u: f32, v: f32) -> u16 {
    let mut x = input;
    let m = u.abs().max(v.abs());
    let scale = if m > 0.0 {
        (u * u + v * v).sqrt() / m
    } else {
        1.0
    };
    x *= scale;
    x = x.clamp(-1.0, 1.0);
    let x = (x * 32768.0) as i32;
    let mut pvalue = ((x + 32768) / 257) as u16;
    if pvalue >= 255 {
        pvalue = PADDLE_MAX_VALUE;
    }
    pvalue
}

fn render_frame(
    shared: &EmuShared,
    ctx: (&mut sdl3::Sdl, &Device, &Window),
    imgui: &mut ImGuiSdl3,
    event_pump: &mut sdl3::EventPump,
    state: &mut EmulatorState,
    image_texture_id: imgui::TextureId,
) {
    let (sdl, device, window) = (ctx.0, ctx.1, ctx.2);

    let Ok(mut cmd_buf) = device.acquire_command_buffer() else {
        return;
    };
    let Ok(swapchain) = cmd_buf.wait_and_acquire_swapchain_texture(window) else {
        cmd_buf.cancel();
        return;
    };

    let Some(swapchain) = swapchain else {
        cmd_buf.cancel();
        return;
    };

    let color_targets = [ColorTargetInfo::default()
        .with_texture(&swapchain)
        .with_load_op(LoadOp::LOAD)
        .with_store_op(StoreOp::STORE)];

    // Lock-free read of the drive-activity dot (see `Stats::disk_activity`).
    let disk_activity = shared.stats.disk_activity.load(Ordering::Relaxed);

    imgui.render(
        sdl,
        device,
        window,
        event_pump,
        &cmd_buf,
        &color_targets,
        |ui| {
            let io = ui.io();
            state.input.want_capture_keyboard = io.want_capture_keyboard;

            state.video.menu_bar_height = if state.video.current_full_screen {
                0.0
            } else {
                ui.frame_height()
            };

            update_emulator_graphics(ui, window, state, image_texture_id, disk_activity);

            if !state.video.current_full_screen {
                prepare_main_menu(ui, state, shared);
                if state.show_settings {
                    state.show_settings = false;
                    ui.open_popup("Settings##settings");
                }
                // The CPU lock is taken inside the popup builder: a closed
                // popup draws nothing, so this no longer interrupts the
                // emulator thread once per frame.
                prepare_settings(shared, ui, state);
            }

            if state.video.menu_bar_height > 0.0 {
                let (w, h) = window.size();
                prepare_statusbar(ui, state, shared, w, h);
            }
        },
    );

    let _ = cmd_buf.submit();
}

// Toggles the window fullscreen state. The SDL calls here (set_fullscreen,
// show_cursor, restore) are potentially blocking OS calls and must not run
// while the `cpu` guard is held (see the EmuShared invariants), so this
// function takes no `cpu` borrow. It returns true when the emulated video
// cache must be invalidated, which the caller then does under a short `cpu`
// lock.
fn handle_fullscreen_toggle(
    window: &mut Window,
    sdl_context: &sdl3::Sdl,
    state: &mut VideoState,
) -> bool {
    if state.full_screen == state.current_full_screen {
        return false;
    }

    let previous = state.current_full_screen;
    state.current_full_screen = state.full_screen;
    let mut invalidate_video = false;

    if state.current_full_screen {
        if let Err(e) = window.set_fullscreen(true) {
            eprintln!("Unable to set full_screen = {e}");
            state.current_full_screen = previous;
            state.full_screen = previous;
        } else {
            sdl_context.mouse().show_cursor(false);
            invalidate_video = true;
        }
    } else if let Err(e) = window.set_fullscreen(false) {
        eprintln!("Unable to restore from full_screen = {e}");
        state.current_full_screen = previous;
        state.full_screen = previous;
    } else {
        window.restore();
        sdl_context.mouse().show_cursor(true);
        invalidate_video = true;
    }

    invalidate_video
}

fn update_mouse_state(cpu: &mut CPU, event_pump: &sdl3::EventPump, state: &mut EmulatorState) {
    let mouse = event_pump.mouse_state();
    let (x, y) = (mouse.x(), mouse.y());
    let buttons = [mouse.left(), mouse.right()];

    let delta_x = (x as i32).saturating_sub(state.input.prev_x);
    let delta_y = (y as i32).saturating_sub(state.input.prev_y);
    state.input.prev_x = x as i32;
    state.input.prev_y = y as i32;

    if y >= state.video.menu_bar_height {
        cpu.bus.set_mouse_state(delta_x, delta_y, &buttons);
    } else {
        cpu.bus.set_mouse_state(0, 0, &[false, false]);
    }
}

/// Publish what the emulator thread has connected so the UI can show the MIDI
/// status - and let Settings -> Cancel restore the combos - without touching
/// the bridge itself. Four relaxed stores per frame is cheaper than a lock
/// that both threads would have to take.
fn publish_midi_status(shared: &EmuShared, midi: &MidiBridge) {
    shared
        .midi_in_connected
        .store(midi.is_input_connected(), Ordering::Relaxed);
    shared
        .midi_out_connected
        .store(midi.is_output_connected(), Ordering::Relaxed);
    shared
        .midi_connected_input
        .store(midi.selected_input.unwrap_or(usize::MAX), Ordering::Relaxed);
    shared.midi_connected_output.store(
        midi.selected_output.unwrap_or(usize::MAX),
        Ordering::Relaxed,
    );
}

/// Apply the connect requests the UI queued since the last frame. The bridge
/// belongs to this thread, so applying one needs no lock at all - the queue is
/// what keeps the two threads from ever sharing it.
///
/// A request made while the machine is parked (an MCP pause, a pending reload)
/// is applied on the first frame after it resumes.
fn pump_midi_commands(
    shared: &EmuShared,
    midi: &mut MidiBridge,
    midi_cmd_rx: &Receiver<MidiCommand>,
) {
    while let Ok(command) = midi_cmd_rx.try_recv() {
        match command {
            MidiCommand::Connect { input, output } => {
                // Reconnect to the selected ports. Disconnect first so the
                // previous midir connection is closed (connect_input
                // overwrites without closing, otherwise it leaks).
                midi.disconnect_input();
                midi.disconnect_output();
                if let Some(index) = input {
                    let _ = midi.connect_input(index);
                }
                if let Some(index) = output {
                    let _ = midi.connect_output(index);
                }
            }
        }
    }
    publish_midi_status(shared, midi);
}

// Runs the CPU emulation and audio generation on a separate thread so that
// audio keeps playing while the UI thread is blocked (e.g. while the window
// is being moved or a file dialog is open).
//
// The thread steps one frame worth of CPU cycles, feeds the generated samples
// into the SDL audio stream, then releases the CPU lock and sleeps for the
// remainder of the video period, so the UI thread can access the emulator.
//
// It also owns the `MidiBridge`: draining input, queueing output and running
// the framer all happen here, once per frame, which is why the UI thread never
// locks the bridge - it queues a `MidiCommand` instead (see `pump_midi_commands`).
fn emulator_thread(
    shared: Arc<EmuShared>,
    mut audio_stream: SendAudioStream,
    mut dcyc: usize,
    mut midi: MidiBridge,
    midi_cmd_rx: Receiver<MidiCommand>,
) {
    // Publish the state the main thread already connected (`--midi-in` /
    // `--midi-out`) before the first frame runs, so the UI never shows a
    // stale "Disconnected" for a port that is live.
    publish_midi_status(&shared, &midi);

    // `fastrand` keeps its state per thread: seed this thread's stream so the
    // disk noise generator (and the joystick jitter) produce the same stream in
    // every run that was started with the same `--seed`.
    if let Some(seed) = shared.seed {
        Bus::seed_rand(seed);
    }

    let mut audio_accumulator: u64 = 0;
    let mut t = Instant::now();
    let mut adj_ms_offset = std::time::Duration::from_micros(0);

    'emulator: loop {
        // Exit promptly once the app is quitting (see `app_quit`), even if no
        // halt was requested through the CPU. This complements the reload-wait
        // and MCP-pause paths, which are woken separately by `app_quit`.
        if shared.shutdown.load(Ordering::Acquire) {
            break 'emulator;
        }

        // MCP: park while paused. Resumed by resume() / step() / run_until().
        #[cfg(feature = "mcp")]
        shared.mcp.wait_if_paused();
        #[cfg(feature = "mcp")]
        let mut pause_now = false;
        // MCP: the resume epoch the current frame started with. A `resume`
        // that arrives while the emulator is on its way to a park point
        // invalidates the park.
        #[cfg(feature = "mcp")]
        let mut resume_epoch = shared.mcp.epoch();

        'break_loop: loop {
            // Apply any connect request the UI queued, then drain native MIDI
            // input and inject it into the emulated Passport card. The bridge
            // is owned by this thread, so none of this takes a lock.
            pump_midi_commands(&shared, &mut midi, &midi_cmd_rx);
            {
                let midi_messages = midi.drain_input();
                if !midi_messages.is_empty() {
                    let mut cpu = shared.cpu.lock_emulator();
                    if cpu.bus.passport.is_enabled() {
                        for msg in midi_messages {
                            cpu.bus.passport.inject_midi_input(&msg);
                        }
                    }
                }
            }

            // Drain MIDI output from emulated Passport card and send to native MIDI
            {
                let midi_output = {
                    let mut cpu = shared.cpu.lock_emulator();
                    let mut output = Vec::new();
                    if cpu.bus.passport.is_enabled() {
                        while let Some(byte) = cpu.bus.passport.take_midi_output() {
                            output.push(byte);
                        }
                    }
                    output
                };
                if !midi_output.is_empty() {
                    let cpu = shared.cpu.lock_emulator();
                    if cpu.full_speed == CpuSpeed::SPEED_FASTEST || cpu.bus.disable_audio {
                        // Send all notes off to all channels
                        for ch in 0..16 {
                            midi.send_output(vec![0xb0 | ch]);
                            midi.send_output(vec![123]);
                            midi.send_output(vec![0x0]);
                        }
                    } else {
                        for byte in midi_output {
                            midi.send_output(vec![byte]);
                        }
                    }
                }
            }

            let (halted, cpu_cycles, cpu_mhz, adj_ms, normal_cpu_speed, track_info, disk_activity) = {
                let mut cpu = shared.cpu.lock_emulator();

                let pacing = &shared.pacing;
                let pacing_cycles = pacing.cpu_cycles.load(Ordering::Relaxed);
                let adj_us = pacing.adj_cpu_ms_us.load(Ordering::Relaxed);
                let audio_sample_size = pacing.audio_sample_size.load(Ordering::Relaxed);
                let speed_index = pacing.speed_index.load(Ordering::Relaxed);
                let pacing_mhz = f32::from_bits(pacing.cpu_mhz.load(Ordering::Relaxed));
                let cpu_cycles = pacing_cycles;
                let cpu_mhz = pacing_mhz;
                let adj_ms = std::time::Duration::from_micros(adj_us);

                let normal_disk_speed = cpu.bus.is_normal_speed();
                let normal_cpu_speed =
                    normal_disk_speed && cpu.full_speed != CpuSpeed::SPEED_FASTEST;

                let mut halted = false;
                #[cfg(feature = "mcp")]
                let mut executed: usize = 0;
                while dcyc < cpu_cycles {
                    #[cfg(feature = "mcp")]
                    let armed = shared.mcp.is_armed();

                    #[cfg(feature = "mcp")]
                    if armed {
                        // A `pause` request has to take effect while the
                        // machine is running: the frame boundary is up to
                        // 17k cycles away, so the request is picked up here.
                        let epoch = shared.mcp.epoch();
                        if shared.mcp.pause_requested() {
                            pause_now = true;
                            break;
                        }
                        // Cycle-level run control: stop as soon as the target
                        // has been reached. This also covers a target that is
                        // already in the past (or equal to the current
                        // cycle), so the machine parks immediately instead of
                        // running on to the next frame boundary.
                        let cycle_target = shared.mcp.run_until_cycle.load(Ordering::Relaxed);
                        if cycle_target != MCP_NO_CYCLE
                            && cpu.bus.get_cycles() as u64 >= cycle_target
                        {
                            shared
                                .mcp
                                .run_until_cycle
                                .store(MCP_NO_CYCLE, Ordering::Relaxed);
                            pause_now = true;
                            break;
                        }
                        let budget = shared.mcp.step_budget.load(Ordering::Relaxed);
                        if budget != MCP_NO_BUDGET && executed >= budget {
                            shared
                                .mcp
                                .step_budget
                                .store(MCP_NO_BUDGET, Ordering::Relaxed);
                            pause_now = true;
                            break;
                        }
                        // Remember the epoch: a `resume` that arrives while
                        // the emulator is on its way to the park point wins.
                        resume_epoch = epoch;
                    }
                    // MCP: a breakpoint, a run-until target or a pending step
                    // budget needs an exact instruction granularity.
                    // `cpu.step()` could step a whole assembly block, so the
                    // program counter would only be observed at block
                    // boundaries (a breakpoint inside a block would be stepped
                    // over) and a step of N would run N *blocks*, not N
                    // instructions.  Step one instruction at a time while such
                    // a target is armed.
                    #[cfg(feature = "mcp")]
                    let precise_step = armed;

                    #[cfg(feature = "mcp")]
                    let prev_cycles = cpu.bus.get_cycles();

                    #[cfg(feature = "mcp")]
                    let stepped: Option<usize> = if precise_step {
                        if cpu.step_with_callback(|_| {}) {
                            Some(cpu.bus.get_cycles() - prev_cycles)
                        } else {
                            None
                        }
                    } else {
                        cpu.step()
                    };

                    #[cfg(not(feature = "mcp"))]
                    let stepped: Option<usize> = cpu.step();

                    let Some(cycles) = stepped else {
                        halted = true;
                        break;
                    };
                    dcyc += cycles;

                    #[cfg(feature = "mcp")]
                    if armed {
                        // `armed` is re-read above every instruction, so a
                        // control that was armed before the step is honoured
                        // here; one instruction of extra latency when a request
                        // lands mid-step is harmless.
                        executed += 1;
                        if shared.mcp.has_breakpoints.load(Ordering::Relaxed)
                            && shared
                                .mcp
                                .breakpoints
                                .lock_unpoisoned()
                                .contains(&cpu.program_counter)
                        {
                            pause_now = true;
                            break;
                        }
                        let target = shared.mcp.run_until_pc.load(Ordering::Relaxed);
                        if target != MCP_NO_PC && cpu.program_counter as u32 == target {
                            shared.mcp.run_until_pc.store(MCP_NO_PC, Ordering::Relaxed);
                            pause_now = true;
                            break;
                        }
                        // Cycle-level target: comparison against
                        // `bus.get_cycles()` after each instruction gives the
                        // first instruction boundary at or after the target.
                        let cycle_target = shared.mcp.run_until_cycle.load(Ordering::Relaxed);
                        if cycle_target != MCP_NO_CYCLE
                            && cpu.bus.get_cycles() as u64 >= cycle_target
                        {
                            shared
                                .mcp
                                .run_until_cycle
                                .store(MCP_NO_CYCLE, Ordering::Relaxed);
                            pause_now = true;
                            break;
                        }
                    }

                    {
                        // Lock-free fast path: skip the lock unless new
                        // clipboard text is pending
                        if shared.clipboard_pending.load(Ordering::Acquire) {
                            let mut clipboard_text = shared.clipboard_text.lock_unpoisoned();
                            process_clipboard(&mut cpu, &mut clipboard_text);
                            if clipboard_text.is_empty() {
                                shared.clipboard_pending.store(false, Ordering::Release);
                            }
                        }
                    }
                }

                update_audio(
                    &mut cpu,
                    &mut audio_stream,
                    &mut audio_accumulator,
                    audio_sample_size,
                    speed_index,
                );
                cpu.bus.audio.clear_buffer();

                // The display update happens on the UI thread; skip the
                // internal video refresh for frames that are not displayed
                cpu.bus.video.skip_update = true;

                let track_info = cpu.bus.disk.get_track_info();
                // Published for the status LED (see `Stats::disk_activity`):
                // read here, while the lock is held anyway, instead of in the
                // render path.
                let disk_activity = if cpu.bus.harddisk.is_busy() {
                    2
                } else if cpu.bus.disk.is_motor_on() {
                    1
                } else {
                    0
                };

                (
                    halted,
                    cpu_cycles,
                    cpu_mhz,
                    adj_ms,
                    normal_cpu_speed,
                    track_info,
                    disk_activity,
                )
            };

            // Process MIDI output from emulated card to native MIDI (outside CPU lock)
            midi.process_output();

            // MCP: a step budget or breakpoint paused the emulator mid-frame.
            // Re-park and restart the run loop; `dcyc` keeps the partial frame
            // so the next resume continues where this stopped.
            #[cfg(feature = "mcp")]
            if pause_now {
                // A `resume` that raced with the decision to park wins: the
                // emulator keeps running instead of parking with the resume
                // already spent.
                if shared.mcp.epoch() == resume_epoch {
                    shared.mcp.park();
                    t = Instant::now();
                    continue 'emulator;
                }
                pause_now = false;
            }

            // Pace the emulator to the video refresh period while the CPU lock
            // is released, so the UI thread can access the emulator
            if normal_cpu_speed {
                let video_cpu_update = t.elapsed() + adj_ms_offset;
                if adj_ms > video_cpu_update {
                    spin_sleep::sleep(adj_ms - video_cpu_update);
                }
            } else {
                // Fastest speed: the emulator is unthrottled, so it would
                // release `cpu` and immediately re-acquire it, leaving only a
                // nanosecond window between frames. The UI thread blocks on
                // `cpu` for every key event (`handle_event`) and every frame
                // (`app_iterate`). `std::sync::Mutex` (SRWLOCK on Windows,
                // futex on Linux) is strictly unfair: the still-running
                // emulator thread barges back in and re-takes the lock before
                // the OS can wake and schedule the blocked UI thread, starving
                // it and lagging key input.
                //
                // `std::thread::yield_now()` is not enough: it only hints and
                // returns almost at once, so the emulator re-locks long before
                // the UI thread is actually scheduled. Instead, do not take
                // the lock while a UI/MCP thread is waiting for it: give that
                // thread the first shot, and lose no throughput to acquisitions
                // that would have slipped between frames anyway (see
                // `Handoff`).
                shared.cpu.yield_to_waiters();
            }

            let elapsed = t.elapsed().as_micros();
            adj_ms_offset =
                std::time::Duration::from_micros(elapsed.saturating_sub(adj_ms.as_micros()) as u64);

            let estimated_mhz_val = (dcyc as f32) / elapsed as f32;
            let fps_val = cpu_mhz / dcyc as f32;
            shared
                .stats
                .estimated_mhz
                .store(estimated_mhz_val.to_bits(), Ordering::Relaxed);
            shared.stats.fps.store(fps_val.to_bits(), Ordering::Relaxed);
            shared
                .stats
                .track_info
                .store(track_info.0 as u8, Ordering::Relaxed);
            shared
                .stats
                .disk_activity
                .store(disk_activity, Ordering::Relaxed);

            dcyc = dcyc.saturating_sub(cpu_cycles);
            t = Instant::now();

            if halted {
                break 'break_loop;
            }
        }

        // The CPU halted: either the UI thread requested a reload, or quit
        let reload_requested = || {
            shared.reload_cpu.load(Ordering::Acquire)
                || shared.model_changed.load(Ordering::Acquire)
        };
        shared.halted.store(true, Ordering::Release);
        if reload_requested() {
            // Wait (bounded) for the UI thread to perform the reload. Re-check
            // the shutdown flag on a timeout so a quit request can always break
            // the wait - even if the UI loop stopped pumping `app_iterate`,
            // which is what normally services the reload - keeping `app_quit`'s
            // join from blocking forever. The timeout also covers the tiny race
            // where `app_quit` notifies between the check below and `wait_for`.
            let mut done = shared.reload_done.lock_unpoisoned();
            while !*done && !shared.shutdown.load(Ordering::Acquire) {
                let (g, _) = shared
                    .reload_cv
                    .wait_timeout(done, std::time::Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner());
                done = g;
            }
            let reloaded = *done;
            *done = false;

            if !reloaded {
                // Shutdown arrived before the UI performed the reload: exit so
                // the thread can be joined.
                break 'emulator;
            }

            shared.halted.store(false, Ordering::Release);
            t = Instant::now();
            adj_ms_offset = std::time::Duration::ZERO;
        } else {
            break 'emulator;
        }
    }
}

// Everything that presents the emulated screen: the window, the GPU device
// driving its swapchain, the imgui context drawn on top of it and the sampler
// used for the emulated screen texture. `None` in headless mode (`--headless`),
// where the SDL video hint put SDL on the dummy video driver: there is no
// screen to present to, so none of these objects are created.
//
// Field order is the drop order: the imgui context and the sampler must be
// released before the GPU device they were created from.
struct VideoOutput {
    imgui: ImGuiSdl3,
    sampler: Sampler,
    device: Device,
    window: Window,
}

// SDL objects that must only be touched on the main thread. Wrapped in
// MainThreadData so the App state stays Send + Sync.
struct AppMain {
    event_pump: sdl3::EventPump,
    emulator_state: EmulatorState,
    video: Option<VideoOutput>,
    // Raw emulator frame copied out under the CPU lock; `blend_buffer` and
    // `barrel_buffer` receive the processed output with the lock released.
    frame_buffer: Vec<u8>,
    blend_buffer: Vec<u8>,
    barrel_buffer: Vec<u8>,
    sdl_context: sdl3::Sdl,
}

// App state for the SDL3 main callbacks (app_init / app_iterate / app_event /
// app_quit). All callbacks run on the main thread; the emulator thread only
// touches `shared` and its atomics.
struct App {
    main: MainThreadData<AppMain>,
    shared: Arc<EmuShared>,
    video_time: Instant,
    emu_handle: Option<thread::JoinHandle<()>>,
    // Set by `--headless`: no window can be closed, so the process also ends
    // when the MCP server thread is gone (its client closed stdin) -
    // otherwise nothing would ever drive the emulator and it would linger
    // forever.
    headless: bool,
    #[cfg(feature = "mcp")]
    mcp_handle: Option<thread::JoinHandle<()>>,
}

#[app_impl]
impl App {
    // Called once by SDL at program start on the main thread
    fn app_init() -> AppResultWithState<Box<Mutex<App>>> {
        match App::create() {
            Ok(Some(app)) => AppResultWithState::Continue(Box::new(Mutex::new(app))),
            Ok(None) => AppResultWithState::Success(None),
            Err(err) => {
                eprintln!("Unable to initialize the emulator : {err}");
                AppResultWithState::Failure(None)
            }
        }
    }

    // Called once per video period by SDL on the main thread. Replaces the old
    // main loop; events are delivered through app_event instead of being polled
    fn app_iterate(&mut self) -> AppResult {
        let main = self.main.assert_get_mut();
        let shared = &*self.shared;

        // Stop when the emulator thread exited (or crashed)
        if let Some(handle) = &self.emu_handle
            && handle.is_finished()
        {
            return AppResult::Success;
        }

        // Headless has no window to close, so nothing can stop the emulator
        // once the MCP server thread is gone (its client closed stdin): no
        // `Event::Quit` will arrive and no client can send `quit`. Halt the
        // CPU the way a window close does, and let the normal paths finish
        // the job - the reload handling below (if a reload was in flight) or
        // `emu_handle` finishing at the top of the next call, which ends the
        // app. Without this the process would keep emulating in the
        // background forever, since `app_quit` can only observe `shutdown`
        // once the run loop leaves the CPU halted. No MCP server was started
        // at all, so nothing is watched.
        #[cfg(feature = "mcp")]
        if self.headless
            && self
                .mcp_handle
                .as_ref()
                .is_some_and(|handle| handle.is_finished())
            && !shared.halted.load(Ordering::Acquire)
        {
            let mut cpu = shared.cpu.lock_unpoisoned();
            cpu.halt_cpu();
            // Wake the emulator if it is parked on a pause (the MCP client is
            // gone, so it would never be resumed otherwise). `mcp.resume()`
            // only locks `mcp.paused`, taken here under the held `cpu` guard
            // to keep the `cpu -> paused` ordering (see `Event::Quit`).
            shared.mcp.resume();
            drop(cpu);
        }

        // The CPU halted: reload the state / model, or exit
        if shared.halted.load(Ordering::Acquire) {
            if shared.model_changed.swap(false, Ordering::AcqRel) {
                // A model change performs its own reload; drop any stale
                // load-state request so a later halt (Exit, Ctrl-F4) does not
                // fall into the reload branch below.
                shared.reload_cpu.store(false, Ordering::Release);
                let mut cpu = shared.cpu.lock_unpoisoned();
                cpu.bus.init_memory();
                cpu.bus.set_apple2c(false);
                cpu.bus.video.set_apple2c(false);
                cpu.bus.set_iwm(false);
                cpu.setup_emulator();
                cpu.reset();
                update_video_state(&mut cpu, &shared.pacing);
                drop(cpu);
                shared.halted.store(false, Ordering::Release);
                *shared.reload_done.lock_unpoisoned() = true;
                shared.reload_cv.notify_all();
            } else if shared.reload_cpu.swap(false, Ordering::AcqRel) {
                #[cfg(feature = "serialization")]
                {
                    // The file was picked and deserialized on the dialog
                    // worker thread before the halt (see `apply_dialog_outcome`),
                    // so no dialog runs while the emulator thread is parked
                    // here and audio does not stop.
                    let result =
                        main.emulator_state.pending_state.take().ok_or_else(|| {
                            "Load state requested without a pending state".to_string()
                        });
                    match result {
                        Ok(mut new_cpu) => {
                            let mut cpu = shared.cpu.lock_unpoisoned();
                            initialize_new_cpu(
                                &mut new_cpu,
                                &mut main.emulator_state,
                                &shared.pacing,
                            );
                            update_video_state(&mut new_cpu, &shared.pacing);
                            *cpu = new_cpu;
                            drop(cpu);
                        }
                        Err(message) => {
                            eprintln!("{message}")
                        }
                    }
                }
                shared.halted.store(false, Ordering::Release);
                *shared.reload_done.lock_unpoisoned() = true;
                shared.reload_cv.notify_all();
            } else {
                return AppResult::Success;
            }
        }

        // Apply the answer of a file dialog running on a worker thread, if the
        // user has answered. Placed after the reload handling above so a
        // reload already in progress completes first; `poll_dialog` never
        // blocks, so this loop keeps rendering while a dialog is open.
        poll_dialog(&mut main.emulator_state, shared);

        // Spawn any pending file dialog right after polling: an answer from
        // the previous dialog frees the slot within the same iteration, and
        // running before the video block means a request is picked up even
        // while the window is minimized or a texture upload is failing. The
        // dialog never blocks this loop (it runs its own modal loop on a
        // worker thread), so rendering and the emulator thread's audio keep
        // going while it is on screen, and no command buffer or swapchain
        // image is ever held open across it.
        //
        // No `cpu` guard is held here (see the EmuShared invariants).
        spawn_dialog(
            &mut main.emulator_state,
            main.video.as_ref().map(|video| &video.window),
        );

        // Update video at multiple of 60Hz or 50Hz (events are delivered
        // through the app_event callback)
        let video_time_elapsed = self.video_time.elapsed().as_micros();
        if video_time_elapsed >= shared.pacing.cpu_period.load(Ordering::Relaxed) as u128 {
            self.video_time = Instant::now();

            let emulator_state = &mut main.emulator_state;

            if emulator_state.save_screenshot {
                emulator_state.save_screenshot = false;
                let frame = capture_prepared_frame(
                    shared,
                    &mut main.frame_buffer,
                    emulator_state,
                    &mut main.blend_buffer,
                    &mut main.barrel_buffer,
                );
                save_emulator_screenshot(frame);
            }

            // MCP screenshot request: produced here on the UI thread (which
            // owns the blend buffers) and handed back to the waiting caller.
            #[cfg(feature = "mcp")]
            if shared.mcp.screenshot.take_request() {
                let frame = capture_prepared_frame(
                    shared,
                    &mut main.frame_buffer,
                    emulator_state,
                    &mut main.blend_buffer,
                    &mut main.barrel_buffer,
                );
                if let Some(bytes) = encode_png_bytes(frame) {
                    shared.mcp.screenshot.serve(bytes);
                }
            }

            // Headless: there is no window, GPU device or imgui context, so
            // nothing is presented below. The emulated frame still has to be
            // refreshed for the screenshot requests above: `video.frame` is
            // only written while `skip_update` is clear, and that flag is
            // re-armed every period by the render path when a window exists.
            // The flag is set in the input block below, which already holds
            // the CPU lock.

            // Everything in this period that needs a consistent view of the
            // machine behind a single CPU lock: the input state the CPU sees
            // (always, also while minimized) and the frame to present (only
            // when there is a visible window). Keeping them together means the
            // emulator thread is interrupted once per frame instead of twice.
            let presented_scanline = {
                let mut cpu = shared.cpu.lock_unpoisoned();

                // While a file dialog is open the emulator must not see input:
                // the dialog is modal by intent. Windows enforces that at the
                // OS level (rfd disables the owner window), but the Linux
                // portal dialog leaves this window usable, so gate input here
                // as well.
                let dialog_open = emulator_state.active_dialog.is_some();

                // Update keyboard akd state
                cpu.bus.any_key_down = !dialog_open
                    && main
                        .event_pump
                        .keyboard_state()
                        .pressed_scancodes()
                        .next()
                        .is_some();

                // Update mouse state
                if dialog_open {
                    // Keep the delta baseline moving so the first frame after
                    // the dialog closes does not inject the whole move made
                    // while it was open, but report no motion and both buttons
                    // released.
                    let mouse = main.event_pump.mouse_state();
                    emulator_state.input.prev_x = mouse.x() as i32;
                    emulator_state.input.prev_y = mouse.y() as i32;
                    cpu.bus.set_mouse_state(0, 0, &[false, false]);
                } else {
                    update_mouse_state(&mut cpu, &main.event_pump, emulator_state);
                }

                let visible = main
                    .video
                    .as_ref()
                    .is_some_and(|video| !video.window.is_minimized());
                // Headless has no window to present into, but the frame still
                // has to be generated for screenshot requests (see above).
                if visible || self.headless {
                    cpu.bus.video.skip_update = false;
                }
                if visible {
                    Some(capture_video_frame(&mut cpu, &mut main.frame_buffer))
                } else {
                    None
                }
            };

            if let Some(scanline) = presented_scanline
                && let Some(video) = main.video.as_mut()
            {
                // The blend / barrel distortion run here, with the CPU lock
                // already released (see `prepare_video_frame`).
                let processed_frame = prepare_video_frame(
                    emulator_state,
                    &main.frame_buffer,
                    scanline,
                    &mut main.blend_buffer,
                    &mut main.barrel_buffer,
                );

                if emulator_state.video.prev_scale != emulator_state.video.scale {
                    emulator_state.video.prev_scale = emulator_state.video.scale;
                    let width = (emulator_state.video.scale * Video::WIDTH as f32) as u32;
                    let height = (emulator_state.video.scale * Video::HEIGHT as f32) as u32
                        + 2 * MENUBAR_HEIGHT;
                    let _ = video.window.set_size(width, height);
                }

                // Upload the texture to the GPU without holding the CPU lock
                let image_texture_id = upload_gpu_texture(
                    &mut video.imgui,
                    &video.device,
                    &video.sampler,
                    processed_frame,
                );

                if let Ok(texture_id) = image_texture_id {
                    render_frame(
                        shared,
                        (&mut main.sdl_context, &video.device, &video.window),
                        &mut video.imgui,
                        &mut main.event_pump,
                        emulator_state,
                        texture_id,
                    );
                }
            }

            // Check the full_screen state is not change. The SDL calls inside
            // are potentially blocking, so they run with the `cpu` lock already
            // released; only the video-cache invalidation (when the mode
            // actually changed) takes it again, briefly.
            if let Some(video) = main.video.as_mut()
                && handle_fullscreen_toggle(
                    &mut video.window,
                    &main.sdl_context,
                    &mut emulator_state.video,
                )
            {
                let mut cpu = shared.cpu.lock_unpoisoned();
                cpu.bus.video.invalidate_video_cache();
            }
        }

        // Sleep until the next video period to avoid busy-waiting. SDL's
        // callback loop does not pace itself by default (SDL_MAIN_CALLBACK_RATE
        // is unset), so the frame rate normally comes from waiting on the
        // swapchain present: `remaining` is then ~0 and this returns at once.
        // It matters when nothing blocks - the window is minimized or a
        // texture upload failed - where the loop would otherwise spin a core,
        // and on displays faster than the emulated rate, where it restores the
        // correct frame pacing. `remaining` can never exceed one cpu_period,
        // so this cannot overshoot.
        let remaining = (shared.pacing.cpu_period.load(Ordering::Relaxed) as u128)
            .saturating_sub(self.video_time.elapsed().as_micros());
        if remaining > 0 {
            spin_sleep::sleep(std::time::Duration::from_micros(remaining as u64));
        }

        AppResult::Continue
    }

    // Called by SDL on the main thread for each delivered event. Replaces the
    // old event_pump.poll_iter() loop
    fn app_event(&mut self, event: &Event) -> AppResult {
        let main = self.main.assert_get_mut();
        if let Some(video) = main.video.as_mut() {
            video.imgui.handle_event(event);
        }

        // Input is gated while a file dialog is open: the dialog is modal by
        // intent. Windows enforces that at the OS level (rfd disables the
        // owner window), on Linux the portal dialog leaves this window usable.
        // Quit still reaches the emulator so closing the window exits; the
        // dialog worker thread dies with the process.
        if main.emulator_state.active_dialog.is_some() && !matches!(event, Event::Quit { .. }) {
            return AppResult::Continue;
        }

        if !main.emulator_state.input.want_capture_keyboard && requires_cpu(event) {
            handle_event(event.clone(), &mut main.emulator_state, &self.shared);
        }
        AppResult::Continue
    }

    // Called once by SDL on the main thread when the app quits. Joins the
    // emulator thread; the app state is dropped afterwards
    fn app_quit(state: Option<&mut App>) {
        let Some(app) = state else { return };

        // Signal shutdown and wake the emulator thread so the join below cannot
        // block forever, even if it is parked on a pending reload (which is only
        // serviced while the UI loop keeps pumping `app_iterate`) or on an MCP
        // pause. The thread checks `shutdown` at the top of its run loop and in
        // its reload wait; `notify_all` / `resume` unblock the two condvar
        // waits so it can observe the flag promptly.
        app.shared.shutdown.store(true, Ordering::Release);
        app.shared.reload_cv.notify_all();
        #[cfg(feature = "mcp")]
        app.shared.mcp.resume();

        if let Some(handle) = app.emu_handle.take()
            && let Err(payload) = handle.join()
        {
            std::panic::resume_unwind(payload);
        }
    }
}

impl App {
    // Creates the emulator, the SDL window and the GPU device, then starts the
    // emulator thread. Returns None for a clean exit (help / version / bad
    // command-line arguments)
    fn create() -> Result<Option<App>, Box<dyn Error + Send + Sync>> {
        #[cfg(target_os = "windows")]
        #[cfg(feature = "pcap")]
        {
            use windows_sys::Win32::System::LibraryLoader::{
                LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
            };
            unsafe {
                SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
            }
        }

        let mut pargs = pico_args::Arguments::from_env();

        if pargs.contains(["-h", "--help"]) {
            print_help();
            return Ok(None);
        }

        if pargs.contains(["-V", "--version"]) {
            print_version();
            return Ok(None);
        }

        // Enable the Model Context Protocol stdio server (see the `mcp`
        // feature). The window still opens (unless `--headless` is given);
        // the server is an extra control surface for automation.
        let _mcp_enabled = pargs.contains("--mcp");

        #[cfg(not(feature = "mcp"))]
        if _mcp_enabled {
            eprintln!("--mcp requires a build with the `mcp` feature enabled");
            return Ok(None);
        }

        // Headless mode: force SDL onto its dummy video and audio drivers.
        // The hints must be set before `sdl3::init()` (SDL reads them while
        // probing the drivers), so they are handled here instead of in
        // `parse_args`. `Override` priority makes the switch win over an
        // ambient SDL_VIDEO_DRIVER / SDL_AUDIO_DRIVER environment variable.
        // Everything else - window, GPU device, imgui, audio stream - is then
        // skipped below, since a dummy video driver cannot back a swapchain
        // and there is nothing to present or play in the first place.
        let headless = pargs.contains("--headless");
        if headless {
            sdl3::hint::set_with_priority(
                sdl3::hint::names::VIDEO_DRIVER,
                "dummy",
                &sdl3::hint::Hint::Override,
            );
            sdl3::hint::set_with_priority(
                sdl3::hint::names::AUDIO_DRIVER,
                "dummy",
                &sdl3::hint::Hint::Override,
            );
        }

        // Deterministic cold-RAM/disk randomness for reproducible runs.
        let mut rng_seed: Option<u64> = None;
        if let Some(seed) = pargs.opt_value_from_str::<_, u64>("--seed")? {
            Bus::seed_rand(seed);
            rng_seed = Some(seed);
        }

        //let _function_test: Vec<u8> = std::fs::read("6502_functional_test.bin").unwrap();
        //let _function_test: Vec<u8> = std::fs::read("65C02_extended_opcodes_test.bin").unwrap();
        //let apple2_rom: Vec<u8> = std::fs::read("Apple2_Plus.rom").unwrap();

        // Create bus
        let bus = Bus::default();

        let mut cpu = CPU::new(bus);
        //let mut _cpu_stats = CpuStats::new();

        // Enable save for disk
        cpu.bus.disk.set_enable_save_disk(true);

        // Enable save for hard disk
        cpu.bus.harddisk.set_enable_save_disk(true);

        // Enable save for cassette
        cpu.bus.audio.set_enable_save_tape(true);

        //cpu.load(apple2_rom, 0xd000);
        //cpu.load(apple2e_rom, 0xc000);
        //cpu.load(&apple2ee_rom, 0xc000);
        //cpu.load(_function_test, 0x0);
        //cpu.program_counter = 0x0400;
        //cpu.self_test = true;
        //cpu.m65c02 = true;

        let mut key_caps = true;
        let mut scale = 1.5;
        let mut shift_mod = false;
        let exit_flag = parse_args(
            &mut cpu,
            &mut pargs,
            &mut key_caps,
            &mut scale,
            &mut shift_mod,
        )?;

        if exit_flag {
            return Ok(None);
        }

        let remaining = pargs.finish();

        // Check that there are no more flags in the remaining arguments
        for item in &remaining {
            let path = Path::new(item);

            if path.display().to_string().starts_with('-') {
                eprintln!("Unrecognized option: {}", path.display());
                eprintln!();
                print_help();
                return Ok(None);
            }
        }

        if !remaining.is_empty() {
            // Load dsk image in drive 1
            let path = Path::new(&remaining[0]);
            let mut loaded_device = Vec::new();
            let result = load_image(&mut cpu, path, &mut loaded_device);
            if let Err(e) = result {
                eprintln!("Unable to load disk {} : {e}", path.display());
            }

            if remaining.len() > 1 {
                // Load dsk image in drive 2
                let path2 = Path::new(&remaining[1]);
                let result = load_image(&mut cpu, path2, &mut loaded_device);
                if let Err(e) = result {
                    eprintln!("Unable to load disk {} : {e}", path2.display());
                }
            }
        }

        // Create the SDL3 context
        let sdl_context = sdl3::init()?;

        // Create window, GPU device, sampler and imgui context. In headless
        // mode none of them exist: the SDL video hint put SDL on the dummy
        // video driver, which cannot back a swapchain, and there is no screen
        // to present to in the first place. SDL itself (video subsystem,
        // event pump) is still initialized, it just drives nothing.
        let width = (scale * Video::WIDTH as f32) as u32;
        let height = (scale * Video::HEIGHT as f32) as u32;
        let video_subsystem = sdl_context.video()?;

        print_version();
        eprintln!("Detected Video Drivers");
        for (i, driver) in sdl3::video::drivers().enumerate() {
            eprintln!("-- Driver #{}: {}", i, driver);
        }
        eprintln!(
            "Using video driver: {}",
            video_subsystem.current_video_driver()
        );

        let video_output = if headless {
            eprintln!("Headless mode: video output disabled");
            None
        } else {
            let window = video_subsystem
                .window("Apple ][ emulator", width, height + 2 * MENUBAR_HEIGHT)
                .position_centered()
                .high_pixel_density()
                .metal_view()
                .build()?;

            video_subsystem.text_input().start(&window);

            let device =
                Device::new(&video_subsystem, ShaderFormat::SPIRV, false)?.with_window(&window)?;

            let sampler = device.create_sampler(
                SamplerCreateInfo::new()
                    .with_min_filter(Filter::Linear)
                    .with_mag_filter(Filter::Linear)
                    .with_mipmap_mode(SamplerMipmapMode::Linear)
                    .with_address_mode_u(SamplerAddressMode::ClampToEdge)
                    .with_address_mode_v(SamplerAddressMode::ClampToEdge)
                    .with_address_mode_w(SamplerAddressMode::ClampToEdge),
            )?;

            // create platform and renderer
            let imgui = ImGuiSdl3::new(&device, &window, |ctx| {
                // disable creation of files on disc
                ctx.set_ini_filename(None);
                ctx.set_log_filename(None);
                // setup platform and renderer, and fonts to imgui
                ctx.fonts().clear();
                ctx.fonts()
                    .add_font(&[imgui::FontSource::DefaultFontData { config: None }]);
            });

            Some(VideoOutput {
                imgui,
                sampler,
                device,
                window,
            })
        };

        // Create the game controller
        let game_controller = sdl_context.gamepad()?;

        const FRAME_BYTES: usize = Video::WIDTH * Video::HEIGHT * 4;
        let frame_buffer = vec![0_u8; FRAME_BYTES];
        let blend_buffer = vec![0xff_u8; FRAME_BYTES];
        let barrel_buffer = vec![0xff_u8; FRAME_BYTES];

        // Set apple2 icon
        /*
        let apple2_icon = Surface::from_file("apple2.png")?;
        window.set_icon(apple2_icon);
        */

        // Create audio
        let audio_subsystem = sdl_context.audio();
        let desired_spec = AudioSpec {
            freq: Some(AUDIO_SAMPLE_RATE as i32),
            channels: Some(2),
            format: Some(AudioFormat::s16_sys()),
        };

        // Init audio callback. In headless mode the SDL audio hint has
        // selected the dummy audio driver: the subsystem is initialized (and
        // reports the driver below) but no playback device stream is opened,
        // so no sample ever reaches an output device.
        let audio_stream = if headless {
            if let Ok(audio) = &audio_subsystem {
                eprintln!(
                    "Headless mode: audio output disabled (driver: {})",
                    audio.current_audio_driver()
                );
            }
            None
        } else if let Ok(audio) = &audio_subsystem {
            init_audio_stream(audio, &desired_spec)
        } else {
            eprintln!("No audio device detected!");
            None
        };

        // Create SDL event pump. SDL delivers events through the app_event
        // callback; the pump is only used for the current mouse / keyboard state
        // and by imgui
        let event_pump = sdl_context.event_pump()?;

        let video_time = Instant::now();

        cpu.setup_emulator();
        cpu.reset();

        // Change the refresh video to the start of the VBL instead of end of the VBL
        let dcyc = if cpu.bus.video.is_video_50hz() {
            CPU_CYCLES_PER_FRAME_50HZ - 65 * 192
        } else {
            CPU_CYCLES_PER_FRAME_60HZ - 65 * 192
        };

        let mut emulator_state = EmulatorState::new(video_subsystem, game_controller);

        emulator_state.video.scale = scale;
        emulator_state.video.prev_scale = scale;
        emulator_state.input.key_caps = key_caps;
        emulator_state.input.shift_mod = shift_mod;
        emulator_state.prev_settings = get_slot_settings(&cpu);
        emulator_state.current_settings = emulator_state.prev_settings.clone();

        // Build the MIDI bridge here, before anything can share it: from now
        // on it belongs to the emulator thread (it is handed to
        // `emulator_thread` below), so neither the UI nor `EmuShared` ever
        // holds it - the UI queues a `MidiCommand` instead and reads back the
        // status the emulator publishes as atomics.
        let midi_bridge = MidiBridge::new().unwrap_or_default();

        // Capture the port names while the bridge is still ours: the UI must
        // not ask the emulator thread's bridge for them every frame.
        emulator_state.midi.input_ports_cached = midi_bridge.input_port_names();
        emulator_state.midi.output_ports_cached = midi_bridge.output_port_names();

        // Queue the UI -> emulator connect requests (the emulator half is
        // moved into the emulator thread together with the bridge).
        let (midi_cmd_tx, midi_cmd_rx) = std::sync::mpsc::channel();

        // State shared between the UI thread and the emulator thread
        let shared = Arc::new(EmuShared {
            cpu: CpuMutex::new(cpu),
            pacing: Pacing::default(),
            stats: Stats::default(),
            #[cfg(feature = "mcp")]
            mcp: McpControl::new(),
            midi_cmd: midi_cmd_tx,
            midi_in_connected: AtomicBool::new(false),
            midi_out_connected: AtomicBool::new(false),
            midi_connected_input: AtomicUsize::new(usize::MAX),
            midi_connected_output: AtomicUsize::new(usize::MAX),
            clipboard_text: Mutex::new(String::new()),
            clipboard_pending: AtomicBool::new(false),
            reload_cpu: AtomicBool::new(false),
            model_changed: AtomicBool::new(false),
            reload_done: Mutex::new(false),
            reload_cv: Condvar::new(),
            halted: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            seed: rng_seed,
        });

        {
            let mut cpu = shared.cpu.lock_unpoisoned();
            update_video_state(&mut cpu, &shared.pacing);
        }

        // Run the emulator on a separate thread so that audio keeps playing while
        // the UI thread is blocked (e.g. while the window is being moved)
        let emu_shared = Arc::clone(&shared);
        let audio_stream = SendAudioStream(audio_stream);
        let emu_handle = thread::Builder::new()
            .name("emulator".to_string())
            .spawn(move || {
                emulator_thread(emu_shared, audio_stream, dcyc, midi_bridge, midi_cmd_rx);
            })?;

        // Start the MCP server. Its thread ends when the client closes stdin
        // (or on the first stdout write error) and is otherwise killed with
        // the process. The handle is kept so a headless app - which has no
        // window to close - can exit once the server thread is gone; windowed
        // mode ignores it and runs on as before.
        #[cfg(feature = "mcp")]
        let mcp_handle = if _mcp_enabled {
            Some(mcp::spawn(Arc::clone(&shared))?)
        } else {
            None
        };

        Ok(Some(App {
            main: MainThreadData::assert_new(AppMain {
                event_pump,
                emulator_state,
                video: video_output,
                frame_buffer,
                blend_buffer,
                barrel_buffer,
                sdl_context,
            }),
            shared,
            video_time,
            emu_handle: Some(emu_handle),
            headless,
            #[cfg(feature = "mcp")]
            mcp_handle,
        }))
    }
}
fn parse_args(
    cpu: &mut CPU,
    pargs: &mut pico_args::Arguments,
    key_caps: &mut bool,
    scale: &mut f32,
    shift_mod: &mut bool,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let mut ntsc_luma = NTSC_LUMA_BANDWIDTH;
    let mut ntsc_chroma = NTSC_CHROMA_BANDWIDTH;

    // Handle optional arguments
    if pargs.contains("--50hz") {
        cpu.bus.video.set_video_50hz(true);
        cpu.bus.audio.update_cycles(true);
    }

    if pargs.contains("--nojoystick") {
        cpu.bus.set_joystick(false);
    }

    if pargs.contains("--swapbuttons") {
        cpu.bus.swap_buttons(true);
    }

    if pargs.contains("--mac_lc_dlgr") {
        cpu.bus.video.set_mac_lc_dlgr(true);
    }

    if let Some(xtrim) = pargs.opt_value_from_str::<_, i8>("--xtrim")? {
        cpu.bus.set_joystick_xtrim(xtrim);
    }

    if let Some(ytrim) = pargs.opt_value_from_str::<_, i8>("--ytrim")? {
        cpu.bus.set_joystick_ytrim(ytrim);
    }

    if pargs.contains("--norgb") {
        cpu.bus.video.set_display_mode(DisplayMode::DEFAULT);
    }

    if pargs.contains("--rgb") {
        cpu.bus.video.set_display_mode(DisplayMode::RGB);
    }

    if pargs.contains("--z80_cirtech") {
        cpu.bus.set_z80_cirtech(true);
    }

    if let Some(dongle_name) = pargs.opt_value_from_str::<_, String>("--dongle")? {
        let dongle_entry = SUPPORTED_DONGLES
            .iter()
            .find(|(name, _)| *name == dongle_name);
        match dongle_entry {
            Some((_, dongle)) => cpu.bus.set_dongle(dongle()),
            None => {
                eprintln!(
                    "Dongle supported: {}",
                    SUPPORTED_DONGLES
                        .iter()
                        .map(|(n, _)| *n)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return Ok(true);
            }
        }
    }

    let mut apple2p = false;
    if let Some(model) = pargs.opt_value_from_str::<_, String>(["-m", "--model"])? {
        match &model[..] {
            "apple2" => {
                initialize_apple_system(cpu, APPLE2_ROM, 0xd000, false);
                cpu.bus.mem.slotc3rom = true;
                cpu.bus.mem.intcxrom = false;
            }
            "apple2p" => {
                apple2p = true;
                initialize_apple_system(cpu, APPLE2P_ROM, 0xd000, false);
                cpu.bus.mem.slotc3rom = true;
                cpu.bus.mem.intcxrom = false;
            }
            "apple2e" => initialize_apple_system(cpu, APPLE2E_ROM, 0xc000, false),
            "apple2ee" => initialize_apple_system(cpu, APPLE2EE_ROM, 0xc000, false),
            "apple2ep" => {
                initialize_apple_system(cpu, APPLE2EE_ROM, 0xc000, false);
                *shift_mod = true
            }
            "apple2c" => initialize_apple_system(cpu, APPLE2C_ROM, 0xc000, false),
            "apple2c0" => initialize_apple_system(cpu, APPLE2C0_ROM, 0xc000, true),
            "apple2c3" => initialize_apple_system(cpu, APPLE2C3_ROM, 0xc000, true),
            "apple2c4" => initialize_apple_system(cpu, APPLE2C4_ROM, 0xc000, true),
            "apple2cp" => initialize_apple_system(cpu, APPLE2CP_ROM, 0xc000, true),
            _ => {
                eprintln!(
                    "Model supported: apple2, apple2p, apple2e, apple2ee, apple2ep, apple2c, apple2c0, apple2c3, apple2c4, apple2cp"
                );
                return Ok(true);
            }
        }
    } else {
        initialize_apple_system(cpu, APPLE2EE_ROM, 0xc000, false)
    }

    if apple2p && pargs.contains("--saturn") {
        cpu.bus.mem.set_saturn_memory(true);
    }

    if let Some(bank) = pargs.opt_value_from_str::<_, u16>("-r")? {
        if bank == 0 || bank > 256 {
            eprintln!("RAMWorks III accepts value from 1 to 256 (inclusive)");
            return Ok(true);
        }
        let mmu = &mut cpu.bus.mem;
        mmu.set_aux_size(bank);
        mmu.aux_type = AuxType::RW3;
        cpu.bus.video.disable_aux = false;
    }

    if let Some(value) = pargs.opt_value_from_str::<_, usize>("--rf")? {
        if value * 1024 > 0x1000000 {
            eprintln!("RAMFactor can accept up to 16 MiB");
            return Ok(true);
        }
        cpu.bus.ramfactor.set_size(value * 1024);
    }

    if let Some(input_rate) = pargs.opt_value_from_str::<_, f32>("--weakbit")? {
        cpu.bus.disk.set_random_one_rate(input_rate);
    }

    if let Some(input_rate) = pargs.opt_value_from_str::<_, u8>("--opt_timing")? {
        cpu.bus.disk.set_override_optimal_timing(input_rate);
    }

    load_drive_option(cpu, pargs, "--d1", 1, |cpu, path: &Path, index| {
        load_disk(cpu, path, index - 1)
    })?;
    load_drive_option(cpu, pargs, "--d2", 2, |cpu, path: &Path, index| {
        load_disk(cpu, path, index - 1)
    })?;
    load_drive_option(cpu, pargs, "--h1", 1, |cpu, path: &Path, index| {
        load_harddisk(cpu, path, index - 1)
    })?;
    load_drive_option(cpu, pargs, "--h2", 2, |cpu, path: &Path, index| {
        load_harddisk(cpu, path, index - 1)
    })?;

    let mut slot_mboard = 0;
    let mut slot_saturn = 0;
    let mut passport_slot: Option<usize> = None;

    if pargs.contains("--vidhd") {
        register_device(cpu, "vidhd", 3, &mut slot_mboard, &mut slot_saturn);
    }

    if pargs.contains("--videoterm") {
        register_device(cpu, "videoterm", 3, &mut slot_mboard, &mut slot_saturn);
    }

    for slot in 1..=7 {
        let slot_setting = match slot {
            1 => "--s1",
            2 => "--s2",
            3 => "--s3",
            4 => "--s4",
            5 => "--s5",
            6 => "--s6",
            7 => "--s7",
            _ => unreachable!(),
        };
        if let Some(device) = pargs.opt_value_from_str::<_, String>(slot_setting)? {
            if matches!(device.as_str(), "passport" | "midi") {
                if let Some(configured_slot) = passport_slot {
                    eprintln!(
                        "Only one Passport MIDI card is supported; slot {configured_slot} is already configured."
                    );
                    return Ok(true);
                }
                passport_slot = Some(slot);
            }
            register_device(cpu, &device, slot, &mut slot_mboard, &mut slot_saturn);
        }
    }

    if slot_mboard > 2 {
        eprintln!("Maximum of two mockingboards supported");
        return Ok(true);
    } else if slot_mboard > 0 {
        let audio = &mut cpu.bus.audio;
        audio.mboard.clear();
        for _ in 0..slot_mboard {
            audio.mboard.push(Mockingboard::new());
        }
    }

    if let Some(mboard) = pargs.opt_value_from_str::<_, u8>("--mboard")? {
        if mboard > 2 {
            eprintln!("mboard only accepts 0, 1 or 2 as value");
            return Ok(true);
        }

        let audio = &mut cpu.bus.audio;
        audio.mboard.clear();
        for _ in 0..mboard {
            audio.mboard.push(Mockingboard::new());
        }

        for i in 0..slot_mboard {
            cpu.bus.clear_device(IODevice::Mockingboard(i))
        }

        for i in 0..mboard {
            cpu.bus
                .register_device(IODevice::Mockingboard(i as usize), (4 + i) as usize);
        }
    }

    if let Some(luma) = pargs.opt_value_from_str::<_, f32>("--luma")? {
        if luma > 7159090.0 {
            eprintln!("luma can only accept value from 0 to 7159090");
            return Ok(true);
        }
        ntsc_luma = luma;
    }

    if let Some(chroma) = pargs.opt_value_from_str::<_, f32>("--chroma")? {
        if chroma > 7159090.0 {
            eprintln!("chroma can only accept value from 0 to 7159090");
            return Ok(true);
        }
        ntsc_chroma = chroma;
    }

    if ntsc_luma != NTSC_LUMA_BANDWIDTH || ntsc_chroma != NTSC_CHROMA_BANDWIDTH {
        cpu.bus.video.update_ntsc_matrix(ntsc_luma, ntsc_chroma);
    }

    if let Some(capslock) = pargs.opt_value_from_str::<_, String>("--capslock")?
        && capslock == "off"
    {
        *key_caps = false;
    }

    if let Some(noslot_clock) = pargs.opt_value_from_str::<_, String>("--noslot_clock")?
        && noslot_clock == "off"
    {
        cpu.bus.set_noslot_clock(false);
    }

    if let Some(name) = pargs.opt_value_from_str::<_, String>("--interface")? {
        cpu.bus.uthernet2.set_interface(name);
    }

    if pargs.contains("--list_interfaces") {
        let names = cpu.bus.uthernet2.list_interfaces();
        eprintln!("No of network interfaces found: {}", names.len());
        for (i, name) in names.iter().enumerate() {
            eprintln!("{}. {}", i + 1, name);
        }
        return Ok(true);
    }

    if let Some(disksound) = pargs.opt_value_from_str::<_, String>("--disksound")?
        && disksound == "off"
    {
        cpu.bus.disk.set_disk_sound_enable(false);
    }

    if pargs.contains("--exact_write") {
        cpu.bus.disk.set_exact_write(true);
    }

    if pargs.contains("--disable_jitter") {
        cpu.bus.disk.set_disable_disk_jitter(true);
    }

    if let Some(aux_type) = pargs.opt_value_from_str::<_, String>("--aux")? {
        let aux_type = match aux_type.as_ref() {
            "ext80" => Some(AuxType::Ext80),
            "std80" => Some(AuxType::Std80),
            "rw3" => Some(AuxType::RW3),
            "none" => Some(AuxType::Empty),
            _ => None,
        };

        if let Some(aux_type) = aux_type {
            cpu.bus.mem.aux_type = aux_type;

            if aux_type == AuxType::RW3 {
                cpu.bus.mem.set_aux_size(16);
            }
        }

        cpu.bus.video.disable_aux = cpu.bus.mem.aux_type == AuxType::Empty;
    }

    if let Some(scale_value) = pargs.opt_value_from_str::<_, f32>("--scale")? {
        if !(1.0..=4.0).contains(&scale_value) {
            eprintln!("Scale value is from 1.0 to 4.0");
            return Ok(true);
        }
        *scale = scale_value;
    }

    Ok(false)
}

fn load_drive_option<F: Fn(&mut CPU, &Path, usize) -> Result<(), Box<dyn Error + Send + Sync>>>(
    cpu: &mut CPU,
    pargs: &mut pico_args::Arguments,
    flag: &'static str,
    drive: usize,
    loader: F,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let Some(input_file) = pargs.opt_value_from_str::<_, String>(flag)? {
        let path = Path::new(&input_file);
        if let Err(e) = loader(cpu, path, drive) {
            eprintln!(
                "Unable to load {} {}: {}",
                if flag.starts_with("-d") {
                    "disk"
                } else {
                    "hard disk"
                },
                path.display(),
                e
            );
        }
    }
    Ok(())
}

fn init_audio_stream(
    audio: &sdl3::AudioSubsystem,
    desired_spec: &sdl3::audio::AudioSpec,
) -> Option<sdl3::audio::AudioStreamOwner> {
    eprintln!("Detected Audio Drivers");
    for (i, driver) in sdl3::audio::drivers().enumerate() {
        eprintln!("-- Driver #{}: {}", i, driver);
    }
    eprintln!("Using audio driver: {}", audio.current_audio_driver());

    // Print out the audio devices
    if let Ok(audio_ids) = audio.audio_playback_device_ids() {
        eprintln!("Detected Audio Devices");
        for (index, id) in audio_ids.iter().enumerate() {
            eprintln!(
                "-- Audio Device #{index} : {}",
                id.name().unwrap_or(id.id().0.to_string())
            );
        }
    } else {
        eprintln!("Unable to enumerate audio device ids");
    }

    let audio_device = audio.default_playback_device();

    // Print out the audio device being used
    eprintln!(
        "Using audio device: {}",
        audio_device
            .name()
            .unwrap_or(audio_device.id().id().0.to_string())
    );

    let audio_status = audio_device.open_device_stream(Some(desired_spec));
    if let Ok(stream) = audio_status {
        if stream.resume().is_ok() {
            Some(stream)
        } else {
            eprintln!("Unable to resume audio playback");
            None
        }
    } else {
        eprintln!("Unable to get audio stream: {:?}", audio_status.err());
        None
    }
}

fn update_emulator_graphics(
    ui: &imgui::Ui,
    window: &Window,
    state: &EmulatorState,
    image_texture_id: imgui::TextureId,
    disk_activity: u8,
) {
    let bg_draw_list = ui.get_background_draw_list();
    let window_size = window.size();
    let mut screen = [window_size.0, window_size.1];

    if state.video.menu_bar_height > 0.0 {
        screen[1] -= state.video.menu_bar_height as u32;
    }

    {
        bg_draw_list
            .add_image(
                image_texture_id,
                [0.0, state.video.menu_bar_height],
                [screen[0] as f32, screen[1] as f32],
            )
            .build();
    }

    update_gpu_harddisk_status(disk_activity, &bg_draw_list, window, state);
}

fn prepare_main_menu(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    ui.main_menu_bar(|| {
        // System menu
        prepare_system_menu(ui, state, shared);

        // Speed menu
        prepare_speed_menu(ui, shared);

        // Video menu
        prepare_video_menu(ui, state, shared);

        // Audio menu
        prepare_audio_menu(ui, shared);

        // Input menu
        prepare_input_menu(ui, state, shared);
    });
}

fn prepare_system_menu(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    ui.menu("System", || {
        prepare_menu_for_model(ui, state, shared);

        if ui.menu_item("Slot Settings...") {
            state.show_settings = true;
        }

        prepare_menu_for_disk(ui, state, shared);

        {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            let noslot_clock = cpu.bus.get_noslot_clock();
            build_toggle_menu_item(ui, "Enable NoSlot Clock", "", noslot_clock, |_| {
                cpu.bus.set_noslot_clock(!noslot_clock);
            });
        }

        ui.separator();

        #[cfg(feature = "serialization")]
        {
            prepare_menu_for_state_management(ui, state, shared);
            ui.separator();
        }

        // Add an "Exit" menu item
        let exit_key = if std::env::consts::OS == "macos" {
            "Option-F4"
        } else {
            "Alt-F4"
        };
        if ui.menu_item_config("Exit").shortcut(exit_key).build() {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            cpu.halt_cpu();
        }
    });
}

fn prepare_speed_menu_item(
    ui: &imgui::Ui,
    shared: &EmuShared,
    label: &str,
    shortcut: &str,
    index: usize,
) {
    // The selected speed lives in the lock-free `Pacing` block, so the menu is
    // built without the CPU lock; it is only taken when an item is clicked.
    let speed_index = shared.pacing.speed_index.load(Ordering::Relaxed);
    if ui
        .menu_item_config(label)
        .shortcut(shortcut)
        .selected(speed_index == index)
        .build()
    {
        let cpu = &mut shared.cpu.lock_unpoisoned();
        shared.pacing.speed_index.store(index, Ordering::Relaxed);
        cpu.set_speed(SPEED_MODES[index]);
        update_video_state(cpu, &shared.pacing);
    }
}

fn prepare_speed_menu(ui: &imgui::Ui, shared: &EmuShared) {
    ui.menu("Speed", || {
        for (index, item) in SPEED_NAMES.iter().enumerate() {
            prepare_speed_menu_item(ui, shared, item, "F9, Shift-F9", index)
        }
    })
}

fn prepare_toggle_video_menu_item(
    cpu: &mut CPU,
    ui: &imgui::Ui,
    state: &mut EmulatorState,
    label: &str,
    shortcut: &str,
    index: usize,
) {
    let disp_index = state.video.display_index;
    build_toggle_menu_item(ui, label, shortcut, disp_index == index, |_| {
        state.video.display_index = index;
        cpu.bus
            .video
            .set_display_mode(DISPLAY_MODES[state.video.display_index]);
        cpu.bus.videoterm.invalidate_video();
    });
}

fn prepare_video_menu(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    ui.menu("Video", || {
        let cpu = &mut shared.cpu.lock_unpoisoned();
        ui.text("Window scale");
        ui.same_line();
        let width = ui.push_item_width(-1.0);
        ui.slider_config("##Scale", 1.0, 4.0)
            .flags(SliderFlags::ALWAYS_CLAMP)
            .build(&mut state.video.scale);
        width.end();
        ui.separator();

        for (index, item) in DISPLAY_MODE_NAMES.iter().enumerate() {
            prepare_toggle_video_menu_item(cpu, ui, state, item, "F6, Shift-F6", index)
        }

        ui.separator();

        build_toggle_menu_item(
            ui,
            "50 Hz Refresh Rate",
            "F7",
            cpu.bus.video.is_video_50hz(),
            |setting| {
                cpu.bus.video.set_video_50hz(setting);
                update_video_state(cpu, &shared.pacing);
            },
        );

        build_toggle_menu_item(
            ui,
            "Scan Line",
            "Ctrl-F5",
            cpu.bus.video.get_scanline(),
            |state| {
                cpu.bus.video.set_scanline(state);
                cpu.bus.videoterm.invalidate_video();
            },
        );

        build_toggle_menu_item(
            ui,
            "Toggle Text Color Burst",
            "Ctrl-F7",
            cpu.bus.video.get_text_color_burst(),
            |state| {
                cpu.bus.video.set_text_color_burst(state);
            },
        );

        build_toggle_menu_item(
            ui,
            "Enable Barrel Distortion",
            "",
            state.video.barrel_distortion,
            |state_value| {
                state.video.barrel_distortion = state_value;
            },
        );

        build_toggle_menu_item(
            ui,
            "Enable Vertical Blend",
            "",
            state.video.vertical_blend,
            |state_value| {
                state.video.vertical_blend = state_value;
            },
        );
    })
}

fn prepare_audio_menu(ui: &imgui::Ui, shared: &EmuShared) {
    ui.menu("Audio", || {
        let cpu = &mut shared.cpu.lock_unpoisoned();
        let enable_audio = !cpu.bus.disable_audio;
        build_toggle_menu_item(ui, "Enable Audio", "", enable_audio, |new_state| {
            cpu.bus.disable_audio = !new_state;
        });

        let audio_filter = cpu.bus.audio.get_filter_enabled();
        build_toggle_menu_item(ui, "Audio Filter", "Ctrl-F6", audio_filter, |new_state| {
            cpu.bus.audio.set_filter_enabled(new_state);
        });

        let disk_sound = cpu.bus.disk.get_disk_sound_enabled();
        build_toggle_menu_item(ui, "Disk Sound", "", disk_sound, |new_state| {
            cpu.bus.disk.set_disk_sound_enable(new_state);
        });
    })
}

fn build_toggle_menu_item<F>(
    ui: &imgui::Ui,
    label: &str,
    shortcut: &str,
    is_active: bool,
    on_toggle: F,
) where
    F: FnOnce(bool),
{
    build_enable_toggle_menu_item(ui, label, shortcut, true, is_active, on_toggle)
}

fn build_enable_toggle_menu_item<F>(
    ui: &imgui::Ui,
    label: &str,
    shortcut: &str,
    enabled: bool,
    is_active: bool,
    on_toggle: F,
) where
    F: FnOnce(bool),
{
    if ui
        .menu_item_config(label)
        .shortcut(shortcut)
        .enabled(enabled)
        .selected(is_active)
        .build()
    {
        // If the item was clicked, call the closure with the toggled state.
        on_toggle(!is_active);
    }
}

fn prepare_menu_for_model(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    ui.menu("Model", || {
        let cpu = &mut shared.cpu.lock_unpoisoned();
        let rom_value = cpu.bus.mem.mem_read(0xfbb3);
        build_toggle_menu_item(ui, "Apple ][", "", rom_value == 0x38, |_| {
            initialize_apple_system(cpu, APPLE2_ROM, 0xd000, false);
            cpu.bus.mem.slotc3rom = true;
            cpu.bus.mem.intcxrom = false;
            change_model(shared);
            cpu.halt_cpu();
        });

        build_toggle_menu_item(ui, "Apple ][ Plus", "", rom_value == 0xea, |_| {
            initialize_apple_system(cpu, APPLE2P_ROM, 0xd000, false);
            cpu.bus.mem.slotc3rom = true;
            cpu.bus.mem.intcxrom = false;
            change_model(shared);
            cpu.halt_cpu();
        });

        build_toggle_menu_item(
            ui,
            "Apple //e",
            "",
            !cpu.is_apple2c() && cpu.is_apple2e() && !cpu.is_apple2e_enh(),
            |_| {
                initialize_apple_system(cpu, APPLE2E_ROM, 0xc000, false);
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //e (Enhanced)",
            "",
            !cpu.is_apple2c() && cpu.is_apple2e_enh() && !state.input.shift_mod,
            |_| {
                initialize_apple_system(cpu, APPLE2EE_ROM, 0xc000, false);
                state.input.shift_mod = false;
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //e (Platinum)",
            "",
            !cpu.is_apple2c() && cpu.is_apple2e_enh() && state.input.shift_mod,
            |_| {
                initialize_apple_system(cpu, APPLE2EE_ROM, 0xc000, false);
                state.input.shift_mod = true;
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        let rom_value = cpu.bus.mem.mem_read(0xfbbf);
        build_toggle_menu_item(
            ui,
            "Apple //c Rom FF",
            "",
            cpu.is_apple2c() && rom_value == 0xff,
            |_| {
                initialize_apple_system(cpu, APPLE2C_ROM, 0xc000, false);
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //c Rom 00",
            "",
            cpu.is_apple2c() && rom_value == 0x00,
            |_| {
                initialize_apple_system(cpu, APPLE2C0_ROM, 0xc000, true);
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //c Rom 03",
            "",
            cpu.is_apple2c() && rom_value == 0x03,
            |_| {
                initialize_apple_system(cpu, APPLE2C3_ROM, 0xc000, true);
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //c Rom 04",
            "",
            cpu.is_apple2c() && rom_value == 0x04,
            |_| {
                initialize_apple_system(cpu, APPLE2C4_ROM, 0xc000, true);
                change_model(shared);
                cpu.halt_cpu();
            },
        );

        build_toggle_menu_item(
            ui,
            "Apple //c Platinum",
            "",
            cpu.is_apple2c() && rom_value == 0x05,
            |_| {
                initialize_apple_system(cpu, APPLE2CP_ROM, 0xc000, true);
                change_model(shared);
                cpu.halt_cpu();
            },
        );
    });
}

// Marks the emulator for a model change on the next halt
fn change_model(shared: &EmuShared) {
    shared.model_changed.store(true, Ordering::Release);
    shared.reload_cpu.store(true, Ordering::Release);
}

fn prepare_input_menu(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    // Deferred so the (potentially blocking) clipboard read happens after the
    // `cpu` guard inside the menu closure is dropped, per the EmuShared
    // invariants.
    let mut paste_requested = false;
    ui.menu("Input", || {
        let cpu = &mut shared.cpu.lock_unpoisoned();
        let fast_disk = !cpu.bus.disk.get_disable_fast_disk();
        build_toggle_menu_item(ui, "Fast Disk", "F5", fast_disk, |new_state| {
            cpu.bus.disk.set_disable_fast_disk(!new_state);
        });

        ui.text("Weakbit");
        ui.same_line();
        let width = ui.push_item_width(-1.0);
        let mut weakbit = cpu.bus.disk.get_random_one_rate();
        ui.slider_config("##Weakbit", 0.0, 1.0)
            .flags(SliderFlags::ALWAYS_CLAMP)
            .build(&mut weakbit);
        width.end();
        cpu.bus.disk.set_random_one_rate(weakbit);

        ui.separator();

        if ui
            .menu_item_config("Soft Reset")
            .shortcut("Ctrl-F12")
            .build()
        {
            cpu.interrupt_reset();
        }

        let is_apple2e = cpu.is_apple2e();
        if ui
            .menu_item_config("Hard Reset")
            .shortcut("Ctrl-Alt-F12")
            .enabled(is_apple2e)
            .build()
        {
            cpu.bus.pushbutton_latch[0] = 0x80;
            cpu.reset();
        }

        if ui
            .menu_item_config("Paste from Clipboard")
            .shortcut("Shift-Insert")
            .build()
        {
            paste_requested = true;
        }

        ui.separator();

        build_toggle_menu_item(ui, "Joystick", "F4", cpu.bus.joystick_flag, |new_state| {
            cpu.bus.set_joystick(new_state);
        });

        build_toggle_menu_item(
            ui,
            "Joystick Jitter",
            "F8",
            cpu.bus.joystick_jitter,
            |new_state| {
                cpu.bus.joystick_jitter = new_state;
            },
        );

        build_enable_toggle_menu_item(
            ui,
            "Joyport Emulation",
            "",
            !cpu.is_apple2c(),
            cpu.bus.joyport_enable,
            |new_state| {
                cpu.bus.set_joyport(new_state);
            },
        );

        ui.separator();
        if ui
            .menu_item_config("Mount Tape")
            .shortcut("Ctrl-F8")
            .build()
        {
            state.file_dialog = OpenFileDialog::Tape;
        }

        if ui
            .menu_item_config("Eject Tape")
            .shortcut("Ctrl-F9")
            .build()
        {
            cpu.bus.audio.eject_tape();
        }
    });

    // Deferred clipboard read (see `paste_requested`): the `cpu` guard held by
    // the menu closure above is released once `ui.menu` returns, so the
    // potentially blocking clipboard access happens with no `cpu` lock held.
    if paste_requested {
        let clipboard = state.video_subsystem.clipboard();
        if let Ok(text) = clipboard.clipboard_text() {
            let mut clipboard_text = shared.clipboard_text.lock_unpoisoned();
            *clipboard_text = text.replace('\n', "");
            shared.clipboard_pending.store(true, Ordering::Release);
        }
    }
}

fn prepare_menu_for_disk(ui: &imgui::Ui, state: &mut EmulatorState, shared: &EmuShared) {
    ui.menu("Disk Drive 1", || {
        if ui.menu_item_config("Open").shortcut("F1").build() {
            state.file_dialog = OpenFileDialog::Disk(0);
        }
        if ui.menu_item_config("Eject").shortcut("Ctrl-F1").build() {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            eject_disk(cpu, 0);
        }
    });

    ui.menu("Disk Drive 2", || {
        if ui.menu_item_config("Open").shortcut("F2").build() {
            state.file_dialog = OpenFileDialog::Disk(1);
        }
        if ui.menu_item_config("Eject").shortcut("Ctrl-F2").build() {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            eject_disk(cpu, 1);
        }
    });

    ui.menu("Hard Drive 1", || {
        if ui.menu_item_config("Open").shortcut("F10").build() {
            state.file_dialog = OpenFileDialog::HardDisk(0);
        }
        if ui.menu_item_config("Eject").shortcut("Ctrl-F10").build() {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            eject_harddisk(cpu, 0);
        }
    });

    ui.menu("Hard Drive 2", || {
        if ui.menu_item_config("Open").shortcut("F11").build() {
            state.file_dialog = OpenFileDialog::HardDisk(1);
        }
        if ui.menu_item_config("Eject").shortcut("Ctrl-F11").build() {
            let cpu = &mut shared.cpu.lock_unpoisoned();
            eject_harddisk(cpu, 1);
        }
    });
}

// Rendered from the `serialization`-gated part of the System menu.
#[cfg(feature = "serialization")]
fn prepare_menu_for_state_management(
    ui: &imgui::Ui,
    state: &mut EmulatorState,
    shared: &EmuShared,
) {
    if ui
        .menu_item_config("Load State")
        .shortcut("Ctrl-F4")
        .build()
    {
        // Deferred: spawned from `app_iterate` on a worker thread before any
        // `cpu` guard is taken, and the file is picked and deserialized before
        // the emulator is halted, so video and audio keep running while the
        // dialog is open.
        state.file_dialog = OpenFileDialog::LoadState;
    }
    if ui
        .menu_item_config("Save State")
        .shortcut("Ctrl-F3")
        .build()
    {
        // Snapshot the state now (short `cpu` lock; no guard is held in this
        // scope) and hand it to the dialog request: the worker thread only
        // shows the dialog and writes the file.
        if let Some(state_yaml) = serialize_state(shared) {
            state.file_dialog = OpenFileDialog::SaveState(state_yaml);
        }
    }
}

fn get_slot_settings(cpu: &CPU) -> Vec<usize> {
    let mut selected = vec![0; 9];

    let mut mockingboard_id = 0;
    let mut saturn_id = 0;

    let iodevice_items: Vec<_> = IODevice::iter().collect();

    for (i, &item) in iodevice_items.iter().enumerate() {
        match item {
            IODevice::Mockingboard(_) => {
                mockingboard_id = i;
            }
            IODevice::Saturn(_) => {
                saturn_id = i;
            }
            _ => {}
        };
    }

    // If it is not apple 2e and above, include slot 0
    if !cpu.is_apple2e() {
        let saturn_flag = cpu.bus.mem.get_saturn_flag() as usize;
        selected[0] = saturn_flag;
    }

    for (i, item) in selected.iter_mut().enumerate().take(8).skip(1) {
        let slot_value = cpu.bus.io_slot[i];
        *item = match slot_value {
            IODevice::Mockingboard(_) => mockingboard_id,
            IODevice::Saturn(_) => saturn_id,
            _ => iodevice_items
                .iter()
                .position(|&x| x == slot_value)
                .unwrap_or(0),
        };
    }

    if cpu.is_apple2e() {
        let auxtype_items: Vec<_> = AuxType::iter().collect();
        let auxtype = &cpu.bus.mem.aux_type;
        let index = auxtype_items.iter().position(|i| i == auxtype).unwrap_or(0);
        selected[8] = index;
    }

    selected
}

fn update_settings(cpu: &mut CPU, settings: &[usize]) -> bool {
    let mut mockingboard_count = 0;
    let mut hard_disk_count = 0;
    let mut disk_drive_count = 0;
    let mut saturn_count = 0;
    let mut passport_count = 0;

    let iodevice_items: Vec<_> = IODevice::iter().collect();

    // If it is not apple 2e and above, include slot 0
    if !cpu.is_apple2e() {
        let saturn_flag = settings[0] != 0;
        cpu.bus.mem.set_saturn_memory(saturn_flag);
    }

    // Check for disk, hard disk, mockingboard, and Passport validity.
    // Only two mockingboards, one disk drive, one hard disk, and one Passport
    // card are allowed.
    for &device_index in &settings[1..8] {
        let device = iodevice_items[device_index];
        match device {
            IODevice::Mockingboard(_) => {
                if mockingboard_count >= 2 {
                    return false;
                }
                mockingboard_count += 1;
            }

            IODevice::Disk | IODevice::Disk13 => {
                if disk_drive_count >= 1 {
                    return false;
                }
                disk_drive_count += 1;
            }

            IODevice::HardDisk => {
                if hard_disk_count >= 1 {
                    return false;
                }
                hard_disk_count += 1;
            }

            IODevice::Passport => {
                if passport_count >= 1 {
                    return false;
                }
                passport_count += 1;
            }

            _ => {}
        }
    }

    // Update mockingboard audio buffers
    let audio = &mut cpu.bus.audio;
    audio.mboard.clear();
    for _ in 0..mockingboard_count {
        audio.mboard.push(Mockingboard::new());
    }

    mockingboard_count = 0;

    for (i, &setting) in settings.iter().enumerate().take(8).skip(1) {
        let slot_value = iodevice_items
            .get(setting)
            .copied()
            .unwrap_or(IODevice::None);
        cpu.bus.io_slot[i] = slot_value;
        if let IODevice::Mockingboard(_) = slot_value {
            cpu.bus.io_slot[i] = IODevice::Mockingboard(mockingboard_count);
            mockingboard_count += 1
        }
        if let IODevice::Saturn(_) = slot_value {
            cpu.bus.io_slot[i] = IODevice::Saturn(saturn_count);
            cpu.bus.mem.init_saturn_memory(saturn_count as usize + 1);
            saturn_count += 1
        }
        cpu.bus.register_device(cpu.bus.io_slot[i], i);
    }

    if cpu.is_apple2e() {
        let auxtype_items: Vec<_> = AuxType::iter().collect();
        let auxtype = auxtype_items[settings[8]];
        cpu.bus.mem.set_aux_size(0);
        cpu.bus.mem.aux_type = auxtype;
        if auxtype == AuxType::RW3 {
            cpu.bus.mem.set_aux_size(16);
        }
        if auxtype == AuxType::Empty {
            cpu.bus.video.enable_video_80col(false);
        }
        cpu.bus.video.disable_aux = cpu.bus.mem.aux_type == AuxType::Empty;
    }

    true
}

fn prepare_settings(shared: &EmuShared, ui: &imgui::Ui, state: &mut EmulatorState) {
    let selected = &mut state.current_settings;
    let prev_selected = &mut state.prev_settings;

    let mut is_open = true;
    let _ = ui
        .modal_popup_config("Settings##settings")
        .flags(imgui::WindowFlags::NO_SAVED_SETTINGS | imgui::WindowFlags::ALWAYS_AUTO_RESIZE)
        .opened(&mut is_open)
        .build(|| {
            // The lock is taken only here: `build` does not run the closure
            // while the popup is closed, so the settings window no longer
            // interrupts the emulator thread once per frame.
            let mut cpu = shared.cpu.lock_unpoisoned();
            if !cpu.is_apple2e() {
                let item = &mut selected[0];
                let items = ["Language Card", "Saturn"];
                ui.align_text_to_frame_padding();
                ui.text(format!("Slot {:3}:", 0));
                ui.same_line();
                ui.set_next_item_width(250.0);
                ui.combo_simple_string("##slot_0", item, &items);
            }

            let items: Vec<&str> = IODevice::iter().map(|item| item.into()).collect();
            let item_obj: Vec<IODevice> = IODevice::iter().map(|item| item.into()).collect();
            for (i, item) in selected.iter_mut().enumerate().skip(1).take(7) {
                ui.align_text_to_frame_padding();
                ui.text(format!("Slot {i:3}:"));
                ui.same_line();
                ui.set_next_item_width(250.0);
                ui.combo_simple_string(format!("##slot_{i}"), item, &items);

                // Show a settings button for cards that have their own dialog
                // (Passport MIDI, Uthernet2), otherwise reserve the same
                // space for alignment
                let device_index = *item;
                let device_name = if device_index < items.len() {
                    item_obj[device_index]
                } else {
                    IODevice::None
                };

                if device_name == IODevice::Passport {
                    ui.same_line();
                    if ui.small_button(format!("...##passport_settings_{i}")) {
                        // Open as a child of the Settings modal: this runs in
                        // the Settings popup's ID context, so the popup stacks
                        // on top of Settings instead of replacing it.
                        ui.open_popup("Passport MIDI Settings");
                    }
                } else if device_name == IODevice::Uthernet2 {
                    #[cfg(feature = "pcap")]
                    {
                        ui.same_line();
                        if ui.small_button(format!("...##uthernet_settings_{i}")) {
                            // Cache the interface list and remember the configured
                            // selection at open time (the card is behind the CPU
                            // lock held by this closure).
                            let current = cpu.bus.uthernet2.get_interface();
                            let ifaces = cpu.bus.uthernet2.list_interfaces();
                            state.network.selected =
                                current.and_then(|name| ifaces.iter().position(|s| *s == name));
                            state.network.interfaces_cached = ifaces;
                            // Same ID context as the MIDI dialog: a child of the
                            // Settings popup, not a replacement for it.
                            ui.open_popup("Uthernet2 Settings");
                        }
                    }
                    #[cfg(not(feature = "pcap"))]
                    {
                        ui.same_line();
                        ui.dummy([30.0, 0.0]);
                    }
                } else {
                    ui.same_line();
                    ui.dummy([30.0, 0.0]);
                }
            }

            if cpu.is_apple2e() {
                let items: Vec<&str> = AuxType::iter().map(|item| item.into()).collect();
                let item = &mut selected[8];
                ui.align_text_to_frame_padding();
                ui.text("Slot Aux:");
                ui.same_line();
                ui.set_next_item_width(250.0);
                ui.combo_simple_string("##aux_type", item, &items);
            }

            let content_region_max_x = ui.content_region_avail()[0];
            let indentation = content_region_max_x * 0.5;

            // Set the cursor position before drawing the button
            ui.set_cursor_pos([
                indentation - ui.current_font_size() * 2.0,
                ui.cursor_pos()[1],
            ]);

            // Child MIDI dialog. It must be opened AND begun inside this
            // closure (the Settings popup's ID context): opening it at the
            // root level would make ImGui close Settings to make room for it.
            let midi_dialog_open =
                prepare_passport_midi_settings(shared, ui, selected, &mut state.midi);

            #[cfg(feature = "pcap")]
            let network_dialog_open =
                prepare_uthernet2_settings(ui, &mut cpu.bus.uthernet2, &mut state.network);

            #[cfg(not(feature = "pcap"))]
            let network_dialog_open = false;

            // Escape only closes Settings when a child dialog isn't showing;
            // otherwise it is handled by the child (which returns to Settings).
            if ui.is_key_pressed(imgui::Key::Escape) && !midi_dialog_open && !network_dialog_open {
                *selected = prev_selected.clone();
                ui.close_current_popup();
            }

            if ui.button("Ok") {
                // Check if Passport is configured in any slot
                let iodevice_items: Vec<&str> = IODevice::iter().map(|item| item.into()).collect();
                let passport_configured = selected.iter().skip(1).take(7).any(|&idx| {
                    idx < iodevice_items.len() && iodevice_items[idx] == "Passport MIDI"
                });

                if update_settings(&mut cpu, selected) {
                    *prev_selected = selected.clone();
                }

                // Apply the MIDI port selection. Passport not configured means
                // "Disconnected" on both sides. The emulator thread owns the
                // bridge and does the actual (re)connecting when it picks the
                // command up, so there is no native MIDI call - and no reason
                // to drop the CPU lock - on this thread.
                if !passport_configured {
                    state.midi.input_port = None;
                    state.midi.output_port = None;
                }
                let _ = shared.midi_cmd.send(MidiCommand::Connect {
                    input: state.midi.input_port,
                    output: state.midi.output_port,
                });
                ui.close_current_popup();
            }

            ui.same_line();

            if ui.button("Cancel") {
                *selected = prev_selected.clone();
                // Restore MIDI port selections to what is actually connected
                // (published by the emulator thread when it applied the last
                // command).
                let input = shared.midi_connected_input.load(Ordering::Relaxed);
                state.midi.input_port = (input != usize::MAX).then_some(input);
                let output = shared.midi_connected_output.load(Ordering::Relaxed);
                state.midi.output_port = (output != usize::MAX).then_some(output);
                ui.close_current_popup();
            }
        });
}

/// Begin the Passport MIDI settings popup. Must be called from inside the
/// Settings modal's build closure so the popup nests as a child of Settings
/// (same ID context for `open_popup` and this `Begin`), otherwise ImGui would
/// close the Settings popup when opening this one.
///
/// Returns true while the popup is showing (so the parent can leave Escape
/// handling to it).
fn prepare_passport_midi_settings(
    shared: &EmuShared,
    ui: &imgui::Ui,
    current_settings: &[usize],
    midi: &mut MidiState,
) -> bool {
    let mut is_open = true;

    let shown = ui
        .modal_popup_config("Passport MIDI Settings")
        .flags(
            imgui::WindowFlags::NO_RESIZE
                | imgui::WindowFlags::NO_SAVED_SETTINGS
                | imgui::WindowFlags::ALWAYS_AUTO_RESIZE,
        )
        .opened(&mut is_open)
        .build(|| {
            // The port names were captured when the bridge was built on the
            // main thread; the bridge itself belongs to the emulator thread
            // and is never locked from here.

            // Use one measured x-position for both combo boxes instead of
            // padding the labels with spaces. This keeps them aligned when
            // the font scale changes.
            const ITEM_SPACING_X: f32 = 11.0;
            let midi_combo_x =
                ui.cursor_pos()[0] + ui.calc_text_size("MIDI Out:")[0] + ITEM_SPACING_X;

            // Input port selection
            let input_items: Vec<&str> = std::iter::once("Disconnected")
                .chain(midi.input_ports_cached.iter().map(|s| s.as_str()))
                .collect();
            let mut input_idx = midi.input_port.map(|i| i + 1).unwrap_or(0);
            ui.align_text_to_frame_padding();
            ui.text("MIDI In:");
            ui.same_line_with_pos(midi_combo_x);
            ui.set_next_item_width(250.0);
            if ui.combo_simple_string("##passport_midi_in", &mut input_idx, &input_items) {
                midi.input_port = if input_idx == 0 {
                    None
                } else {
                    Some(input_idx - 1)
                };
            }

            // Output port selection
            let output_items: Vec<&str> = std::iter::once("Disconnected")
                .chain(midi.output_ports_cached.iter().map(|s| s.as_str()))
                .collect();
            let mut output_idx = midi.output_port.map(|i| i + 1).unwrap_or(0);
            ui.align_text_to_frame_padding();
            ui.text("MIDI Out:");
            ui.same_line_with_pos(midi_combo_x);
            ui.set_next_item_width(250.0);
            if ui.combo_simple_string("##passport_midi_out", &mut output_idx, &output_items) {
                midi.output_port = if output_idx == 0 {
                    None
                } else {
                    Some(output_idx - 1)
                };
            }

            // MIDI connection status
            ui.separator();
            ui.text("MIDI Status:");
            // Published by the emulator thread; plain atomic loads, no lock.
            let in_connected = shared.midi_in_connected.load(Ordering::Relaxed);
            let out_connected = shared.midi_out_connected.load(Ordering::Relaxed);
            ui.align_text_to_frame_padding();
            ui.text("Input: ");
            ui.same_line();
            if in_connected {
                ui.text_colored([0.0, 1.0, 0.0, 1.0], "Connected");
            } else {
                ui.text_colored([1.0, 0.0, 0.0, 1.0], "Disconnected");
            }
            ui.align_text_to_frame_padding();
            ui.text("Output:");
            ui.same_line();
            if out_connected {
                ui.text_colored([0.0, 1.0, 0.0, 1.0], "Connected");
            } else {
                ui.text_colored([1.0, 0.0, 0.0, 1.0], "Disconnected");
            }

            ui.separator();

            let content_region_max_x = ui.content_region_avail()[0];
            let indentation = content_region_max_x * 0.5;

            // Set the cursor position before drawing the button
            ui.set_cursor_pos([
                indentation - ui.current_font_size() * 2.0,
                ui.cursor_pos()[1],
            ]);

            if ui.is_key_pressed(imgui::Key::Escape) {
                ui.close_current_popup();
            }

            if ui.button("OK") {
                // Check if Passport is configured in any slot
                let iodevice_items: Vec<IODevice> =
                    IODevice::iter().map(|item| item.into()).collect();
                let passport_configured = current_settings.iter().skip(1).take(7).any(|&idx| {
                    idx < iodevice_items.len() && iodevice_items[idx] == IODevice::Passport
                });

                // Hand the selection to the emulator thread, which owns the
                // bridge and does the actual (re)connecting. No native MIDI
                // call happens here, so it does not matter that the Settings
                // closure still holds the CPU lock.
                if !passport_configured {
                    midi.input_port = None;
                    midi.output_port = None;
                }
                let _ = shared.midi_cmd.send(MidiCommand::Connect {
                    input: midi.input_port,
                    output: midi.output_port,
                });
                ui.close_current_popup();
            }

            ui.same_line();

            if ui.button("Cancel") {
                // Restore MIDI port selections to what is actually connected
                // (published by the emulator thread when it applied the last
                // command).
                let input = shared.midi_connected_input.load(Ordering::Relaxed);
                midi.input_port = (input != usize::MAX).then_some(input);
                let output = shared.midi_connected_output.load(Ordering::Relaxed);
                midi.output_port = (output != usize::MAX).then_some(output);
                ui.close_current_popup();
            }
        })
        .is_some();
    shown
}

/// Begin the Uthernet2 network-interface popup. Like the Passport MIDI
/// dialog it must be called from inside the Settings modal's build closure
/// so it nests as a child of Settings (same ID context for `open_popup` and
/// this `Begin`), otherwise ImGui would close Settings when opening it.
///
/// Returns true while the popup is showing (so the parent can leave Escape
/// handling to it).
#[cfg(feature = "pcap")]
fn prepare_uthernet2_settings(
    ui: &imgui::Ui,
    uthernet: &mut Uthernet2,
    network: &mut NetworkState,
) -> bool {
    let mut is_open = true;

    ui.modal_popup_config("Uthernet2 Settings")
        .flags(imgui::WindowFlags::NO_SAVED_SETTINGS | imgui::WindowFlags::ALWAYS_AUTO_RESIZE)
        .opened(&mut is_open)
        .build(|| {
            ui.align_text_to_frame_padding();
            ui.text("Interface:");
            ui.same_line();
            ui.set_next_item_width(250.0);
            let mut idx = network.selected.map(|i| i + 1).unwrap_or(0);
            let items: Vec<&str> = std::iter::once("Default")
                .chain(network.interfaces_cached.iter().map(|s| s.as_str()))
                .collect();
            if ui.combo_simple_string("##uthernet_interface", &mut idx, &items) {
                network.selected = if idx == 0 { None } else { Some(idx - 1) };
            }
            if network.interfaces_cached.is_empty() {
                ui.text_disabled("(no network interfaces found)");
            }

            ui.separator();

            let content_region_max_x = ui.content_region_avail()[0];
            let indentation = content_region_max_x * 0.5;

            // Set the cursor position before drawing the buttons
            ui.set_cursor_pos([
                indentation - ui.current_font_size() * 2.0,
                ui.cursor_pos()[1],
            ]);

            if ui.is_key_pressed(imgui::Key::Escape) {
                // Discard the pending selection.
                restore_network_selection(uthernet, network);
                ui.close_current_popup();
            }

            if ui.button("OK") {
                match network.selected {
                    Some(i) if i < network.interfaces_cached.len() => {
                        uthernet.set_interface(network.interfaces_cached[i].clone());
                    }
                    _ => uthernet.clear_interface(),
                }
                ui.close_current_popup();
            }

            ui.same_line();

            if ui.button("Cancel") {
                restore_network_selection(uthernet, network);
                ui.close_current_popup();
            }
        })
        .is_some()
}

/// Reset the pending interface selection to what the card actually has.
#[cfg(feature = "pcap")]
fn restore_network_selection(uthernet: &Uthernet2, network: &mut NetworkState) {
    let current = uthernet.get_interface();
    network.selected =
        current.and_then(|name| network.interfaces_cached.iter().position(|s| *s == name));
}

fn prepare_statusbar(
    ui: &imgui::Ui,
    state: &EmulatorState,
    shared: &EmuShared,
    width: u32,
    height: u32,
) {
    const PADDING_X: f32 = 13.0;
    const PADDING_Y: f32 = 2.0;
    let style_token = ui.push_style_var(StyleVar::WindowMinSize([
        width as f32,
        state.video.menu_bar_height,
    ]));
    let pad_token = ui.push_style_var(StyleVar::WindowPadding([PADDING_X, PADDING_Y]));
    ui.window("##StatusBar")
        .position(
            [0.0, height as f32 - state.video.menu_bar_height],
            imgui::Condition::Always,
        ) // Position at bottom
        .flags(
            imgui::WindowFlags::NO_DECORATION
                | imgui::WindowFlags::NO_MOVE
                | imgui::WindowFlags::NO_RESIZE
                | imgui::WindowFlags::NO_SAVED_SETTINGS
                | imgui::WindowFlags::NO_BRING_TO_FRONT_ON_FOCUS
                | imgui::WindowFlags::NO_NAV_FOCUS
                | imgui::WindowFlags::NO_DOCKING,
        )
        .build(|| {
            // Render your status bar content here
            let version_text = STATUS_VERSION_TEXT.get_or_init(|| {
                format!(
                    "emu6502 v{} - SDL3 {} ImGui {}",
                    VERSION,
                    sdl3::version::version(),
                    imgui::dear_imgui_version()
                )
            });

            let estimated_mhz = f32::from_bits(shared.stats.estimated_mhz.load(Ordering::Relaxed));
            let fps = f32::from_bits(shared.stats.fps.load(Ordering::Relaxed));
            let track_info = shared.stats.track_info.load(Ordering::Relaxed);

            ui.text(version_text);
            ui.same_line();
            ui.text(format!("FPS: {:.2}", fps));
            ui.same_line();
            ui.text(format!("MHz: {:.3}", estimated_mhz));

            ui.same_line();
            ui.text(format!(
                "T:{:02}.{:02}",
                track_info / 4,
                track_info % 4 * 25
            ));
        });
    pad_token.pop();
    style_token.pop();
}

fn update_video_state(cpu: &mut CPU, pacing: &Pacing) {
    let video_50hz = cpu.bus.video.is_video_50hz();
    if video_50hz {
        pacing
            .cpu_cycles
            .store(CPU_CYCLES_PER_FRAME_50HZ, Ordering::Relaxed);
        pacing.cpu_period.store(19_968, Ordering::Relaxed);
        pacing
            .cpu_mhz
            .store(1015625.0_f32.to_bits(), Ordering::Relaxed);
        pacing
            .audio_sample_size
            .store(AUDIO_SAMPLE_SIZE_50HZ, Ordering::Relaxed);
    } else {
        pacing
            .cpu_cycles
            .store(CPU_CYCLES_PER_FRAME_60HZ, Ordering::Relaxed);
        pacing.cpu_period.store(16_688, Ordering::Relaxed);
        pacing
            .cpu_mhz
            .store(1020484.0_f32.to_bits(), Ordering::Relaxed);
        pacing
            .audio_sample_size
            .store(AUDIO_SAMPLE_SIZE, Ordering::Relaxed);
    }

    // Update speed_index
    let cpu_period = pacing.cpu_period.load(Ordering::Relaxed);
    let speed_index = pacing.speed_index.load(Ordering::Relaxed);
    let speed = SPEED.get(speed_index).copied().unwrap_or(SPEED_FACTOR);
    pacing
        .adj_cpu_ms_us
        .store(cpu_period * SPEED_FACTOR / speed, Ordering::Relaxed);

    cpu.bus.audio.update_cycles(video_50hz);
}

fn initialize_apple_system(cpu: &mut CPU, rom_image: &[u8], offset: u16, extended_rom: bool) {
    if !extended_rom {
        // Initialize 0xc000 to 0xcfff to zero
        for i in 0xc000..=0xcfff {
            cpu.bus.mem.cpu_memory[i] = 0;
            cpu.bus.mem.alt_cpu_memory[i] = 0;
        }
        cpu.load(rom_image, offset);
    } else {
        cpu.load(&rom_image[0..0x4000], 0xc000);
        cpu.bus.mem.rom_bank = true;
        cpu.load(&rom_image[0x4000..], 0xc000);
        cpu.bus.mem.rom_bank = false;
    }
}
