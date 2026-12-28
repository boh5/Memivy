//! macOS desktop entry points. Window state is not a second memory store.
use crate::{
    capture_panel,
    workspace::{HostResult, UiRecordKey, UiTopic, Workspace},
};
use memivy_core::vault::{Result as VaultResult, VaultError};
use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_foundation::{MainThreadMarker, NSRect, NSSize};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, io::Write, path::PathBuf, sync::Mutex, time::Instant};
use tauri::{Emitter, Manager, tray::TrayIconBuilder};
use tauri_nspanel::ManagerExt;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}

mod geometry;
mod termination;

use geometry::{Drag, Placement};
mod menu;

mod panel_events {
    // The pinned panel-event macro requires and repeats an explicit return type.
    #![allow(clippy::unused_unit)]
    tauri_nspanel::tauri_panel! {
        panel_event!(DesktopPanelEvents {
            window_did_resign_key(notification: &NSNotification) -> ()
        })
    }

    pub(super) fn install(app: &tauri::AppHandle) {
        use tauri::Emitter;
        use tauri_nspanel::ManagerExt;
        let handler = DesktopPanelEvents::new();
        let h = app.clone();
        handler.window_did_resign_key(move |_| {
            let _ = h.emit_to("capture", "desktop-blur", ());
        });
        app.get_webview_panel("capture")
            .unwrap()
            .set_event_handler(Some(handler.as_ref()));
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
struct Preferences {
    #[serde(default = "login_already_initialized")]
    login_initialized: bool,
    shortcut: String,
    visible: bool,
    pinned: bool,
    topic_id: Option<String>,
    source_app: String,
    position: Option<(i32, i32)>,
    position_scale: Option<f64>,
    last_memory: Option<String>,
}
fn login_already_initialized() -> bool {
    true
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            login_initialized: false,
            shortcut: "Alt+KeyM".into(),
            visible: true,
            pinned: false,
            topic_id: None,
            source_app: "Memivy".into(),
            position: None,
            position_scale: None,
            last_memory: None,
        }
    }
}
pub struct Desktop {
    login_operation: Mutex<()>,
    path: PathBuf,
    inner: Mutex<State>,
}
struct State {
    sequence: u64,
    topic: Option<UiTopic>,
    configured: bool,
    prefs: Preferences,
    expanded: bool,
    generation: u64,
    previous_pid: Option<i32>,
    opened: Option<Instant>,
    ready_ms: Option<u128>,
    error: Option<String>,
    drag: Drag,
    ready_windows: HashSet<String>,
    quit: Option<(u64, HashSet<String>)>,
    next_quit: u64,
    shortcut_down: bool,
    receipt: Option<u64>,
    receipt_pending: bool,
    next_receipt: u64,
    receipt_on_right: bool,
    handoff: Option<u64>,
    modal_open: bool,
}
#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub sequence: u64,
    pub expanded: bool,
    pub generation: u64,
    pub pinned: bool,
    pub visible: bool,
    pub shortcut: String,
    pub configured: bool,
    pub topic: Option<UiTopic>,
    pub source_app: String,
    pub last_memory: Option<String>,
    pub error: Option<String>,
    pub ready_ms: Option<u128>,
    pub receipt: bool,
    pub receipt_pending: bool,
    pub receipt_on_right: bool,
}
impl Desktop {
    fn remember_topic(&self, topic: UiTopic) -> bool {
        let mut state = self.inner.lock().unwrap();
        let enter_discussion = state.expanded && state.prefs.topic_id.is_none();
        state.prefs.topic_id = Some(topic.id.clone());
        state.topic = Some(topic);
        // The conversation is already durable. A failed optional window setting
        // remains visible, but must not prevent the Agent from starting.
        if let Err(error) = self.persist(&state.prefs) {
            state.error = Some(error.to_string());
        }
        enter_discussion
    }
    fn refresh_topic_title(&self, topic: &UiTopic) -> bool {
        let mut state = self.inner.lock().unwrap();
        let Some(current) = state
            .topic
            .as_mut()
            .filter(|current| current.id == topic.id)
        else {
            return false;
        };
        current.title.clone_from(&topic.title);
        true
    }
    pub fn new(path: PathBuf) -> Self {
        let (prefs, error) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Preferences>(&bytes) {
                Ok(p) => (p, None),
                Err(_) => (
                    Preferences {
                        login_initialized: true,
                        ..Default::default()
                    },
                    Some("desktop_settings_invalid".into()),
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Preferences::default(), None),
            Err(_) => (
                Preferences {
                    login_initialized: true,
                    ..Default::default()
                },
                Some("desktop_settings_unreadable".into()),
            ),
        };
        Self {
            login_operation: Mutex::new(()),
            path,
            inner: Mutex::new(State {
                sequence: 0,
                topic: None,
                configured: false,
                prefs,
                expanded: false,
                generation: 0,
                previous_pid: None,
                opened: None,
                ready_ms: None,
                error,
                drag: Drag::default(),
                ready_windows: HashSet::new(),
                quit: None,
                next_quit: 0,
                shortcut_down: false,
                receipt: None,
                receipt_pending: false,
                next_receipt: 0,
                receipt_on_right: false,
                handoff: None,
                modal_open: false,
            }),
        }
    }
    fn persist(&self, prefs: &Preferences) -> HostResult<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let temp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(prefs).map_err(|_| "desktop_settings_save_failed")?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|_| "desktop_settings_save_failed")?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(|_| "desktop_settings_save_failed")?;
        fs::rename(&temp, &self.path).map_err(|_| "desktop_settings_save_failed")?;
        if let Some(parent) = self.path.parent() {
            fs::File::open(parent)
                .and_then(|f| f.sync_all())
                .map_err(|_| "desktop_settings_confirm_failed")?;
        }
        Ok(())
    }
}
fn diagnostic(name: &str, milliseconds: u128) {
    #[cfg(debug_assertions)]
    if std::env::var_os("MEMIVY_ENTRY_DIAGNOSTICS").is_some() {
        eprintln!("{name}={milliseconds}");
    }
    #[cfg(not(debug_assertions))]
    let _ = (name, milliseconds);
}
fn require(window: &tauri::WebviewWindow) -> HostResult<()> {
    if matches!(window.label(), "main" | "capture") {
        Ok(())
    } else {
        Err("forbidden".into())
    }
}
fn login_status() -> String {
    let started = Instant::now();
    // SMAppService is available on the supported macOS version. No credentials or helpers.
    unsafe {
        let service: Retained<AnyObject> = msg_send![class!(SMAppService), mainAppService];
        let status: isize = msg_send![&*service, status];
        let result = match status {
            1 => "enabled",
            2 => "requires_approval",
            3 => "not_found",
            _ => "disabled",
        }
        .into();
        diagnostic("login_status_ms", started.elapsed().as_millis());
        result
    }
}
pub fn launched_at_login() -> bool {
    if std::env::args().any(|s| s == "--background") {
        return true;
    }
    unsafe {
        let manager: Retained<AnyObject> =
            msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
        let event: Option<Retained<AnyObject>> = msg_send![&*manager, currentAppleEvent];
        let Some(event) = event else {
            return false;
        };
        let props: Option<Retained<AnyObject>> =
            msg_send![&*event, paramDescriptorForKeyword: u32::from_be_bytes(*b"prdt")];
        let Some(props) = props else {
            return false;
        };
        let item: Option<Retained<AnyObject>> =
            msg_send![&*props, descriptorForKeyword: u32::from_be_bytes(*b"lgit")];
        item.is_some_and(|item| msg_send![&*item, booleanValue])
    }
}
fn snapshot(app: &tauri::AppHandle) -> Snapshot {
    let started = Instant::now();
    let desktop = app.state::<Desktop>();
    let mut s = desktop.inner.lock().unwrap();
    s.sequence += 1;
    let p = &s.prefs;
    let result = Snapshot {
        sequence: s.sequence,
        expanded: s.expanded,
        generation: s.generation,
        pinned: p.pinned,
        visible: p.visible,
        shortcut: p.shortcut.clone(),
        configured: s.configured,
        topic: s.topic.clone(),
        source_app: p.source_app.clone(),
        last_memory: p.last_memory.clone(),
        error: s.error.clone(),
        ready_ms: s.ready_ms,
        receipt: s.receipt.is_some(),
        receipt_pending: s.receipt_pending,
        receipt_on_right: s.receipt_on_right,
    };
    diagnostic("snapshot_ms", started.elapsed().as_millis());
    result
}
// Context IO is separate from geometry/focus snapshots. A failed read must not
// convert a live discussion into a new capture surface.
struct DesktopContext {
    topic_id: Option<String>,
    previous_title: Option<String>,
    topic: Option<VaultResult<UiTopic>>,
    configured: bool,
}
fn read_context(app: &tauri::AppHandle) -> DesktopContext {
    let desktop = app.state::<Desktop>();
    let (topic_id, previous_title) = {
        let state = desktop.inner.lock().unwrap();
        (
            state.prefs.topic_id.clone(),
            state.topic.as_ref().map(|topic| topic.title.clone()),
        )
    };
    let store = app.state::<Workspace>().store();
    let topic = topic_id
        .as_ref()
        .map(|id| crate::workspace::load_topic(&store, id));
    let configured = crate::workspace::model_available(&app.state::<Workspace>());
    DesktopContext {
        topic_id,
        previous_title,
        topic,
        configured,
    }
}
// Call only on the main thread, where all preference read/modify/write operations
// are serialized with change(), open(), and the window lifecycle.
fn apply_context(desktop: &Desktop, context: DesktopContext) {
    let mut state = desktop.inner.lock().unwrap();
    state.configured = context.configured;
    if state.prefs.topic_id == context.topic_id {
        match context.topic {
            Some(Ok(mut value)) => {
                if let Some(current) = state
                    .topic
                    .as_ref()
                    .filter(|current| current.id == value.id)
                    && Some(current.title.as_str()) != context.previous_title.as_deref()
                {
                    // An auxiliary title arrived after this read began. Its
                    // database write does not change the conversation timestamp.
                    value.title.clone_from(&current.title);
                }
                state.topic = Some(value);
            }
            None => state.topic = None,
            Some(Err(VaultError::Unavailable)) => {
                state.topic = None;
                state.prefs.topic_id = None;
                if let Err(error) = desktop.persist(&state.prefs) {
                    state.error = Some(error.to_string());
                }
            }
            Some(Err(error)) => {
                state.error = Some(crate::errors::HostError::from(error).to_string())
            }
        }
    }
}
fn publish(app: &tauri::AppHandle) {
    let _ = app.emit("desktop-state", snapshot(app));
}
pub fn refresh_topic_title(app: &tauri::AppHandle, topic: &UiTopic) {
    if app.state::<Desktop>().refresh_topic_title(topic) {
        publish(app);
    }
}
pub fn reset_topic_on_vault_switch(app: &tauri::AppHandle) {
    let h = app.clone();
    let _ = app.run_on_main_thread(move || {
        let desktop = h.state::<Desktop>();
        {
            let mut state = desktop.inner.lock().unwrap();
            state.topic = None;
            state.prefs.topic_id = None;
            state.prefs.last_memory = None;
            state.receipt = None;
            state.receipt_pending = false;
            let _ = desktop.persist(&state.prefs);
        }
        publish(&h);
    });
}
// Main thread only. AppKit screen and panel frames are logical points in one
// global coordinate space, independent of each screen's backing scale.
fn screens() -> HostResult<Vec<objc2::rc::Retained<objc2_app_kit::NSScreen>>> {
    let marker = MainThreadMarker::new().ok_or("window_operation_failed")?;
    let screens: Vec<_> = objc2_app_kit::NSScreen::screens(marker).iter().collect();
    if screens.is_empty() {
        return Err("display_unavailable".into());
    }
    Ok(screens)
}
fn layout(app: &tauri::AppHandle, width: f64, height: f64, placement: Placement) -> HostResult<()> {
    layout_panel(app, NSSize::new(width, height), placement, false)
}

