//! The browser shell: the web services of the UI (file pickers, downloads), dropped files, the
//! autosave, and eframe's web runner.
//!
//! Structure follows VectorCraft's `apps/vectorcraft-web/src/web.rs` and SolidCraft's
//! `apps/solidcraft-web/src/main.rs` (MIT OR Apache-2.0), see ATTRIBUTION.md.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use fieldcraft_engine::Session;
use fieldcraft_engine::autosave::Autosaver;
use fieldcraft_ui_egui::files::Kind;
use fieldcraft_ui_egui::{Filter, ModelApp, Services};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast as _;
use web_sys::{Headers, MessageEvent, RequestInit, RequestMode, Response};
use wasm_bindgen::JsValue;

use crate::storage::{self, Store};

const CANVAS_ID: &str = "fieldcraft_canvas";
const LOADING_ID: &str = "fieldcraft_loading";
const DEPTH_BITS: u8 = 24;
/// The page's samples per pixel: eframe's web runner makes its render pass without multisampling
/// (`WebOptions` has no setting for it).
const SAMPLES: u32 = 1;

/// The page's folder for files from the computer and the files commands write.
const FILES_DIR: &str = "/files";

/// How often unsaved changes are autosaved for recovery (seconds), as on the desktop.
const AUTOSAVE_SECONDS: f64 = 30.0;

/// Files read from the computer (picked together or dropped together), waiting for the next
/// frame: (name, bytes or why they could not be read) each.
type Batch = Vec<(String, Result<Vec<u8>, String>)>;
type Inbox = Rc<RefCell<Vec<Batch>>>;

#[derive(Clone)]
struct WebDavAccess {
    url: String,
    token: String,
}

/// A document the host sent over the Craft bridge, waiting for its referenced files
/// (design and imported meshes) to arrive from WebDAV before the model opens.
struct PendingOpen {
    name: String,
    bytes: Vec<u8>,
    references: Vec<String>,
}

/// The same-origin parent window that hosts FieldCraft (`?host=parent`), following the
/// Craft web host contract: `fieldcraft:ready/open/save/dirty/failed` messages.
#[derive(Clone)]
struct Host {
    parent: web_sys::Window,
    origin: String,
}

enum Message {
    Open { name: Option<String>, bytes: Vec<u8> },
    WebDav { url: String, token: String },
}

impl Host {
    fn connect() -> Option<Self> {
        let window = web_sys::window()?;
        let search = window.location().search().ok()?;
        if !search.trim_start_matches('?').split('&').any(|pair| pair == "host=parent") {
            return None;
        }
        let parent = window.parent().ok().flatten()?;
        if js_sys::Object::is(&parent, &window) {
            return None;
        }
        let origin = window.location().origin().ok()?;
        if origin == "null" || parent.location().origin().ok()? != origin {
            return None;
        }
        Some(Self { parent, origin })
    }

    fn post(&self, message: &JsValue, transfer: Option<&js_sys::ArrayBuffer>) -> Result<(), String> {
        let result = match transfer {
            Some(buffer) => self.parent.post_message_with_transfer(
                message,
                &self.origin,
                &js_sys::Array::of1(buffer).into(),
            ),
            None => self.parent.post_message(message, &self.origin),
        };
        result.map_err(js_err)
    }

