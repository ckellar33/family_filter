import Tauri
import UIKit
import WebKit

/// Suppresses `WKWebView`'s top scroll-edge effect.
///
/// iOS 26 added `UIScrollView.topEdgeEffect`: a progressive blur/gradient
/// UIKit draws wherever scrollable content passes under the status bar. This
/// app's sticky `.navbar` is laid out exactly there -- `padding-top:
/// calc(env(safe-area-inset-top) + 10px)` over a 94%-opaque
/// `backdrop-filter` -- so the system effect lands on top of the app's own
/// treatment of that strip and reads as an unexplained gradient.
///
/// `topEdgeEffect` is `readonly` on the scroll view, but the object it returns
/// is mutable, which is what `isHidden` sets. Note the property is declared
/// `getter=isHidden`, so Swift spells the setter `isHidden`.
class EdgeEffectPlugin: Plugin {
    @objc public override func load(webview: WKWebView) {
        super.load(webview: webview)

        // The Swift package builds at deployment target iOS 15.0 (swift-rs
        // derives it from the Rust target triple, not Package.swift), so the
        // iOS 26 API has to be behind a runtime check even though this app
        // ships with minimumSystemVersion 27.0.
        if #available(iOS 26.0, *) {
            webview.scrollView.topEdgeEffect.isHidden = true
        }

        // Loud on purpose. `register_ios_plugin` silently does nothing when no
        // webview exists yet, so a missing line here and a failed fix are
        // otherwise indistinguishable -- this says the hook really fired, and
        // which way `isHidden` actually landed.
        if #available(iOS 26.0, *) {
            NSLog(
                "[ios-edge-effect] load(webview:) fired; topEdgeEffect.isHidden=%d",
                webview.scrollView.topEdgeEffect.isHidden ? 1 : 0
            )
        } else {
            NSLog("[ios-edge-effect] load(webview:) fired below iOS 26; nothing to hide")
        }
    }
}

@_cdecl("init_plugin_ios_edge_effect")
func initPlugin() -> Plugin {
    return EdgeEffectPlugin()
}