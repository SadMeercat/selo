use gpui::{App, AsyncApp, Entity, QuitMode, WindowHandle, point, px};
use selo_core::{
    Error, Image, OcrProvider, Region, SelectionProvider, TranslateProvider, TranslateRequest,
};
use selo_engine::{JsOcr, JsPlugin, Loaded, load_all};
use selo_i18n::{Key, Locale, t};
use selo_ocr::Ocr;
// Only non-Wayland platforms can read the cursor directly; Linux probes it via the dismiss surface.
#[cfg(not(target_os = "linux"))]
use selo_platform::cursor_display;
#[cfg(not(target_os = "linux"))]
use selo_platform::cursor_position;
use selo_platform::{
    Code, Hotkeys, Modifiers, OutsideClick, PlatformSelection, Tray, capture, frontmost_name,
    prompt_pick_file, set_launch_at_login,
};
use selo_plugin::{ConfigType, PluginKind, Settings};
use selo_ui::{
    Dismiss, DismissEvent, Overlay, OverlayPhase, Popup, PopupPhase, RegionSelect, SettingsChoice,
    SettingsField, SettingsFieldKind, SettingsGroup, SettingsSave, SettingsService, SettingsView,
    prepare_overlay,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(40);
/// ponytail: fixed delay for the compositor to drop the overlay before the shot; a frozen-image capture would remove the race.
const OVERLAY_SETTLE: Duration = Duration::from_millis(120);

const TRANSLATE: usize = 0;
const CAPTURE: usize = 1;
const STOP_LIVE: usize = 2;
/// KDE won't take `Alt+letter` globally; `Ctrl+Alt+letter` is the free family there.
#[cfg(target_os = "linux")]
const HOTKEYS: [(Modifiers, Code); 2] = [
    (Modifiers::CONTROL.union(Modifiers::ALT), Code::KeyD),
    (Modifiers::CONTROL.union(Modifiers::ALT), Code::KeyS),
];
#[cfg(not(target_os = "linux"))]
const HOTKEYS: [(Modifiers, Code); 2] =
    [(Modifiers::ALT, Code::KeyD), (Modifiers::ALT, Code::KeyS)];

#[cfg(target_os = "linux")]
const DEFAULT_HOTKEY_TRANSLATE: &str = "ctrl-alt-d";
#[cfg(not(target_os = "linux"))]
const DEFAULT_HOTKEY_TRANSLATE: &str = "alt-d";
#[cfg(target_os = "linux")]
const DEFAULT_HOTKEY_CAPTURE: &str = "ctrl-alt-s";
#[cfg(not(target_os = "linux"))]
const DEFAULT_HOTKEY_CAPTURE: &str = "alt-s";

type Engine = Arc<dyn TranslateProvider + Send + Sync>;

type OcrEngine = Arc<dyn OcrProvider + Send + Sync>;

const BUILTIN_PLUGINS: [&str; 7] = [
    include_str!("../../../plugins/deepseek.js"),
    include_str!("../../../plugins/google.js"),
    include_str!("../../../plugins/deepl.js"),
    include_str!("../../../plugins/bing.js"),
    include_str!("../../../plugins/youdao.js"),
    include_str!("../../../plugins/ocrspace.js"),
    include_str!("../../../plugins/local.js"),
];
const DEFAULT_ENGINE: &str = "deepl";

const DEFAULT_PLUGINS: [&str; 4] = ["deepl", "google", "bing", "local"];

struct Selo {
    engine: Engine,
    ocr: OcrEngine,
    target: Option<String>,
    popup: Option<WindowHandle<Popup>>,
    region: Sender<Option<Region>>,
    select: Option<Vec<WindowHandle<RegionSelect>>>,
    result: Option<WindowHandle<Overlay>>,
    cancel_translations: Option<Arc<AtomicBool>>,
    live_mode_active: bool,
    live_refresh_ms: Arc<AtomicU64>,
    /// Full-display click catcher under the popup/overlay; Wayland has no global pointer monitor.
    dismiss: Option<WindowHandle<Dismiss>>,
    dismiss_tx: Sender<DismissEvent>,
    dismiss_events: Receiver<DismissEvent>,
    pointer: Option<(f32, f32)>,
    pending_popup: Option<PendingPopup>,
    settings: Option<WindowHandle<SettingsView>>,
    settings_tx: Sender<SettingsSave>,
    settings_add_external: Sender<()>,
    settings_saved: Receiver<SettingsSave>,
    add_external_requests: Receiver<()>,
    reopen_requests: Receiver<()>,
}

enum PendingPopup {
    Translate(TranslateRequest),
    Error(String),
}

struct LiveTranslationJob {
    text: String,
    target: Option<String>,
    rate_limit_retries: u8,
}

#[derive(Default)]
struct LiveTranslations {
    pending: VecDeque<LiveTranslationJob>,
    queued: HashSet<String>,
    visible: HashSet<String>,
    active: Option<String>,
    results: HashMap<String, OverlayPhase>,
}

struct RegionFrame {
    rendered: Arc<gpui::RenderImage>,
    device_scale: f32,
    fills: Vec<u32>,
    paragraphs: Vec<selo_layout::Paragraph>,
    fingerprint: u64,
}

fn main() {
    let (reopen_tx, reopen_requests) = channel();
    let application = gpui_platform::application();
    // macOS calls this only when no window is open, so it means "open settings".
    application.on_reopen(move |_| {
        let _ = reopen_tx.send(());
    });
    // GPUI's default quit mode is `LastWindowClosed` off macOS, which would kill the tray app.
    application
        .with_quit_mode(QuitMode::Explicit)
        .run(|cx: &mut App| {
            let support = support_dir();
            let plugins_dir = support.join("plugins");
            let _ = std::fs::create_dir_all(&plugins_dir);
            let mut settings = match Settings::load(support.join("config.toml")) {
                Ok(settings) => settings,
                Err(err) => {
                    eprintln!("settings: {err}");
                    cx.quit();
                    return;
                }
            };
            selo_i18n::set(
                settings
                    .language()
                    .map(Locale::from_code)
                    .or_else(|| selo_platform::system_language().map(|tag| Locale::from_tag(&tag)))
                    .unwrap_or_default(),
            );
            if let Err(err) = selo_platform::install_app_entry() {
                eprintln!("launcher entry: {err}");
            }
            let mut tray = match Tray::new("Selo") {
                Ok(tray) => tray,
                Err(err) => {
                    eprintln!("tray: {err}");
                    cx.quit();
                    return;
                }
            };
            // A global hotkey is exclusive per process; a second instance must exit rather than linger.
            let hotkeys = match Hotkeys::new(&HOTKEYS) {
                Ok(hotkeys) => hotkeys,
                Err(err) => {
                    eprintln!("hotkey: {err} (is another Selo instance already running?)");
                    cx.quit();
                    return;
                }
            };
            let mut plugins = load_all(&plugins_dir, &BUILTIN_PLUGINS);
            let engine = match select_engine(&settings, &plugins) {
                Ok(engine) => engine,
                Err(err) => {
                    eprintln!("engine: {err}");
                    cx.quit();
                    return;
                }
            };
            let ocr = select_ocr(&settings, &plugins);
            let target = target_code(&settings);

            let outside = OutsideClick::new();
            if outside.is_none() && !cfg!(target_os = "linux") {
                eprintln!("no global mouse monitor — the popup will not close on an outside click");
            }

            let (region_tx, regions) = channel();
            let (settings_tx, settings_saved) = channel();
            let (add_external_tx, add_external_requests) = channel();
            let (dismiss_tx, dismiss_events) = channel();
            let mut app = Selo {
                engine,
                ocr,
                target,
                popup: None,
                region: region_tx,
                select: None,
                result: None,
                cancel_translations: None,
                live_mode_active: false,
                live_refresh_ms: Arc::new(AtomicU64::new(settings.live_refresh_ms())),
                dismiss: None,
                dismiss_tx,
                dismiss_events,
                pointer: None,
                pending_popup: None,
                settings: None,
                settings_tx,
                settings_add_external: add_external_tx,
                settings_saved,
                add_external_requests,
                reopen_requests,
            };
            println!(
                "selo ready — {} translates the selection, {} captures a region",
                settings
                    .hotkey_translate()
                    .unwrap_or(DEFAULT_HOTKEY_TRANSLATE),
                settings.hotkey_capture().unwrap_or(DEFAULT_HOTKEY_CAPTURE)
            );

            cx.spawn(async move |cx| {
                let mut hotkeys = hotkeys;
                let mut stop_hotkey_active = false;
                loop {
                    cx.background_executor().timer(POLL).await;

                    let tray_event = tray.poll();
                    if tray_event.quit {
                        cx.update(|cx| cx.quit());
                        return;
                    }
                    if tray_event.settings {
                        app.open_settings(cx, &settings, &plugins);
                    }
                    // A global NSEvent monitor only sees presses to *other* apps, so no hit test is needed.
                    let clicked_away = outside.as_ref().is_some_and(OutsideClick::take);
                    if clicked_away {
                        app.dismiss_result(cx);
                        app.dismiss_popup_on_outside(cx);
                    }
                    let mut at = None;
                    while let Ok(event) = app.dismiss_events.try_recv() {
                        match event {
                            DismissEvent::Click => {
                                app.pending_popup = None;
                                app.dismiss_result(cx);
                                app.dismiss_popup_on_outside(cx);
                            }
                            DismissEvent::Pointer(position) => {
                                at = Some((position.x.as_f32(), position.y.as_f32()));
                            }
                        }
                    }
                    if let Some(at) = at {
                        app.pointer = Some(at);
                    }
                    if let Some(pending) = app.pending_popup.take() {
                        match app.pointer {
                            Some(at) => app.open_popup(cx, at, pending),
                            None => app.pending_popup = Some(pending),
                        }
                    }
                    if let Ok(region) = regions.try_recv() {
                        app.dismiss_select(cx);
                        if let Some(region) = region
                            && let Err(err) =
                                app.translate_region(cx, region, settings.live_enabled()).await
                        {
                            eprintln!("region translation failed: {err}");
                            app.show_error(cx, err);
                        }
                    }
                    if let Ok(save) = app.settings_saved.try_recv() {
                        app.apply_settings(
                            cx,
                            &mut settings,
                            &mut plugins,
                            &plugins_dir,
                            save,
                            &mut tray,
                            &mut hotkeys,
                        );
                    }
                    if drained(&app.add_external_requests) {
                        app.import_plugin(cx, &settings, &mut plugins, &plugins_dir);
                    }
                    if drained(&app.reopen_requests) {
                        app.open_settings(cx, &settings, &plugins);
                    }
                    let should_bind_stop = app.result.is_some()
                        && (!app.live_mode_active
                            || matches!(settings.live_stop(), "escape" | "both"));
                    if should_bind_stop != stop_hotkey_active {
                        if let Err(err) = hotkeys.set_live_active(should_bind_stop) {
                            eprintln!("live stop shortcut: {err}");
                        }
                        stop_hotkey_active = should_bind_stop;
                    }
                    for press in hotkeys.drain_presses() {
                        match press {
                            TRANSLATE => {
                                if let Err(err) = app.translate_selection(cx) {
                                    eprintln!("{err} (frontmost: {})", frontmost_name());
                                }
                            }
                            CAPTURE => {
                                if app.live_mode_active {
                                    if matches!(settings.live_stop(), "capture" | "both") {
                                        app.dismiss_result(cx);
                                    }
                                } else {
                                    app.select_region(cx);
                                }
                            }
                            STOP_LIVE if app.result.is_some() => app.dismiss_result(cx),
                            _ => {}
                        }
                    }
                    app.tick_result(cx);
                    app.sync_dismiss(cx);
                }
            })
            .detach();
        });
}

fn drained(requests: &Receiver<()>) -> bool {
    let mut any = false;
    while requests.try_recv().is_ok() {
        any = true;
    }
    any
}

#[cfg(target_os = "macos")]
fn support_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join("Library/Application Support/Selo")
}

