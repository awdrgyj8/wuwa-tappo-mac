use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager};

// Every native event becomes one WKWebView evaluateJavaScript. While macOS reports
// the desktop window as occluded, WebKit raises the WebContent process to the
// foreground for each script and drops it again afterwards, so each delivery costs
// RunningBoard, WindowServer and logd work. Raw mouse movement (60-1000 Hz) is
// therefore coalesced to the latest position and paced by what it can affect.
const DRAG_MOVE_INTERVAL: Duration = Duration::from_millis(16);
const NEAR_MOVE_INTERVAL: Duration = Duration::from_millis(33);
const IDLE_MOVE_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InputStatus {
    pub granted: bool,
    pub running: bool,
    pub error: Option<String>,
}

fn input_status_snapshot(
    granted: bool,
    worker_running: bool,
    tap_enabled: bool,
    recorded_error: Option<String>,
) -> InputStatus {
    let running = granted && worker_running && tap_enabled;
    let error = if !granted {
        Some(
            if worker_running {
                "input_monitoring_permission_revoked"
            } else {
                "input_monitoring_permission_required"
            }
            .into(),
        )
    } else if running {
        None
    } else if worker_running && !tap_enabled {
        Some("input_event_tap_disabled".into())
    } else {
        match recorded_error.as_deref() {
            Some(
                "input_monitoring_permission_required" | "input_monitoring_permission_revoked",
            ) => Some("input_access_granted_waiting_for_resume".into()),
            Some(_) => recorded_error,
            None => Some("input_monitor_not_running".into()),
        }
    };
    InputStatus {
        granted,
        running,
        error,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct MousePosition {
    pub x: f64,
    pub y: f64,
    #[serde(rename = "memberId", skip_serializing_if = "Option::is_none")]
    pub member_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct MouseButton {
    button: &'static str,
    action: &'static str,
    #[serde(rename = "memberId", skip_serializing_if = "Option::is_none")]
    member_id: Option<u64>,
}

const CONCEALED_POSITION: MousePosition = MousePosition {
    x: -1.0e7,
    y: -1.0e7,
    member_id: None,
};

type MemberResolver = Arc<dyn Fn(f64, f64) -> Option<u64> + Send + Sync>;
type AuxiliaryHitTest = Arc<dyn Fn(f64, f64) -> bool + Send + Sync>;
type InteractiveHitTest = Arc<dyn Fn(f64, f64) -> bool + Send + Sync>;
type CursorObserver = Arc<dyn Fn(f64, f64) + Send + Sync>;

struct MonitorState {
    running: AtomicBool,
    stop: AtomicBool,
    scale: AtomicU64,
    window_listener_installed: AtomicBool,
    concealed: AtomicBool,
    run_loop: Mutex<usize>,
    event_tap: Mutex<usize>,
    error: Mutex<Option<String>>,
    member_resolver: Mutex<Option<MemberResolver>>,
    auxiliary_hit_test: Mutex<Option<AuxiliaryHitTest>>,
    interactive_hit_test: Mutex<Option<InteractiveHitTest>>,
    cursor_observer: Mutex<Option<CursorObserver>>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            scale: AtomicU64::new(1.0f64.to_bits()),
            window_listener_installed: AtomicBool::new(false),
            concealed: AtomicBool::new(false),
            run_loop: Mutex::new(0),
            event_tap: Mutex::new(0),
            error: Mutex::new(None),
            member_resolver: Mutex::new(None),
            auxiliary_hit_test: Mutex::new(None),
            interactive_hit_test: Mutex::new(None),
            cursor_observer: Mutex::new(None),
        }
    }

    fn error(&self, message: String) {
        if let Ok(mut error) = self.error.lock() {
            *error = Some(message);
        }
    }

    fn status(&self) -> InputStatus {
        let granted = unsafe { CGPreflightListenEventAccess() };
        let worker_running = self.running.load(Ordering::Acquire);
        let mut recorded_error = match self.error.lock() {
            Ok(error) => error.clone(),
            Err(_) => Some("input_status_lock_poisoned".into()),
        };
        let tap_enabled = match self.event_tap.lock() {
            Ok(tap) => *tap != 0 && unsafe { CGEventTapIsEnabled(*tap as *mut c_void) },
            Err(_) => {
                recorded_error = Some("input_event_tap_lock_poisoned".into());
                false
            }
        };
        input_status_snapshot(granted, worker_running, tap_enabled, recorded_error)
    }

    fn wake_and_stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(run_loop) = self.run_loop.lock() {
            if *run_loop != 0 {
                // The worker retains this run loop while its pointer is in the mutex.
                unsafe {
                    CFRunLoopStop(*run_loop as *mut c_void);
                    CFRunLoopWakeUp(*run_loop as *mut c_void);
                }
            }
        }
    }
}

