mod config;
mod glyph;
mod gpu;
mod integration;
mod pty;
mod term;
mod view;

/// "0.2.0 (build 57)": the Cargo version, plus the commit count when built with bundle.sh.
fn version_string() -> String {
    match option_env!("MTERM_BUILD") {
        Some(b) => format!("{} (build {b})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn main() {
    if std::env::args().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("mTerm {}", version_string());
        return;
    }
    view::run();
}