    fn listen(&self, handler: impl Fn(Message) + 'static) {
        let Some(window) = web_sys::window() else { return };
        let parent = self.parent.clone();
        let origin = self.origin.clone();
        let on_message = Closure::<dyn Fn(MessageEvent)>::new(move |event: MessageEvent| {
            if event.origin() != origin || !event.source().is_some_and(|s| js_sys::Object::is(&s, &parent)) {
                return;
            }
            let data = event.data();
            let kind = js_sys::Reflect::get(&data, &JsValue::from_str("type"))
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            match kind.as_str() {
                "fieldcraft:open" => {
                    let name = js_sys::Reflect::get(&data, &JsValue::from_str("name"))
                        .ok()
                        .and_then(|v| v.as_string());
                    let bytes = js_sys::Reflect::get(&data, &JsValue::from_str("bytes"))
                        .ok()
                        .map(|v| js_sys::Uint8Array::new(&v).to_vec());
                    if let Some(bytes) = bytes {
                        handler(Message::Open { name, bytes });
                    }
                }
                "fieldcraft:webdav" => {
                    let url = js_sys::Reflect::get(&data, &JsValue::from_str("url"))
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    let token = js_sys::Reflect::get(&data, &JsValue::from_str("token"))
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    handler(Message::WebDav { url, token });
                }
                _ => {}
            }
        });
        let _ = window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref());
        on_message.forget();
    }

    fn post_ready(&self, version: &str) -> Result<(), String> {
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("type"), &JsValue::from_str("fieldcraft:ready"));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("version"), &JsValue::from_str("1"));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("appVersion"), &JsValue::from_str(version));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("file"), &JsValue::from_bool(false));
        self.post(&message.into(), None)
    }

    fn post_dirty(&self, dirty: bool) {
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("type"), &JsValue::from_str("fieldcraft:dirty"));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("dirty"), &JsValue::from_bool(dirty));
        let _ = self.post(&message.into(), None);
    }

    fn post_save(&self, name: &str, bytes: &[u8], save_as: bool) -> Result<(), String> {
        let buffer = js_sys::Uint8Array::from(bytes).buffer();
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("type"), &JsValue::from_str("fieldcraft:save"));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("name"), &JsValue::from_str(name));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("bytes"), &buffer.clone());
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("saveAs"), &JsValue::from_bool(save_as));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("export"), &JsValue::from_bool(false));
        self.post(&message.into(), Some(&buffer))
    }

    fn post_failed(&self, error: &str) -> Result<(), String> {
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("type"), &JsValue::from_str("fieldcraft:failed"));
        let _ = js_sys::Reflect::set(&message, &JsValue::from_str("error"), &JsValue::from_str(error));
        self.post(&message.into(), None)
    }
}

/// Largest file read from the computer: what the page can hold.
const MAX_READ_BYTES: f64 = fieldcraft_io::memory::MAX_TOTAL_BYTES as f64;

/// Why a file of `size` bytes is not read, if it is too large.
fn too_large(size: f64) -> Option<String> {
    (size > MAX_READ_BYTES)
        .then(|| format!("{} MB is more than this page holds ({} MB)", (size / 1048576.0).round(), fieldcraft_io::memory::MAX_TOTAL_BYTES >> 20))
}

/// Hand files read from the computer to the next frame.
fn deliver(inbox: &Inbox, ctx: &egui::Context, batch: Batch) {
    inbox.borrow_mut().push(batch);
    ctx.request_repaint();
}

/// Where a file named `name` is kept in the page.
fn page_path(name: &str) -> String {
    format!("{FILES_DIR}/{}", crate::safe_name(name))
}

thread_local! {
    /// The model has unsaved changes: leaving the page asks first.
    static UNSAVED: Cell<bool> = const { Cell::new(false) };
}

pub fn js_err(e: wasm_bindgen::JsValue) -> String {
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

fn query() -> String {
    web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
}

fn element(id: &str) -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id(id)
}

