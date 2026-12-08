//! Native PDF page rendering (using `Windows.Data.Pdf` on Windows) and an
//! asynchronous thumbnail cache for chat bubbles and attachment previews.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

/// Maximum PDF file size read into memory for preview rendering (128 MiB).
const MAX_PDF_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum number of PDF page-1 thumbnails kept in GPU texture memory.
const MAX_THUMBNAILS: usize = 64;

/// Whether a document is a PDF based on its MIME type, file name, or path.
pub fn is_pdf(mime: &str, file_name: &str, path: Option<&Path>) -> bool {
    let base_mime = mime.split(';').next().unwrap_or(mime).trim();
    if base_mime.eq_ignore_ascii_case("application/pdf") {
        return true;
    }
    if file_name.trim().to_ascii_lowercase().ends_with(".pdf") {
        return true;
    }
    path.and_then(|p| p.extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

/// A rendered PDF page in RGBA8 format along with the document's total page count.
pub struct RenderedPage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub page_count: u32,
}

/// Renders a single PDF page (0-indexed) at `max_width` pixels wide.
pub fn render_page(path: &Path, page_index: u32, max_width: u32) -> Result<RenderedPage, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_PDF_BYTES {
        return Err("PDF file is too large to preview".to_owned());
    }
    platform::render_page(path, page_index, max_width.max(64))
}

/// Queues a PDF page render on the dedicated background worker thread and
/// invokes `on_done` once finished, then requests an egui repaint.
pub fn render_page_async<F>(
    ctx: egui::Context,
    path: PathBuf,
    page_index: u32,
    max_width: u32,
    on_done: F,
) where
    F: FnOnce(Result<RenderedPage, String>) + Send + 'static,
{
    let sender = worker();
    let _ = sender.send(Job {
        path,
        page_index,
        max_width,
        ctx,
        on_done: Box::new(on_done),
    });
}

enum ThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

fn thumb_cache() -> &'static Mutex<HashMap<PathBuf, ThumbState>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ThumbState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the cached page-1 thumbnail texture for `path`, or kicks off an
/// asynchronous render on the background worker and returns `None` until ready.
pub fn thumbnail_texture(
    ctx: &egui::Context,
    path: &Path,
    max_width: u32,
) -> Option<egui::TextureHandle> {
    let key = path.to_path_buf();
    {
        let mut cache = thumb_cache().lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(&key) {
            Some(ThumbState::Ready(handle)) => return Some(handle.clone()),
            Some(ThumbState::Loading | ThumbState::Failed) => return None,
            None => {
                if cache.len() >= MAX_THUMBNAILS {
                    cache.clear();
                }
                cache.insert(key.clone(), ThumbState::Loading);
            }
        }
    }
    let ctx_for_texture = ctx.clone();
    let key_for_store = key.clone();
    render_page_async(ctx.clone(), key, 0, max_width, move |result| {
        let next = match result {
            Ok(page) => {
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([page.width, page.height], &page.rgba);
                let name = format!("pdf-thumb-{}", key_for_store.display());
                let handle = ctx_for_texture.load_texture(
                    name,
                    Arc::new(image),
                    egui::TextureOptions::LINEAR,
                );
                ThumbState::Ready(handle)
            }
            Err(error) => {
                log::debug!(
                    "pdf thumbnail failed for {}: {error}",
                    key_for_store.display()
                );
                ThumbState::Failed
            }
        };
        let mut cache = thumb_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(key_for_store, next);
    });
    None
}

struct Job {
    path: PathBuf,
    page_index: u32,
    max_width: u32,
    ctx: egui::Context,
    on_done: Box<dyn FnOnce(Result<RenderedPage, String>) + Send>,
}

fn worker() -> &'static mpsc::Sender<Job> {
    static WORKER: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("pdf-renderer".into())
            .spawn(move || {
                platform::init_thread();
                while let Ok(job) = rx.recv() {
                    let result = render_page(&job.path, job.page_index, job.max_width);
                    (job.on_done)(result);
                    job.ctx.request_repaint();
                }
            });
        tx
    })
}

#[cfg(windows)]
mod platform {
    use std::path::Path;

    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    use super::RenderedPage;

    pub fn init_thread() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
    }

    pub fn render_page(
        path: &Path,
        page_index: u32,
        max_width: u32,
    ) -> Result<RenderedPage, String> {
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let input_stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
        {
            let output = input_stream
                .GetOutputStreamAt(0)
                .map_err(|e| e.to_string())?;
            let writer = DataWriter::CreateDataWriter(&output).map_err(|e| e.to_string())?;
            writer.WriteBytes(&bytes).map_err(|e| e.to_string())?;
            writer
                .StoreAsync()
                .map_err(|e| e.to_string())?
                .join()
                .map_err(|e| e.to_string())?;
            let _ = writer.DetachStream();
        }
        input_stream.Seek(0).map_err(|e| e.to_string())?;

        let doc = PdfDocument::LoadFromStreamAsync(&input_stream)
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|e| format!("Could not open PDF: {e}"))?;

        let page_count = doc.PageCount().map_err(|e| e.to_string())?;
        if page_count == 0 {
            return Err("PDF has no pages".to_owned());
        }
        if page_index >= page_count {
            return Err(format!(
                "Page {} out of range (1..={page_count})",
                page_index + 1
            ));
        }

        let page = doc.GetPage(page_index).map_err(|e| e.to_string())?;
        let options = PdfPageRenderOptions::new().map_err(|e| e.to_string())?;
        options
            .SetDestinationWidth(max_width)
            .map_err(|e| e.to_string())?;

        let out_stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
        page.RenderWithOptionsToStreamAsync(&out_stream, &options)
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|e| format!("Could not render PDF page: {e}"))?;
        let _ = page.Close();

        let size = out_stream.Size().map_err(|e| e.to_string())?;
        let size_u32 = u32::try_from(size).map_err(|_| "Rendered page is too large".to_owned())?;
        if size_u32 == 0 {
            return Err("Rendered PDF page is empty".to_owned());
        }
        let reader_input = out_stream.GetInputStreamAt(0).map_err(|e| e.to_string())?;
        let reader = DataReader::CreateDataReader(&reader_input).map_err(|e| e.to_string())?;
        reader
            .LoadAsync(size_u32)
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|e| e.to_string())?;
        let mut encoded = vec![0u8; size_u32 as usize];
        reader.ReadBytes(&mut encoded).map_err(|e| e.to_string())?;
        let _ = reader.DetachStream();

        let decoded = image::load_from_memory(&encoded)
            .map_err(|e| format!("Could not decode rendered PDF page: {e}"))?
            .to_rgba8();
        let (width, height) = decoded.dimensions();
        Ok(RenderedPage {
            width: width as usize,
            height: height as usize,
            rgba: decoded.into_raw(),
            page_count,
        })
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::Path;

    use super::RenderedPage;

    pub fn init_thread() {}

    pub fn render_page(
        _path: &Path,
        _page_index: u32,
        _max_width: u32,
    ) -> Result<RenderedPage, String> {
        Err("PDF preview is currently supported on Windows only".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_pdf_detects_mime_filename_and_extension() {
        assert!(is_pdf("application/pdf", "doc", None));
        assert!(is_pdf("application/pdf; charset=utf-8", "doc", None));
        assert!(is_pdf("application/octet-stream", "Contract.PDF", None));
        assert!(is_pdf(
            "application/octet-stream",
            "file",
            Some(Path::new("/downloads/invoice.pdf"))
        ));
        assert!(!is_pdf(
            "image/jpeg",
            "photo.jpg",
            Some(Path::new("/downloads/photo.jpg"))
        ));
    }
}