fn layout_leaf(app: &tauri::AppHandle, placement: Placement, receipt: bool) -> HostResult<()> {
    layout_panel(app, geometry::LEAF_SIZE, placement, receipt)
}

fn layout_panel(
    app: &tauri::AppHandle,
    size: NSSize,
    placement: Placement,
    receipt: bool,
) -> HostResult<()> {
    let panel = app
        .get_webview_panel("capture")
        .map_err(|_| "capture_window_unavailable")?;
    let native = panel.as_panel();
    let displays = screens()?;
    let display_frames: Vec<_> = displays.iter().map(|screen| screen.frame()).collect();
    let primary_top = display_frames[0].origin.y + display_frames[0].size.height;
    let desktop = app.state::<Desktop>();
    let (saved, receipt_on_right) = {
        let state = desktop.inner.lock().unwrap();
        let saved = state.prefs.position.map(|position| {
            let scale = state
                .prefs
                .position_scale
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .unwrap_or_else(|| {
                    let geometry: Vec<_> = displays
                        .iter()
                        .map(|screen| (screen.frame(), screen.backingScaleFactor()))
                        .collect();
                    geometry::legacy_position_scale(position, primary_top, &geometry)
                });
            geometry::saved_leaf(position, scale, primary_top)
        });
        (saved, state.receipt_on_right)
    };
    let previous = native.frame();
    let anchor = geometry::leaf_anchor_frame(previous, receipt_on_right);
    let destination = match placement {
        Placement::Cursor => objc2_app_kit::NSEvent::mouseLocation(),
        Placement::SavedLeaf => saved
            .map(|point| geometry::center(NSRect::new(point, geometry::LEAF_SIZE)))
            .unwrap_or_else(|| geometry::center(anchor)),
        Placement::KeepAnchor | Placement::KeepTop => geometry::center(anchor),
    };
    let display = &displays[geometry::screen_for_point(&display_frames, destination)];
    let area = display.visibleFrame();
    let frame = geometry::panel_frame(size, placement, anchor, saved, area);
    let (next, on_right) = if receipt {
        geometry::receipt_frame(frame, area)
    } else {
        (frame, false)
    };
    {
        let mut state = desktop.inner.lock().unwrap();
        state.receipt_on_right = on_right;
        if next != previous {
            state.drag.relayout(previous, next);
        }
    }
    if next != previous {
        native.setFrame_display_animate(next, true, false);
    }
    Ok(())
}
pub fn open(app: &tauri::AppHandle, at_cursor: bool) -> HostResult<()> {
    let started = Instant::now();
    let panel = app
        .get_webview_panel("capture")
        .map_err(|_| "capture_window_unavailable")?;
    let front = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication();
    let desktop = app.state::<Desktop>();
    let (was_expanded, discussion);
    {
        let mut s = desktop.inner.lock().unwrap();
        was_expanded = s.expanded;
        if !was_expanded {
            s.previous_pid = front.as_ref().map(|p| p.processIdentifier());
            let store = app.state::<Workspace>().store();
            let draft_key = s
                .prefs
                .topic_id
                .as_ref()
                .map(|id| format!("discussion:{id}"))
                .unwrap_or_else(|| "quick_input".into());
            if crate::workspace::read_draft_body_empty(&store, &draft_key)
                .map_err(crate::errors::HostError::from)?
            {
                s.prefs.source_app = front
                    .as_ref()
                    .and_then(|p| p.localizedName())
                    .map(|n| n.to_string())
                    .unwrap_or_default();
            }
        }
        let persist_started = Instant::now();
        desktop.persist(&s.prefs)?;
        diagnostic("entry_prefs_ms", persist_started.elapsed().as_millis());
        s.expanded = true;
        s.handoff = None;
        s.generation += 1;
        s.drag.cancel();
        s.opened = Some(started);
        s.ready_ms = None;
        discussion = s.prefs.topic_id.is_some();
    }
    layout(
        app,
        500.0,
        if discussion { 620.0 } else { 260.0 },
        if !was_expanded && at_cursor {
            Placement::Cursor
        } else {
            Placement::KeepAnchor
        },
    )?;
    capture_panel::set_accepts_keyboard(true);
    panel.show_and_make_key();
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.as_ref().set_focus();
    }
    publish(app);
    diagnostic("entry_native_ms", started.elapsed().as_millis());
    Ok(())
}
fn collapse(app: &tauri::AppHandle, restore: bool) -> HostResult<()> {
    let started = Instant::now();
    let panel = app
        .get_webview_panel("capture")
        .map_err(|_| "capture_window_unavailable")?;
    let was_key = panel.as_panel().isKeyWindow();
    let (pid, visible, receipt) = {
        let desktop = app.state::<Desktop>();
        let mut s = desktop.inner.lock().unwrap();
        s.expanded = false;
        s.handoff = None;
        s.generation += 1;
        s.drag.cancel();
        (s.previous_pid, s.prefs.visible, s.receipt.is_some())
    };
    panel.hide();
    capture_panel::set_accepts_keyboard(false);
    layout_leaf(app, Placement::SavedLeaf, receipt)?;
    if visible {
        panel.order_front_regardless();
    }
    if restore && was_key {
        let front = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication();
        let current = front.as_ref().map(|p| p.processIdentifier());
        // Do not steal focus from a newly selected app while a disk write was pending.
        if (current == Some(std::process::id() as i32) || current == pid)
            && let Some(previous) = pid.and_then(
                objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier,
            )
        {
            previous.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
        }
    }
    publish(app);
    diagnostic("collapse_native_ms", started.elapsed().as_millis());
    Ok(())
}
pub fn show_main(app: &tauri::AppHandle) -> HostResult<()> {
    let w = app
        .get_webview_window("main")
        .ok_or("main_window_unavailable")?;
    w.show()
        .and_then(|_| w.set_focus())
        .and_then(|_| w.as_ref().set_focus())
        .map_err(|_| "main_window_unavailable".into())
}
pub(crate) fn parse_shortcut(text: &str) -> HostResult<Shortcut> {
    if text.len() > 100 {
        return Err("shortcut_invalid".into());
    }
    let shortcut: Shortcut = text.parse().map_err(|_| "shortcut_invalid")?;
    if !shortcut
        .mods
        .intersects(Modifiers::CONTROL | Modifiers::SUPER | Modifiers::ALT)
        || shortcut.mods.contains(Modifiers::CONTROL | Modifiers::ALT)
    {
        return Err("shortcut_modifiers_required".into());
    }
    if shortcut.key == Code::Space
        || (shortcut.mods.contains(Modifiers::SUPER)
            && matches!(shortcut.key, Code::KeyQ | Code::KeyW | Code::Tab))
    {
        return Err("shortcut_reserved".into());
    }
    Ok(shortcut)
}

