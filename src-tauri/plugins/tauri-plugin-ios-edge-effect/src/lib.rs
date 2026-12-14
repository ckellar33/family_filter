//! iOS-only bridge to the Swift side in `ios/Sources`.
//!
//! Its whole job is one line: hide `WKWebView`'s top scroll-edge effect, which
//! iOS 26+ draws as a progressive blur/gradient wherever scrollable content
//! passes under the status bar. That is exactly the strip at the top of the
//! screen this app's sticky `.navbar` occupies (it is deliberately laid out
//! under the status bar with a translucent `backdrop-filter`), and it is the
//! band reported as a gradient across the top of the device but not the
//! Simulator -- see docs/white-gradient-top-ios-device.md.
//!
//! A no-op on every other platform, so callers never need their own `cfg`.

use tauri::{
    Runtime,
    plugin::{Builder, TauriPlugin},
};

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_ios_edge_effect);

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("ios-edge-effect")
        .setup(|_app, api| {
            // The handle is deliberately dropped: nothing on the Rust side ever
            // calls back into this plugin. `register_ios_plugin` has no `else`
            // branch for "no webview yet", so if this ever silently no-ops the
            // symptom is identical to the fix not working -- which is why the
            // Swift side logs when it actually runs (EdgeEffectPlugin.swift).
            #[cfg(target_os = "ios")]
            let _handle = api.register_ios_plugin(init_plugin_ios_edge_effect)?;
            #[cfg(not(target_os = "ios"))]
            let _ = api;
            Ok(())
        })
        .build()
}