#[cfg(target_os = "windows")]
fn support_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
        .join("Selo")
}

#[cfg(target_os = "linux")]
fn support_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Selo")
}

fn select_engine(settings: &Settings, plugins: &[Loaded]) -> selo_core::Result<Engine> {
    let usable = |id: &str| {
        plugins
            .iter()
            .any(|plugin| plugin.meta.id == id && plugin.meta.kind == PluginKind::Translate)
            && !settings.removed().iter().any(|removed| removed == id)
    };
    let wanted = settings.engine().unwrap_or(DEFAULT_ENGINE);
    if usable(wanted) {
        match build_engine(wanted, settings, plugins) {
            Ok(engine) => return Ok(engine),
            Err(err) => eprintln!("plugin `{wanted}`: {err}"),
        }
    }
    if wanted != DEFAULT_ENGINE
        && usable(DEFAULT_ENGINE)
        && let Ok(engine) = build_engine(DEFAULT_ENGINE, settings, plugins)
    {
        return Ok(engine);
    }
    plugins
        .iter()
        .find(|plugin| usable(&plugin.meta.id))
        .map_or_else(
            || Err(Error::Translate("no usable translation plugin".into())),
            |plugin| build_engine(&plugin.meta.id, settings, plugins),
        )
}

fn build_engine(id: &str, settings: &Settings, plugins: &[Loaded]) -> selo_core::Result<Engine> {
    let loaded = plugins
        .iter()
        .find(|loaded| loaded.meta.id == id)
        .ok_or_else(|| Error::Translate(format!("no plugin `{id}`")))?;
    let plugin = JsPlugin::new(
        loaded.source.clone(),
        settings.config_for_meta(&loaded.meta),
    )?;
    println!("engine: plugin `{}`", loaded.meta.name);
    Ok(Arc::new(plugin))
}

