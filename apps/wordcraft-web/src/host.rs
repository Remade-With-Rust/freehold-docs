//! The `postMessage` bridge to a same-origin parent page (`?host=parent`), for pages that embed
//! WordCraft in an `<iframe>` and keep its files (a Nextcloud app, a personal file server). The
//! same messages as GridCraft's and PdfCraft's bridges; each is a plain object with a `type`:
//!
//! - `wordcraft:ready` (to the parent): `{ version }`, sent once the app is running and
//!   listening; send a file now.
//! - `wordcraft:open` (from the parent): `{ name, bytes }`, bytes an `ArrayBuffer` or
//!   `Uint8Array`. It opens like a document picked with File › Open or dropped on the window.
//! - `wordcraft:save` (to the parent): `{ name, saveAs, bytes }` (a transferred `ArrayBuffer`) for
//!   every file WordCraft would otherwise download. The parent stores it and reports failures
//!   itself. `saveAs` says whether the file becomes the document's file:
//!   - Save: `false`. It writes the opened file under its own name and format, as the desktop
//!     app does. A name the parent never sent (an untitled document, an imported .doc saved as
//!     .docx) is a new file: `true`, as for Save As.
//!   - Save As, and File › Export to another document format (which runs Save As): `true` for a
//!     format that keeps everything (.docx and the other Word packages, .odt, .rtf). The document
//!     is now that file; the next Save sends its name with `false`.
//!   - Save As or Export to a format that doesn't (PDF, Markdown, plain text), Export as PDF and
//!     Export Page as PNG: `false`. They are copies; the document's file stays the same.
//! - `wordcraft:dirty` (to the parent): `{ dirty }` whenever unsaved changes appear or go away.
//! - `wordcraft:opened` (to the parent): `{ name, password? }`, a file the parent sent is open. With
//!   `password: true` it isn't yet: the tool's own prompt is showing, nothing is saved or copied to
//!   the parent, and a second `opened` follows if the file opens.
//! - `wordcraft:open-failed` (to the parent): `{ name, error, code? }`, a file couldn't be opened;
//!   `code` is `cancelled` when the person cancelled its password prompt. Nothing is saved or
//!   copied to the parent after this, until that file opens.
//! - `wordcraft:fonts-missing` (to the parent): `{ scripts }`, scripts the font pack couldn't supply.
//! - `wordcraft:print` (to the parent): `{ name, bytes }`, the PDF to print. A sandboxed frame
//!   can't show a PDF to print, so the app opens no print dialog of its own here.
//! - `wordcraft:failed` (to the parent): `{ error }` when the app couldn't start.
//! - `wordcraft:snapshot` (to the parent): `{ name, bytes }`, a recovery copy of a document with
//!   unsaved changes, while it stays dirty (`snapshot_pace`). It doesn't mark anything saved, and
//!   a document with a password keeps it here as it does in a save.
//! - `wordcraft:request-save` (from the parent): save as File › Save does; the file arrives as
//!   `wordcraft:save`.
//! - `wordcraft:open-url` (to the parent): `{ url }`, a link the user followed. A sandboxed frame
//!   can't open a window itself.
//!
//! Only the parent window on the page's own origin is heard or answered. In host mode the parent
//! guards leaving the page, and `?author=` names the user for comments and tracked changes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wordcraft_ui_egui::{Inbox, Services, WordApp};

use crate::snapshot_pace::SnapshotPace;

/// The longest user name taken from `?author=`.
const MAX_AUTHOR_CHARS: usize = 200;

/// The document's file name, or what it would be saved as.
fn document_name(app: &WordApp) -> String {
    app.session.path.as_ref().and_then(|p| p.file_name()).map_or_else(|| format!("{}.docx", app.title_stem()), |n| n.to_string_lossy().to_string())
}

#[derive(Clone)]
pub struct Bridge {
    window: web_sys::Window,
    parent: web_sys::Window,
    origin: String,
    /// The parent asked for a save; the next frame does it.
    save_requested: Rc<Cell<bool>>,
    pace: Rc<RefCell<SnapshotPace>>,
    /// The document's name, for the print job.
    print_name: Rc<RefCell<String>>,
    /// The file the parent sent: the first one any open reported on.
    host_file: Rc<RefCell<Option<String>>>,
    /// That file didn't open. What the app holds now isn't that file, so nothing goes back: a save
    /// or a recovery copy could replace the real one.
    open_failed: Rc<Cell<bool>>,
}