pub struct InputMonitor {
    state: Arc<MonitorState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for InputMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl InputMonitor {
    pub fn new() -> Self {
        Self {
            state: Arc::new(MonitorState::new()),
            worker: Mutex::new(None),
        }
    }

    pub fn set_member_resolver<F>(&self, resolver: F) -> Result<(), String>
    where
        F: Fn(f64, f64) -> Option<u64> + Send + Sync + 'static,
    {
        *self
            .state
            .member_resolver
            .lock()
            .map_err(|_| "input_router_lock_poisoned")? = Some(Arc::new(resolver));
        Ok(())
    }

    pub fn set_auxiliary_hit_test<F>(&self, hit_test: F) -> Result<(), String>
    where
        F: Fn(f64, f64) -> bool + Send + Sync + 'static,
    {
        *self
            .state
            .auxiliary_hit_test
            .lock()
            .map_err(|_| "input_auxiliary_hit_test_lock_poisoned")? = Some(Arc::new(hit_test));
        Ok(())
    }

    /// Main-window physical coordinates near interactive pet or dock content.
    pub fn set_interactive_hit_test<F>(&self, hit_test: F) -> Result<(), String>
    where
        F: Fn(f64, f64) -> bool + Send + Sync + 'static,
    {
        *self
            .state
            .interactive_hit_test
            .lock()
            .map_err(|_| "input_interactive_hit_test_lock_poisoned")? = Some(Arc::new(hit_test));
        Ok(())
    }

    /// Receives every raw cursor location (global logical points) before pacing.
    pub fn set_cursor_observer<F>(&self, observer: F) -> Result<(), String>
    where
        F: Fn(f64, f64) + Send + Sync + 'static,
    {
        *self
            .state
            .cursor_observer
            .lock()
            .map_err(|_| "input_cursor_observer_lock_poisoned")? = Some(Arc::new(observer));
        Ok(())
    }

    pub fn set_concealed(&self, concealed: bool) {
        self.state.concealed.store(concealed, Ordering::Release);
    }

    pub fn status(&self) -> InputStatus {
        self.state.status()
    }

    pub fn start(&self, app: AppHandle) -> Result<InputStatus, String> {
        let result = self.start_inner(app.clone());
        if let Err(error) = &result {
            self.state.error(error.clone());
        }
        let status = self.emit_status(&app)?;
        result.map(|_| status)
    }

    fn start_inner(&self, app: AppHandle) -> Result<InputStatus, String> {
        let mut worker = self
            .worker
            .lock()
            .map_err(|_| "input_worker_lock_poisoned")?;
        if self.status().running {
            return Ok(self.status());
        }
        if let Some(previous) = worker.take() {
            self.state.wake_and_stop();
            previous.join().map_err(|_| "input_worker_panicked")?;
        }
        if !unsafe { CGPreflightListenEventAccess() } {
            self.state
                .error("input_monitoring_permission_required".into());
            return Ok(self.status());
        }
        let window = app
            .get_webview_window("main")
            .ok_or("main_window_missing")?;
        let scale = window
            .scale_factor()
            .map_err(|error| format!("input_window_scale_failed: {error}"))?;
        self.state.scale.store(scale.to_bits(), Ordering::Release);
        if !self
            .state
            .window_listener_installed
            .swap(true, Ordering::AcqRel)
        {
            let state = self.state.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::ScaleFactorChanged { scale_factor, .. } = event {
                    state.scale.store(scale_factor.to_bits(), Ordering::Release);
                }
            });
        }
        self.state.stop.store(false, Ordering::Release);
        *self
            .state
            .error
            .lock()
            .map_err(|_| "input_status_lock_poisoned")? = None;
        let state = self.state.clone();
        let worker_app = app.clone();
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        *worker = Some(
            thread::Builder::new()
                .name("wuwatappo-input".into())
                .spawn(move || {
                    run_monitor(worker_app, state, ready_sender);
                })
                .map_err(|error| format!("input_worker_spawn_failed: {error}"))?,
        );
        let initialized = ready_receiver
            .recv()
            .map_err(|_| "input_worker_initialization_failed")?;
        initialized.map(|()| self.status())
    }

    fn emit_status(&self, app: &AppHandle) -> Result<InputStatus, String> {
        let status = self.status();
        app.emit("mac-input-status", &status)
            .map_err(|error| format!("input_status_delivery_failed: {error}"))?;
        Ok(status)
    }

    pub fn stop(&self) -> Result<(), String> {
        let mut worker = self
            .worker
            .lock()
            .map_err(|_| "input_worker_lock_poisoned")?;
        self.state.wake_and_stop();
        if let Some(worker) = worker.take() {
            worker.join().map_err(|_| "input_worker_panicked")?;
        }
        Ok(())
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            self.state.error(error);
        }
    }
}

pub fn start(app: AppHandle) -> Result<InputStatus, String> {
    let monitor = app.state::<InputMonitor>();
    monitor.start(app.clone())
}

// Polled by the main window; the permission preflight need not occupy the main thread.
#[tauri::command(async)]
pub fn get_input_status(app: AppHandle) -> InputStatus {
    app.state::<InputMonitor>().status()
}

#[tauri::command]
pub fn resume_input_monitor(app: AppHandle) -> Result<InputStatus, String> {
    // Recheck existing permission only; this path never requests access.
    start(app)
}

#[tauri::command]
pub fn request_input_access(app: AppHandle) -> Result<InputStatus, String> {
    // This is the only permission-requesting path, invoked by an explicit app action.
    if !unsafe { CGPreflightListenEventAccess() } {
        unsafe {
            CGRequestListenEventAccess();
        }
    }
    start(app)
}

#[derive(Debug)]
enum NativeInput {
    Key {
        key: String,
        pressed: bool,
    },
    Move(Point),
    Button {
        point: Point,
        button: &'static str,
        pressed: bool,
    },
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Point {
    x: f64,
    y: f64,
}

struct TapContext {
    sender: mpsc::Sender<NativeInput>,
    state: Arc<MonitorState>,
    tap: *mut c_void,
    pressed: BTreeSet<u16>,
}

impl TapContext {
    fn send(&self, event: NativeInput) {
        if self.sender.send(event).is_err() {
            self.state.error("input_dispatch_disconnected".into());
            self.state.wake_and_stop();
        }
    }

