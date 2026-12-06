//! The text-operation flow (port of `AppDelegate.handleHotkey` / `runOperation`): capture the
//! selection, resolve the target language, run the provider, show the result.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use lingopop_core::detector;
use lingopop_core::errors::TranslationError;
use lingopop_core::operation::AIOperation;
use lingopop_core::provider::ProviderType;
use lingopop_core::records::{HistoryEntry, UsageRecord};
use lingopop_core::runner::{ConfigSnapshot, OperationRunner, RunRequest, TranslationResult};
use lingopop_core::settings::Settings;
use lingopop_core::target_language::{operation_uses_auto_detect, target_language_for};
use lingopop_core::time::Clock;
use lingopop_platform::{
    bring_to_front, capture_selection, ensure_permission, monitor_at, physical_size,
    CaptureOptions, DismissEvent, LogFn, MonitorInfo, PermissionKind, Platform, PlatformError,
    Point, Rect, ReplaceOptions, WindowHandle,
};

use crate::gate::PlatformGate;
use crate::messages::{
    gate_message, max_input, missing_key, nothing_selected, platform_message,
    translation_error_view, KEY_INPUT_BLOCKED, KEY_PLATFORM_GENERIC,
};
use crate::placement::popup_origin;
use crate::popup::{PopupView, MAX_LOGICAL_SIDE};
use crate::presentation::*;
use crate::providers::retry_providers;
use crate::screen::RegionPicker;
use crate::session::{Session, SessionState};
use crate::view_model::{PopupPhase, PopupViewModel, UserMessageView};

/// Settings and the provider snapshot, read fresh for every run.
pub trait ConfigSource: Send + Sync {
    fn settings(&self) -> Settings;
    fn snapshot(&self) -> ConfigSnapshot;
}

/// History and usage writes. The shell implements it over the stores, logs store errors and
/// never fails the flow. Implementations must not synchronously call back into Orchestrator.
pub trait Persist: Send + Sync {
    fn add_history(&self, entry: HistoryEntry, max_count: u32);
    fn append_usage(&self, record: UsageRecord);
}

/// How long the administrator-app (`KEY_INPUT_BLOCKED`) error stays before it closes by itself.
pub const INPUT_BLOCKED_AUTO_CLOSE: std::time::Duration = std::time::Duration::from_secs(6);

/// What started a text operation. A hotkey fires while the user's window is in front; a tray
/// click leaves the tray menu or one of our windows in front, so the remembered external window
/// has to be brought back before the selection can be copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    Hotkey,
    Tray,
}

pub struct Deps {
    pub status: Option<Arc<dyn crate::StatusSink>>,
    pub platform: Platform,
    pub runner: Arc<OperationRunner>,
    pub registry_has: Arc<dyn Fn(ProviderType) -> bool + Send + Sync>,
    pub config: Arc<dyn ConfigSource>,
    pub stores: Arc<dyn Persist>,
    pub popup: Arc<dyn PopupView>,
    pub gate: PlatformGate,
    pub clock: Arc<dyn Clock>,
    pub log: Option<Arc<LogFn>>,
    /// The interactive region picker of Screen Translate (async UI, not a gate job).
    pub picker: Arc<dyn RegionPicker>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HideWaitError {
    TimedOut,
    Failed,
    Disconnected,
    Superseded,
    Queue(PresentationQueueError),
}

pub(crate) struct Inner {
    pub deps: Deps,
    state: Mutex<SessionState>,
    fence: Arc<PresentationFence>,
}

#[derive(Clone)]
pub struct Orchestrator {
    pub(crate) inner: Arc<Inner>,
}

/// Everything the one capture gate job returns. Cursor and monitor failures are not fatal.
struct Captured {
    cursor: Option<Point>,
    monitors: Option<Vec<MonitorInfo>>,
    target: Option<WindowHandle>,
    selection: Result<Option<String>, PlatformError>,
}

/// The physical rect of a popup of `size_logical` at `origin`, with the scale of the monitor
/// under the origin (the same conversion the shell applies when placing the window).
fn popup_rect(origin: Point, size_logical: (f64, f64), monitors: &[MonitorInfo]) -> Rect {
    let scale = monitor_at(origin, monitors).map_or(1.0, |m| m.scale_factor);
    let size = physical_size(size_logical.0, size_logical.1, scale);
    Rect::new(origin.x, origin.y, size.width, size.height)
}

impl Orchestrator {
    pub fn new(deps: Deps) -> Self {
        let me = Self {
            inner: Arc::new(Inner {
                deps,
                state: Mutex::new(SessionState::new()),
                fence: Arc::new(PresentationFence::default()),
            }),
        };
        let weak = Arc::downgrade(&me.inner);
        me.deps().popup.bind(
            me.inner.fence.clone(),
            Arc::new(move |ack| {
                if let Some(inner) = weak.upgrade() {
                    Orchestrator { inner }.presentation_acked(ack);
                }
            }),
        );
        me
    }