impl Bridge {
    /// `None` when the page isn't framed (there is no parent to talk to), or when the parent is
    /// on another origin: messages only go to this origin, so the browser would drop every save
    /// without an error while the document showed as saved.
    pub fn new() -> Option<Self> {
        let window = web_sys::window()?;
        let parent = window.parent().ok().flatten()?;
        if js_sys::Object::is(&parent, &window) {
            return None;
        }
        let origin = window.location().origin().ok()?;
        // An opaque origin (a `file://` page in some browsers) can't be a `postMessage` target.
        if origin == "null" {
            return None;
        }
        // Reading another origin's location throws, which is `None` too.
        if parent.location().origin().ok()? != origin {
            return None;
        }
        Some(Self { window, parent, origin, save_requested: Rc::default(), pace: Rc::default(), print_name: Rc::default(), host_file: Rc::default(), open_failed: Rc::default() })
    }

    /// Hand saved and exported files to the parent instead of downloading them, report unsaved
    /// changes to it, and hear the files it sends.
    pub fn connect(&self, services: &mut Services, inbox: Inbox, ctx: egui::Context) {
        self.listen(inbox, ctx);
        let bridge = self.clone();
        services.host_save = Some(Box::new(move |name: &str, bytes: &[u8], save_as: bool| bridge.post_save(name, bytes, save_as)));
        // Anything else that would download goes to the parent too.
        let bridge = self.clone();
        services.download = Some(Box::new(move |name: &str, bytes: &[u8]| bridge.post_save(name, bytes, false)));
        let bridge = self.clone();
        services.print = Some(Box::new(move |bytes: &[u8]| bridge.post_print(bytes)));
        let bridge = self.clone();
        services.on_open = Some(Box::new(move |name: &str, result: Result<(), &str>| {
            bridge.note_open(name, result.is_ok());
            match result {
                Ok(()) => bridge.send(&[("type", "wordcraft:opened".into()), ("name", name.into())]),
                Err(wordcraft_ui_egui::OPEN_PASSWORD) => bridge.send(&[("type", "wordcraft:opened".into()), ("name", name.into()), ("password", true.into())]),
                Err(wordcraft_ui_egui::OPEN_CANCELLED) => bridge.send(&[("type", "wordcraft:open-failed".into()), ("name", name.into()), ("error", "The password prompt was cancelled.".into()), ("code", "cancelled".into())]),
                Err(error) => bridge.send(&[("type", "wordcraft:open-failed".into()), ("name", name.into()), ("error", error.into())]),
            };
        }));
        // The browser's save picker is never used, so no save finishes later.
        services.async_saves = None;
        let bridge = self.clone();
        let reported: Rc<Cell<Option<bool>>> = Rc::default();
        services.on_dirty = Some(Box::new(move |dirty: bool| {
            if reported.get() != Some(dirty) && bridge.send(&[("type", "wordcraft:dirty".into()), ("dirty", dirty.into())]) {
                reported.set(Some(dirty));
            }
        }));
    }

    /// Each frame: a save the parent asked for, links, and a recovery copy when one is due.
    pub fn tick(&self, app: &mut WordApp, ctx: &egui::Context) {
        *self.print_name.borrow_mut() = document_name(app);
        if self.save_requested.take() {
            let _ = app.run("file.save", serde_json::json!({}));
        }
        self.forward_urls(ctx);
        let now = js_sys::Date::now();
        let due = self.pace.borrow_mut().due(now, app.session.edit_revision(), app.session.dirty);
        if self.pace.borrow().waiting() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        if !due || self.open_failed.get() {
            return;
        }
        let name = document_name(app);
        let password = app.session.password.as_ref().map(wordcraft_engine::io::Password::as_str);
        let bytes = wordcraft_engine::io::save_bytes_with(&name, &app.session.doc, password, &Default::default());
        let finished = js_sys::Date::now();
        self.pace.borrow_mut().taken(finished, finished - now);
        match bytes {
            Ok(bytes) => {
                let buffer = js_sys::Uint8Array::from(bytes.as_slice()).buffer();
                let sent = message(&[("type", "wordcraft:snapshot".into()), ("name", name.as_str().into()), ("bytes", buffer.clone().into())])
                    .is_some_and(|m| self.parent.post_message_with_transfer(&m, &self.origin, &js_sys::Array::of1(&buffer)).is_ok());
                if !sent {
                    log::error!("couldn't hand a recovery copy of {name} to the page");
                }
            }
            Err(e) => log::error!("no recovery copy of {name}: {e}"),
        }
    }

    /// Links can't open a window from a sandboxed frame, so they go to the parent.
    fn forward_urls(&self, ctx: &egui::Context) {
        let urls: Vec<String> = ctx.output_mut(|o| {
            let mut urls = Vec::new();
            o.commands.retain(|c| match c {
                egui::OutputCommand::OpenUrl(open) => {
                    urls.push(open.url.clone());
                    false
                }
                _ => true,
            });
            urls
        });
        for url in urls {
            self.post_url(&url);
        }
    }

    /// Scripts the font pack couldn't supply, so the host can say so. Text in them still opens.
    pub fn post_fonts_missing(&self, scripts: &[String]) {
        let scripts: js_sys::Array = scripts.iter().map(|s| wasm_bindgen::JsValue::from_str(s)).collect();
        self.send(&[("type", "wordcraft:fonts-missing".into()), ("scripts", scripts.into())]);
    }

