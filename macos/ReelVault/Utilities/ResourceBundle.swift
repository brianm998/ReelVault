import Foundation

/// Crash-safe lookup for the SwiftPM resource bundle.
///
/// SwiftPM's synthesized `Bundle.module` calls `fatalError` when it can't find
/// `ReelVault_ReelVault.bundle` — and in a packaged .app it only looks at the
/// app's root, while `release-macos.sh` places the bundle in `Contents/Resources`.
/// Touching `Bundle.module` there kills the app at launch, so inside a .app we
/// never evaluate it; we search `Bundle.main` and the embedded bundle instead.
enum ResourceBundle {
    private static let bundleName = "ReelVault_ReelVault"

    private static let resourceBundle: Bundle = {
        if let embedded = Bundle.main.url(forResource: bundleName, withExtension: "bundle"),
           let bundle = Bundle(url: embedded) {
            return bundle
        }
        // `swift run` / raw .build binary: Bundle.module resolves via the build
        // directory there. Never reached inside a packaged .app.
        if Bundle.main.bundleURL.pathExtension != "app" {
            return Bundle.module
        }
        return Bundle.main
    }()

    static func url(forResource name: String, withExtension ext: String) -> URL? {
        Bundle.main.url(forResource: name, withExtension: ext)
            ?? resourceBundle.url(forResource: name, withExtension: ext)
    }

    /// SwiftPM copies the raw string catalog into the bundle in command-line
    /// builds. Read simple string entries there when compiled strings are absent.
    static func localizedString(_ key: String) -> String {
        let compiled = resourceBundle.localizedString(forKey: key, value: nil, table: nil)
        guard compiled == key,
              let catalog,
              let translations = catalog.strings[key]?.localizations else { return compiled }
        let language = Bundle.preferredLocalizations(
            from: [catalog.sourceLanguage] + translations.keys.sorted(),
            forPreferences: Locale.preferredLanguages
        ).first
        return language.flatMap { translations[$0]?.stringUnit?.value } ?? compiled
    }

    private static let catalog: StringCatalog? = {
        guard let url = url(forResource: "Localizable", withExtension: "xcstrings") else { return nil }
        do {
            let data = try Data(contentsOf: url)
            return try JSONDecoder().decode(StringCatalog.self, from: data)
        } catch {
            NSLog("ReelVault: Failed to load string catalog at %@: %@", url.path, String(describing: error))
            return nil
        }
    }()

    private struct StringCatalog: Decodable, Sendable {
        let sourceLanguage: String
        let strings: [String: Entry]

        struct Entry: Decodable, Sendable {
            let localizations: [String: Translation]?
        }

        struct Translation: Decodable, Sendable {
            let stringUnit: StringUnit?
        }

        struct StringUnit: Decodable, Sendable {
            let value: String
        }
    }
}