    fn release_keys(&mut self) {
        for code in std::mem::take(&mut self.pressed) {
            self.send(NativeInput::Key {
                key: key_label(code),
                pressed: false,
            });
        }
    }
}

unsafe extern "C" fn observe_event(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    context: *mut c_void,
) -> *mut c_void {
    let context = unsafe { &mut *(context as *mut TapContext) };
    if event_type == 0xffff_fffe || event_type == 0xffff_ffff {
        context.release_keys();
        if unsafe { CGPreflightListenEventAccess() } {
            unsafe {
                CGEventTapEnable(context.tap, true);
            }
        } else {
            context
                .state
                .error("input_monitoring_permission_revoked".into());
            context.state.wake_and_stop();
        }
        return event;
    }
    if event.is_null() || context.state.stop.load(Ordering::Acquire) {
        return event;
    }
    match event_type {
        10 | 11 | 12 => {
            let code = unsafe { CGEventGetIntegerValueField(event, 9) } as u16;
            if event_type == 12 && code == 57 {
                // Caps Lock sends a flag transition, not a normal down/up pair.
                context.send(NativeInput::Key {
                    key: key_label(code),
                    pressed: true,
                });
                context.send(NativeInput::Key {
                    key: key_label(code),
                    pressed: false,
                });
                return event;
            }
            let pressed = if event_type == 12 {
                unsafe { CGEventSourceKeyState(0, code) }
            } else {
                event_type == 10
            };
            if pressed {
                if context.pressed.insert(code) {
                    context.send(NativeInput::Key {
                        key: key_label(code),
                        pressed: true,
                    });
                }
            } else if context.pressed.remove(&code) {
                context.send(NativeInput::Key {
                    key: key_label(code),
                    pressed: false,
                });
            }
        }
        1 | 2 | 3 | 4 | 25 | 26 => {
            let button = match event_type {
                1 | 2 => "left",
                3 | 4 => "right",
                _ => "middle",
            };
            // OtherMouse events can also represent extra side buttons; preserve only the supported middle button.
            if matches!(event_type, 25 | 26)
                && unsafe { CGEventGetIntegerValueField(event, 3) } != 2
            {
                return event;
            }
            context.send(NativeInput::Button {
                point: unsafe { CGEventGetLocation(event) },
                button,
                pressed: matches!(event_type, 1 | 3 | 25),
            });
        }
        5 | 6 | 7 | 27 => context.send(NativeInput::Move(unsafe { CGEventGetLocation(event) })),
        _ => {}
    }
    event
}

fn run_monitor(
    app: AppHandle,
    state: Arc<MonitorState>,
    ready: mpsc::SyncSender<Result<(), String>>,
) {
    let (sender, receiver) = mpsc::channel();
    let mut context = Box::new(TapContext {
        sender,
        state: state.clone(),
        tap: std::ptr::null_mut(),
        pressed: BTreeSet::new(),
    });
    let mask = [1u32, 2, 3, 4, 5, 6, 7, 10, 11, 12, 25, 26, 27]
        .into_iter()
        .fold(0u64, |mask, event| mask | (1u64 << event));
    let tap = unsafe {
        CGEventTapCreate(
            1,
            0,
            1,
            mask,
            observe_event,
            (&mut *context as *mut TapContext).cast(),
        )
    };
    if tap.is_null() {
        let error = "input_event_tap_create_failed".to_owned();
        state.error(error.clone());
        let _ = ready.send(Err(error));
        return;
    }
    context.tap = tap;
    let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0) };
    if source.is_null() {
        unsafe {
            CFMachPortInvalidate(tap);
            CFRelease(tap);
        }
        let error = "input_run_loop_source_create_failed".to_owned();
        state.error(error.clone());
        let _ = ready.send(Err(error));
        return;
    }
    let dispatch_state = state.clone();
    let dispatch_app = app.clone();
    let dispatch = match thread::Builder::new()
        .name("wuwatappo-input-events".into())
        .spawn(move || dispatch_events(dispatch_app, dispatch_state, receiver))
    {
        Ok(thread) => thread,
        Err(error) => {
            unsafe {
                CFMachPortInvalidate(tap);
                CFRelease(source);
                CFRelease(tap);
            }
            let error = format!("input_dispatch_spawn_failed: {error}");
            state.error(error.clone());
            let _ = ready.send(Err(error));
            return;
        }
    };
    let run_loop = unsafe { CFRunLoopGetCurrent() };
    unsafe {
        CFRetain(run_loop);
        CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
    }
    let initialization = (|| -> Result<(), String> {
        *state
            .run_loop
            .lock()
            .map_err(|_| "input_run_loop_lock_poisoned")? = run_loop as usize;
        *state
            .event_tap
            .lock()
            .map_err(|_| "input_event_tap_lock_poisoned")? = tap as usize;
        if !unsafe { CGEventTapIsEnabled(tap) } {
            return Err("input_event_tap_enable_failed".into());
        }
        state.running.store(true, Ordering::Release);
        Ok(())
    })();
    if let Err(error) = &initialization {
        state.error(error.clone());
        state.stop.store(true, Ordering::Release);
    }
    if ready.send(initialization).is_err() {
        state.stop.store(true, Ordering::Release);
    }
    // Bounded native run-loop iterations also observe a stop that races entry.
    // wake_and_stop interrupts a running iteration, so the bound only matters in
    // that race; one second keeps the idle thread from waking four times a second.
    while !state.stop.load(Ordering::Acquire) {
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0, 0);
        }
    }
    context.release_keys();
    state.running.store(false, Ordering::Release);
    let status = state.status();
    if let Err(error) = app.emit("mac-input-status", status) {
        state.error(format!("input_status_delivery_failed: {error}"));
    }
    unsafe {
        CGEventTapEnable(tap, false);
        CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(tap);
        CFRelease(source);
    }
    {
        // A status read holds this mutex while querying the native tap, so it
        // cannot race destruction of the CFMachPort.
        let mut stored = match state.event_tap.lock() {
            Ok(stored) => stored,
            Err(poisoned) => poisoned.into_inner(),
        };
        *stored = 0;
        unsafe {
            CFRelease(tap);
        }
    }
    {
        let mut stored = match state.run_loop.lock() {
            Ok(stored) => stored,
            Err(poisoned) => poisoned.into_inner(),
        };
        *stored = 0;
        unsafe {
            CFRelease(run_loop);
        }
    }
    drop(context);
    if dispatch.join().is_err() {
        state.error("input_dispatch_panicked".into());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseTarget {
    Main,
    Auxiliary,
    Concealed,
}

#[derive(Default)]
struct MouseRouting {
    main_hover: bool,
    pressed: BTreeMap<&'static str, MouseTarget>,
}

impl MouseRouting {
    fn button(
        &mut self,
        button: &'static str,
        pressed: bool,
        over_auxiliary: bool,
        concealed: bool,
    ) -> Option<MouseTarget> {
        let target = if pressed {
            if self.pressed.contains_key(button) {
                return None;
            }
            let target = if over_auxiliary {
                MouseTarget::Auxiliary
            } else if concealed {
                MouseTarget::Concealed
            } else {
                MouseTarget::Main
            };
            self.pressed.insert(button, target);
            target
        } else {
            self.pressed.remove(button)?
        };
        (target != MouseTarget::Auxiliary).then_some(target)
    }

    fn movement(&self, over_auxiliary: bool, concealed: bool) -> bool {
        self.main_button_held() || (self.pressed.is_empty() && !over_auxiliary && !concealed)
    }

    fn main_button_held(&self) -> bool {
        self.pressed
            .values()
            .any(|target| *target == MouseTarget::Main)
    }
}

/// How quickly the frontend needs fresh cursor positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MovePace {
    /// A main-owned button is held: pet and dock drags follow the display rate.
    Drag,
    /// Over or near pet/dock content: hover, cursor shape and member routing.
    Near,
    /// Elsewhere on the desktop: the frontend only tracks the last position.
    Idle,
}

impl MovePace {
    fn interval(self) -> Duration {
        match self {
            Self::Drag => DRAG_MOVE_INTERVAL,
            Self::Near => NEAR_MOVE_INTERVAL,
            Self::Idle => IDLE_MOVE_INTERVAL,
        }
    }
}

/// The frontend rounds coordinates, so sub-pixel jitter carries no new state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MoveKey {
    x: i64,
    y: i64,
    member_id: Option<u64>,
}

impl MoveKey {
    fn of(position: &MousePosition) -> Self {
        Self {
            x: position.x.round() as i64,
            y: position.y.round() as i64,
            member_id: position.member_id,
        }
    }
}

