//! The documentation window: one webview that shows the bundled docs site (`/docs/`, staged into
//! the frontend assets by `shell/scripts/stage-docs.mjs`).
//!
//! The docs can never sit in an iframe (the shell CSP says `frame-ancestors 'none'`) and must not
//! replace the main window, so "Learn more" asks for a window of their own. That window gets **no
//! IPC**, by two mechanisms: no `capabilities/*.json` names the label below (so plugin commands
//! are denied), and, because this app has no ACL manifest of its own (see `lib.rs`) and Tauri does
//! not ACL-check app commands, the invoke handler in `lib.rs` rejects every call whose webview is
//! this one (`ipc_allowed_for`).

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// The window's label. No capability may scope itself to this word.
pub const LABEL: &str = "docs";

/// Logical size of the window.
const WIDTH: f64 = 1000.0;
const HEIGHT: f64 = 800.0;

/// Whether the webview labelled `label` may call app commands: every one but the docs window.
pub fn ipc_allowed_for(label: &str) -> bool {
    label != LABEL
}

/// Whether `url` is a path into the bundled docs: it starts with `/docs/` and cannot climb out of
/// it or name another origin. The shell sends `/docs/<page>?theme=<theme>`.
fn docs_path_ok(url: &str) -> bool {
    url.starts_with("/docs/")
        && !url.contains("..")
        && !url.contains("//")
        && !url.contains(':')
        && !url.contains('\\')
        && !url.contains('%')
        && !url.chars().any(char::is_control)
}

/// Whether the docs window may navigate to `url`: only the app's own origin, under `/docs/`.
/// The origin is `tauri://localhost` (macOS/Linux) or `http(s)://tauri.localhost` (Windows/Android).
fn docs_nav_allowed(url: &tauri::Url) -> bool {
    let own_origin = match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    };
    own_origin
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path().starts_with("/docs/")
        && !url.path().contains("/../")
}

/// Sends an `http(s)` URL the docs window refused to the system browser.
fn open_externally(app: &AppHandle, url: &tauri::Url) {
    if matches!(url.scheme(), "http" | "https") && url.host_str() != Some("tauri.localhost") {
        use tauri_plugin_opener::OpenerExt;
        let _ = app.opener().open_url(url.as_str(), None::<&str>);
    }
}

/// Opens the docs window at `url`, or re-navigates and focuses the one that already exists.
///
/// The build blocks until the main thread has created the window, so it runs on a blocking worker
/// and never on the main thread (see the "Threading" note in `browser.rs`).
#[tauri::command]
pub async fn open_docs(app: AppHandle, url: String) -> Result<(), String> {
    if !docs_path_ok(&url) {
        return Err("not a docs path".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || show(&app, &url))
        .await
        .map_err(|e| e.to_string())?
}

fn show(app: &AppHandle, url: &str) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(LABEL) {
        // Closing the window only hides it, so the next open re-navigates a hidden one.
        let target = window.url().map_err(|e| e.to_string())?;
        let next = target.join(url).map_err(|e| e.to_string())?;
        window.navigate(next).map_err(|e| e.to_string())?;
        let _ = window.unminimize();
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let (nav_app, win_app) = (app.clone(), app.clone());
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App(url.into()))
        .on_navigation(move |next| {
            if docs_nav_allowed(next) {
                return true;
            }
            open_externally(&nav_app, next);
            false
        })
        .on_new_window(move |requested, _features| {
            open_externally(&win_app, &requested);
            tauri::webview::NewWindowResponse::Deny
        })
        .title("NucleOS docs")
        .inner_size(WIDTH, HEIGHT)
        .center()
        .focused(true)
        // Same origin as the main window (`useHttpsScheme` in tauri.conf.json).
        .use_https_scheme(true)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_paths_inside_the_docs() {
        assert!(docs_path_ok("/docs/"));
        assert!(docs_path_ok("/docs/use/x/?theme=dark"));
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "/docs/../x",
            "/other",
            "//docs/",
            "https://x/docs/",
            "/docs",
            "/docs//evil.example/",
            "/docs/a:b",
            "/docs/%2e%2e/x",
            "/docs/a%2Fb",
            "",
        ] {
            assert!(!docs_path_ok(bad), "{bad}");
        }
    }

    fn u(s: &str) -> tauri::Url {
        s.parse().expect("url")
    }

    #[test]
    fn navigation_stays_inside_the_docs_of_the_app_origin() {
        assert!(docs_nav_allowed(&u("https://tauri.localhost/docs/use/x/")));
        assert!(docs_nav_allowed(&u("http://tauri.localhost/docs/")));
        assert!(docs_nav_allowed(&u(
            "tauri://localhost/docs/use/x/?theme=dark#a"
        )));
        for bad in [
            "https://tauri.localhost/",
            "https://tauri.localhost/index.html",
            "tauri://localhost/",
            "tauri://localhost/index.html",
            "https://tauri.localhost/docs",
            "https://github.com/docs/use/",
            "https://tauri.localhost.evil.example/docs/",
            "https://tauri.localhost:8443/docs/",
            "https://user@tauri.localhost/docs/",
            "javascript:alert(1)",
            "data:text/html,<p>x</p>",
            "file:///docs/",
            "about:blank",
        ] {
            assert!(!docs_nav_allowed(&u(bad)), "{bad}");
        }
    }

    #[test]
    fn only_the_docs_webview_is_denied_ipc() {
        assert!(!ipc_allowed_for(LABEL));
        assert!(ipc_allowed_for("main"));
        assert!(ipc_allowed_for("quick-capture"));
    }

    /// The docs window gets no IPC: no capability may be scoped to it, by name or by glob.
    #[test]
    fn no_capability_reaches_the_docs_window() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        for entry in std::fs::read_dir(dir).expect("capabilities dir") {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).expect("read"))
                    .expect("capability parses");
            let windows = json["windows"].as_array().cloned().unwrap_or_default();
            for w in windows {
                let w = w.as_str().unwrap_or_default();
                assert!(
                    w != LABEL && !w.contains('*'),
                    "{} scopes a capability to `{w}`, which reaches the docs window",
                    path.display()
                );
            }
        }
    }
}