fn select_ocr(settings: &Settings, plugins: &[Loaded]) -> OcrEngine {
    let wanted = settings.ocr_engine();
    if let Some(id) = wanted
        && !settings.removed().iter().any(|removed| removed == id)
        && let Some(loaded) = plugins
            .iter()
            .find(|plugin| plugin.meta.id == id && plugin.meta.kind == PluginKind::Ocr)
        && let Ok(provider) = build_ocr(loaded, settings)
    {
        return provider;
    }
    Arc::new(Ocr)
}

fn build_ocr(loaded: &Loaded, settings: &Settings) -> selo_core::Result<OcrEngine> {
    let provider = JsOcr::new(
        loaded.source.clone(),
        settings.config_for_meta(&loaded.meta),
    )?;
    println!("ocr: plugin `{}`", loaded.meta.name);
    Ok(Arc::new(provider))
}

fn is_hidden(settings: &Settings, loaded: &Loaded) -> bool {
    if settings.removed().iter().any(|id| id == &loaded.meta.id) {
        return true;
    }
    loaded.builtin
        && !DEFAULT_PLUGINS.contains(&loaded.meta.id.as_str())
        && !settings.added().iter().any(|id| id == &loaded.meta.id)
        && settings.engine() != Some(loaded.meta.id.as_str())
        && settings.ocr_engine() != Some(loaded.meta.id.as_str())
}

fn settings_view_data(
    settings: &Settings,
    plugins: &[Loaded],
) -> (
    Vec<SettingsGroup>,
    Vec<SettingsService>,
    Vec<SettingsService>,
) {
    let mut services = Vec::new();
    let mut available = Vec::new();
    let mut engine_options = Vec::new();
    let mut ocr_options = vec![("system".to_string(), t(Key::SystemDefault).to_string())];
    for loaded in plugins {
        let service = SettingsService {
            id: loaded.meta.id.clone(),
            name: loaded.meta.name.clone(),
            builtin: loaded.builtin,
            ocr: loaded.meta.kind == PluginKind::Ocr,
            fields: plugin_fields(settings, loaded),
        };
        if is_hidden(settings, loaded) {
            available.push(service);
            continue;
        }
        match loaded.meta.kind {
            PluginKind::Translate => {
                engine_options.push((loaded.meta.id.clone(), loaded.meta.name.clone()))
            }
            PluginKind::Ocr => ocr_options.push((loaded.meta.id.clone(), loaded.meta.name.clone())),
        }
        services.push(service);
    }

    let groups = vec![
        SettingsGroup {
            label: t(Key::General).to_string(),
            fields: vec![
                choice_field(
                    "ui_language",
                    t(Key::UiLanguage),
                    selo_i18n::current().code(),
                    Locale::ALL
                        .iter()
                        .map(|locale| (locale.code().to_string(), locale.label().to_string()))
                        .collect(),
                ),
                SettingsField {
                    key: "launch_at_login".to_string(),
                    label: t(Key::LaunchAtLogin).to_string(),
                    kind: SettingsFieldKind::Toggle,
                    value: settings.launch_at_login().to_string(),
                    show_if: None,
                },
            ],
        },
        SettingsGroup {
            label: t(Key::Translation).to_string(),
            fields: vec![
                choice_field(
                    "engine",
                    t(Key::TranslationEngine),
                    settings.engine().unwrap_or(DEFAULT_ENGINE),
                    engine_options,
                ),
                choice_field(
                    "target_language",
                    t(Key::TargetLanguage),
                    target_code(settings).as_deref().unwrap_or("auto"),
                    vec![
                        ("auto".to_string(), t(Key::Auto).to_string()),
                        ("zh".to_string(), "中文（简体）".to_string()),
                        ("zh-Hant".to_string(), "中文（繁體）".to_string()),
                        ("en".to_string(), "English".to_string()),
                        ("ja".to_string(), "日本語".to_string()),
                        ("ko".to_string(), "한국어".to_string()),
                        ("fr".to_string(), "Français".to_string()),
                        ("de".to_string(), "Deutsch".to_string()),
                        ("es".to_string(), "Español".to_string()),
                        ("ru".to_string(), "Русский".to_string()),
                        ("pt".to_string(), "Português".to_string()),
                        ("it".to_string(), "Italiano".to_string()),
                        ("ar".to_string(), "العربية".to_string()),
                        ("th".to_string(), "ไทย".to_string()),
                        ("vi".to_string(), "Tiếng Việt".to_string()),
                    ],
                ),
                SettingsField {
                    key: "hotkey_translate".to_string(),
                    label: t(Key::TranslateHotkey).to_string(),
                    kind: SettingsFieldKind::Hotkey,
                    value: settings
                        .hotkey_translate()
                        .unwrap_or(DEFAULT_HOTKEY_TRANSLATE)
                        .to_string(),
                    show_if: None,
                },
            ],
        },
        SettingsGroup {
            label: t(Key::Capture).to_string(),
            fields: vec![
                choice_field(
                    "ocr_engine",
                    t(Key::OcrEngine),
                    settings.ocr_engine().unwrap_or("system"),
                    ocr_options,
                ),
                SettingsField {
                    key: "hotkey_capture".to_string(),
                    label: t(Key::CaptureHotkey).to_string(),
                    kind: SettingsFieldKind::Hotkey,
                    value: settings
                        .hotkey_capture()
                        .unwrap_or(DEFAULT_HOTKEY_CAPTURE)
                        .to_string(),
                    show_if: None,
                },
                SettingsField {
                    key: "live_enabled".to_string(),
                    label: t(Key::LiveTranslations).to_string(),
                    kind: SettingsFieldKind::Toggle,
                    value: settings.live_enabled().to_string(),
                    show_if: None,
                },
                choice_field(
                    "live_refresh_ms",
                    t(Key::LiveRefreshInterval),
                    &settings.live_refresh_ms().to_string(),
                    [
                        ("500", "0.5 s"),
                        ("1000", "1 s"),
                        ("2000", "2 s"),
                        ("3000", "3 s"),
                        ("5000", "5 s"),
                    ]
                    .into_iter()
                    .map(|(value, label)| (value.to_string(), label.to_string()))
                    .collect(),
                ),
                choice_field(
                    "live_stop",
                    t(Key::LiveStopShortcut),
                    settings.live_stop(),
                    vec![
                        ("escape".into(), t(Key::LiveStopEscape).into()),
                        ("capture".into(), t(Key::LiveStopCapture).into()),
                        ("both".into(), t(Key::LiveStopBoth).into()),
                    ],
                ),
            ],
        },
    ];
    (groups, services, available)
}