    /// Runs `operation` on the current selection. A newer `trigger` (or action) cancels this
    /// one: the call then returns without having touched the popup or the stores.
    pub async fn trigger(&self, operation: AIOperation) {
        self.trigger_from(operation, TriggerSource::Hotkey).await;
    }

    /// Like `trigger`, for an operation started from `source`. Screen Translate ignores it.
    pub async fn trigger_from(&self, operation: AIOperation, source: TriggerSource) {
        self.start(move |me, generation| async move {
            if operation == AIOperation::ScreenTranslate {
                me.screen_flow(generation).await;
            } else {
                me.text_flow(operation, source, generation).await;
            }
        })
        .await;
    }

    /// Runs `operation` on `text` taken from a clipboard history entry instead of the selection:
    /// no Accessibility request, keystroke, focus change or clipboard access. The popup opens at
    /// the cursor and never offers Replace. Screen Translate needs an image and is ignored.
    pub async fn trigger_on_text(&self, operation: AIOperation, text: String) {
        if operation == AIOperation::ScreenTranslate {
            self.log("trigger_on_text: unsupported operation");
            return;
        }
        self.start(move |me, generation| async move {
            me.entry_flow(operation, text, generation).await;
        })
        .await;
    }

    async fn entry_flow(&self, operation: AIOperation, text: String, generation: u64) {
        {
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            if let Some(session) = st.session.as_mut() {
                session.image = None;
            }
        }
        let monitors = self.deps().platform.monitors.clone();
        let place = self
            .deps()
            .gate
            .run(move || Ok((monitors.cursor_position().ok(), monitors.monitors().ok())))
            .await;
        {
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            if let Ok((cursor, monitor_list)) = place {
                if let Some(c) = cursor {
                    st.cursor = c;
                }
                if let Some(m) = monitor_list {
                    st.monitors = m;
                }
            }
        }
        self.log(&format!(
            "clipboard entry: {} characters",
            text.chars().count()
        ));
        self.run_text(generation, operation, text, None, true).await;
    }

    /// The shell reports the measured LOGICAL popup size after layout. The orchestrator owns the
    /// geometry: the size is stored (so every later show and the dismiss rect use it), and a
    /// visible popup is re-placed with `popup_origin(size, last cursor, last monitors)`, which
    /// keeps it inside the work area, and the dismiss rect follows. All of it happens under the
    /// commit lock and only while the popup is visible, so a resize racing a Close can never
    /// resurrect the popup. Geometry only: it never bumps the generation or cancels the
    /// current translation.
    pub fn popup_resized(&self, size_logical: (f64, f64)) {
        let (width, height) = size_logical;
        if !(width.is_finite() && height.is_finite() && width >= 1.0 && height >= 1.0) {
            return;
        }
        let size = (width.min(MAX_LOGICAL_SIDE), height.min(MAX_LOGICAL_SIDE));
        let mut st = self.state();
        st.size = size;
        // No generation condition: an action that presents nothing (a successful Copy) starts a
        // new generation while the popup stays on screen as `Visible(old)`. `start` turns every
        // `Pending` into `Hidden`, so a non-Hidden visibility here is a popup that is on screen
        // (or being placed in this generation), and a hidden or closing one is never resurrected.
        // The Resize gets a current-generation id from `submit_locked`, so the fence applies it.
        if st.pending_hiding
            || !matches!(
                st.visibility,
                Visibility::Pending(_) | Visibility::Visible(_)
            )
        {
            return;
        }
        let origin = popup_origin(size, st.cursor, &st.monitors);
        let _ = self.submit_locked(
            &mut st,
            PresentationKind::Resize {
                origin,
                size_logical: size,
            },
        );
    }

    /// Called by the shell's dismiss-event forwarder (the shell owns the async runtime).
    pub async fn dismissed(&self, event: DismissEvent) {
        match event {
            DismissEvent::Escape => self.escape().await,
            DismissEvent::ClickOutside => self.close().await,
        }
    }