fn optional_shortcut(text: &str) -> HostResult<Option<Shortcut>> {
    if text.is_empty() {
        Ok(None)
    } else {
        parse_shortcut(text).map(Some)
    }
}

fn register(app: &tauri::AppHandle, text: &str) -> HostResult<()> {
    let Some(shortcut) = optional_shortcut(text)? else {
        return Ok(());
    };
    if app.global_shortcut().is_registered(shortcut) {
        return Err("shortcut_taken".into());
    }
    app.global_shortcut()
        .on_shortcut(shortcut, |app, shortcut, e| {
            let shortcut = *shortcut;
            let app = app.clone();
            let h = app.clone();
            let _ = app.run_on_main_thread(move || {
                {
                    let d = h.state::<Desktop>();
                    let mut s = d.inner.lock().unwrap();
                    if optional_shortcut(&s.prefs.shortcut).ok().flatten() != Some(shortcut) {
                        return;
                    }
                    if e.state == ShortcutState::Released {
                        s.shortcut_down = false;
                        return;
                    }
                    if s.shortcut_down {
                        return;
                    }
                    s.shortcut_down = true;
                }
                let (expanded, generation) = {
                    let d = h.state::<Desktop>();
                    let s = d.inner.lock().unwrap();
                    (s.expanded, s.generation)
                };
                if expanded
                    && h.get_webview_panel("capture")
                        .is_ok_and(|p| p.as_panel().isKeyWindow())
                {
                    let _ = h.emit_to("capture", "desktop-dismiss-request", generation);
                } else if let Err(e) = open(&h, true) {
                    set_error(&h, e.to_string());
                }
            });
        })
        .map_err(|_| "shortcut_register_failed".into())
}
pub(crate) fn set_error(app: &tauri::AppHandle, error: String) {
    app.state::<Desktop>().inner.lock().unwrap().error = Some(error);
    publish(app);
}
pub(crate) use menu::update_menu;
pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let path = app.state::<Workspace>().app_dir.join("desktop.json");
    let development = app.config().identifier == crate::storage::DEVELOPMENT_IDENTIFIER;
    let fresh = !path.exists();
    let desktop = Desktop::new(path);
    if development && fresh {
        let mut state = desktop.inner.lock().unwrap();
        state.prefs.shortcut = "Alt+Shift+KeyM".into();
        state.prefs.login_initialized = true;
    }
    app.manage(desktop);
    apply_context(&app.state::<Desktop>(), read_context(app.handle()));
    termination::install(app.handle())?;
    capture_panel::configure(app.handle())?;
    panel_events::install(app.handle());
    TrayIconBuilder::with_id("memivy")
        .icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/tray-icon.png"
        ))?)
        .icon_as_template(true)
        .tooltip(app.package_info().name.clone())
        .on_menu_event(menu::handle_event)
        .build(app)?;
    crate::i18n::update_native(app.handle());
    let p = app.state::<Desktop>().inner.lock().unwrap().prefs.clone();
    if let Err(e) = register(app.handle(), &p.shortcut) {
        set_error(app.handle(), e.to_string());
    }
    if !development && !p.login_initialized {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(error) =
                objc2::rc::autoreleasepool(|_| set_login_enabled(&handle, true, true))
            {
                set_error(&handle, error.to_string());
            }
        });
    }
    layout_leaf(app.handle(), Placement::SavedLeaf, false)?;
    if p.visible {
        app.get_webview_panel("capture")
            .unwrap()
            .order_front_regardless();
    }
    if !launched_at_login() {
        show_main(app.handle())?;
    }
    Ok(())
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    shortcut: Option<String>,
    visible: Option<bool>,
    pinned: Option<bool>,
    topic_id: Option<String>,
    clear_topic: Option<bool>,
}
fn change(app: &tauri::AppHandle, patch: Patch) -> HostResult<()> {
    let desktop = app.state::<Desktop>();
    if desktop.inner.lock().unwrap().modal_open
        && (patch.topic_id.is_some() || patch.clear_topic == Some(true))
    {
        return Err("desktop_dialog_active".into());
    }
    let old = desktop.inner.lock().unwrap().prefs.clone();
    let mut p = old.clone();
    let mut next_topic = None;
    let shortcut_requested = patch.shortcut.is_some();
    if let Some(v) = patch.shortcut {
        optional_shortcut(&v)?;
        p.shortcut = v;
    }
    if let Some(v) = patch.visible {
        p.visible = v;
    }
    if let Some(v) = patch.pinned {
        p.pinned = v;
    }
    if let Some(id) = patch.topic_id {
        let store = app.state::<Workspace>().store();
        let topic =
            crate::workspace::load_topic(&store, &id).map_err(crate::errors::HostError::from)?;
        next_topic = Some(Some(topic));
        p.topic_id = Some(id);
    }
    if patch.clear_topic == Some(true) {
        next_topic = Some(None);
        p.topic_id = None;
    }
    let changed = old.shortcut != p.shortcut;
    let retry = shortcut_requested
        && !changed
        && optional_shortcut(&p.shortcut)?
            .is_some_and(|shortcut| !app.global_shortcut().is_registered(shortcut));
    if retry {
        register(app, &p.shortcut)?;
    }
    if changed {
        register(app, &p.shortcut)?;
        if let Some(shortcut) = optional_shortcut(&old.shortcut)?
            && app.global_shortcut().unregister(shortcut).is_err()
        {
            if let Some(shortcut) = optional_shortcut(&p.shortcut)? {
                let _ = app.global_shortcut().unregister(shortcut);
            }
            return Err("shortcut_remove_failed".into());
        }
    }
    let mut s = desktop.inner.lock().unwrap();
    p.login_initialized = s.prefs.login_initialized;
    if let Err(e) = desktop.persist(&p) {
        if changed {
            if let Some(shortcut) = optional_shortcut(&p.shortcut)? {
                let _ = app.global_shortcut().unregister(shortcut);
            }
            let _ = register(app, &old.shortcut);
        }
        return Err(e);
    }
    {
        s.prefs = p.clone();
        if changed {
            s.shortcut_down = false;
        }
        if let Some(topic) = next_topic {
            s.topic = topic;
        }
        s.error = None;
    }
    drop(s);
    if !p.visible && !snapshot(app).expanded {
        collapse(app, false)?;
    } else if !snapshot(app).expanded {
        let receipt = desktop.inner.lock().unwrap().receipt.is_some();
        layout_leaf(app, Placement::SavedLeaf, receipt)?;
        app.get_webview_panel("capture")
            .map_err(|_| "capture_window_unavailable")?
            .order_front_regardless();
    }
    if snapshot(app).expanded && p.topic_id != old.topic_id {
        layout(
            app,
            500.0,
            if p.topic_id.is_some() { 620.0 } else { 260.0 },
            Placement::KeepAnchor,
        )?;
    }
    update_menu(app).map_err(|_| "native_menu_unavailable")?;
    publish(app);
    Ok(())
}
pub(crate) async fn on_main<T: Send + 'static>(
    app: &tauri::AppHandle,
    work: impl FnOnce(tauri::AppHandle) -> HostResult<T> + Send + 'static,
) -> HostResult<T> {
    let h = app.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(work(h));
    })
    .map_err(|_| "window_operation_failed")?;
    rx.await.map_err(|_| "window_operation_failed")?
}
#[tauri::command]
pub async fn desktop_state(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> HostResult<Snapshot> {
    require(&window)?;
    let context_app = app.clone();
    let context = tauri::async_runtime::spawn_blocking(move || read_context(&context_app))
        .await
        .map_err(|_| "desktop_status_failed")?;
    on_main(&app, move |h| {
        apply_context(&h.state::<Desktop>(), context);
        Ok(snapshot(&h))
    })
    .await
}
#[tauri::command]
pub fn desktop_modal(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    open: bool,
) -> HostResult<()> {
    if window.label() != "capture" {
        return Err("capture_window_required".into());
    }
    app.state::<Desktop>().inner.lock().unwrap().modal_open = open;
    Ok(())
}
#[tauri::command]
pub async fn desktop_update(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    patch: Patch,
) -> HostResult<Snapshot> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    on_main(&app, move |h| {
        change(&h, patch)?;
        Ok(snapshot(&h))
    })
    .await
}
#[tauri::command]
pub async fn desktop_open(app: tauri::AppHandle, window: tauri::WebviewWindow) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let at_cursor = window.label() == "main";
    on_main(&app, move |h| open(&h, at_cursor)).await
}
#[tauri::command]
pub async fn desktop_dismiss(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    generation: u64,
    reason: String,
    requested_at: Option<u128>,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    on_main(&app, move |h| {
        let (active, pinned, handing_off) = {
            let d = h.state::<Desktop>();
            let s = d.inner.lock().unwrap();
            (
                s.generation == generation && s.expanded,
                s.prefs.pinned,
                s.handoff == Some(generation),
            )
        };
        if !active {
            return Ok(());
        }
        if reason == "blur"
            && (handing_off
                || pinned
                || h.get_webview_panel("capture")
                    .is_ok_and(|p| p.as_panel().isKeyWindow()))
        {
            return Ok(());
        }
        if reason == "saved" && pinned {
            return Ok(());
        }
        collapse(&h, reason != "blur")?;
        if let Some(start) = requested_at {
            diagnostic(
                "dismiss_total_ms",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .saturating_sub(start),
            );
        }
        Ok(())
    })
    .await
}
#[tauri::command]
pub async fn desktop_composer_resize(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    generation: u64,
    height: f64,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    if window.label() != "capture" || !height.is_finite() {
        return Err("window_size_invalid".into());
    }
    on_main(&app, move |h| {
        let desktop = h.state::<Desktop>();
        let s = desktop.inner.lock().unwrap();
        if !s.expanded || s.generation != generation || (s.prefs.topic_id.is_some()) {
            return Ok(());
        }
        drop(s);
        layout(&h, 500.0, height.clamp(260.0, 620.0), Placement::KeepTop)
    })
    .await
}
#[tauri::command]
pub async fn desktop_ready(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    generation: Option<u64>,
) -> HostResult<()> {
    require(&window)?;
    on_main(&app, move |h| {
        let native_focus = h
            .get_webview_panel("capture")
            .is_ok_and(|p| p.as_panel().isKeyWindow());
        let desktop = h.state::<Desktop>();
        let mut s = desktop.inner.lock().unwrap();
        s.ready_windows.insert(window.label().into());
        if window.label() == "capture"
            && native_focus
            && generation == Some(s.generation)
            && s.ready_ms.is_none()
        {
            s.ready_ms = s.opened.map(|t| t.elapsed().as_millis());
            diagnostic("entry_ready_ms", s.ready_ms.unwrap_or_default());
        }
        Ok(())
    })
    .await
}
pub(crate) async fn remember_topic(app: &tauri::AppHandle, topic: &UiTopic) -> HostResult<()> {
    let topic = topic.clone();
    on_main(app, move |app| {
        let desktop = app.state::<Desktop>();
        if desktop.remember_topic(topic)
            && let Err(error) = layout(&app, 500.0, 620.0, Placement::KeepTop)
        {
            // Input is already saved; an optional panel resize must not stop it.
            desktop.inner.lock().unwrap().error = Some(error.to_string());
        }
        publish(&app);
        Ok(())
    })
    .await
}

