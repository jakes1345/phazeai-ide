//! The phone page: plain HTML, CSS and JavaScript, built into the binary so
//! nothing is fetched from anywhere else.

pub(crate) const HTML: &str = include_str!("page/index.html");
pub(crate) const JS: &str = include_str!("page/app.js");
pub(crate) const CSS: &str = include_str!("page/app.css");
pub(crate) const MANIFEST: &str = include_str!("page/manifest.json");