pub fn start() {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    // The browser's clock for the recovery entries (the plain wasm target has none).
    fieldcraft_io::recovery::set_clock(|| js_sys::Date::now().max(0.0) as u64);
    let Some(window) = web_sys::window() else { return };
    ask_before_unload(&window);
    let usage_recorder = std::sync::Arc::new(fieldcraft_engine::usage::Recorder::new());
    crate::usage::send_when_hidden(&window, std::sync::Arc::clone(&usage_recorder));
    let Some(canvas) = element(CANVAS_ID).and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok()) else {
        log::error!("missing <canvas id=\"{CANVAS_ID}\">");
        return;
    };
    let host = Host::connect();
    let save_requested = Rc::new(Cell::new(false));
    let webdav: Rc<RefCell<Option<WebDavAccess>>> = Rc::new(RefCell::new(None));
    let pending_open: Rc<RefCell<Option<PendingOpen>>> = Rc::new(RefCell::new(None));
    let ready_path: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let save_as_next = Rc::new(Cell::new(false));
    wasm_bindgen_futures::spawn_local(async move {
        let result = eframe::WebRunner::new()
            .start(
                canvas,
                web_options(),
                Box::new(move |cc| {
                    install_host_bridge(
                        host.as_ref(),
                        &save_requested,
                        &webdav,
                        &pending_open,
                        &cc.egui_ctx,
                    );
                    let inbox = Inbox::default();
                    let mut app = ModelApp::new(Session::default()).with_services(services(
                        inbox.clone(),
                        cc.egui_ctx.clone(),
                        save_as_next.clone(),
                        host.is_some(),
                    ));
                    // Anonymous usage: asked once, recorded only when the user agreed (docs/privacy.md).
                    // `with_usage` takes the app by value, so it is called here, not in a closure.
                    let usage = match crate::usage::host(std::sync::Arc::clone(&usage_recorder)) {
                        Some(host) => {
                            app = app.with_usage(host);
                            Some(usage_recorder)
                        }
                        None => None,
                    };
                    if let Some(rs) = &cc.wgpu_render_state {
                        let info = rs.adapter.get_info();
                        log::info!("fieldcraft-web: graphics {:?} {}, MSAA {SAMPLES}x", info.backend, info.name);
                        app.set_wgpu(rs, DEPTH_BITS, SAMPLES, &cc.egui_ctx);
                    }
                    // The autosaves a closed or crashed page left, back in the recovery folder.
                    let store = Store::load();
                    let listed = app.session.execute("file.recovery.list", &serde_json::json!({}));
                    let recoverable = listed.ok().and_then(|v| v.as_array().map(Vec::len)).unwrap_or(0);
                    let autosaver = Autosaver::new(storage::dir()).map_err(|e| log::warn!("autosave unavailable: {e}")).ok();
                    if let Some(name) = crate::sample_in_query(&query()) {
                        app.open_sample(&name);
                    }
                    app.launch_start();
                    if recoverable > 0 {
                        app.set_status(format!("{recoverable} autosaved model(s) can be recovered: File › Recover…"), false);
                    }
                    let deploy = crate::deploy::Watch::start();
                    Ok(Box::new(Shell {
                        app,
                        inbox,
                        store,
                        autosaver,
                        autosaved_at: 0.0,
                        storage_error: false,
                        sent_at: 0.0,
                        usage,
                        deploy,
                        host,
                        save_requested,
                        webdav,
                        pending_open,
                        ready_path,
                        save_as_next,
                        unsaved_sent: false,
                    }))
                }),
            )
            .await;
        match result {
            Ok(()) => {
                if let Some(el) = element(LOADING_ID) {
                    el.remove();
                }
            }
            Err(e) => failed(&format!("FieldCraft could not start: {}", js_err(e))),
        }
    });
}

/// The runner's options: wgpu (WebGPU where available, else WebGL2; `?webgl` forces WebGL2).
fn web_options() -> eframe::WebOptions {
    let mut options = eframe::WebOptions { depth_buffer: DEPTH_BITS, ..Default::default() };
    if query().split(['?', '&']).any(|kv| kv == "webgl")
        && let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup
    {
        create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
    }
    options
}

/// Replace the loading screen with why the app could not start.
fn failed(why: &str) {
    log::error!("{why}");
    let Some(el) = element(LOADING_ID) else { return };
    let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
    el.set_text_content(None);
    // Best effort: the console has the message too.
    let _ = el.class_list().add_1("failed");
    for line in
        [why, "FieldCraft needs a browser with WebGPU or WebGL2 (a current Chrome, Edge, Firefox or Safari) and graphics acceleration turned on."]
    {
        if let Ok(p) = document.create_element("p") {
            p.set_text_content(Some(line));
            let _ = el.append_child(&p);
        }
    }
}

/// The browser's "leave site? changes you made may not be saved" prompt while the model has
/// unsaved changes (a page that is closing can't show its own dialog).
fn ask_before_unload(window: &web_sys::Window) {
    let on_unload = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::BeforeUnloadEvent)>::new(|e: web_sys::BeforeUnloadEvent| {
        if UNSAVED.with(Cell::get) {
            e.prevent_default();
            e.set_return_value("unsaved");
        }
    });
    if let Err(e) = window.add_event_listener_with_callback("beforeunload", on_unload.as_ref().unchecked_ref()) {
        log::warn!("couldn't ask before leaving: {}", js_err(e));
    }
    // The listener lives as long as the page.
    on_unload.forget();
}

