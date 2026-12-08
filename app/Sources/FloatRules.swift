import Foundation

/// Apps that an older float shortcut floated as a whole: `State/paneru/floating-apps.json`, a JSON array of bundle ids.
/// The shortcut no longer writes it (it now remembers single windows), and the engine only reads it, so Settings owns
/// edits: it lists the entries in Window Rules and removes them, and the engine notices the changed file within a second.
enum LegacyFloatApps {
    static var url: URL { MicrofishPaths.engineState.appendingPathComponent("floating-apps.json") }

    /// The bundle ids in the file, sorted; a missing or unreadable file is an empty list.
    static func read(_ file: URL = url) -> [String] {
        guard let data = try? Data(contentsOf: file), let ids = try? JSONDecoder().decode([String].self, from: data) else { return [] }
        return Array(Set(ids.filter { !$0.isEmpty })).sorted()
    }

    /// Removes `bundle` and writes the rest atomically. Returns false when there was nothing to remove or the write failed.
    @discardableResult
    static func remove(_ bundle: String, from file: URL = url) -> Bool {
        let before = read(file)
        guard before.contains(bundle) else { return false }
        let after = before.filter { $0 != bundle }
        guard let data = try? JSONEncoder().encode(after) else { return false }
        do { try data.write(to: file, options: .atomic); return true } catch { return false }
    }
}
