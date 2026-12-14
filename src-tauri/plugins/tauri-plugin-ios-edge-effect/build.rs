// No frontend-callable commands: the Swift side does its work in
// `Plugin.load(webview:)` and needs nothing from Rust, so there's nothing to
// grant in a capability file.
const COMMANDS: &[&str] = &[];

fn main() {
    tauri_plugin::Builder::new(COMMANDS).ios_path("ios").build();
}