/// Install the Craft host bridge: listen for documents and WebDAV capabilities from
/// linchange, publish `window.fieldcraft.execute` for the host's save requests, and
/// announce readiness.
fn install_host_bridge(
    host: Option<&Host>,
    save_requested: &Rc<Cell<bool>>,
    webdav: &Rc<RefCell<Option<WebDavAccess>>>,
    pending_open: &Rc<RefCell<Option<PendingOpen>>>,
    ctx: &egui::Context,
) {
    let Some(host) = host else { return };
    let slot = webdav.clone();
    let queue = pending_open.clone();
    let ctx_in = ctx.clone();
    let host_listener = host.clone();
    let host_in = host.clone();
    host.listen(move |message| match message {
        Message::WebDav { url, token } => {
            *slot.borrow_mut() = Some(WebDavAccess { url, token });
            ctx_in.request_repaint();
        }
        Message::Open { name, bytes } => {
            let mut name = name.map(|n| crate::safe_name(&n)).unwrap_or_else(|| "model.fc".to_string());
            if !fieldcraft_io::is_model_path(Path::new(&name)) {
                name.push_str(".fc");
            }
            // The model package names its design and imported meshes relative to the
            // model's folder; fetch those through WebDAV before opening the model.
            let references = match fieldcraft_io::read_versioned(&bytes) {
                Ok((file, _)) => file
                    .geometry
                    .design
                    .into_iter()
                    .chain(file.geometry.meshes)
                    .map(|source| source.path().to_string())
                    .collect(),
                Err(_) => Vec::new(),
            };
            *queue.borrow_mut() = Some(PendingOpen { name, bytes, references });
            ctx_in.request_repaint();
        }
    });

    // `window.fieldcraft.execute('file.save')`: the host asks the app to save its document.
    let flag = save_requested.clone();
    let ctx_ctl = ctx.clone();
    let api = js_sys::Object::new();
    let execute = Closure::<dyn FnMut(String, JsValue) -> js_sys::Promise>::new(
        move |command: String, _params: JsValue| match command.as_str() {
            "file.save" | "file.save_as" => {
                flag.set(true);
                ctx_ctl.request_repaint();
                js_sys::Promise::resolve(&JsValue::UNDEFINED)
            }
            other => js_sys::Promise::reject(&JsValue::from_str(&format!(
                "unsupported command: {other}"
            ))),
        },
    );
    let _ = js_sys::Reflect::set(&api, &JsValue::from_str("execute"), execute.as_ref());
    execute.forget();
    if let Some(window) = web_sys::window() {
        let _ = js_sys::Reflect::set(&window, &JsValue::from_str("fieldcraft"), &api);
    }
    let _ = host_listener.post_ready(env!("CARGO_PKG_VERSION"));
    let _ = host_in;
}