fn target_code(settings: &Settings) -> Option<String> {
    match settings.target_language()? {
        "auto" | "" => None,
        code => Some(code.to_string()),
    }
}

fn plugin_fields(settings: &Settings, loaded: &Loaded) -> Vec<SettingsField> {
    let meta = &loaded.meta;
    meta.config
        .iter()
        .map(|field| {
            let secret = field.kind == ConfigType::Secret;
            let value = match field.kind {
                ConfigType::Secret => settings.secret(&meta.id, &field.key).unwrap_or_default(),
                ConfigType::String => settings
                    .value(&meta.id, &field.key)
                    .map(str::to_string)
                    .or_else(|| field.default.clone())
                    .unwrap_or_default(),
            };
            let kind = if secret {
                SettingsFieldKind::Secret
            } else if field.options.is_empty() {
                SettingsFieldKind::Text
            } else {
                SettingsFieldKind::Choice(
                    field
                        .options
                        .iter()
                        .map(|option| SettingsChoice {
                            label: option.clone(),
                            value: option.clone(),
                        })
                        .collect(),
                )
            };
            SettingsField {
                key: field.key.clone(),
                label: field.label.clone(),
                kind,
                value,
                show_if: field
                    .show_if
                    .as_ref()
                    .map(|show| (show.key.clone(), show.value.clone())),
            }
        })
        .collect()
}

fn parse_hotkey(chord: &str) -> Option<(Modifiers, Code)> {
    let mut modifiers = Modifiers::empty();
    let mut parts = chord.split('-');
    let key = loop {
        let part = parts.next()?;
        match part {
            "ctrl" => modifiers |= Modifiers::CONTROL,
            "alt" => modifiers |= Modifiers::ALT,
            "shift" => modifiers |= Modifiers::SHIFT,
            "cmd" => modifiers |= Modifiers::META,
            _ => break part,
        }
    };
    if modifiers.is_empty() {
        return None;
    }
    let code = match key {
        "space" => Code::Space,
        "enter" => Code::Enter,
        "tab" => Code::Tab,
        "escape" => Code::Escape,
        _ => {
            let letter = key.chars().next()?.to_ascii_uppercase();
            Code::from_str(&format!("Key{letter}")).ok()?
        }
    };
    Some((modifiers, code))
}

fn choice_field(
    key: &str,
    label: &str,
    value: &str,
    options: Vec<(String, String)>,
) -> SettingsField {
    SettingsField {
        key: key.to_string(),
        label: label.to_string(),
        kind: SettingsFieldKind::Choice(
            options
                .into_iter()
                .map(|(value, label)| SettingsChoice { value, label })
                .collect(),
        ),
        value: value.to_string(),
        show_if: None,
    }
}

impl Selo {
    fn open_settings(&mut self, cx: &mut AsyncApp, settings: &Settings, plugins: &[Loaded]) {
        self.dismiss_settings(cx);
        let (groups, services, available) = settings_view_data(settings, plugins);
        let result = cx.update(|cx| {
            SettingsView::open(
                cx,
                groups,
                services,
                available,
                self.settings_add_external.clone(),
                self.settings_tx.clone(),
            )
        });
        match result {
            Ok(window) => {
                cx.update(|cx| cx.activate(true));
                self.settings = Some(window);
            }
            Err(err) => eprintln!("settings window: {err}"),
        }
    }

