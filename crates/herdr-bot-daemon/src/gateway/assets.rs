//! The web app, built into the program: the files of `web/` at the root of
//! the repository. The gateway serves them from wherever the daemon runs,
//! and they have no data in them: everything a device sees it asks for with
//! its token.

use std::borrow::Cow;

use super::http::Asset;

const HTML: &str = "text/html; charset=utf-8";
const SCRIPT: &str = "text/javascript; charset=utf-8";

const INDEX: &[u8] = include_bytes!("../../../../web/index.html");
const MANIFEST: &[u8] = include_bytes!("../../../../web/manifest.webmanifest");
const WORKER: &[u8] = include_bytes!("../../../../web/sw.js");
const APP: &[u8] = include_bytes!("../../../../web/app.js");
const STYLE: &[u8] = include_bytes!("../../../../web/app.css");
const ICON: &[u8] = include_bytes!("../../../../web/icon.svg");

/// The file that is served at `path`, one of `http::ASSETS`.
pub fn asset(path: &str) -> Option<Asset> {
    let (mime, body) = match path {
        "/" | "/index.html" => (HTML, INDEX),
        "/manifest.webmanifest" => ("application/manifest+json", MANIFEST),
        "/sw.js" => (SCRIPT, WORKER),
        "/app.js" => (SCRIPT, APP),
        "/app.css" => ("text/css; charset=utf-8", STYLE),
        "/icon.svg" => ("image/svg+xml", ICON),
        _ => return None,
    };
    Some(Asset {
        mime,
        body: Cow::Borrowed(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::http::ASSETS;

    #[test]
    fn every_file_that_is_served_is_built_in() {
        for path in ASSETS {
            let asset = asset(path).unwrap_or_else(|| panic!("{path} is not built in"));
            assert!(!asset.body.is_empty(), "{path}");
        }
        assert_eq!(asset("/"), asset("/index.html"));
        assert_eq!(asset("/secrets.json"), None);
        let text = |path: &str| String::from_utf8(asset(path).unwrap().body.into_owned()).unwrap();
        // The page loads only what the gateway serves.
        let page = text("/index.html");
        for file in ["app.js", "app.css", "manifest.webmanifest", "icon.svg"] {
            assert!(page.contains(file), "{file}");
        }
        assert!(!page.contains("http://") && !page.contains("https://"));
        let manifest: serde_json::Value =
            serde_json::from_str(&text("/manifest.webmanifest")).unwrap();
        assert_eq!(manifest["display"], "standalone");
        assert!(manifest["theme_color"].is_string() && manifest["icons"].is_array());
        // A token goes in a header, never in an address.
        let app = text("/app.js");
        assert!(
            app.contains("Authorization") && !app.contains("?token=") && !app.contains("&token=")
        );
        // The worker keeps the shell, and nothing a device asked for.
        let worker = text("/sw.js");
        for path in ["/api/", "/blob/", "/events", "/hooks/"] {
            assert!(worker.contains(path), "{path}");
        }
    }
}