/// Coalesces routed movement to the newest position and paces its delivery.
/// Keys and buttons are never delayed; a button flushes the position it needs.
#[derive(Default)]
struct MoveThrottle {
    pending: Option<(MousePosition, MovePace)>,
    delivered: Option<(MoveKey, MovePace, Instant)>,
}

impl MoveThrottle {
    fn queue(&mut self, position: MousePosition, pace: MovePace) {
        if self
            .delivered
            .is_some_and(|(key, ..)| key == MoveKey::of(&position))
        {
            // Back at the last delivered point: the frontend already has it.
            self.pending = None;
        } else {
            self.pending = Some((position, pace));
        }
    }

    fn due_at(&self, now: Instant) -> Option<Instant> {
        let (_, pace) = self.pending?;
        Some(match self.delivered {
            // Entering or leaving pet content, or starting/ending a drag, uses the
            // faster pace so the transition arrives promptly; jitter on a zone edge
            // still cannot exceed that pace.
            Some((_, delivered_pace, at)) => at + pace.interval().min(delivered_pace.interval()),
            None => now,
        })
    }

    fn take_due(&mut self, now: Instant) -> Option<MousePosition> {
        if self.due_at(now)? > now {
            return None;
        }
        let (position, pace) = self.pending.take()?;
        self.delivered = Some((MoveKey::of(&position), pace, now));
        Some(position)
    }

    /// The cursor left main-owned content: a queued position must not arrive after
    /// the leave, and the next position on return is delivered at once.
    fn leave(&mut self) {
        self.pending = None;
        self.delivered = None;
    }

    /// Records the position a button carries; returns whether it must be sent.
    fn lead_button(&mut self, position: MousePosition, pace: MovePace, now: Instant) -> bool {
        self.pending = None;
        let needed = self
            .delivered
            .is_none_or(|(key, ..)| key != MoveKey::of(&position));
        self.delivered = Some((MoveKey::of(&position), pace, now));
        needed
    }
}

#[derive(Debug)]
enum RoutedInput {
    Key {
        key: String,
        pressed: bool,
    },
    Move(MousePosition),
    Leave,
    Button {
        position: MousePosition,
        button: MouseButton,
    },
}

fn route_event(
    event: NativeInput,
    routing: &mut MouseRouting,
    state: &MonitorState,
) -> Result<Option<RoutedInput>, String> {
    match event {
        NativeInput::Key { key, pressed } => Ok(Some(RoutedInput::Key { key, pressed })),
        NativeInput::Move(point) => {
            let point = physical_mouse_point(point, state);
            let over_auxiliary = over_auxiliary_window(point, state)?;
            let concealed = state.concealed.load(Ordering::Acquire);
            if !routing.movement(over_auxiliary, concealed) {
                return Ok(std::mem::take(&mut routing.main_hover).then_some(RoutedInput::Leave));
            }
            routing.main_hover = true;
            Ok(Some(RoutedInput::Move(resolve_mouse_position(
                point, state,
            )?)))
        }
        NativeInput::Button {
            point,
            button,
            pressed,
        } => {
            let point = physical_mouse_point(point, state);
            // The first down owns the complete gesture. A main-origin drag keeps its
            // up event over an auxiliary window; an auxiliary-origin gesture never
            // reaches the main frontend or its synthetic DOM routing.
            let over_auxiliary = if pressed {
                over_auxiliary_window(point, state)?
            } else {
                false
            };
            let concealed = state.concealed.load(Ordering::Acquire);
            let Some(target) = routing.button(button, pressed, over_auxiliary, concealed) else {
                return Ok(None);
            };
            let position = if target == MouseTarget::Concealed {
                CONCEALED_POSITION
            } else {
                routing.main_hover = true;
                resolve_mouse_position(point, state)?
            };
            Ok(Some(RoutedInput::Button {
                position,
                button: MouseButton {
                    button,
                    action: if pressed { "press" } else { "release" },
                    member_id: position.member_id,
                },
            }))
        }
    }
}

fn observe_cursor(event: &NativeInput, state: &MonitorState) -> Result<(), String> {
    let point = match event {
        NativeInput::Move(point) | NativeInput::Button { point, .. } => *point,
        NativeInput::Key { .. } => return Ok(()),
    };
    let observer = state
        .cursor_observer
        .lock()
        .map_err(|_| "input_cursor_observer_lock_poisoned")?
        .clone();
    if let Some(observer) = observer {
        observer(point.x, point.y);
    }
    Ok(())
}

fn move_pace(
    position: &MousePosition,
    routing: &MouseRouting,
    state: &MonitorState,
) -> Result<MovePace, String> {
    if routing.main_button_held() {
        return Ok(MovePace::Drag);
    }
    if position.member_id.is_some() {
        return Ok(MovePace::Near);
    }
    let hit_test = state
        .interactive_hit_test
        .lock()
        .map_err(|_| "input_interactive_hit_test_lock_poisoned")?
        .clone();
    // Without layout information keep the responsive pace rather than guessing.
    Ok(match hit_test {
        Some(hit_test) if !hit_test(position.x, position.y) => MovePace::Idle,
        _ => MovePace::Near,
    })
}

fn deliver(
    app: &AppHandle,
    event: RoutedInput,
    routing: &MouseRouting,
    moves: &mut MoveThrottle,
    state: &MonitorState,
) -> Result<(), String> {
    match event {
        RoutedInput::Key { key, pressed } => app
            .emit(if pressed { "key-press" } else { "key-release" }, key)
            .map_err(|error| error.to_string()),
        RoutedInput::Move(position) => {
            moves.queue(position, move_pace(&position, routing, state)?);
            Ok(())
        }
        RoutedInput::Leave => {
            moves.leave();
            app.emit("mouse-leave", ())
                .map_err(|error| error.to_string())
        }
        RoutedInput::Button { position, button } => {
            // Keep global cursor state current before the main-owned button event,
            // without repeating a position the frontend already holds.
            let pace = move_pace(&position, routing, state)?;
            if moves.lead_button(position, pace, Instant::now()) {
                app.emit("mouse-move", position)
                    .map_err(|error| error.to_string())?;
            }
            app.emit("mouse-button", button)
                .map_err(|error| error.to_string())
        }
    }
}

