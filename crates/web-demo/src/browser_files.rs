//! Browser file upload and download bridge for the WebAssembly demo.
//!
//! On `wasm32`, downloads create a temporary object URL from a `Blob` and
//! click a hidden `<a download>` anchor; uploads attach a hidden
//! `<input type="file">` element, read the selected `File` asynchronously via
//! `Blob::array_buffer`, and request an egui repaint when bytes arrive.
//!
//! Non-WASM targets keep the same API so the demo compiles natively and unit
//! tests can drive upload/download flows deterministically.

use std::cell::RefCell;
use std::rc::Rc;

#[cfg(target_arch = "wasm32")]
const MAX_UPLOAD_BYTES: f64 = 16.0 * 1024.0 * 1024.0;

#[cfg(target_arch = "wasm32")]
const FILE_INPUT_ID: &str = "sift_demo_file_input";

/// Which composer import slot requested a browser file picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Payload,
    Template,
    Batch,
}

impl UploadKind {
    #[cfg(target_arch = "wasm32")]
    fn accept(self) -> &'static str {
        match self {
            Self::Payload => ".json,.xml,.txt,.bin,.dat,.gz",
            Self::Template => ".json,.sift-message.json,application/json",
            Self::Batch => ".json,.jsonl,.ndjson,application/json,application/x-ndjson",
        }
    }
}

