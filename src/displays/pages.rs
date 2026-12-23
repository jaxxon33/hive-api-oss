//! The pages a display loads. Written for old TV browsers: no modules, no
//! arrow functions, no `fetch`.

use super::Item;

/// `/tv`: shows a code until the owner adds the display, then whatever is sent.
pub const RECEIVER: &str = include_str!("receiver.html");

const CONTENT: &str = include_str!("content.html");

/// The page around one picture or video. `None` for links: a display opens
/// those itself.
pub fn content(item: &Item, ticket: &str) -> Option<String> {
    let src = format!("/api/displays/media/{ticket}");
    let tag = match item {
        Item::Image { .. } => format!(r#"<img id="item" src="{src}" alt="">"#),
        Item::Video { .. } => format!(r#"<video id="item" src="{src}" autoplay playsinline></video>"#),
        Item::Link { .. } => return None,
    };
    Some(CONTENT.replace("<!--item-->", &tag))
}

/// Shown when a ticket is over (or the server restarted): a plain dark screen.
pub const ENDED: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Hive</title>\
<style>html,body{margin:0;height:100%;background:#000}</style></head><body></body></html>";