/// A relative file path inside the document's folder, rejecting absolute paths and `..`.
fn safe_relative_asset(path: &str) -> Option<String> {
    let normalized = path.trim().replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        parts.push(segment);
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

fn encoded_path(path: &str) -> String {
    path.split('/')
        .map(|segment| String::from(js_sys::encode_uri_component(segment)))
        .collect::<Vec<_>>()
        .join("/")
}

/// Fetch one referenced file from the read-only WebDAV capability.
async fn fetch_webdav(access: &WebDavAccess, relative: &str) -> Option<Vec<u8>> {
    let window = web_sys::window()?;
    let base = if access.url.ends_with('/') { access.url.clone() } else { format!("{}/", access.url) };
    let url = format!("{}{}", base, encoded_path(relative));
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_mode(RequestMode::SameOrigin);
    if let Ok(headers) = Headers::new() {
        let _ = headers.set("X-Linchange-WebDAV-Token", &access.token);
        init.set_headers(&headers);
    }
    let response: Response = wasm_bindgen_futures::JsFuture::from(window.fetch_with_str_and_init(&url, &init))
        .await
        .ok()?
        .dyn_into()
        .ok()?;
    if !response.ok() {
        return None;
    }
    let buffer = wasm_bindgen_futures::JsFuture::from(response.array_buffer().ok()?).await.ok()?;
    Some(js_sys::Uint8Array::new(&buffer).to_vec())
}

/// The UI's host services in the browser.
fn services(inbox: Inbox, ctx: egui::Context, save_as_next: Rc<Cell<bool>>, hosted: bool) -> Services {
    Services {
        // The browser's file picker: the files arrive in a later frame (the picker and the reads
        // are asynchronous), so the call itself picks nothing.
        pick_open: Some(Box::new(move |filters: &[Filter]| {
            let (inbox, ctx) = (inbox.clone(), ctx.clone());
            let dialog = filters.iter().fold(rfd::AsyncFileDialog::new(), |d, f| d.add_filter(f.name, f.extensions.as_slice()));
            wasm_bindgen_futures::spawn_local(async move {
                let Some(files) = dialog.pick_files().await else { return };
                let mut batch = Vec::with_capacity(files.len());
                for f in files {
                    let read = match too_large(f.inner().size()) {
                        Some(why) => Err(why),
                        None => Ok(f.read().await),
                    };
                    batch.push((f.file_name(), read));
                }
                deliver(&inbox, &ctx, batch);
            });
            None
        })),
        // Saving writes into the page; the shell hands each model write to the host bridge
        // (when hosted) or out as a download.
        pick_save: Some(Box::new(move |name: &str, _: &[Filter]| {
            if hosted && fieldcraft_io::is_model_path(Path::new(name)) {
                save_as_next.set(true);
            }
            Some(page_path(name))
        })),
        // The recent list holds the page's files, which go with the page.
        recent_path: None,
        // Preferences are kept in the browser's local storage.
        prefs: Some(crate::usage::prefs_store()),
        // egui opens links itself in the browser.
        open_url: None,
        ..Default::default()
    }
}

/// The app with the browser's files around it.
struct Shell {
    app: ModelApp,
    inbox: Inbox,
    store: Store,
    /// `None` when autosave could not start.
    autosaver: Option<Autosaver>,
    /// App time of the last autosave check.
    autosaved_at: f64,
    /// The last autosave did not fit in the browser's storage (said once until one fits).
    storage_error: bool,
    /// App time usage events were last sent.
    sent_at: f64,
    /// Shared usage recorder for periodic posting, when usage reporting is active.
    usage: Option<std::sync::Arc<fieldcraft_engine::usage::Recorder>>,
    /// Looks for a new deployment of the app.
    deploy: crate::deploy::Watch,
    /// linchange's Craft host bridge, when framed by it.
    host: Option<Host>,
    /// Set when the host asks for a save.
    save_requested: Rc<Cell<bool>>,
    /// Read-only WebDAV capability for the document's folder.
    webdav: Rc<RefCell<Option<WebDavAccess>>>,
    /// Document waiting for its referenced files.
    pending_open: Rc<RefCell<Option<PendingOpen>>>,
    /// Path inserted by the companion fetch, to open in the next frame.
    ready_path: Rc<RefCell<Option<String>>>,
    /// Whether the next model write came from Save As.
    save_as_next: Rc<Cell<bool>>,
    /// Last dirty state reported to the host.
    unsaved_sent: bool,
}

impl Shell {
    /// Files read from the computer go into the page's folder, then open: a model with the
    /// design and meshes it refers to picked or dropped with it, else each file in turn.
    fn open_arrived(&mut self) {
        let batches: Vec<_> = self.inbox.borrow_mut().drain(..).collect();
        for batch in batches {
            let mut paths = Vec::with_capacity(batch.len());
            for (name, read) in batch {
                let path = page_path(&name);
                match read.and_then(|bytes| fieldcraft_io::fs::insert(Path::new(&path), bytes).map_err(|e| e.to_string())) {
                    Ok(()) => paths.push(path),
                    Err(e) => self.app.set_status(format!("{name}: {e}"), true),
                }
            }
            let model = paths.iter().find(|p| Kind::of(p) == Some(Kind::Model)).cloned();
            match model {
                // Its geometry files open with it, from the same folder.
                Some(model) => self.app.open_path(&model),
                None => {
                    for p in &paths {
                        self.app.open_path(p);
                    }
                }
            }
        }
    }

    /// Open the host's pending document once its referenced files have been fetched from
    /// WebDAV into the page's file system, before the model is opened.
    fn process_pending_open(&mut self, ctx: &egui::Context) {
        if let Some(path) = self.ready_path.borrow_mut().take() {
            self.app.open_path(&path);
            return;
        }
        let Some(pending) = self.pending_open.borrow_mut().take() else { return };
        let access = self.webdav.borrow().clone();
        let Some(access) = access else {
            // Wait for linchange's capability message; it is posted right after ready.
            *self.pending_open.borrow_mut() = Some(pending);
            return;
        };
        let ready = self.ready_path.clone();
        let ctx = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            if !access.token.is_empty() && !access.url.is_empty() {
                for reference in &pending.references {
                    let Some(relative) = safe_relative_asset(reference) else { continue };
                    if let Some(bytes) = fetch_webdav(&access, &relative).await {
                        let path = format!("{FILES_DIR}/{relative}");
                        if let Err(e) = fieldcraft_io::fs::insert(Path::new(&path), bytes) {
                            log::warn!("{reference}: {e}");
                        }
                    }
                }
            }
            let model_path = page_path(&pending.name);
            if let Err(e) = fieldcraft_io::fs::insert(Path::new(&model_path), pending.bytes) {
                log::warn!("{}: {e}", pending.name);
            } else {
                *ready.borrow_mut() = Some(model_path);
            }
            ctx.request_repaint();
        });
    }

    /// What commands wrote: autosaves to the browser's storage, model saves to the host
    /// bridge when framed by linchange, everything else downloaded.
    fn hand_out_writes(&mut self) {
        for (path, bytes) in fieldcraft_io::fs::take_writes() {
            if path.parent() == Some(storage::dir()) {
                match self.store.put(&path, &bytes) {
                    Ok(()) => self.storage_error = false,
                    Err(e) if !self.storage_error => {
                        self.storage_error = true;
                        self.app.set_status(format!("Autosave: {e}. Save the model to keep it (File › Save downloads it)"), true);
                    }
                    Err(e) => log::warn!("autosave: {e}"),
                }
            } else if fieldcraft_io::is_model_path(&path)
                && self.host.is_some()
                && path.starts_with(FILES_DIR)
            {
                let save_as = self.save_as_next.replace(false);
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("model.fc");
                if let Some(host) = &self.host {
                    if let Err(e) = host.post_save(name, &bytes, save_as) {
                        self.app.set_status(format!("{name}: save did not reach the host ({e})"), true);
                    }
                }
            } else if let Err(e) = download(&path, &bytes) {
                self.app.set_status(format!("{}: the download did not start ({e})", path.display()), true);
            }
        }
        self.store.sync_removals();
    }

    fn autosave(&mut self, ctx: &egui::Context) {
        let Some(a) = &mut self.autosaver else { return };
        if self.app.now - self.autosaved_at >= AUTOSAVE_SECONDS {
            self.autosaved_at = self.app.now;
            if let Err(e) = a.save(&self.app.session) {
                log::warn!("autosave: {e}");
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(AUTOSAVE_SECONDS));
    }
}