    /// True while the session holds the captured Screen Translate image (diagnostics / tests).
    pub fn has_captured_image(&self) -> bool {
        self.state()
            .session
            .as_ref()
            .is_some_and(|s| s.image.is_some())
    }

    /// The cancellation primitive shared by `trigger` and the popup actions: bumps the
    /// generation, aborts the previous flow, spawns `make(self, generation)` and waits for it
    /// (a cancelled join is ignored; a panic of the flow task is logged with a fixed line and shown as a generic error while its generation is current). The previous flow's blocking gate job still finishes.
    pub(crate) async fn start<F, Fut>(&self, make: F)
    where
        F: FnOnce(Orchestrator, u64) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (handle, generation) = {
            let mut st = self.state();
            if st.working {
                self.set_status_locked(&mut st, crate::TrayStatus::Idle);
            }
            st.status_sent = false;
            st.generation += 1;
            st.sequence += 1;
            self.inner.fence.advance(PresentationId {
                generation: st.generation,
                sequence: st.sequence,
            });
            // A Hide still pending would be fenced out by the advance above and never run: the
            // popup would stay on screen with `Hidden` visibility and no watcher if the new flow
            // presents nothing (a cancelled Screen Translate pick). Re-queue it in the new
            // generation; `submit_locked` only enqueues, no native dispatch happens here.
            let reissue_hide = st.pending_hiding && matches!(st.visibility, Visibility::Pending(_));
            if matches!(st.visibility, Visibility::Pending(_)) {
                // A fenced non-Hide command (e.g. a Resize) leaves the popup where the last
                // ack put it: still on screen if that ack confirmed it.
                st.visibility = match st.last_visible {
                    Some(id) if !st.pending_hiding => Visibility::Visible(id),
                    _ => Visibility::Hidden,
                };
            }
            if reissue_hide {
                let _ = self.submit_locked(&mut st, PresentationKind::Hide);
            }
            let generation = st.generation;
            if let Some(previous) = st.current.take() {
                previous.abort();
            }
            let handle = tokio::spawn(make(self.clone(), generation));
            st.current = Some(handle.abort_handle());
            (handle, generation)
        };
        match handle.await {
            Ok(()) => {}
            // Superseded by a newer generation (or the runtime is shutting down).
            Err(e) if e.is_cancelled() => {}
            Err(e) if e.is_panic() => {
                // Fixed text only: the panic payload may hold user text.
                self.log("operation flow panicked");
                self.present_error(
                    generation,
                    UserMessageView::new(KEY_PLATFORM_GENERIC, vec!["internal error".to_string()]),
                );
            }
            Err(_) => {}
        }
        let mut st = self.state();
        if st.generation == generation && (st.working || !st.status_sent) {
            self.set_status_locked(&mut st, crate::TrayStatus::Idle);
        }
    }

