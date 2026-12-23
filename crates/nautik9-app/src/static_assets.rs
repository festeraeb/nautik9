//! Static files compiled into the binary, served without a token under `/static/`.
//!
//! Nothing here is private (page script, style, and the vendored KaTeX 0.16.11, MIT; see
//! `static/katex/LICENSE`). Lookup is by exact name in a fixed table, so a request path can
//! never reach the file system.

use axum::{
    extract::Path,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};

type Asset = (&'static str, &'static str, &'static [u8]);

static ASSETS: &[Asset] = &[
    ("notes-plus.js", "text/javascript; charset=utf-8", include_bytes!("../static/notes-plus.js")),
    ("notes-plus.css", "text/css; charset=utf-8", include_bytes!("../static/notes-plus.css")),
    ("katex/katex.min.js", "text/javascript; charset=utf-8", include_bytes!("../static/katex/katex.min.js")),
    ("katex/katex.min.css", "text/css; charset=utf-8", include_bytes!("../static/katex/katex.min.css")),
    ("themes.css", "text/css; charset=utf-8", include_bytes!("../static/themes.css")),
    ("themes.js", "text/javascript; charset=utf-8", include_bytes!("../static/themes.js")),
    ("nexus-panel.js", "text/javascript; charset=utf-8", include_bytes!("../static/nexus-panel.js")),
    ("voice.js", "text/javascript; charset=utf-8", include_bytes!("../static/voice.js")),
    ("model-search.js", "text/javascript; charset=utf-8", include_bytes!("../static/model-search.js")),
    ("jade-pages.js", "text/javascript; charset=utf-8", include_bytes!("../static/jade-pages.js")),
    ("jade-pages.css", "text/css; charset=utf-8", include_bytes!("../static/jade-pages.css")),
    ("pngtuber.js", "text/javascript; charset=utf-8", include_bytes!("../static/pngtuber.js")),
    ("apps/wayfinder/index.html", "text/html; charset=utf-8", include_bytes!("../apps/wayfinder/index.html")),
    ("apps/wayfinder/n9-mobile.css", "text/css; charset=utf-8", include_bytes!("../apps/wayfinder/n9-mobile.css")),
    ("apps/wayfinder/n9-shim.js", "text/javascript; charset=utf-8", include_bytes!("../apps/wayfinder/n9-shim.js")),
    ("apps/wayfinder/assets/index-BKQ3o2zA.js", "text/javascript; charset=utf-8", include_bytes!("../apps/wayfinder/assets/index-BKQ3o2zA.js")),
    ("apps/wayfinder/assets/index-koCH1vY3.css", "text/css; charset=utf-8", include_bytes!("../apps/wayfinder/assets/index-koCH1vY3.css")),
    ("apps/wayfinder/LICENSE", "text/plain; charset=utf-8", include_bytes!("../apps/wayfinder/LICENSE")),
    ("katex/LICENSE", "text/plain; charset=utf-8", include_bytes!("../static/katex/LICENSE")),
    ("katex/fonts/KaTeX_AMS-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_AMS-Regular.woff2")),
    ("katex/fonts/KaTeX_Caligraphic-Bold.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Caligraphic-Bold.woff2")),
    ("katex/fonts/KaTeX_Caligraphic-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Caligraphic-Regular.woff2")),
    ("katex/fonts/KaTeX_Fraktur-Bold.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Fraktur-Bold.woff2")),
    ("katex/fonts/KaTeX_Fraktur-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Fraktur-Regular.woff2")),
    ("katex/fonts/KaTeX_Main-Bold.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Main-Bold.woff2")),
    ("katex/fonts/KaTeX_Main-BoldItalic.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Main-BoldItalic.woff2")),
    ("katex/fonts/KaTeX_Main-Italic.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Main-Italic.woff2")),
    ("katex/fonts/KaTeX_Main-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Main-Regular.woff2")),
    ("katex/fonts/KaTeX_Math-BoldItalic.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Math-BoldItalic.woff2")),
    ("katex/fonts/KaTeX_Math-Italic.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Math-Italic.woff2")),
    ("katex/fonts/KaTeX_SansSerif-Bold.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_SansSerif-Bold.woff2")),
    ("katex/fonts/KaTeX_SansSerif-Italic.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_SansSerif-Italic.woff2")),
    ("katex/fonts/KaTeX_SansSerif-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_SansSerif-Regular.woff2")),
    ("katex/fonts/KaTeX_Script-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Script-Regular.woff2")),
    ("katex/fonts/KaTeX_Size1-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Size1-Regular.woff2")),
    ("katex/fonts/KaTeX_Size2-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Size2-Regular.woff2")),
    ("katex/fonts/KaTeX_Size3-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Size3-Regular.woff2")),
    ("katex/fonts/KaTeX_Size4-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Size4-Regular.woff2")),
    ("katex/fonts/KaTeX_Typewriter-Regular.woff2", "font/woff2", include_bytes!("../static/katex/fonts/KaTeX_Typewriter-Regular.woff2")),
];

pub fn lookup(name: &str) -> Option<(&'static str, &'static [u8])> {
    ASSETS.iter().find(|a| a.0 == name).map(|a| (a.1, a.2))
}

/// Fonts never change. Scripts, styles and pages come with the app: kept for an hour, an updated app ran the old
/// script (seen on the phone 2026-12-23, right after an install), so a fixed button looked unfixed.
fn cache_rule(content_type: &str) -> &'static str {
    if content_type.starts_with("font/") { "public, max-age=86400" } else { "no-cache" }
}

pub async fn serve(Path(name): Path<String>) -> Response {
    match lookup(&name) {
        Some((ct, body)) => (
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, cache_rule(ct)),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn katex_is_vendored_with_its_licence_and_fonts() {
        assert!(lookup("katex/katex.min.js").unwrap().1.len() > 100_000);
        assert!(std::str::from_utf8(lookup("katex/LICENSE").unwrap().1).unwrap().contains("MIT License"));
        let css = std::str::from_utf8(lookup("katex/katex.min.css").unwrap().1).unwrap();
        // Every font the stylesheet names is in the table (works offline).
        for part in css.split("url(fonts/").skip(1) {
            let f = part.split(')').next().unwrap();
            assert!(lookup(&format!("katex/fonts/{f}")).is_some(), "missing font {f}");
        }
        assert!(!css.contains("http"), "stylesheet must not fetch anything remote");
    }

    #[test]
    fn an_updated_app_never_runs_an_old_script() {
        for a in ASSETS.iter().filter(|a| !a.1.starts_with("font/")) {
            assert_eq!(cache_rule(a.1), "no-cache", "{}", a.0);
        }
    }

    #[test]
    fn only_listed_names_resolve() {
        assert!(lookup("../Cargo.toml").is_none());
        assert!(lookup("katex/../notes-plus.js").is_none());
        assert!(lookup("").is_none());
    }
}