    fn import_plugin(
        &mut self,
        cx: &mut AsyncApp,
        settings: &Settings,
        plugins: &mut Vec<Loaded>,
        plugins_dir: &std::path::Path,
    ) {
        let picked = match prompt_pick_file(t(Key::PickPluginFile)) {
            Ok(Some(path)) => path,
            Ok(None) => return,
            Err(err) => return eprintln!("pick file: {err}"),
        };
        if picked.extension().is_none_or(|ext| ext != "js") {
            return eprintln!("not a .js plugin: {}", picked.display());
        }
        let Some(file_name) = picked.file_name() else {
            return;
        };
        if let Err(err) = std::fs::create_dir_all(plugins_dir) {
            return eprintln!("plugins dir: {err}");
        }
        if let Err(err) = std::fs::copy(&picked, plugins_dir.join(file_name)) {
            return eprintln!("copy plugin: {err}");
        }
        *plugins = load_all(plugins_dir, &BUILTIN_PLUGINS);
        self.open_settings(cx, settings, plugins);
    }

    fn dismiss_settings(&mut self, cx: &mut AsyncApp) {
        if let Some(window) = self.settings.take() {
            cx.update(|cx| {
                let _closed = window.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_settings(
        &mut self,
        cx: &mut AsyncApp,
        settings: &mut Settings,
        plugins: &mut Vec<Loaded>,
        plugins_dir: &std::path::Path,
        save: SettingsSave,
        tray: &mut Tray,
        hotkeys: &mut Hotkeys,
    ) {
        for id in &save.removed {
            if let Some(path) = plugins
                .iter()
                .find(|plugin| &plugin.meta.id == id)
                .and_then(|plugin| plugin.path.clone())
            {
                let _ = std::fs::remove_file(path);
            }
        }
        settings.set_removed(save.removed.clone());
        let added: Vec<String> = plugins
            .iter()
            .filter(|plugin| {
                plugin.builtin
                    && !DEFAULT_PLUGINS.contains(&plugin.meta.id.as_str())
                    && !save.removed.contains(&plugin.meta.id)
            })
            .map(|plugin| plugin.meta.id.clone())
            .collect();
        settings.set_added(added);

        let mut locale = selo_i18n::current();
        for (key, value) in save.general {
            match key.as_str() {
                "ui_language" => {
                    locale = Locale::from_code(&value);
                    settings.set_language(Some(value));
                }
                "engine" => settings.set_engine(Some(value)),
                "ocr_engine" => settings.set_ocr_engine((value != "system").then_some(value)),
                "target_language" => settings.set_target_language(Some(value)),
                "launch_at_login" => settings.set_launch_at_login(value == "true"),
                "hotkey_translate" => settings.set_hotkey_translate(Some(value)),
                "hotkey_capture" => settings.set_hotkey_capture(Some(value)),
                "live_refresh_ms" => {
                    if let Ok(value) = value.parse() {
                        settings.set_live_refresh_ms(value);
                    }
                }
                "live_stop" => settings.set_live_stop(&value),
                "live_enabled" => settings.set_live_enabled(value == "true"),
                _ => {}
            }
        }
        self.live_refresh_ms
            .store(settings.live_refresh_ms(), Ordering::Release);
        let relocalise = locale != selo_i18n::current();
        for (engine, key, secret, value) in save.values {
            if value.is_empty() {
                continue;
            }
            if secret {
                if let Err(err) = settings.set_secret(&engine, &key, &value) {
                    eprintln!("keyring: {err}");
                }
            } else {
                settings.set_value(&engine, &key, value);
            }
        }

        for (index, chord) in [
            (TRANSLATE, settings.hotkey_translate()),
            (CAPTURE, settings.hotkey_capture()),
        ] {
            if let Some(binding) = chord.and_then(parse_hotkey)
                && let Err(err) = hotkeys.rebind(index, binding)
            {
                eprintln!("hotkey: {err}");
            }
        }
        if let Err(err) = set_launch_at_login(settings.launch_at_login()) {
            eprintln!("login item: {err}");
        }
        self.target = target_code(settings);

        if let Err(err) = settings.save() {
            eprintln!("settings: {err}");
        }
        *plugins = load_all(plugins_dir, &BUILTIN_PLUGINS);
        match select_engine(settings, plugins) {
            Ok(engine) => self.engine = engine,
            Err(err) => eprintln!("engine: {err}"),
        }
        self.ocr = select_ocr(settings, plugins);

        if relocalise {
            selo_i18n::set(locale);
            match Tray::new("Selo") {
                Ok(new) => *tray = new,
                Err(err) => eprintln!("tray: {err}"),
            }
            self.open_settings(cx, settings, plugins);
        }
    }

    fn dismiss_popup(&mut self, cx: &mut AsyncApp) {
        if let Some(window) = self.popup.take() {
            cx.update(|cx| {
                let _closed = window.update(cx, |_, window, _| window.remove_window());
            });
        }
        self.sync_dismiss(cx);
    }

    fn dismiss_popup_on_outside(&mut self, cx: &mut AsyncApp) {
        if !self.popup_pinned(cx) {
            self.dismiss_popup(cx);
        }
    }

    fn popup_pinned(&self, cx: &mut AsyncApp) -> bool {
        self.popup.as_ref().is_some_and(|window| {
            cx.update(|cx| {
                window
                    .update(cx, |popup, _, _| popup.is_pinned())
                    .unwrap_or(false)
            })
        })
    }

    fn dismiss_select(&mut self, cx: &mut AsyncApp) {
        if let Some(windows) = self.select.take() {
            cx.update(|cx| {
                for window in windows {
                    let _closed = window.update(cx, |_, window, _| window.remove_window());
                }
            });
        }
    }

    fn dismiss_result(&mut self, cx: &mut AsyncApp) {
        if let Some(cancel) = self.cancel_translations.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(window) = self.result.take() {
            cx.update(|cx| {
                let _closed = window.update(cx, |_, window, _| window.remove_window());
            });
        }
        self.live_mode_active = false;
        self.sync_dismiss(cx);
    }

    fn sync_dismiss(&mut self, cx: &mut AsyncApp) {
        if !cfg!(target_os = "linux") {
            return;
        }
        let wanted = self.pending_popup.is_some()
            || (self.popup.is_some() && !self.popup_pinned(cx));
        match (wanted, self.dismiss) {
            (true, None) => {
                let events = self.dismiss_tx.clone();
                match cx.update(|cx| Dismiss::open(cx, events)) {
                    Ok(window) => self.dismiss = Some(window),
                    Err(err) => eprintln!("dismiss overlay: {err}"),
                }
            }
            (false, Some(window)) => {
                self.dismiss = None;
                cx.update(|cx| {
                    let _closed = window.update(cx, |_, window, _| window.remove_window());
                });
            }
            _ => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn reset_dismiss(&mut self, cx: &mut AsyncApp) {
        self.pointer = None;
        if let Some(window) = self.dismiss.take() {
            cx.update(|cx| {
                let _closed = window.update(cx, |_, window, _| window.remove_window());
            });
        }
        self.sync_dismiss(cx);
    }

    fn prime_pointer(&mut self, cx: &mut AsyncApp) {
        #[cfg(target_os = "linux")]
        {
            self.reset_dismiss(cx);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (x, y) = cursor_position();
            self.pointer = Some((x as f32, y as f32));
            let _ = cx;
        }
    }

    fn open_popup(&mut self, cx: &mut AsyncApp, at: (f32, f32), pending: PendingPopup) {
        let source = match &pending {
            PendingPopup::Translate(request) => Some(request.text.clone()),
            PendingPopup::Error(_) => None,
        };
        match cx.update(|cx| Popup::open(cx, point(px(at.0), px(at.1)), source)) {
            Ok((window, view)) => {
                match pending {
                    PendingPopup::Translate(request) => {
                        spawn_translation(cx, self.engine.clone(), request, view)
                    }
                    PendingPopup::Error(err) => cx.update(|cx| {
                        view.update(cx, |popup, cx| popup.set_phase(PopupPhase::Failed(err), cx))
                    }),
                }
                self.popup = Some(window);
            }
            Err(err) => eprintln!("popup: {err}"),
        }
        self.sync_dismiss(cx);
    }

    // Edge resizing is polled: during a drag the pointer's events go elsewhere, so read the cursor.
    fn tick_result(&mut self, cx: &mut AsyncApp) {
        if let Some(window) = self.result {
            cx.update(|cx| {
                let _ = window.update(cx, |overlay, window, cx| overlay.tick(window, cx));
            });
        }
    }

    fn select_region(&mut self, cx: &mut AsyncApp) {
        if self.select.is_some() {
            return;
        }
        self.dismiss_popup(cx);
        self.dismiss_result(cx);
        self.pending_popup = None;
        #[cfg(target_os = "linux")]
        let displays = cx.update(|cx| {
            cx.displays()
                .into_iter()
                .map(|display| u64::from(display.id()))
                .collect::<Vec<_>>()
        });
        #[cfg(not(target_os = "linux"))]
        let displays = vec![cursor_display().unwrap_or(0)];

        let windows = cx.update(|cx| {
            displays
                .into_iter()
                .filter_map(
                    |display| match RegionSelect::open(cx, display, self.region.clone()) {
                        Ok(window) => Some(window),
                        Err(err) => {
                            eprintln!("region overlay on display {display}: {err}");
                            None
                        }
                    },
                )
                .collect::<Vec<_>>()
        });
        if windows.is_empty() {
            eprintln!("region overlay: no display could be opened");
        } else {
            self.select = Some(windows);
        }
    }

    async fn translate_region(
        &mut self,
        cx: &mut AsyncApp,
        region: Region,
        live_enabled: bool,
    ) -> selo_core::Result<()> {
        cx.background_executor().timer(OVERLAY_SETTLE).await;
        let ocr = self.ocr.clone();
        let (image, fingerprint) = capture_region_image(cx, region).await?;
        let frame = recognize_region_frame(cx, region, image, ocr, fingerprint).await?;
        if frame.paragraphs.is_empty() {
            return Err(Error::Ocr("no text recognised in that region".into()));
        }
        println!(
            "live OCR: region {}x{} at ({},{}), {} paragraphs",
            region.width,
            region.height,
            region.x,
            region.y,
            frame.paragraphs.len()
        );

        self.dismiss_popup(cx);
        self.dismiss_result(cx);
        let translations = Arc::new(Mutex::new(LiveTranslations::default()));
        let phases = queue_live_frame(&translations, &frame.paragraphs, self.target.clone());
        let (window, view) = cx
            .update(|cx| {
                Overlay::open(
                    cx,
                    region,
                    frame.device_scale,
                    frame.rendered,
                    &frame.fills,
                    &frame.paragraphs,
                    &phases,
                )
            })
            .map_err(|err| Error::Platform(err.to_string()))?;

        self.result = Some(window);
        self.live_mode_active = live_enabled;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_translations = Some(cancel.clone());
        spawn_live_translations(
            cx,
            self.engine.clone(),
            view.clone(),
            translations.clone(),
            cancel.clone(),
        );
        if live_enabled {
            spawn_live_refresh(
                cx,
                region,
                self.ocr.clone(),
                self.target.clone(),
                view,
                translations,
                self.live_refresh_ms.clone(),
                cancel,
                frame.fingerprint,
            );
        }
        self.sync_dismiss(cx);
        Ok(())
    }

    fn show_error(&mut self, cx: &mut AsyncApp, err: Error) {
        self.dismiss_popup(cx);
        self.dismiss_result(cx);
        self.pending_popup = Some(PendingPopup::Error(err.to_string()));
        self.prime_pointer(cx);
    }

    fn translate_selection(&mut self, cx: &mut AsyncApp) -> selo_core::Result<()> {
        // The a11y read is immediate and the ⌘C fallback waits on the target app, so nothing of ours blocks long.
        let selection = PlatformSelection.selection()?;
        println!(
            "selection via {:?}: {} chars",
            selection.via,
            selection.text.chars().count()
        );

        self.dismiss_popup(cx);
        self.dismiss_result(cx);
        let request = TranslateRequest::with_target(selection.text, self.target.clone());
        self.pending_popup = Some(PendingPopup::Translate(request));
        self.prime_pointer(cx);
        Ok(())
    }
}

fn spawn_translation(
    cx: &mut AsyncApp,
    engine: Engine,
    request: TranslateRequest,
    view: Entity<Popup>,
) {
    cx.spawn(async move |cx| {
        let outcome = cx
            .background_executor()
            .spawn(async move { engine.translate(&request) })
            .await;
        let phase = match outcome {
            Ok(text) => PopupPhase::Done(text),
            Err(err) => PopupPhase::Failed(err.to_string()),
        };
        view.update(cx, |popup, cx| popup.set_phase(phase, cx));
    })
    .detach();
}

async fn capture_region_image(
    cx: &mut AsyncApp,
    region: Region,
) -> selo_core::Result<(Image, u64)> {
    cx.background_executor()
        .spawn(async move {
            catch_unwind(AssertUnwindSafe(|| {
                let image = capture(region)?;
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                image.png.hash(&mut hasher);
                Ok::<_, Error>((image, hasher.finish()))
            }))
            .map_err(|_| Error::Platform("region capture worker panicked".into()))?
        })
        .await
}

async fn recognize_region_frame(
    cx: &mut AsyncApp,
    region: Region,
    image: Image,
    ocr: OcrEngine,
    fingerprint: u64,
) -> selo_core::Result<RegionFrame> {
    cx.background_executor()
        .spawn(async move {
            catch_unwind(AssertUnwindSafe(|| {
                let blocks = ocr.recognize(&image)?;
                let device_scale = image.width as f32 / region.width.max(1) as f32;
                let paragraphs =
                    selo_layout::cluster_in_bounds(&blocks, (image.width, image.height));
                let (rendered, fills) = prepare_overlay(&image, &paragraphs)
                    .map_err(|err| Error::Platform(err.to_string()))?;
                Ok::<_, Error>(RegionFrame {
                    rendered,
                    device_scale,
                    fills,
                    paragraphs,
                    fingerprint,
                })
            }))
            .map_err(|_| Error::Platform("region OCR worker panicked".into()))?
        })
        .await
}

fn queue_live_frame(
    queue: &Arc<Mutex<LiveTranslations>>,
    paragraphs: &[selo_layout::Paragraph],
    target: Option<String>,
) -> Vec<OverlayPhase> {
    let mut queue = queue.lock().expect("live translation queue poisoned");
    queue.visible = paragraphs
        .iter()
        .map(|paragraph| paragraph.text.clone())
        .collect();
    let visible = queue.visible.clone();
    queue.pending.retain(|job| visible.contains(&job.text));
    let active = queue.active.clone();
    queue
        .queued
        .retain(|text| visible.contains(text) || active.as_ref() == Some(text));
    queue.results.retain(|text, _| visible.contains(text));
    paragraphs
        .iter()
        .map(|paragraph| {
            if let Some(result) = queue.results.get(&paragraph.text) {
                result.clone()
            } else {
                if queue.queued.insert(paragraph.text.clone()) {
                    queue.pending.push_back(LiveTranslationJob {
                        text: paragraph.text.clone(),
                        target: target.clone(),
                        rate_limit_retries: 0,
                    });
                }
                OverlayPhase::Translating
            }
        })
        .collect()
}

fn next_live_job(queue: &mut LiveTranslations) -> Option<LiveTranslationJob> {
    loop {
        match queue.pending.pop_front() {
            Some(job) if queue.visible.contains(&job.text) => {
                queue.active = Some(job.text.clone());
                return Some(job);
            }
            Some(job) => {
                queue.queued.remove(&job.text);
            }
            None => return None,
        }
    }
}

fn spawn_live_translations(
    cx: &mut AsyncApp,
    engine: Engine,
    view: Entity<Overlay>,
    queue: Arc<Mutex<LiveTranslations>>,
    cancel: Arc<AtomicBool>,
) {
    cx.spawn(async move |cx| {
        let min_request_interval = Duration::from_secs(1);
        let mut next_request_at = Instant::now();
        while !cancel.load(Ordering::Acquire) {
            let job = {
                let mut queue = queue.lock().expect("live translation queue poisoned");
                next_live_job(&mut queue)
            };
            let Some(job) = job else {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                continue;
            };
            let wait = next_request_at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let text = job.text;
            let request = TranslateRequest::with_target(text.clone(), job.target.clone());
            let engine = engine.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { engine.translate(&request) })
                .await;
            next_request_at = Instant::now() + min_request_interval;
            if cancel.load(Ordering::Acquire) {
                break;
            }
            if let Err(err) = &outcome
                && is_rate_limited(err)
            {
                let retry_delay = if job.rate_limit_retries == 0 {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(15)
                };
                let mut queue = queue.lock().expect("live translation queue poisoned");
                queue.active = None;
                if job.rate_limit_retries == 0 && queue.visible.contains(&text) {
                    eprintln!(
                        "translation rate limited: {err}; retrying in {} seconds",
                        retry_delay.as_secs()
                    );
                    queue.pending.push_front(LiveTranslationJob {
                        text,
                        target: job.target,
                        rate_limit_retries: 1,
                    });
                    drop(queue);
                    cx.background_executor().timer(retry_delay).await;
                    continue;
                }
                queue.queued.remove(&text);
                if queue.visible.contains(&text) {
                    queue
                        .results
                        .insert(text.clone(), OverlayPhase::Failed(err.to_string()));
                }
                drop(queue);
                view.update(cx, |overlay, cx| {
                    overlay.set_phase_for_text(
                        &text,
                        OverlayPhase::Failed(err.to_string()),
                        cx,
                    )
                });
                let reason = if job.rate_limit_retries == 0 {
                    "text is no longer visible"
                } else {
                    "retry exhausted"
                };
                eprintln!("translation rate limit ({reason}): {err}");
                cx.background_executor().timer(retry_delay).await;
                continue;
            }
            let phase = match outcome {
                Ok(text) => OverlayPhase::Done(text),
                Err(err) => {
                    eprintln!("translation request failed: {err}");
                    OverlayPhase::Failed(err.to_string())
                }
            };
            {
                let mut queue = queue.lock().expect("live translation queue poisoned");
                queue.active = None;
                queue.queued.remove(&text);
                if queue.visible.contains(&text) {
                    queue.results.insert(text.clone(), phase.clone());
                }
            }
            view.update(cx, |overlay, cx| {
                overlay.set_phase_for_text(&text, phase, cx)
            });
        }
    })
    .detach();
}

fn is_rate_limited(error: &Error) -> bool {
    matches!(error, Error::Translate(message) if message.contains("HTTP 429"))
}

fn spawn_live_refresh(
    cx: &mut AsyncApp,
    region: Region,
    ocr: OcrEngine,
    target: Option<String>,
    view: Entity<Overlay>,
    translations: Arc<Mutex<LiveTranslations>>,
    refresh_ms: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    mut fingerprint: u64,
) {
    cx.spawn(async move |cx| {
        while !cancel.load(Ordering::Acquire) {
            let interval = refresh_ms.load(Ordering::Acquire).max(500);
            cx.background_executor()
                .timer(Duration::from_millis(interval))
                .await;
            if cancel.load(Ordering::Acquire) {
                break;
            }
            view.update(cx, |overlay, cx| overlay.set_capture_hidden(true, cx));
            cx.background_executor().timer(OVERLAY_SETTLE).await;
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let captured = capture_region_image(cx, region).await;
            if cancel.load(Ordering::Acquire) {
                break;
            }
            view.update(cx, |overlay, cx| overlay.set_capture_hidden(false, cx));
            match captured {
                Ok((image, next_fingerprint)) if next_fingerprint != fingerprint => {
                    let frame = match recognize_region_frame(
                        cx,
                        region,
                        image,
                        ocr.clone(),
                        next_fingerprint,
                    )
                    .await
                    {
                        Ok(frame) => frame,
                        Err(err) => {
                            eprintln!("live OCR: {err}");
                            continue;
                        }
                    };
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    fingerprint = frame.fingerprint;
                    let phases = queue_live_frame(&translations, &frame.paragraphs, target.clone());
                    view.update(cx, |overlay, cx| {
                        overlay.update_frame(
                            frame.rendered,
                            frame.device_scale,
                            &frame.paragraphs,
                            &frame.fills,
                            &phases,
                            cx,
                        )
                    });
                    apply_cached_live_translations(cx, &view, &translations);
                }
                Ok(_) => {}
                Err(err) => eprintln!("live capture: {err}"),
            }
        }
    })
    .detach();
}

fn apply_cached_live_translations(
    cx: &mut AsyncApp,
    view: &Entity<Overlay>,
    queue: &Arc<Mutex<LiveTranslations>>,
) {
    let results: Vec<(String, OverlayPhase)> = queue
        .lock()
        .expect("live translation queue poisoned")
        .results
        .iter()
        .map(|(text, phase)| (text.clone(), phase.clone()))
        .collect();
    view.update(cx, |overlay, cx| {
        for (text, phase) in results {
            overlay.set_phase_for_text(&text, phase, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_default_plugins_are_listed_by_default() {
        let plugins = load_all("/nonexistent/selo/plugins", &BUILTIN_PLUGINS);
        let settings = Settings::load("/nonexistent/selo/config.toml").unwrap();
        let mut visible: Vec<&str> = plugins
            .iter()
            .filter(|plugin| !is_hidden(&settings, plugin))
            .map(|plugin| plugin.meta.id.as_str())
            .collect();
        visible.sort();
        assert_eq!(visible, ["bing", "deepl", "google", "local"]);
    }

    #[test]
    fn a_restored_builtin_stays_visible() {
        let plugins = load_all("/nonexistent/selo/plugins", &BUILTIN_PLUGINS);
        let youdao = plugins.iter().find(|p| p.meta.id == "youdao").unwrap();
        let mut settings = Settings::load("/nonexistent/selo/config.toml").unwrap();
        assert!(is_hidden(&settings, youdao));
        settings.set_added(vec!["youdao".into()]);
        assert!(!is_hidden(&settings, youdao));
    }

    #[test]
    fn live_frames_queue_each_text_once_and_reuse_completed_translations() {
        let queue = Arc::new(Mutex::new(LiveTranslations::default()));
        let paragraphs = vec![paragraph("hello"), paragraph("hello")];

        let phases = queue_live_frame(&queue, &paragraphs, None);
        assert!(
            phases
                .iter()
                .all(|phase| matches!(phase, OverlayPhase::Translating))
        );
        assert_eq!(queue.lock().unwrap().pending.len(), 1);

        queue_live_frame(&queue, &paragraphs, None);
        let mut state = queue.lock().unwrap();
        let job = next_live_job(&mut state).unwrap();
        assert_eq!(job.text, "hello");
        state.active = None;
        state.queued.remove("hello");
        state
            .results
            .insert("hello".into(), OverlayPhase::Done("bonjour".into()));
        drop(state);

        let phases = queue_live_frame(&queue, &paragraphs, None);
        assert!(
            phases
                .iter()
                .all(|phase| matches!(phase, OverlayPhase::Done(text) if text == "bonjour"))
        );
        assert!(queue.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn live_translation_queue_discards_text_that_left_the_region() {
        let queue = Arc::new(Mutex::new(LiveTranslations::default()));
        queue_live_frame(&queue, &[paragraph("old")], None);
        queue_live_frame(&queue, &[paragraph("new")], None);

        let mut state = queue.lock().unwrap();
        assert_eq!(state.pending.len(), 1);
        assert!(!state.queued.contains("old"));
        assert_eq!(next_live_job(&mut state).unwrap().text, "new");
    }

    #[test]
    fn only_plugin_http_429_errors_are_rate_limited() {
        assert!(is_rate_limited(&Error::Translate("plugin: HTTP 429".into())));
        assert!(!is_rate_limited(&Error::Translate("plugin: HTTP 500".into())));
        assert!(!is_rate_limited(&Error::Platform("plugin: HTTP 429".into())));
    }

    fn paragraph(text: &str) -> selo_layout::Paragraph {
        selo_layout::Paragraph {
            rect: selo_core::Rect {
                x: 0.,
                y: 0.,
                width: 20.,
                height: 10.,
            },
            text: text.into(),
            line_height: 10.,
        }
    }
}