impl eframe::App for Shell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.open_arrived();
        self.process_pending_open(ctx);
        self.app.logic(ctx);
        if self.save_requested.replace(false) {
            self.app.save();
        }
        self.autosave(ctx);
        if let Some(recorder) = &self.usage
            && self.app.now - self.sent_at >= crate::usage::INTERVAL
        {
            self.sent_at = self.app.now;
            crate::usage::send(recorder);
        }
        let unsaved = self.app.session.is_dirty() && !self.app.session.journal.is_empty();
        UNSAVED.with(|u| u.set(unsaved));
        if unsaved != self.unsaved_sent {
            self.unsaved_sent = unsaved;
            if let Some(host) = &self.host {
                host.post_dirty(unsaved);
            }
        }
        if self.app.now - self.deploy.looked_at >= crate::deploy::INTERVAL || self.app.now < self.deploy.looked_at {
            self.deploy.looked_at = self.app.now;
            self.deploy.look();
        }
        if self.deploy.found() && !self.app.reload_offered() {
            self.app.offer_reload(Box::new(crate::deploy::reload));
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(crate::deploy::INTERVAL));
    }

    /// Dropped files are read here (browsers read them asynchronously) and arrive through the
    /// inbox; the app never sees their names as paths.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let dropped = std::mem::take(&mut raw.dropped_files);
        if !dropped.is_empty() {
            let (inbox, ctx) = (self.inbox.clone(), ctx.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let mut batch = Vec::with_capacity(dropped.len());
                for f in dropped {
                    let name = f.path().to_string_lossy().to_string();
                    let read = match f.web_file().and_then(|w| too_large(w.size())) {
                        Some(why) => Err(why),
                        None => f.bytes_async().await,
                    };
                    batch.push((name, read));
                }
                deliver(&inbox, &ctx, batch);
            });
        }
        self.app.raw_input_hook(ctx, raw);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.app.ui(ui);
        // Once a frame, after everything that writes: autosaves, saves and decks.
        self.hand_out_writes();
    }
}

/// Hand `bytes` out as a download named after the last part of `path`.
fn download(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("fieldcraft").to_string();
    let window = web_sys::window().ok_or("no window")?;
    let document = window.document().ok_or("no document")?;
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("application/octet-stream");
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options).map_err(js_err)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(js_err)?;
    let a: web_sys::HtmlAnchorElement = document.create_element("a").map_err(js_err)?.dyn_into().map_err(|_| "not a link")?;
    a.set_href(&url);
    a.set_download(&name);
    a.style().set_property("display", "none").map_err(js_err)?;
    document.body().ok_or("no body")?.append_child(&a).map_err(js_err)?;
    a.click();
    a.remove();
    // Revoked once the click has been dispatched; the download keeps its own reference.
    let revoke = wasm_bindgen::closure::Closure::once_into_js(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    // The download has started: a timer that can't be set leaves the URL allocated, no more.
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 10_000);
    Ok(())
}
