// swift-tools-version:5.9

import PackageDescription

let package = Package(
  name: "tauri-plugin-ios-edge-effect",
  platforms: [
    // Deliberately not higher, and not a number this app actually targets
    // (bundle.iOS.minimumSystemVersion is 27.0): swift-rs derives the Swift
    // deployment target from the *Rust* target triple, which carries no iOS
    // version, and clamps it to iOS 15.0 ("Xcode 27 SDKs hard-reject
    // deployment targets below iOS 15"). Declaring anything here is ignored at
    // build time, so 15.0 is stated to keep it honest -- and it is why
    // EdgeEffectPlugin.swift needs its `#available` guard rather than being
    // able to assume iOS 26.
    .iOS(.v15)
  ],
  products: [
    .library(
      name: "tauri-plugin-ios-edge-effect",
      type: .static,
      targets: ["tauri-plugin-ios-edge-effect"])
  ],
  dependencies: [
    .package(name: "Tauri", path: "../.tauri/tauri-api")
  ],
  targets: [
    .target(
      name: "tauri-plugin-ios-edge-effect",
      dependencies: [
        .byName(name: "Tauri")
      ],
      path: "Sources")
  ]
)