/// Result delivered asynchronously once the user picks a file in the browser.
#[derive(Debug)]
pub struct CompletedUpload {
    pub generation: u64,
    pub kind: UploadKind,
    pub file_name: String,
    pub result: Option<Result<Vec<u8>, String>>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedDownload {
    pub file_name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[cfg(target_arch = "wasm32")]
struct ActiveFileInput {
    generation: u64,
    input: web_sys::HtmlInputElement,
    _on_change: eframe::wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
    on_cancel: eframe::wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

#[cfg(target_arch = "wasm32")]
impl std::fmt::Debug for ActiveFileInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveFileInput").finish_non_exhaustive()
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for ActiveFileInput {
    fn drop(&mut self) {
        use eframe::wasm_bindgen::JsCast as _;

        self.input.set_onchange(None);
        let _ = self
            .input
            .remove_event_listener_with_callback("cancel", self.on_cancel.as_ref().unchecked_ref());
        self.input.remove();
    }
}

/// Stateful browser file-transfer bridge owned by the demo composer.
#[derive(Debug, Default)]
pub struct BrowserFileBridge {
    uploads: Rc<RefCell<Vec<CompletedUpload>>>,
    #[cfg(target_arch = "wasm32")]
    active_input: Option<ActiveFileInput>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    downloads: RefCell<Vec<RecordedDownload>>,
}

impl BrowserFileBridge {
    /// Drain any completed browser file reads since the previous frame.
    pub fn drain_uploads(&mut self) -> Vec<CompletedUpload> {
        let completed = std::mem::take(&mut *self.uploads.borrow_mut());
        #[cfg(target_arch = "wasm32")]
        if self.active_input.as_ref().is_some_and(|active| {
            completed
                .iter()
                .any(|upload| upload.generation == active.generation)
        }) {
            self.active_input = None;
        }
        completed
    }

    /// Clean up any open hidden file-picker input when a draft closes or resets.
    #[allow(clippy::unused_self)] // wasm32 drops its active hidden <input>
    pub fn cancel_picker(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            self.active_input = None;
        }
    }

    /// Trigger a browser file download with the supplied bytes and MIME type.
    #[cfg(target_arch = "wasm32")]
    #[allow(clippy::unused_self)] // non-wasm32 tests record downloads on `self`
    pub fn download_bytes(
        &self,
        file_name: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        use eframe::wasm_bindgen::JsCast as _;
        use eframe::wasm_bindgen::closure::Closure;
        use web_sys::js_sys;

        let window =
            web_sys::window().ok_or_else(|| "Browser window is unavailable.".to_owned())?;
        let document = window
            .document()
            .ok_or_else(|| "Browser document is unavailable.".to_owned())?;
        let body = document
            .body()
            .ok_or_else(|| "Browser document body is unavailable.".to_owned())?;

        let anchor: web_sys::HtmlAnchorElement = document
            .create_element("a")
            .ok()
            .and_then(|element| element.dyn_into().ok())
            .ok_or_else(|| "Could not create a download link.".to_owned())?;

        let array = js_sys::Uint8Array::from(bytes);
        let parts = js_sys::Array::new();
        parts.push(&array);
        let options = web_sys::BlobPropertyBag::new();
        options.set_type(mime_type);
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|_| "Could not create the browser download blob.".to_owned())?;
        let url = web_sys::Url::create_object_url_with_blob(&blob)
            .map_err(|_| "Could not create a browser download URL.".to_owned())?;

        anchor.set_href(&url);
        anchor.set_download(file_name);
        let _ = anchor.set_attribute("style", "display: none");
        if body.append_child(&anchor).is_err() {
            let _ = web_sys::Url::revoke_object_url(&url);
            return Err("Could not attach the download link to the page.".to_owned());
        }
        anchor.click();
        anchor.remove();

        // Defer revocation slightly so the browser starts streaming the Blob
        // before its object URL is invalidated.
        let revoke_url = url.clone();
        let revoke = Closure::once_into_js(move || {
            let _ = web_sys::Url::revoke_object_url(&revoke_url);
        });
        let scheduled = revoke
            .dyn_ref::<js_sys::Function>()
            .and_then(|callback| {
                window
                    .set_timeout_with_callback_and_timeout_and_arguments_0(callback, 1_000)
                    .ok()
            })
            .is_some();
        if !scheduled {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
        Ok(())
    }

    /// Trigger a browser file download (test capture / native stub).
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // matches wasm32 Result signature
    pub fn download_bytes(
        &self,
        file_name: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            self.downloads.borrow_mut().push(RecordedDownload {
                file_name: file_name.to_owned(),
                mime_type: mime_type.to_owned(),
                bytes: bytes.to_vec(),
            });
            Ok(())
        }
        #[cfg(not(test))]
        {
            let _ = (file_name, mime_type, bytes);
            Err("Browser file download is only available in the WebAssembly build.".to_owned())
        }
    }

    /// Open a browser `<input type="file">` picker and queue the selected file's bytes.
    #[cfg(target_arch = "wasm32")]
    pub fn pick_file(
        &mut self,
        ctx: &egui::Context,
        generation: u64,
        kind: UploadKind,
    ) -> Result<(), String> {
        use eframe::wasm_bindgen::JsCast as _;
        use eframe::wasm_bindgen::closure::Closure;
        use web_sys::js_sys;

        self.active_input = None;

        let window =
            web_sys::window().ok_or_else(|| "Browser window is unavailable.".to_owned())?;
        let document = window
            .document()
            .ok_or_else(|| "Browser document is unavailable.".to_owned())?;
        let body = document
            .body()
            .ok_or_else(|| "Browser document body is unavailable.".to_owned())?;

        if let Some(existing) = document.get_element_by_id(FILE_INPUT_ID) {
            existing.remove();
        }

        let input: web_sys::HtmlInputElement = document
            .create_element("input")
            .ok()
            .and_then(|element| element.dyn_into().ok())
            .ok_or_else(|| "Could not create a browser file picker.".to_owned())?;
        input.set_id(FILE_INPUT_ID);
        input.set_type("file");
        input.set_accept(kind.accept());
        let _ = input.set_attribute("style", "display: none");
        body.append_child(&input)
            .map_err(|_| "Could not attach the file picker to the page.".to_owned())?;

        let change_input = input.clone();
        let uploads = Rc::clone(&self.uploads);
        let egui_ctx = ctx.clone();
        let on_change = Closure::wrap(Box::new(move |_event: web_sys::Event| {
            change_input.remove();
            let Some(file) = change_input.files().and_then(|files| files.get(0)) else {
                return;
            };
            let file_name = file.name();
            let size = file.size();
            let (limit, label) = if kind == UploadKind::Batch {
                // All wasm32 usize values are represented exactly in f64.
                #[allow(clippy::cast_precision_loss)]
                let limit = sift_core::message_batch::MAX_BATCH_FILE_BYTES as f64;
                (limit, "4 MiB batch")
            } else {
                (MAX_UPLOAD_BYTES, "16 MiB browser demo")
            };
            if size.is_nan() || size > limit {
                uploads.borrow_mut().push(CompletedUpload {
                    generation,
                    kind,
                    file_name,
                    result: Some(Err(format!("File exceeds the {label} limit."))),
                });
                egui_ctx.request_repaint();
                return;
            }
            let uploads = Rc::clone(&uploads);
            let egui_ctx = egui_ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let result = match wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                    Ok(buffer) => Ok(js_sys::Uint8Array::new(&buffer).to_vec()),
                    Err(_) => Err(format!("Could not read '{file_name}' from the browser.")),
                };
                uploads.borrow_mut().push(CompletedUpload {
                    generation,
                    kind,
                    file_name,
                    result: Some(result),
                });
                egui_ctx.request_repaint();
            });
        }) as Box<dyn FnMut(web_sys::Event)>);
        input.set_onchange(Some(on_change.as_ref().unchecked_ref()));

        let cancel_input = input.clone();
        let uploads = Rc::clone(&self.uploads);
        let egui_ctx = ctx.clone();
        let on_cancel = Closure::wrap(Box::new(move |_event: web_sys::Event| {
            cancel_input.remove();
            uploads.borrow_mut().push(CompletedUpload {
                generation,
                kind,
                file_name: String::new(),
                result: None,
            });
            egui_ctx.request_repaint();
        }) as Box<dyn FnMut(web_sys::Event)>);
        let _ =
            input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());

        input.click();
        self.active_input = Some(ActiveFileInput {
            generation,
            input,
            _on_change: on_change,
            on_cancel,
        });
        Ok(())
    }

    /// Open a browser file picker (native stub).
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::unused_self)] // wasm32 mutates active_input
    pub fn pick_file(
        &mut self,
        ctx: &egui::Context,
        generation: u64,
        kind: UploadKind,
    ) -> Result<(), String> {
        let _ = (ctx, generation, kind);
        Err("Browser file upload is only available in the WebAssembly build.".to_owned())
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn enqueue_test_upload(&self, upload: CompletedUpload) {
        self.uploads.borrow_mut().push(upload);
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn take_test_downloads(&self) -> Vec<RecordedDownload> {
        std::mem::take(&mut *self.downloads.borrow_mut())
    }
}