pub(crate) async fn record_completed(
    app: &tauri::AppHandle,
    topic_id: &str,
    memory_id: Option<String>,
    pending: bool,
) -> HostResult<()> {
    let topic_id = topic_id.to_owned();
    let accepted = on_main(app, move |h| {
        let desktop = h.state::<Desktop>();
        let mut state = desktop.inner.lock().unwrap();
        if state.prefs.topic_id.as_deref() != Some(&topic_id) {
            return Ok(None);
        }
        state.next_receipt += 1;
        let receipt_id = state.next_receipt;
        state.receipt = Some(receipt_id);
        state.receipt_pending = pending;
        if let Some(mem) = memory_id {
            state.prefs.last_memory = Some(mem);
        }
        if let Err(error) = desktop.persist(&state.prefs) {
            state.error = Some(error.to_string());
        }
        let show = !state.expanded && state.prefs.visible;
        drop(state);
        if show && let Err(error) = layout_leaf(&h, Placement::KeepAnchor, true) {
            desktop.inner.lock().unwrap().error = Some(error.to_string());
        }
        publish(&h);
        Ok(Some(receipt_id))
    })
    .await?;
    if let Some(receipt_id) = accepted {
        let timer_app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2800)).await;
            let _ = on_main(&timer_app, move |h| {
                let desktop = h.state::<Desktop>();
                let mut state = desktop.inner.lock().unwrap();
                if state.receipt != Some(receipt_id) {
                    return Ok(());
                }
                state.receipt = None;
                state.receipt_pending = false;
                let expanded = state.expanded;
                drop(state);
                if !expanded && let Err(error) = layout_leaf(&h, Placement::KeepAnchor, false) {
                    desktop.inner.lock().unwrap().error = Some(error.to_string());
                }
                publish(&h);
                Ok(())
            })
            .await;
        });
    }
    Ok(())
}
#[derive(Clone, Serialize)]
pub struct MainRoute {
    pub generation: u64,
    pub topic: Option<UiTopic>,
    pub quick: bool,
    pub record: Option<UiRecordKey>,
    pub settings: bool,
}
#[tauri::command]
pub async fn desktop_expand(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    record: Option<UiRecordKey>,
    settings: bool,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    on_main(&app, move |h| {
        if !h
            .state::<Desktop>()
            .inner
            .lock()
            .unwrap()
            .ready_windows
            .contains("main")
        {
            return Err("window_not_ready".into());
        }
        let s = snapshot(&h);
        let route = MainRoute {
            generation: s.generation,
            topic: s.topic,
            quick: true,
            record,
            settings,
        };
        h.state::<Desktop>().inner.lock().unwrap().handoff = Some(s.generation);
        if let Err(error) = show_main(&h).and_then(|_| {
            h.emit_to("main", "desktop-route", route)
                .map_err(|_| crate::errors::HostError::new("window_not_ready"))
        }) {
            h.state::<Desktop>().inner.lock().unwrap().handoff = None;
            return Err(error);
        }
        Ok(())
    })
    .await
}
#[tauri::command]
pub async fn desktop_handoff_ready(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    generation: u64,
    failed: Option<bool>,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    if window.label() != "main" {
        return Err("main_window_required".into());
    }
    on_main(&app, move |h| {
        if snapshot(&h).generation == generation {
            h.state::<Desktop>().inner.lock().unwrap().handoff = None;
            if failed == Some(true) {
                Ok(())
            } else {
                collapse(&h, false)
            }
        } else {
            Ok(())
        }
    })
    .await
}
#[tauri::command]
pub async fn desktop_menu(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    x: f64,
    y: f64,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    if window.label() != "capture" {
        return Err("capture_window_required".into());
    }
    if !x.is_finite() || !y.is_finite() {
        return Err("desktop_menu_failed".into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Menu tracking runs a nested AppKit loop. Enter it outside Tao's event
    // callback so queued IPC, including the quit acknowledgement, can run.
    dispatch2::DispatchQueue::main().exec_async(move || {
        let _ = tx.send(menu::popup(&app, &window, x, y));
    });
    rx.await.map_err(|_| "window_operation_failed")?
}
#[tauri::command]
pub async fn desktop_drag(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    gesture: u64,
    generation: u64,
    phase: String,
    x: f64,
    y: f64,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    if window.label() != "capture" {
        return Err("capture_window_required".into());
    }
    if !x.is_finite() || !y.is_finite() {
        return Err("window_drag_invalid".into());
    }
    on_main(&app, move |h| {
        let panel = h
            .get_webview_panel("capture")
            .map_err(|_| "capture_window_unavailable")?;
        let native = panel.as_panel();
        let desktop = h.state::<Desktop>();
        let current = native.frame();
        let (mut frame, finished) = {
            let mut state = desktop.inner.lock().unwrap();
            if state.generation != generation {
                return Ok(());
            }
            match phase.as_str() {
                "start" => {
                    if !state.drag.start(gesture, current) {
                        return Ok(());
                    }
                    (state.drag.frame(gesture, x, y).unwrap(), false)
                }
                "move" | "end" => {
                    let Some(frame) = state.drag.frame(gesture, x, y) else {
                        return Ok(());
                    };
                    let finished = phase == "end";
                    if finished {
                        state.drag.finish(gesture);
                    }
                    (frame, finished)
                }
                "cancel" => {
                    if !state.drag.finish(gesture) {
                        return Ok(());
                    }
                    (current, true)
                }
                _ => return Err("window_drag_invalid".into()),
            }
        };
        let displays = screens()?;
        let display_frames: Vec<_> = displays.iter().map(|screen| screen.frame()).collect();
        let display =
            &displays[geometry::screen_for_point(&display_frames, geometry::center(frame))];
        if finished {
            frame = geometry::fit_and_clamp(frame, display.visibleFrame());
        }
        // Synchronous on the AppKit thread: the final frame is committed before
        // persistence. No queued cursor sample can move the panel after release.
        if frame != current {
            native.setFrame_display_animate(frame, true, false);
        }
        if finished {
            let primary_top = display_frames[0].origin.y + display_frames[0].size.height;
            let scale = display.backingScaleFactor();
            let mut state = desktop.inner.lock().unwrap();
            let anchor = geometry::leaf_anchor_frame(native.frame(), state.receipt_on_right);
            state.prefs.position = Some(geometry::save_leaf(anchor, scale, primary_top));
            state.prefs.position_scale = Some(scale);
            desktop.persist(&state.prefs)?;
        }
        Ok(())
    })
    .await
}
#[tauri::command]
pub async fn desktop_login_status(window: tauri::WebviewWindow) -> HostResult<String> {
    let _update_work = crate::updates::work()?;
    if window.label() != "main" {
        return Err("main_window_required".into());
    }
    // ServiceManagement synchronously talks to a system service. Query only
    // when Settings needs it, and never block AppKit's window/event thread.
    tauri::async_runtime::spawn_blocking(|| objc2::rc::autoreleasepool(|_| login_status()))
        .await
        .map_err(|_| "login_status_failed".into())
}
#[tauri::command]
pub async fn desktop_login(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    enabled: Option<bool>,
) -> HostResult<String> {
    let _update_work = crate::updates::work()?;
    if window.label() != "main" {
        return Err("main_window_required".into());
    }
    if let Some(enabled) = enabled {
        tauri::async_runtime::spawn_blocking(move || {
            objc2::rc::autoreleasepool(|_| set_login_enabled(&app, enabled, false))
        })
        .await
        .map_err(|_| "login_update_failed")?
    } else {
        on_main(&app, move |_| {
            unsafe {
                let _: () = msg_send![class!(SMAppService), openSystemSettingsLoginItems];
            }
            Ok(login_status())
        })
        .await
    }
}
fn set_login_enabled(app: &tauri::AppHandle, enabled: bool, initial: bool) -> HostResult<String> {
    let desktop = app.state::<Desktop>();
    let _operation = desktop.login_operation.lock().unwrap();
    if initial && desktop.inner.lock().unwrap().prefs.login_initialized {
        return Ok(login_status());
    }
    unsafe {
        let service: Retained<AnyObject> = msg_send![class!(SMAppService), mainAppService];
        let mut error: Option<Retained<objc2_foundation::NSError>> = None;
        let ok: bool = if enabled {
            msg_send![&*service,registerAndReturnError:&mut error]
        } else {
            msg_send![&*service,unregisterAndReturnError:&mut error]
        };
        if !ok {
            return Err("login_update_failed".into());
        }
    }
    let mut state = desktop.inner.lock().unwrap();
    let mut prefs = state.prefs.clone();
    prefs.login_initialized = true;
    desktop.persist(&prefs)?;
    state.prefs = prefs;
    drop(state);
    let status = login_status();
    let _ = app.emit("desktop-login-changed", &status);
    Ok(status)
}

pub(crate) fn ready_for_update(app: &tauri::AppHandle) -> bool {
    let d = app.state::<Desktop>();
    let s = d.inner.lock().unwrap();
    s.quit.is_none()
        && app
            .webview_windows()
            .keys()
            .all(|label| s.ready_windows.contains(label))
}
pub fn request_quit(app: &tauri::AppHandle) {
    if crate::updates::installing(app) {
        termination::reply(false);
        return;
    }
    let (id, windows) = {
        let d = app.state::<Desktop>();
        let mut s = d.inner.lock().unwrap();
        if s.quit.is_some() {
            return;
        }
        s.next_quit += 1;
        let id = s.next_quit;
        let windows = s.ready_windows.clone();
        s.quit = Some((id, windows.clone()));
        (id, windows)
    };
    crate::updates::quit_requested(app, id);
    if windows.is_empty() {
        finish_quit(app);
        return;
    }
    for label in windows {
        let event = if crate::updates::preparing() {
            "update-exit-request"
        } else {
            "desktop-exit-request"
        };
        let _ = app.emit_to(&label, event, id);
    }
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
        let _ = on_main(&h, move |app| {
            let waiting = {
                let d = app.state::<Desktop>();
                let mut s = d.inner.lock().unwrap();
                if s.quit.as_ref().is_some_and(|(token, _)| *token == id) {
                    s.quit.take().map(|(_, windows)| windows)
                } else {
                    None
                }
            };
            if let Some(waiting) = waiting {
                termination::reply(false);
                crate::backup::cancel_restart(&app);
                crate::updates::cancel_restart(&app, "quit_draft_unconfirmed");
                set_error(&app, "quit_draft_unconfirmed".into());
                if waiting.contains("capture") {
                    open(&app, true)?;
                } else {
                    show_main(&app)?;
                }
            }
            Ok(())
        })
        .await;
    });
}

