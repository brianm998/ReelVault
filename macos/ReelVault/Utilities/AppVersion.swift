// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

// Single source of truth: root VERSION file at the repository root.
// scripts/bump-version.sh rewrites `current` below along with VERSION,
// core/Cargo.toml, core/Cargo.lock, Info.plist and ios/project.yml;
// CI fails when they disagree.

enum AppVersion {
    static let current      = "0.3.13"
    static let githubOwner  = "brianm998"
    static let githubRepo   = "ReelVault"
}
