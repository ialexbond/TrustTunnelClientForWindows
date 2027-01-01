//! The windows show the app's own pages only. A page of the app may ask the program behind it for
//! everything the app can do, so a page from elsewhere must never take its place: not through a
//! link nobody handles, and not through a file dropped where nothing takes it. Links open in the
//! user's browser (`openExternalLink.ts`). A second window is refused by Tauri itself.

use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, Runtime, Url};

/// Asks before every page of every window.
pub(crate) fn guard<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("own-pages")
        .on_navigation(|webview, url| {
            let config = webview.config();
            let dev = config.build.dev_url.as_ref().filter(|_| tauri::is_dev());
            let own = is_own(url, dev);
            if !own {
                // Without the address: it can carry what the user typed (D-29).
                crate::logging::log_app("WARN", "[window] a page from elsewhere was refused");
            }
            own
        })
        .build()
}

/// The pages come out of the program itself, under a name Windows gives them, or from the server of
/// a developer.
fn is_own(url: &Url, dev: Option<&Url>) -> bool {
    let inside = match url.scheme() {
        "http" | "https" => url.host_str() == Some("tauri.localhost") && url.port().is_none(),
        "tauri" => url.host_str() == Some("localhost"),
        _ => false,
    };
    inside || dev.is_some_and(|dev| dev.origin() == url.origin())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(url: &str, dev: Option<&str>) -> bool {
        let dev = dev.map(|dev| Url::parse(dev).unwrap());
        is_own(&Url::parse(url).unwrap(), dev.as_ref())
    }

    #[test]
    fn only_the_pages_of_the_program_are_shown() {
        for url in [
            "http://tauri.localhost/",
            "http://tauri.localhost/notification.html?x=1#y",
            "https://tauri.localhost/index.html",
            "tauri://localhost/index.html",
        ] {
            assert!(own(url, None), "{url}");
        }
        for url in [
            "https://example.org/",
            "https://tauri.localhost.example.org/",
            "https://example.org/tauri.localhost",
            "https://tauri.localhost@example.org/",
            "http://tauri.localhost:8080/",
            "http://localhost/",
            "http://ipc.localhost/",
            "http://asset.localhost/C%3A%2Fpage.html",
            "file:///C:/page.html",
            "data:text/html,page",
            "javascript:alert(1)",
            "about:blank",
        ] {
            assert!(!own(url, None), "{url}");
        }
    }

    #[test]
    fn the_app_starts_with_the_guard() {
        let start = include_str!("lib.rs");
        assert!(start.contains(concat!(".plugin(own_pages::", "guard())")));
    }

    #[test]
    fn a_developer_sees_the_pages_of_the_dev_server_as_well() {
        let dev = Some("http://127.0.0.1:1420");
        assert!(own("http://127.0.0.1:1420/index.html", dev));
        assert!(own("http://tauri.localhost/", dev));
        assert!(!own("http://127.0.0.1:1420/", None));
        assert!(!own("http://127.0.0.1:1421/", dev));
        assert!(!own("https://127.0.0.1:1420/", dev));
    }
}