    pub(crate) fn set_status_locked(&self, st: &mut SessionState, status: crate::TrayStatus) {
        st.status_sent = true;
        st.working = status == crate::TrayStatus::Working;
        if let Some(sink) = &self.deps().status {
            sink.status(status);
        }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, SessionState> {
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn deps(&self) -> &Deps {
        &self.inner.deps
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.state().generation == generation
    }

    pub(crate) fn log(&self, message: &str) {
        if let Some(log) = &self.deps().log {
            log(message);
        }
    }

    /// Shows or updates the popup unless `generation` is stale. A hidden popup is placed near
    /// the last known cursor.
    pub(crate) fn present(&self, generation: u64, model: &PopupViewModel) {
        let mut st = self.state();
        if st.generation != generation {
            return;
        }
        self.present_locked(&mut st, model);
    }

    // Caller holds the generation mutex through every synchronous side effect.
    pub(crate) fn present_locked(&self, st: &mut SessionState, model: &PopupViewModel) {
        self.present_inner(st, model, false);
    }

    /// Like `present_locked`, but a visible popup is moved to the cursor anchor too (the first
    /// Loading of a Screen Translate flow: the new region may be on another monitor).
    pub(crate) fn present_at_locked(&self, st: &mut SessionState, model: &PopupViewModel) {
        self.present_inner(st, model, true);
    }

    fn present_inner(&self, st: &mut SessionState, model: &PopupViewModel, reposition: bool) {
        match model.phase {
            PopupPhase::Loading { .. } => self.set_status_locked(st, crate::TrayStatus::Working),
            PopupPhase::Error(_) => self.set_status_locked(st, crate::TrayStatus::Error),
            PopupPhase::Result(_) => self.set_status_locked(st, crate::TrayStatus::Idle),
            _ => {}
        }
        // After a Replace of unknown outcome no later Result offers Replace again.
        let replace_disabled = st.session.as_ref().is_some_and(|s| s.replace_disabled);
        let hidden;
        let model = match &model.phase {
            PopupPhase::Result(r) if replace_disabled && r.show_replace => {
                hidden = model.clone().without_replace();
                &hidden
            }
            _ => model,
        };
        if let Some(session) = st.session.as_mut() {
            // The OCR phase's text is what Copy offers there.
            session.last_result = match &model.phase {
                PopupPhase::Result(result) => Some(result.text.clone()),
                PopupPhase::Ocr { text, .. } => Some(text.clone()),
                _ => None,
            };
            session.last_model =
                matches!(model.phase, PopupPhase::Result(_) | PopupPhase::Ocr { .. })
                    .then(|| model.clone());
        }
        let kind = if !reposition && matches!(st.visibility, Visibility::Visible(_)) {
            PresentationKind::Update {
                model: model.clone(),
            }
        } else {
            PresentationKind::Show {
                origin: popup_origin(st.size, st.cursor, &st.monitors),
                size_logical: st.size,
                model: model.clone(),
            }
        };
        let _ = self.submit_locked(st, kind);
    }

    pub fn visibility(&self) -> Visibility {
        self.state().visibility
    }

    pub(crate) fn submit_locked(
        &self,
        st: &mut SessionState,
        kind: PresentationKind,
    ) -> Result<AckReceiver, PresentationQueueError> {
        st.sequence += 1;
        let id = PresentationId {
            generation: st.generation,
            sequence: st.sequence,
        };
        self.inner.fence.advance(id);
        let hiding = matches!(kind, PresentationKind::Hide);
        match self.deps().popup.submit(PresentationCommand { id, kind }) {
            Ok(rx) => {
                st.visibility = Visibility::Pending(id);
                st.pending_hiding = hiding;
                Ok(rx)
            }
            Err(e) => {
                self.log_queue_error(e);
                Err(e)
            }
        }
    }

    /// Synchronous consumer callback, always before the command's oneshot is resolved.
    pub fn presentation_acked(&self, ack: PresentationAck) {
        let mut st = self.state();
        if ack.id.sequence <= st.acked_sequence {
            return;
        }
        st.acked_sequence = ack.id.sequence;
        let has_current_presentation = matches!(st.visibility, Visibility::Pending(id) | Visibility::Visible(id) if id.generation == st.generation);
        if ack.effect_left_visible
            && ack.result == Ok(PresentationVisibility::Superseded)
            && !has_current_presentation
            && st.last_visible.is_none()
        {
            let _ = self.submit_locked(&mut st, PresentationKind::Hide);
            return;
        }
        if st.visibility != Visibility::Pending(ack.id) {
            if ack.result == Ok(PresentationVisibility::Visible)
                && st.session.is_none()
                && st.visibility == Visibility::Hidden
            {
                let _ = self.submit_locked(&mut st, PresentationKind::Hide);
            }
            return;
        }
        match ack.result {
            Ok(PresentationVisibility::Visible) => {
                st.visibility = Visibility::Visible(ack.id);
                st.last_visible = Some(ack.id);
                let origin = popup_origin(st.size, st.cursor, &st.monitors);
                let rect = popup_rect(origin, st.size, &st.monitors);
                // Watcher calls have no native presentation dispatch/wait.
                if st.watching {
                    if st.watched_rect != Some(rect) {
                        self.deps().platform.dismiss.update_rect(rect);
                    }
                } else if self.deps().platform.dismiss.start(rect).is_err() {
                    self.log("popup dismiss watcher failed to start");
                } else {
                    st.watching = true;
                }
                st.watched_rect = Some(rect);
            }
            _ => {
                st.visibility = Visibility::Hidden;
                st.last_visible = None;
                if st.watching {
                    self.deps().platform.dismiss.stop();
                    st.watching = false;
                }
                if ack.result.is_err() {
                    self.log(if st.pending_hiding {
                        "popup hide failed"
                    } else {
                        "popup show failed"
                    });
                }
            }
        }
    }

    fn log_queue_error(&self, error: PresentationQueueError) {
        self.log(match error {
            PresentationQueueError::Full => "popup presentation queue full",
            PresentationQueueError::Closed => "popup presentation queue closed",
        });
    }

    /// Final Hide for a future shutdown caller. The caller supplies a deterministic deadline.
    pub async fn hide_and_wait(&self, deadline: impl Future<Output = ()>) -> bool {
        self.wait_for_hide(deadline).await.is_ok()
    }

    pub(crate) async fn wait_for_hide(
        &self,
        deadline: impl Future<Output = ()>,
    ) -> Result<(), HideWaitError> {
        let (command, previous, previous_hiding) = {
            let mut st = self.state();
            let previous = st.visibility;
            let previous_hiding = st.pending_hiding;
            st.sequence += 1;
            let id = PresentationId {
                generation: st.generation,
                sequence: st.sequence,
            };
            self.inner.fence.advance(id);
            st.visibility = Visibility::Pending(id);
            st.pending_hiding = true;
            (
                PresentationCommand {
                    id,
                    kind: PresentationKind::Hide,
                },
                previous,
                previous_hiding,
            )
        };
        let id = command.id;
        let receiver = match self.deps().popup.submit(command) {
            Ok(receiver) => receiver,
            Err(error) => {
                let mut st = self.state();
                if st.visibility == Visibility::Pending(id) {
                    st.visibility = previous;
                    st.pending_hiding = previous_hiding;
                }
                self.log_queue_error(error);
                return Err(HideWaitError::Queue(error));
            }
        };
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            ack = receiver => match ack {
                Ok(PresentationAck { result: Ok(PresentationVisibility::Hidden), .. }) if self.inner.fence.is_current(id) => Ok(()),
                Ok(PresentationAck { result: Err(_), .. }) => Err(HideWaitError::Failed),
                Ok(_) => Err(HideWaitError::Superseded),
                Err(_) => Err(HideWaitError::Disconnected),
            },
            () = &mut deadline => Err(HideWaitError::TimedOut),
        }
    }

    pub(crate) fn present_error(
        &self,
        generation: u64,
        message: crate::view_model::UserMessageView,
    ) {
        let auto_close = message.key == KEY_INPUT_BLOCKED;
        self.present(generation, &PopupViewModel::error(message, Vec::new(), &[]));
        if auto_close {
            self.schedule_auto_close(generation);
        }
    }

    /// Windows delivers neither clicks nor Esc of an elevated window to our hooks, so the
    /// administrator-app error could only be closed with the x. After `INPUT_BLOCKED_AUTO_CLOSE`
    /// it closes like `close()`, but only while `generation` is still the one on screen.
    fn schedule_auto_close(&self, generation: u64) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(INPUT_BLOCKED_AUTO_CLOSE).await;
            let mut st = me.state();
            if st.generation != generation {
                return;
            }
            let _ = me.submit_locked(&mut st, PresentationKind::Hide);
            me.deps().platform.dismiss.stop();
            st.watching = false;
            st.session = None;
        });
    }

    /// Shows the on-screen Result / OCR model again with `notice` (a failed Copy or Replace),
    /// so the user keeps the translation. Without a stored model it falls back to an error.
    pub(crate) fn present_notice(&self, generation: u64, notice: UserMessageView) {
        let mut st = self.state();
        if st.generation != generation {
            return;
        }
        let model = match st.session.as_ref().and_then(|s| s.last_model.clone()) {
            Some(m) => m.with_notice(notice),
            None => PopupViewModel::error(notice, Vec::new(), &[]),
        };
        self.present_locked(&mut st, &model);
    }

    /// After a successful Copy: drops a notice left by an earlier failure.
    pub(crate) fn clear_notice(&self, generation: u64) {
        let mut st = self.state();
        if st.generation != generation {
            return;
        }
        let model = match st.session.as_ref().and_then(|s| s.last_model.clone()) {
            Some(m) if m.notice.is_some() => m.without_notice(),
            _ => return,
        };
        self.present_locked(&mut st, &model);
    }

    async fn text_flow(&self, operation: AIOperation, source: TriggerSource, generation: u64) {
        {
            // A text operation ends any Screen Translate session: drop the captured image.
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            if let Some(session) = st.session.as_mut() {
                session.image = None;
            }
        }
        let d = self.deps();
        let (permissions, clipboard, keys, foreground, last_foreground, sleeper, monitors, log) = (
            d.platform.permissions.clone(),
            d.platform.clipboard.clone(),
            d.platform.keys.clone(),
            d.platform.foreground.clone(),
            d.platform.last_foreground.clone(),
            d.platform.sleeper.clone(),
            d.platform.monitors.clone(),
            d.log.clone(),
        );
        let job_log = log.clone();
        let captured = d
            .gate
            .run(move || {
                let note = |m: &str| {
                    if let Some(l) = &job_log {
                        l(m);
                    }
                };
                let cursor = monitors
                    .cursor_position()
                    .map_err(|_| note("cursor position unavailable"))
                    .ok();
                let monitor_list = monitors
                    .monitors()
                    .map_err(|_| note("monitor list unavailable"))
                    .ok();
                // Reading the selection needs Accessibility: ask once when it was never decided,
                // never when it was denied, and touch nothing (no focus change, no keystroke,
                // no clipboard access) without it.
                if let Err(e) =
                    ensure_permission(permissions.as_ref(), PermissionKind::Accessibility, &note)
                {
                    return Ok(Captured {
                        cursor,
                        monitors: monitor_list,
                        target: None,
                        selection: Err(e),
                    });
                }
                // A tray click left the tray menu or our own window in front: bring the window
                // the user was in back first. No remembered window, a failed restore and a
                // timeout all end as "nothing selected" (KEY_FOREGROUND_LOST would claim the
                // text is on the clipboard, which is false here).
                if source == TriggerSource::Tray {
                    let restored = last_foreground.last_external().is_some_and(|w| {
                        bring_to_front(
                            foreground.as_ref(),
                            sleeper.as_ref(),
                            w,
                            &ReplaceOptions::default(),
                        )
                    });
                    if !restored {
                        note("tray trigger: no external window to restore");
                        return Ok(Captured {
                            cursor,
                            monitors: monitor_list,
                            target: None,
                            selection: Ok(None),
                        });
                    }
                }
                let target = foreground.current();
                let options = CaptureOptions {
                    log,
                    ..Default::default()
                };
                let selection = capture_selection(
                    clipboard.as_ref(),
                    keys.as_ref(),
                    foreground.as_ref(),
                    sleeper.as_ref(),
                    &options,
                );
                Ok(Captured {
                    cursor,
                    monitors: monitor_list,
                    target,
                    selection,
                })
            })
            .await;
        if !self.is_current(generation) {
            return;
        }
        let captured = match captured {
            Ok(c) => c,
            Err(e) => {
                self.log("capture did not run");
                self.present_error(generation, gate_message(&e));
                return;
            }
        };
        {
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            if let Some(c) = captured.cursor {
                st.cursor = c;
            }
            if let Some(m) = captured.monitors {
                st.monitors = m;
            }
        }
        let text = match captured.selection {
            Ok(Some(text)) => text,
            Ok(None) => {
                self.log("capture: nothing selected");
                self.present_error(generation, nothing_selected());
                return;
            }
            Err(e) => {
                self.log("capture failed");
                self.present_error(generation, platform_message(&e));
                return;
            }
        };

        self.log(&format!("capture: {} characters", text.chars().count()));
        self.run_text(generation, operation, text, captured.target, false)
            .await;
    }

    /// Runs a text operation on `text` that is already in hand: what follows the capture of a
    /// selection, and the whole of an operation started on a clipboard history entry. With
    /// `replace_disabled` the session never offers Replace (there is no window to paste into).
    async fn run_text(
        &self,
        generation: u64,
        operation: AIOperation,
        text: String,
        target_window: Option<WindowHandle>,
        replace_disabled: bool,
    ) {
        let d = self.deps();
        let settings = d.config.settings();
        let chars = text.chars().count();
        if settings.max_input_chars > 0 && chars > settings.max_input_chars as usize {
            self.present_error(generation, max_input(chars, settings.max_input_chars));
            return;
        }
        let snapshot = d.config.snapshot();
        let detected_source = if operation_uses_auto_detect(operation) {
            detector::detect(&text).map(str::to_string)
        } else {
            None
        };
        let target_language = target_language_for(&settings, operation, &text);
        let primary = settings.active_provider;
        {
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            st.session = Some(Session {
                operation,
                text: text.clone(),
                captured: text.clone(),
                last_result: None,
                detected_source: detected_source.clone(),
                target_language: target_language.clone(),
                target_window,
                primary,
                image: None,
                last_model: None,
                replace_disabled,
            });
        }
        self.present(generation, &PopupViewModel::loading(operation, &text));
        self.run_and_present(
            generation,
            &settings,
            &snapshot,
            RunRequest {
                operation,
                text,
                detected_source,
                target_language,
                primary,
                allow_fallback: true,
            },
        )
        .await;
    }

    /// Runs the request, persists a success and shows the result or the error. Reused by the
    /// popup actions (Retry / Rewrite / Explain). A stale generation persists and shows nothing.
    pub(crate) async fn run_and_present(
        &self,
        generation: u64,
        settings: &Settings,
        snapshot: &ConfigSnapshot,
        request: RunRequest,
    ) {
        let operation = request.operation;
        let primary = request.primary;
        let outcome = self.deps().runner.run(request, snapshot).await;
        self.finish(generation, settings, snapshot, operation, primary, outcome)
            .await;
    }

    /// Commits a run outcome under the generation lock: persists a success and shows it or the
    /// error. A stale generation persists, shows and copies nothing. A Screen Translate success
    /// is then copied when `auto_copy_ocr` is on (mac `OperationPresenter.present`): the copy
    /// runs after the commit, so a result that was displayed is also copied.
    pub(crate) async fn finish(
        &self,
        generation: u64,
        settings: &Settings,
        snapshot: &ConfigSnapshot,
        operation: AIOperation,
        primary: ProviderType,
        outcome: Result<TranslationResult, TranslationError>,
    ) {
        let d = self.deps();
        let registry_has = |p: ProviderType| (d.registry_has)(p);
        let copy = {
            let mut st = self.state();
            if st.generation != generation {
                return;
            }
            match outcome {
                Ok(result) => {
                    let now = d.clock.now();
                    d.stores
                        .add_history(result.history_entry(now), settings.max_history_count);
                    if let Some(usage) = result.usage_record(now) {
                        d.stores.append_usage(usage);
                    }
                    let retry = retry_providers(result.provider, operation, snapshot, registry_has);
                    self.present_locked(&mut st, &PopupViewModel::result(&result, &retry));
                    (operation == AIOperation::ScreenTranslate && settings.auto_copy_ocr)
                        .then_some(result.translated)
                }
                Err(error) => {
                    let (message, details) = match &error {
                        TranslationError::MissingApiKey => (missing_key(primary), Vec::new()),
                        other => translation_error_view(other),
                    };
                    let retry = retry_providers(primary, operation, snapshot, registry_has);
                    self.present_locked(&mut st, &PopupViewModel::error(message, details, &retry));
                    None
                }
            }
        };
        if let Some(text) = copy {
            self.auto_copy(generation, text).await;
        }
    }

    /// Writes `text` to the clipboard through the gate (autoCopyOCR). A failure is logged
    /// without any text and not shown. `spawn_blocking` survives cancellation, so the
    /// generation is re-checked INSIDE the blocking closure right before `write_text`; the
    /// session mutex is taken only for that check, never during the write (a hung clipboard
    /// owner must not freeze the orchestrator). A sub-millisecond window remains between the
    /// check and the write.
    pub(crate) async fn auto_copy(&self, generation: u64, text: String) {
        if !self.is_current(generation) {
            return;
        }
        let clipboard = self.deps().platform.clipboard.clone();
        let me = self.clone();
        if self
            .deps()
            .gate
            .run(move || {
                if !me.is_current(generation) {
                    return Ok(());
                }
                clipboard.write_text(&text)
            })
            .await
            .is_err()
        {
            self.log("auto-copy failed");
        }
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use crate::fake::{FakeConfig, FakePersist, FakePopup};
    use lingopop_core::{http::FakeTransport, providers::ProviderRegistry, time::SystemClock};
    use std::sync::OnceLock;

    fn test_platform() -> Platform {
        use lingopop_platform::fake::*;
        struct Protector;
        impl lingopop_core::secrets::SecretProtector for Protector {
            fn protect(&self, _: &[u8]) -> Result<Vec<u8>, lingopop_core::secrets::ProtectError> {
                Ok(vec![])
            }
            fn unprotect(&self, _: &[u8]) -> Result<Vec<u8>, lingopop_core::secrets::ProtectError> {
                Ok(vec![])
            }
        }
        let sleeper = Arc::new(FakeSleeper::new());
        let clipboard = FakeClipboard::new(sleeper.clone());
        Platform {
            overlay: Arc::new(lingopop_platform::fake::FakeOverlay::new(Ok(None))),
            system: Arc::new(lingopop_platform::fake::FakeSystem::new(vec![])),
            login_item: Arc::new(FakeLoginItem::new()),
            popup_window: Arc::new(FakePopupWindow::default()),
            dismiss: Arc::new(FakeDismissWatcher::default()),
            keys: FakeKeys::new(clipboard.clone(), sleeper.clone()),
            clipboard,
            foreground: FakeForeground::new(None),
            last_foreground: lingopop_platform::fake::FakeLastForeground::new(None),
            monitors: Arc::new(FakeMonitors::new(Point { x: 0, y: 0 }, vec![])),
            capture: Arc::new(FakeCapture::new([0; 4])),
            ocr: Arc::new(FakeOcr::new(Err(PlatformError::OcrUnavailable))),
            permissions: Arc::new(lingopop_platform::AlwaysGranted),
            protector: Arc::new(Protector),
            sleeper,
        }
    }

    struct CheckedPopup {
        inner: OnceLock<std::sync::Weak<Inner>>,
        view: FakePopup,
    }
    impl PopupView for CheckedPopup {
        fn submit(&self, cmd: PresentationCommand) -> Result<AckReceiver, PresentationQueueError> {
            assert!(self
                .inner
                .get()
                .unwrap()
                .upgrade()
                .unwrap()
                .state
                .try_lock()
                .is_err());
            self.view.submit(cmd)
        }
        fn bind(&self, fence: Arc<PresentationFence>, sink: Arc<AckSink>) {
            self.view.bind(fence, sink);
        }
    }

    struct CheckedPersist {
        inner: OnceLock<std::sync::Weak<Inner>>,
        records: FakePersist,
    }
    impl Persist for CheckedPersist {
        fn add_history(&self, entry: HistoryEntry, max: u32) {
            // Deterministically pin the check/commit boundary: a newer start cannot bump
            // generation while persistence is in progress. No scheduling or timeout needed.
            let inner = self.inner.get().unwrap().upgrade().unwrap();
            assert!(
                inner.state.try_lock().is_err(),
                "generation bump must be excluded during persistence"
            );
            self.records.add_history(entry, max);
        }
        fn append_usage(&self, record: UsageRecord) {
            let inner = self.inner.get().unwrap().upgrade().unwrap();
            assert!(inner.state.try_lock().is_err());
            self.records.append_usage(record);
        }
    }

    #[tokio::test]
    async fn superseded_run_after_check_never_presents_or_persists() {
        let stores = Arc::new(CheckedPersist {
            inner: OnceLock::new(),
            records: FakePersist::new(),
        });
        let popup = Arc::new(CheckedPopup {
            inner: OnceLock::new(),
            view: FakePopup::new(),
        });
        let settings = Settings::default();
        let snapshot = ConfigSnapshot {
            magic_prompt: String::new(),
            fallbacks: Default::default(),
            connections: Default::default(),
            api_keys: Default::default(),
        };
        let me = Orchestrator::new(Deps {
            status: None,
            platform: test_platform(),
            runner: Arc::new(OperationRunner::new(
                ProviderRegistry::standard(),
                Arc::new(FakeTransport::json(200, r#"[[["B"]]]"#)),
            )),
            registry_has: Arc::new(|_| true),
            config: Arc::new(FakeConfig::new(settings.clone(), snapshot.clone())),
            stores: stores.clone(),
            popup: popup.clone(),
            gate: PlatformGate::new(Default::default()),
            clock: Arc::new(SystemClock),
            log: None,
            picker: Arc::new(crate::fake::FakePicker::new(Ok(None))),
        });
        stores.inner.set(Arc::downgrade(&me.inner)).unwrap();
        popup.inner.set(Arc::downgrade(&me.inner)).unwrap();
        me.state().generation = 2;
        me.popup_resized((300.0, 200.0));
        assert_eq!(me.state().generation, 2, "resize must not cancel a run");
        let request = || RunRequest {
            operation: AIOperation::Translate,
            text: "original".into(),
            detected_source: None,
            target_language: "German".into(),
            primary: ProviderType::GoogleFree,
            allow_fallback: false,
        };
        me.run_and_present(1, &settings, &snapshot, request()).await;
        assert!(stores.records.history().is_empty());
        assert!(popup.view.calls().is_empty());
        me.run_and_present(2, &settings, &snapshot, request()).await;
        assert_eq!(stores.records.history().len(), 1);
        assert!(
            matches!(&popup.view.calls()[0], crate::fake::PopupCall::ShowAt(_, m) if matches!(&m.phase, crate::view_model::PopupPhase::Result(r) if r.text == "B"))
        );
    }
}