fn finish_quit(app: &tauri::AppHandle) {
    if crate::updates::finish_restart(app) || crate::backup::finish_restart(app) {
        termination::reply(false);
        return;
    }
    app.state::<Workspace>()
        .exiting
        .store(true, std::sync::atomic::Ordering::Relaxed);
    memivy_core::model::cli::kill_all_active_cli_processes();
    if !termination::reply(true) {
        app.exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shortcut_validation_handles_modifier_order_and_system_combinations() {
        assert!(optional_shortcut("").unwrap().is_none());
        assert!(optional_shortcut(" ").is_err());
        assert!(optional_shortcut("Control+Super+KeyM").unwrap().is_some());
        assert!(parse_shortcut("Control+Super+KeyM").is_ok());
        assert!(parse_shortcut("Super+Shift+KeyM").is_ok());
        for reserved in [
            "KeyM",
            "Shift+KeyM",
            "Control+Alt+KeyM",
            "Alt+Control+KeyM",
            "Super+Space",
            "Super+KeyQ",
            "Shift+Super+KeyQ",
        ] {
            assert!(parse_shortcut(reserved).is_err(), "{reserved}");
        }
    }
    #[test]
    fn new_install_enables_login_once_and_existing_preferences_keep_system_choice() {
        let fresh = Preferences::default();
        assert!(!fresh.login_initialized);
        assert!(fresh.visible);
        assert_eq!(fresh.shortcut, "Alt+KeyM");
        let existing: Preferences =
            serde_json::from_str(r#"{"shortcut":"","visible":false}"#).unwrap();
        assert!(existing.login_initialized);
        assert!(existing.shortcut.is_empty());
        assert!(!existing.visible);
    }
    #[test]
    fn failed_preferences_read_does_not_schedule_login_initialization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop.json");
        let fresh = Desktop::new(path.clone());
        assert!(!fresh.inner.lock().unwrap().prefs.login_initialized);

        fs::write(&path, "{").unwrap();
        let corrupt = Desktop::new(path.clone());
        let state = corrupt.inner.lock().unwrap();
        assert!(state.prefs.login_initialized);
        assert_eq!(state.error.as_deref(), Some("desktop_settings_invalid"));
        assert_eq!(fs::read(&path).unwrap(), b"{");
        drop(state);

        // A directory exercises a read failure without relying on user permissions.
        let unreadable = Desktop::new(dir.path().to_path_buf());
        let state = unreadable.inner.lock().unwrap();
        assert!(state.prefs.login_initialized);
        assert_eq!(state.error.as_deref(), Some("desktop_settings_unreadable"));
    }
    #[test]
    fn preferences_roundtrip_preserves_unset_shortcut_visibility_and_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop.json");
        let desktop = Desktop::new(path.clone());
        let prefs = Preferences {
            visible: false,
            shortcut: String::new(),
            pinned: true,
            position: Some((-500, 400)),
            position_scale: Some(2.0),
            ..Default::default()
        };
        desktop.persist(&prefs).unwrap();
        let loaded = Desktop::new(path.clone());
        let s = loaded.inner.lock().unwrap();
        assert!(!s.prefs.visible);
        assert!(s.prefs.shortcut.is_empty());
        assert!(s.prefs.pinned);
        assert_eq!(s.prefs.position, Some((-500, 400)));
        assert_eq!(s.prefs.position_scale, Some(2.0));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    #[test]
    fn delayed_context_cleanup_preserves_newer_topic_and_preference_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = memivy_core::vault::VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        let previous = uuid::Uuid::new_v4().to_string();
        let next = UiTopic::from(
            store
                .state_db()
                .create_conversation(&uuid::Uuid::new_v4().to_string(), "New discussion", None)
                .unwrap(),
        );
        let path = dir.path().join("desktop.json");
        let desktop = Desktop::new(path.clone());
        {
            let mut state = desktop.inner.lock().unwrap();
            state.prefs.topic_id = Some(next.id.clone());
            state.prefs.pinned = true;
            state.prefs.shortcut = "Super+Shift+KeyM".into();
            state.topic = Some(next.clone());
            desktop.persist(&state.prefs).unwrap();
        }
        apply_context(
            &desktop,
            DesktopContext {
                topic_id: Some(previous),
                previous_title: None,
                topic: Some(Err(VaultError::Unavailable)),
                configured: true,
            },
        );
        {
            let state = desktop.inner.lock().unwrap();
            assert_eq!(state.topic.as_ref().unwrap().id, next.id);
            assert_eq!(state.prefs.topic_id.as_deref(), Some(next.id.as_str()));
            assert!(state.prefs.pinned && state.configured);
        }
        let saved = Desktop::new(path.clone());
        assert_eq!(
            saved.inner.lock().unwrap().prefs.topic_id,
            Some(next.id.clone())
        );

        apply_context(
            &desktop,
            DesktopContext {
                topic_id: Some(next.id),
                previous_title: Some(next.title),
                topic: Some(Err(VaultError::Unavailable)),
                configured: true,
            },
        );
        assert!(desktop.inner.lock().unwrap().topic.is_none());
        let saved = Desktop::new(path);
        let prefs = &saved.inner.lock().unwrap().prefs;
        assert!(prefs.topic_id.is_none());
        assert!(prefs.pinned);
        assert_eq!(prefs.shortcut, "Super+Shift+KeyM");
    }
    #[test]
    fn first_quick_submission_expands_capture_but_followups_preserve_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let store = memivy_core::vault::VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        let topic = UiTopic::from(
            store
                .state_db()
                .create_conversation(&uuid::Uuid::new_v4().to_string(), "Quick discussion", None)
                .unwrap(),
        );
        let desktop = Desktop::new(dir.path().join("desktop.json"));
        desktop.inner.lock().unwrap().expanded = true;

        assert!(desktop.remember_topic(topic.clone()));
        assert!(!desktop.remember_topic(topic.clone()));

        // Starting a fresh discussion must expand again after capture shrinks.
        {
            let mut state = desktop.inner.lock().unwrap();
            state.prefs.topic_id = None;
            state.topic = None;
        }
        assert!(desktop.remember_topic(topic));
    }

    #[test]
    fn background_quick_submission_does_not_resize_the_collapsed_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let store = memivy_core::vault::VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        let topic = UiTopic::from(
            store
                .state_db()
                .create_conversation(
                    &uuid::Uuid::new_v4().to_string(),
                    "Background discussion",
                    None,
                )
                .unwrap(),
        );
        let desktop = Desktop::new(dir.path().join("desktop.json"));

        assert!(!desktop.remember_topic(topic.clone()));
        let state = desktop.inner.lock().unwrap();
        assert!(!state.expanded);
        assert_eq!(state.prefs.topic_id.as_deref(), Some(topic.id.as_str()));
    }

    #[test]
    fn failed_optional_preferences_keep_the_durable_discussion_available_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = memivy_core::vault::VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        let topic = UiTopic::from(
            store
                .state_db()
                .create_conversation(
                    &uuid::Uuid::new_v4().to_string(),
                    "Durable discussion",
                    None,
                )
                .unwrap(),
        );
        let path = dir.path().join("desktop.json");
        let desktop = Desktop::new(path.clone());
        // Block only this optional preference file, leaving SQLite writable.
        fs::create_dir(path.with_extension("json.tmp")).unwrap();
        desktop.inner.lock().unwrap().expanded = true;
        assert!(desktop.remember_topic(topic.clone()));
        let state = desktop.inner.lock().unwrap();
        assert_eq!(state.topic.as_ref().unwrap().id, topic.id);
        assert_eq!(state.prefs.topic_id.as_deref(), Some(topic.id.as_str()));
        assert_eq!(state.error.as_deref(), Some("desktop_settings_save_failed"));
        assert!(
            !path.exists(),
            "the failed preference write must not be presented as durable"
        );
        assert_eq!(
            crate::workspace::load_topic(&store, &topic.id).unwrap().id,
            topic.id
        );
    }
    #[test]
    fn delayed_context_read_cannot_replace_a_generated_title_for_the_same_topic() {
        let dir = tempfile::tempdir().unwrap();
        let store = memivy_core::vault::VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        let old = UiTopic::from(
            store
                .state_db()
                .create_conversation(&uuid::Uuid::new_v4().to_string(), "New discussion", None)
                .unwrap(),
        );
        let desktop = Desktop::new(dir.path().join("desktop.json"));
        desktop.remember_topic(old.clone());
        let pending = DesktopContext {
            topic_id: Some(old.id.clone()),
            previous_title: Some(old.title.clone()),
            topic: Some(Ok(old.clone())),
            configured: true,
        };
        let mut generated = old.clone();
        generated.title = "Weekly practice schedule".into();
        assert!(desktop.refresh_topic_title(&generated));
        apply_context(&desktop, pending);
        let state = desktop.inner.lock().unwrap();
        assert_eq!(state.topic.as_ref().unwrap().title, generated.title);
        assert_eq!(state.topic.as_ref().unwrap().updated_at, old.updated_at);
        assert!(state.configured);
    }
}
#[tauri::command]
pub async fn desktop_exit_ready(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    id: u64,
    error: bool,
) -> HostResult<()> {
    require(&window)?;
    on_main(&app, move |h| {
        let quit = {
            let d = h.state::<Desktop>();
            let mut s = d.inner.lock().unwrap();
            let Some(done) = acknowledge_exit(&mut s.quit, id, window.label(), error) else {
                return Ok(());
            };
            done
        };
        if error {
            termination::reply(false);
            crate::backup::cancel_restart(&h);
            crate::updates::cancel_restart(&h, "update_busy");
            set_error(&h, "quit_dialog_active".into());
            if window.label() == "capture" {
                open(&h, true)?;
            } else {
                show_main(&h)?;
            }
        } else if quit {
            finish_quit(&h);
        }
        Ok(())
    })
    .await
}