fn dispatch_events(
    app: AppHandle,
    state: Arc<MonitorState>,
    receiver: mpsc::Receiver<NativeInput>,
) {
    let mut routing = MouseRouting::default();
    let mut moves = MoveThrottle::default();
    loop {
        let now = Instant::now();
        let next = match moves.due_at(now) {
            Some(due) if due <= now => Err(RecvTimeoutError::Timeout),
            Some(due) => receiver.recv_timeout(due - now),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let result = match next {
            Ok(event) => {
                if let Err(error) = observe_cursor(&event, &state) {
                    state.error(format!("input_cursor_observer_failed: {error}"));
                }
                match route_event(event, &mut routing, &state) {
                    Ok(Some(event)) => deliver(&app, event, &routing, &mut moves, &state),
                    Ok(None) => Ok(()),
                    Err(error) => {
                        state.error(format!("input_event_route_failed: {error}"));
                        state.wake_and_stop();
                        break;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => match moves.take_due(Instant::now()) {
                Some(position) => app
                    .emit("mouse-move", position)
                    .map_err(|error| error.to_string()),
                None => Ok(()),
            },
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Err(error) = result {
            state.error(format!("input_event_delivery_failed: {error}"));
            state.wake_and_stop();
            break;
        }
    }
}

/// Current cursor in global top-left points (the coordinate space of tao's cursor
/// position divided by the primary scale). Safe off the main thread.
pub fn cursor_location() -> Option<(f64, f64)> {
    let event = unsafe { CGEventCreate(std::ptr::null_mut()) };
    if event.is_null() {
        return None;
    }
    let point = unsafe { CGEventGetLocation(event) };
    unsafe { CFRelease(event) };
    (point.x.is_finite() && point.y.is_finite()).then_some((point.x, point.y))
}

fn physical_mouse_point(point: Point, state: &MonitorState) -> Point {
    let scale = f64::from_bits(state.scale.load(Ordering::Acquire));
    let (x, y) = target_window_physical_point(point.x, point.y, scale);
    Point { x, y }
}

fn over_auxiliary_window(point: Point, state: &MonitorState) -> Result<bool, String> {
    let hit_test = state
        .auxiliary_hit_test
        .lock()
        .map_err(|_| "input_auxiliary_hit_test_lock_poisoned")?
        .clone();
    Ok(hit_test.is_some_and(|hit_test| hit_test(point.x, point.y)))
}

fn resolve_mouse_position(point: Point, state: &MonitorState) -> Result<MousePosition, String> {
    let resolver = state
        .member_resolver
        .lock()
        .map_err(|_| "input_router_lock_poisoned")?
        .clone();
    Ok(MousePosition {
        x: point.x,
        y: point.y,
        member_id: resolver.and_then(|resolve| resolve(point.x, point.y)),
    })
}

fn target_window_physical_point(x: f64, y: f64, scale: f64) -> (f64, f64) {
    // Tao's macOS inner_position is the entire logical global origin multiplied by
    // the target window's backing scale. The frontend subtracts that position and
    // divides by the same scale, including when the window is on a secondary display.
    (x * scale, y * scale)
}

fn key_label(code: u16) -> String {
    match code {
        0 => "a",
        1 => "s",
        2 => "d",
        3 => "f",
        4 => "h",
        5 => "g",
        6 => "z",
        7 => "x",
        8 => "c",
        9 => "v",
        10 => "§",
        11 => "b",
        12 => "q",
        13 => "w",
        14 => "e",
        15 => "r",
        16 => "y",
        17 => "t",
        18 => "1",
        19 => "2",
        20 => "3",
        21 => "4",
        22 => "6",
        23 => "5",
        24 => "=",
        25 => "9",
        26 => "7",
        27 => "-",
        28 => "8",
        29 => "0",
        30 => "]",
        31 => "o",
        32 => "u",
        33 => "[",
        34 => "i",
        35 => "p",
        36 => "Enter",
        37 => "l",
        38 => "j",
        39 => "'",
        40 => "k",
        41 => ";",
        42 => "\\",
        43 => ",",
        44 => "/",
        45 => "n",
        46 => "m",
        47 => ".",
        48 => "Tab",
        49 => " ",
        50 => "`",
        51 => "Backspace",
        53 => "Escape",
        54 => "MetaRight",
        55 => "MetaLeft",
        56 => "ShiftLeft",
        57 => "CapsLock",
        58 => "AltLeft",
        59 => "ControlLeft",
        60 => "ShiftRight",
        61 => "AltRight",
        62 => "ControlRight",
        63 => "Fn",
        64 => "F17",
        65 => "NumpadDecimal",
        67 => "NumpadMultiply",
        69 => "NumpadAdd",
        71 => "NumLock",
        72 => "AudioVolumeUp",
        73 => "AudioVolumeDown",
        74 => "AudioVolumeMute",
        75 => "NumpadDivide",
        76 => "NumpadEnter",
        78 => "NumpadSubtract",
        79 => "F18",
        80 => "F19",
        81 => "NumpadEqual",
        82 => "Numpad0",
        83 => "Numpad1",
        84 => "Numpad2",
        85 => "Numpad3",
        86 => "Numpad4",
        87 => "Numpad5",
        88 => "Numpad6",
        89 => "Numpad7",
        90 => "F20",
        91 => "Numpad8",
        92 => "Numpad9",
        93 => "¥",
        94 => "_",
        95 => "NumpadComma",
        96 => "F5",
        97 => "F6",
        98 => "F7",
        99 => "F3",
        100 => "F8",
        101 => "F9",
        102 => "Eisu",
        103 => "F11",
        104 => "Kana",
        105 => "F13",
        106 => "F16",
        107 => "F14",
        109 => "F10",
        111 => "F12",
        113 => "F15",
        114 => "Help",
        115 => "Home",
        116 => "PageUp",
        117 => "Delete",
        118 => "F4",
        119 => "End",
        120 => "F2",
        121 => "PageDown",
        122 => "F1",
        123 => "ArrowLeft",
        124 => "ArrowRight",
        125 => "ArrowDown",
        126 => "ArrowUp",
        _ => return format!("Key{code}"),
    }
    .to_owned()
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGEventTapCreate(
        location: u32,
        placement: u32,
        options: u32,
        mask: u64,
        callback: unsafe extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enabled: bool);
    fn CGEventTapIsEnabled(tap: *mut c_void) -> bool;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventGetLocation(event: *mut c_void) -> Point;
    fn CGEventCreate(source: *mut c_void) -> *mut c_void;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    #[cfg(test)]
    fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> *mut c_void;
    #[cfg(test)]
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        event_type: u32,
        point: Point,
        button: u32,
    ) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *mut c_void;
    static kCFRunLoopDefaultMode: *mut c_void;
    fn CFRetain(object: *mut c_void) -> *mut c_void;
    fn CFRelease(object: *mut c_void);
    fn CFMachPortCreateRunLoopSource(
        allocator: *mut c_void,
        tap: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(tap: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *mut c_void);
    fn CFRunLoopRemoveSource(run_loop: *mut c_void, source: *mut c_void, mode: *mut c_void);
    fn CFRunLoopRunInMode(mode: *mut c_void, seconds: f64, return_after_source_handled: u8) -> i32;
    fn CFRunLoopStop(run_loop: *mut c_void);
    fn CFRunLoopWakeUp(run_loop: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64, y: f64) -> MousePosition {
        MousePosition {
            x,
            y,
            member_id: None,
        }
    }

    #[test]
    fn idle_movement_is_coalesced_to_the_latest_position_per_interval() {
        let start = Instant::now();
        let mut moves = MoveThrottle::default();
        moves.queue(at(10.0, 10.0), MovePace::Idle);
        assert_eq!(moves.take_due(start), Some(at(10.0, 10.0)));
        // A burst of raw events inside one interval produces no delivery...
        for step in 1..=50 {
            moves.queue(at(10.0 + step as f64, 10.0), MovePace::Idle);
            assert_eq!(moves.take_due(start + Duration::from_millis(step)), None);
        }
        // ...and only the newest position once the interval elapses.
        let due = moves.due_at(start).unwrap();
        assert_eq!(due, start + IDLE_MOVE_INTERVAL);
        assert_eq!(moves.take_due(due), Some(at(60.0, 10.0)));
        assert_eq!(moves.take_due(due + IDLE_MOVE_INTERVAL), None);
    }

    #[test]
    fn subpixel_jitter_and_returning_to_the_delivered_point_send_nothing() {
        let start = Instant::now();
        let mut moves = MoveThrottle::default();
        moves.queue(at(100.2, 50.4), MovePace::Near);
        assert!(moves.take_due(start).is_some());
        moves.queue(at(99.8, 49.6), MovePace::Near);
        assert_eq!(moves.due_at(start), None);
        moves.queue(at(140.0, 50.0), MovePace::Near);
        moves.queue(at(100.0, 50.0), MovePace::Near);
        assert_eq!(moves.due_at(start), None);
    }

    #[test]
    fn approaching_pet_content_is_delivered_at_the_responsive_pace() {
        let start = Instant::now();
        let mut moves = MoveThrottle::default();
        moves.queue(at(500.0, 500.0), MovePace::Idle);
        assert!(moves.take_due(start).is_some());
        moves.queue(at(120.0, 80.0), MovePace::Near);
        assert_eq!(moves.due_at(start), Some(start + NEAR_MOVE_INTERVAL));
        // Leaving pet content is also a transition and is not held for the idle pace.
        let entered = start + NEAR_MOVE_INTERVAL;
        assert!(moves.take_due(entered).is_some());
        moves.queue(at(900.0, 900.0), MovePace::Idle);
        assert_eq!(moves.due_at(entered), Some(entered + NEAR_MOVE_INTERVAL));
    }

    #[test]
    fn leaving_drops_the_queued_move_and_returning_is_delivered_at_once() {
        let start = Instant::now();
        let mut moves = MoveThrottle::default();
        moves.queue(at(100.0, 50.0), MovePace::Near);
        assert!(moves.take_due(start).is_some());
        moves.queue(at(110.0, 50.0), MovePace::Near);
        // No stale position may follow the mouse-leave event.
        moves.leave();
        assert_eq!(moves.due_at(start), None);
        // Back at the last delivered point is still news after a leave.
        moves.queue(at(100.0, 50.0), MovePace::Near);
        assert_eq!(moves.take_due(start), Some(at(100.0, 50.0)));
    }

    #[test]
    fn drags_follow_display_rate_and_buttons_flush_without_duplicates() {
        let start = Instant::now();
        let mut moves = MoveThrottle::default();
        assert!(moves.lead_button(at(40.0, 40.0), MovePace::Drag, start));
        moves.queue(at(41.0, 40.0), MovePace::Drag);
        assert_eq!(moves.due_at(start), Some(start + DRAG_MOVE_INTERVAL));
        // The release carries its own position and supersedes the pending move.
        assert!(moves.lead_button(at(45.0, 40.0), MovePace::Near, start));
        assert_eq!(moves.due_at(start), None);
        // A click at the already delivered position needs no extra mouse-move.
        assert!(!moves.lead_button(at(45.2, 39.8), MovePace::Drag, start));
    }

    #[test]
    fn pace_follows_drag_ownership_member_hover_and_interactive_layout() {
        let (context, _) = test_context();
        let state = context.state;
        let mut routing = MouseRouting::default();
        // No layout yet: stay responsive.
        assert_eq!(
            move_pace(&at(0.0, 0.0), &routing, &state).unwrap(),
            MovePace::Near
        );
        *state.interactive_hit_test.lock().unwrap() = Some(Arc::new(|x, _| x < 100.0));
        assert_eq!(
            move_pace(&at(50.0, 0.0), &routing, &state).unwrap(),
            MovePace::Near
        );
        assert_eq!(
            move_pace(&at(500.0, 0.0), &routing, &state).unwrap(),
            MovePace::Idle
        );
        let member = MousePosition {
            member_id: Some(3),
            ..at(500.0, 0.0)
        };
        assert_eq!(
            move_pace(&member, &routing, &state).unwrap(),
            MovePace::Near
        );
        assert!(routing.button("left", true, false, false).is_some());
        assert_eq!(
            move_pace(&at(500.0, 0.0), &routing, &state).unwrap(),
            MovePace::Drag
        );
    }

    #[test]
    fn cursor_observer_sees_raw_logical_points_but_not_keys() {
        let (context, _) = test_context();
        let state = context.state;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        *state.cursor_observer.lock().unwrap() =
            Some(Arc::new(move |x, y| sink.lock().unwrap().push((x, y))));
        state.scale.store(2.0f64.to_bits(), Ordering::Release);
        observe_cursor(&NativeInput::Move(Point { x: 3.0, y: 4.0 }), &state).unwrap();
        observe_cursor(
            &NativeInput::Key {
                key: "a".into(),
                pressed: true,
            },
            &state,
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(3.0, 4.0)]);
    }

    struct TestEvent(*mut c_void);
    impl Drop for TestEvent {
        fn drop(&mut self) {
            unsafe {
                CFRelease(self.0);
            }
        }
    }

    fn test_context() -> (TapContext, mpsc::Receiver<NativeInput>) {
        let state = Arc::new(MonitorState::new());
        let (sender, receiver) = mpsc::channel();
        (
            TapContext {
                sender,
                state,
                tap: std::ptr::null_mut(),
                pressed: BTreeSet::new(),
            },
            receiver,
        )
    }

    fn send_test_event(context: &mut TapContext, kind: u32, event: &TestEvent) {
        unsafe {
            observe_event(
                std::ptr::null_mut(),
                kind,
                event.0,
                (context as *mut TapContext).cast(),
            );
        }
    }

    #[test]
    fn native_keyboard_repeat_produces_one_press_release_pair() {
        let (mut context, receiver) = test_context();
        let down = TestEvent(unsafe { CGEventCreateKeyboardEvent(std::ptr::null_mut(), 49, true) });
        let up = TestEvent(unsafe { CGEventCreateKeyboardEvent(std::ptr::null_mut(), 49, false) });
        assert!(!down.0.is_null() && !up.0.is_null());
        send_test_event(&mut context, 10, &down);
        send_test_event(&mut context, 10, &down);
        send_test_event(&mut context, 11, &up);
        let events: Vec<_> = receiver.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], NativeInput::Key { key, pressed: true } if key == " "));
        assert!(matches!(&events[1], NativeInput::Key { key, pressed: false } if key == " "));
    }

    #[test]
    fn native_mouse_has_no_keyboard_or_clap_duplicate() {
        let (mut context, receiver) = test_context();
        let point = Point { x: -20.0, y: 30.0 };
        let down = TestEvent(unsafe { CGEventCreateMouseEvent(std::ptr::null_mut(), 1, point, 0) });
        let up = TestEvent(unsafe { CGEventCreateMouseEvent(std::ptr::null_mut(), 2, point, 0) });
        assert!(!down.0.is_null() && !up.0.is_null());
        send_test_event(&mut context, 1, &down);
        send_test_event(&mut context, 2, &up);
        let events: Vec<_> = receiver.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], NativeInput::Button { button: "left", pressed: true, point } if point.x == -20.0 && point.y == 30.0)
        );
        assert!(matches!(
            &events[1],
            NativeInput::Button {
                button: "left",
                pressed: false,
                ..
            }
        ));
    }

    #[test]
    fn native_stream_shutdown_releases_held_keys() {
        let (mut context, receiver) = test_context();
        let down =
            TestEvent(unsafe { CGEventCreateKeyboardEvent(std::ptr::null_mut(), 100, true) });
        assert!(!down.0.is_null());
        send_test_event(&mut context, 10, &down);
        context.release_keys();
        assert!(context.pressed.is_empty());
        let events: Vec<_> = receiver.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], NativeInput::Key { key, pressed: false } if key == "F8"));
    }

    #[test]
    fn hotkeys_and_space_keep_original_payload_contract() {
        assert_eq!(key_label(49), " ");
        assert_eq!(key_label(100), "F8");
        assert_eq!(key_label(101), "F9");
        assert_eq!(key_label(118), "F4");
        assert_eq!(key_label(96), "F5");
        assert_ne!(key_label(56), key_label(60));
    }

    fn route_button(
        routing: &mut MouseRouting,
        state: &MonitorState,
        x: f64,
        button: &'static str,
        pressed: bool,
    ) -> Option<RoutedInput> {
        route_event(
            NativeInput::Button {
                point: Point { x, y: 50.0 },
                button,
                pressed,
            },
            routing,
            state,
        )
        .unwrap()
    }

    fn auxiliary_test_state() -> Arc<MonitorState> {
        let (context, _) = test_context();
        let state = context.state;
        *state.auxiliary_hit_test.lock().unwrap() = Some(Arc::new(|x, _| x >= 100.0 && x < 200.0));
        *state.member_resolver.lock().unwrap() = Some(Arc::new(|_, _| Some(7)));
        state
    }

    #[test]
    fn panel_dom_clap_is_the_only_count_for_an_auxiliary_click() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        let main_events = [
            route_button(&mut routing, &state, 150.0, "left", true),
            route_button(&mut routing, &state, 150.0, "left", false),
        ];
        let main_press_count = main_events
            .into_iter()
            .flatten()
            .filter(|event| {
                matches!(
                    event,
                    RoutedInput::Button {
                        button: MouseButton {
                            action: "press",
                            ..
                        },
                        ..
                    }
                )
            })
            .count();
        let panel_dom_pet_clap_count = 1; // Original panel onMousedownCapture emits pet-clap once.
        assert_eq!(main_press_count + panel_dom_pet_clap_count, 1);
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn auxiliary_origin_release_stays_suppressed_outside_auxiliary_window() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_event(
            NativeInput::Move(Point { x: 50.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(routing.pressed.is_empty());
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 50.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Move(_))
        ));
    }

    #[test]
    fn main_origin_drag_keeps_move_and_release_over_auxiliary_window() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(matches!(
            route_button(&mut routing, &state, 50.0, "left", true),
            Some(RoutedInput::Button {
                button: MouseButton {
                    action: "press",
                    ..
                },
                ..
            })
        ));
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 150.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Move(_))
        ));
        assert!(matches!(
            route_button(&mut routing, &state, 150.0, "left", false),
            Some(RoutedInput::Button {
                button: MouseButton {
                    action: "release",
                    ..
                },
                ..
            })
        ));
        assert!(routing.pressed.is_empty());
        let mut over_panel = || route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state,
        ).unwrap();
        assert!(matches!(over_panel(), Some(RoutedInput::Leave)));
        assert!(over_panel().is_none());
    }

    #[test]
    fn covered_pet_hover_does_not_resolve_members_or_dispatch_main_dom_input() {
        let state = auxiliary_test_state();
        *state.member_resolver.lock().unwrap() =
            Some(Arc::new(|_, _| panic!("covered pet must not be resolved")));
        let mut routing = MouseRouting::default();
        assert!(route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
    }

    fn concealed_test_state() -> Arc<MonitorState> {
        let (context, _) = test_context();
        let state = context.state;
        *state.member_resolver.lock().unwrap() = Some(Arc::new(|_, _| Some(7)));
        state.concealed.store(true, Ordering::Release);
        state
    }

    fn button_position(event: Option<RoutedInput>) -> Option<(MousePosition, Option<u64>)> {
        match event {
            Some(RoutedInput::Button { position, button }) => Some((position, button.member_id)),
            _ => None,
        }
    }

    #[test]
    fn concealed_pet_receives_counted_clicks_away_from_every_region() {
        let state = concealed_test_state();
        let mut routing = MouseRouting::default();
        let press = button_position(route_button(&mut routing, &state, 40.0, "right", true));
        let release = button_position(route_button(&mut routing, &state, 40.0, "right", false));
        assert_eq!(press, Some((CONCEALED_POSITION, None)));
        assert_eq!(release, Some((CONCEALED_POSITION, None)));
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn concealed_pet_gets_one_leave_and_no_hover_or_member_lookup() {
        let state = concealed_test_state();
        *state.member_resolver.lock().unwrap() = Some(Arc::new(|_, _| {
            panic!("concealed pet must not be resolved")
        }));
        let mut routing = MouseRouting {
            main_hover: true,
            ..MouseRouting::default()
        };
        let mut movement = || {
            route_event(
                NativeInput::Move(Point { x: 40.0, y: 50.0 }),
                &mut routing,
                &state,
            )
            .unwrap()
        };
        assert!(matches!(movement(), Some(RoutedInput::Leave)));
        assert!(movement().is_none());
        assert!(movement().is_none());
    }

    #[test]
    fn press_before_concealment_keeps_its_real_release_and_drag() {
        let state = concealed_test_state();
        state.concealed.store(false, Ordering::Release);
        let mut routing = MouseRouting::default();
        let press = button_position(route_button(&mut routing, &state, 40.0, "left", true));
        assert_eq!(press.map(|(position, _)| position.x), Some(40.0));
        state.concealed.store(true, Ordering::Release);
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 60.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Move(_))
        ));
        let release = button_position(route_button(&mut routing, &state, 60.0, "left", false));
        assert_eq!(release.map(|(position, _)| position.x), Some(60.0));
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn press_during_concealment_releases_cleanly_after_the_pet_returns() {
        let state = concealed_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 40.0, "left", true).is_some());
        state.concealed.store(false, Ordering::Release);
        assert!(route_event(
            NativeInput::Move(Point { x: 60.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
        let release = button_position(route_button(&mut routing, &state, 60.0, "left", false));
        assert_eq!(release, Some((CONCEALED_POSITION, None)));
        let next = route_event(
            NativeInput::Move(Point { x: 60.0, y: 50.0 }),
            &mut routing,
            &state,
        )
        .unwrap();
        assert!(matches!(next, Some(RoutedInput::Move(position)) if position.member_id == Some(7)));
    }

    #[test]
    fn auxiliary_window_keeps_priority_over_concealment() {
        let state = auxiliary_test_state();
        state.concealed.store(true, Ordering::Release);
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
    }

    #[test]
    fn auxiliary_filter_receives_main_physical_coordinates_and_preserves_keyboard_stream() {
        let state = auxiliary_test_state();
        state.scale.store(2.0f64.to_bits(), Ordering::Release);
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 75.0, "left", true).is_none());
        assert!(
            matches!(route_event(NativeInput::Key { key: "a".into(), pressed: true }, &mut routing, &state).unwrap(), Some(RoutedInput::Key { key, pressed: true }) if key == "a")
        );
        assert!(
            matches!(route_event(NativeInput::Key { key: "a".into(), pressed: false }, &mut routing, &state).unwrap(), Some(RoutedInput::Key { key, pressed: false }) if key == "a")
        );
        assert!(route_button(&mut routing, &state, 25.0, "left", false).is_none());
    }

    #[test]
    fn simultaneous_buttons_keep_separate_press_owners() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "right", true).is_some());
        assert!(route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_some());
        assert!(route_button(&mut routing, &state, 150.0, "right", false).is_some());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn unobserved_releases_and_duplicate_presses_cannot_create_main_clicks() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", true).is_some());
        assert!(route_button(&mut routing, &state, 50.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 150.0, "left", false).is_some());
    }

    #[test]
    fn physical_coordinates_follow_target_window_scale_on_mixed_dpi() {
        let pointer = (1590.0, 100.0);
        let window_logical_origin = (1512.0, 20.0);
        for scale in [1.0, 2.0] {
            let physical = target_window_physical_point(pointer.0, pointer.1, scale);
            let relative = (
                (physical.0 - window_logical_origin.0 * scale) / scale,
                (physical.1 - window_logical_origin.1 * scale) / scale,
            );
            assert_eq!(relative, (78.0, 80.0));
        }
        assert_eq!(
            target_window_physical_point(-200.0, -20.0, 2.0),
            (-400.0, -40.0)
        );
    }

    #[test]
    fn mouse_payloads_preserve_numeric_members_and_no_extra_coordinate_fields() {
        let movement = serde_json::to_value(MousePosition {
            x: 10.0,
            y: 20.0,
            member_id: Some(5),
        })
        .unwrap();
        assert_eq!(movement["memberId"].as_u64(), Some(5));
        assert_eq!(movement["x"].as_f64(), Some(10.0));
        let button = serde_json::to_value(MouseButton {
            button: "left",
            action: "press",
            member_id: None,
        })
        .unwrap();
        assert_eq!(
            button,
            serde_json::json!({"button":"left","action":"press"})
        );
    }

    #[test]
    fn granted_permission_without_an_enabled_tap_is_not_running() {
        let status = input_status_snapshot(true, true, false, None);
        assert!(status.granted);
        assert!(!status.running);
        assert_eq!(status.error.as_deref(), Some("input_event_tap_disabled"));
    }

    #[test]
    fn revoked_permission_stops_reported_activity_even_if_worker_is_alive() {
        let status = input_status_snapshot(false, true, true, None);
        assert!(!status.granted);
        assert!(!status.running);
        assert_eq!(
            status.error.as_deref(),
            Some("input_monitoring_permission_revoked")
        );
    }

    #[test]
    fn newly_granted_permission_reports_pending_resume_not_missing_permission() {
        let status = input_status_snapshot(
            true,
            false,
            false,
            Some("input_monitoring_permission_required".into()),
        );
        assert!(status.granted);
        assert!(!status.running);
        assert_eq!(
            status.error.as_deref(),
            Some("input_access_granted_waiting_for_resume")
        );
    }

    #[test]
    fn enabled_monitor_clears_stale_permission_failure_from_its_status() {
        let status = input_status_snapshot(
            true,
            true,
            true,
            Some("input_monitoring_permission_required".into()),
        );
        assert_eq!(
            status,
            InputStatus {
                granted: true,
                running: true,
                error: None
            }
        );
    }

    #[test]
    fn failed_monitor_start_keeps_the_actual_failure_visible() {
        let status = input_status_snapshot(
            true,
            false,
            false,
            Some("input_event_tap_enable_failed".into()),
        );
        assert!(!status.running);
        assert_eq!(
            status.error.as_deref(),
            Some("input_event_tap_enable_failed")
        );
    }

    #[test]
    fn status_serializes_permission_failure_without_changing_other_capabilities() {
        let status = InputStatus {
            granted: false,
            running: false,
            error: Some("input_monitoring_permission_required".into()),
        };
        assert_eq!(serde_json::to_value(status).unwrap()["granted"], false);
    }
}