    fn post_url(&self, url: &str) {
        self.send(&[("type", "wordcraft:open-url".into()), ("url", url.into())]);
    }

    /// `?author=`: the host's name for the user signs comments and tracked changes.
    pub fn set_author(app: &mut WordApp, author: &str) {
        let author: String = author.trim().chars().take(MAX_AUTHOR_CHARS).collect();
        if !author.is_empty() {
            app.session.author = author;
        }
    }

    pub fn post_ready(&self) {
        self.send(&[("type", "wordcraft:ready".into()), ("version", env!("CARGO_PKG_VERSION").into())]);
    }

    /// The app couldn't start (no WebGPU or WebGL2, for example): let the parent say so.
    pub fn post_failed(&self, error: &str) {
        self.send(&[("type", "wordcraft:failed".into()), ("error", error.into())]);
    }

    /// The PDF to print goes to the parent: a sandboxed frame can't show a PDF to print.
    fn post_print(&self, bytes: &[u8]) -> Result<(), String> {
        let name = std::path::Path::new(self.print_name.borrow().as_str()).with_extension("pdf").to_string_lossy().to_string();
        let buffer = js_sys::Uint8Array::from(bytes).buffer();
        let message = message(&[("type", "wordcraft:print".into()), ("name", name.as_str().into()), ("bytes", buffer.clone().into())])
            .ok_or_else(|| "couldn't build the message".to_string())?;
        self.parent
            .post_message_with_transfer(&message, &self.origin, &js_sys::Array::of1(&buffer))
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))
    }

    /// Remembers whether the parent's file opened.
    fn note_open(&self, name: &str, opened: bool) {
        let mut host_file = self.host_file.borrow_mut();
        if host_file.get_or_insert_with(|| name.to_string()) == name {
            self.open_failed.set(!opened);
        }
    }

    fn post_save(&self, path: &str, bytes: &[u8], save_as: bool) -> Result<(), String> {
        if self.open_failed.get() {
            return Err("the file didn't open, so nothing is saved".to_string());
        }
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
        let buffer = js_sys::Uint8Array::from(bytes).buffer();
        let message = message(&[
            ("type", "wordcraft:save".into()),
            ("name", name.as_str().into()),
            ("saveAs", save_as.into()),
            ("bytes", buffer.clone().into()),
        ])
        .ok_or_else(|| "couldn't build the message".to_string())?;
        self.parent
            .post_message_with_transfer(&message, &self.origin, &js_sys::Array::of1(&buffer))
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))
    }

    /// Hear `wordcraft:open` from the parent and queue the file like a dropped one.
    fn listen(&self, inbox: Inbox, ctx: egui::Context) {
        let parent = self.parent.clone();
        let origin = self.origin.clone();
        let save_requested = self.save_requested.clone();
        let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            if event.origin() != origin || !event.source().is_some_and(|s| js_sys::Object::is(&s, &parent)) {
                return;
            }
            let data = event.data();
            let kind = string(&data, "type");
            if kind.as_deref() == Some("wordcraft:request-save") {
                save_requested.set(true);
                ctx.request_repaint();
                return;
            }
            if kind.as_deref() != Some("wordcraft:open") {
                return;
            }
            let name = string(&data, "name").filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Document.docx".to_string());
            let Some(bytes) = bytes(&data) else { return };
            inbox.lock().unwrap_or_else(|e| e.into_inner()).push((name, bytes));
            ctx.request_repaint();
        });
        if self.window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_ok() {
            // The listener lives as long as the page.
            on_message.forget();
        }
    }

    /// Post a message to the parent; false if it couldn't be sent.
    fn send(&self, fields: &[(&str, JsValue)]) -> bool {
        message(fields).is_some_and(|m| self.parent.post_message(&m, &self.origin).is_ok())
    }
}

fn message(fields: &[(&str, JsValue)]) -> Option<js_sys::Object> {
    let m = js_sys::Object::new();
    for (key, value) in fields {
        js_sys::Reflect::set(&m, &JsValue::from_str(key), value).ok()?;
    }
    Some(m)
}

fn string(data: &JsValue, key: &str) -> Option<String> {
    js_sys::Reflect::get(data, &JsValue::from_str(key)).ok()?.as_string()
}

/// `bytes` as an `ArrayBuffer` or `Uint8Array`.
fn bytes(data: &JsValue) -> Option<Vec<u8>> {
    let bytes = js_sys::Reflect::get(data, &JsValue::from_str("bytes")).ok()?;
    if let Some(array) = bytes.dyn_ref::<js_sys::Uint8Array>() {
        Some(array.to_vec())
    } else if bytes.is_instance_of::<js_sys::ArrayBuffer>() {
        Some(js_sys::Uint8Array::new(&bytes).to_vec())
    } else {
        None
    }
}