// Consume each window acknowledgement once, including during asynchronous restore arming.
fn acknowledge_exit(
    quit: &mut Option<(u64, HashSet<String>)>,
    id: u64,
    window: &str,
    error: bool,
) -> Option<bool> {
    let (token, remaining) = quit.as_mut()?;
    if *token != id || !remaining.remove(window) {
        return None;
    }
    let done = remaining.is_empty() && !error;
    if error || done {
        *quit = None;
    }
    Some(done)
}
#[cfg(test)]
mod exit_ack_tests {
    use super::*;
    #[test]
    fn duplicate_or_late_acknowledgements_cannot_exit_during_restore_arming() {
        let mut quit = Some((7, HashSet::from(["main".into(), "capture".into()])));
        assert_eq!(acknowledge_exit(&mut quit, 6, "main", false), None);
        assert_eq!(acknowledge_exit(&mut quit, 7, "main", false), Some(false));
        assert_eq!(acknowledge_exit(&mut quit, 7, "main", false), None);
        assert_eq!(acknowledge_exit(&mut quit, 7, "capture", false), Some(true));
        assert_eq!(acknowledge_exit(&mut quit, 7, "capture", false), None);
        assert!(quit.is_none());
        quit = Some((8, HashSet::from(["main".into()])));
        assert_eq!(acknowledge_exit(&mut quit, 8, "main", true), Some(false));
        assert!(quit.is_none());
    }
}
