//! Read a WebView's current URL without tripping wry's macOS panic.
//!
//! wry 0.57's `url_from_webview` does `WKWebView::URL().unwrap()`. While a
//! first load is still provisional (for example a dev server compiling) the
//! URL is nil, and the panic fires on the AppKit main thread where
//! `catch_unwind` in plugin code cannot reach it. On macOS the plugin therefore
//! never calls `Webview::url()`; it reads the nil-able property itself on the
//! UI thread and reports "no URL yet" instead.
//!
//! Failures start with a code that `handlers::not_dispatched_code` knows, so a
//! caller can pass them on as the reason nothing was sent.
use std::time::Duration;
use tauri::Url;

#[cfg(any(target_os = "macos", test))]
pub const NO_URL: &str = "page_loading: the webview has no URL yet";

/// Says nothing about the page or its origin: the question went unanswered.
const UI_BUSY: &str =
    "window_not_ready: the app's UI thread did not answer in time, so the page URL is unknown";

/// Turns a raw native URL string into a parsed URL; `None` means the WebView
/// has not committed a URL yet.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn from_native(raw: Option<String>) -> Result<Url, String> {
    let raw = raw
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| NO_URL.to_owned())?;
    Url::parse(&raw).map_err(|error| format!("webview URL is not parseable: {error}"))
}

/// What the UI thread answered, if it did so in time.
async fn answered<T, E>(
    answer: impl Future<Output = Result<T, E>>,
    wait: Duration,
) -> Result<T, String> {
    match tokio::time::timeout(wait, answer).await {
        Ok(Ok(value)) => Ok(value),
        _ => Err(UI_BUSY.to_owned()),
    }
}

/// [`current`] for async code, which must not hold up a runtime thread while
/// the UI thread is busy.
#[cfg(target_os = "macos")]
pub async fn current_async<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    wait: Duration,
) -> Result<Url, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    window
        .with_webview(move |platform| {
            let _ = sender.send(macos::read(platform.inner()));
        })
        .map_err(|error| error.to_string())?;
    from_native(answered(receiver, wait).await?)
}

/// [`current`] for async code, which must not hold up a runtime thread while
/// the UI thread is busy.
#[cfg(not(target_os = "macos"))]
pub async fn current_async<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    wait: Duration,
) -> Result<Url, String> {
    let window = window.clone();
    answered(tokio::task::spawn_blocking(move || window.url()), wait)
        .await?
        .map_err(|error| error.to_string())
}

/// Blocks the calling thread; async code uses [`current_async`].
#[cfg(target_os = "macos")]
pub fn current<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) -> Result<Url, String> {
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel();
    window
        .with_webview(move |platform| {
            let _ = sender.send(macos::read(platform.inner()));
        })
        .map_err(|error| error.to_string())?;
    // with_webview runs inline on the main thread and is queued elsewhere.
    let raw = receiver
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| UI_BUSY.to_owned())?;
    from_native(raw)
}

/// True while a main-frame navigation is requested but has not committed:
/// the old document is still live and would answer commands meant for the
/// new one. WKWebView's `isLoading` covers the provisional phase (page JS
/// sees no event then); after commit the plugin's own loading flag is set
/// and the page-side gate takes over. Other platforms report `false`.
#[cfg(target_os = "macos")]
pub fn provisional_navigation<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) -> bool {
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel();
    if window
        .with_webview(move |platform| {
            let _ = sender.send(macos::is_loading(platform.inner()));
        })
        .is_err()
    {
        return false;
    }
    // A busy main thread must not stall every command; assume settled.
    let loading = receiver
        .recv_timeout(Duration::from_millis(250))
        .unwrap_or(false);
    loading && !crate::identity::page_loading(window.label())
}

#[cfg(not(target_os = "macos"))]
pub fn provisional_navigation<R: tauri::Runtime>(_window: &tauri::WebviewWindow<R>) -> bool {
    false
}

/// Blocks the calling thread; async code uses [`current_async`].
#[cfg(not(target_os = "macos"))]
pub fn current<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) -> Result<Url, String> {
    window.url().map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::{msg_send, rc::Retained, runtime::AnyObject};
    use std::ffi::{CStr, c_char, c_void};

    pub(super) fn is_loading(webview: *mut c_void) -> bool {
        if webview.is_null() {
            return false;
        }
        // SAFETY: as in `read`; `isLoading` is a plain BOOL property.
        unsafe {
            let webview = &*(webview as *const AnyObject);
            let loading: objc2::runtime::Bool = msg_send![webview, isLoading];
            loading.as_bool()
        }
    }

    pub(super) fn read(webview: *mut c_void) -> Option<String> {
        if webview.is_null() {
            return None;
        }
        // SAFETY: with_webview hands over the live WKWebView on its UI thread.
        // `URL` and `absoluteString` are nullable and checked before use; the
        // UTF-8 buffer is copied before the autoreleased string can go away.
        unsafe {
            let webview = &*(webview as *const AnyObject);
            let url: Option<Retained<AnyObject>> = msg_send![webview, URL];
            let url = url?;
            let text: Option<Retained<AnyObject>> = msg_send![&*url, absoluteString];
            let text = text?;
            let bytes: *const c_char = msg_send![&*text, UTF8String];
            (!bytes.is_null()).then(|| CStr::from_ptr(bytes).to_string_lossy().into_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_webview_without_a_url_reports_loading_instead_of_panicking() {
        assert_eq!(from_native(None).unwrap_err(), NO_URL);
        assert_eq!(from_native(Some(String::new())).unwrap_err(), NO_URL);
        assert!(from_native(Some("not a url".into())).is_err());
        assert_eq!(
            from_native(Some("http://localhost:3000/a?b=1".into()))
                .unwrap()
                .as_str(),
            "http://localhost:3000/a?b=1"
        );
    }

    #[tokio::test]
    async fn a_busy_ui_thread_neither_blocks_the_runtime_nor_passes_for_another_failure() {
        // This runtime has one thread, so the other task runs only if waiting
        // for the UI thread gives it up.
        let (_unanswered, answer) = tokio::sync::oneshot::channel::<Option<String>>();
        let other = tokio::spawn(async {});
        let busy = answered(answer, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(other.is_finished());
        let code = crate::handlers::not_dispatched_code;
        assert_eq!(code(&busy), "window_not_ready");
        assert_eq!(code(&from_native(None).unwrap_err()), "page_not_ready");
    }

    #[test]
    fn plugin_code_never_calls_the_panicking_url_getter() {
        fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, hits);
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && !path.ends_with("webview_url.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (line, code) in text.lines().enumerate() {
                        if (code.contains("window.url()") || code.contains("webview.url()"))
                            && !code.trim_start().starts_with("//")
                        {
                            hits.push(format!("{}:{}", path.display(), line + 1));
                        }
                    }
                }
            }
        }
        let mut hits = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "use webview_url::current instead: {hits:?}"
        );
    }
}
