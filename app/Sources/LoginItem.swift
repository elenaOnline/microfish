import Foundation
import Observation
import ServiceManagement

// "Open Microfish at login". The engine is a launch agent with RunAtLoad=false that the app kickstarts, so
// nothing runs after a restart unless the app itself opens at login; this registers the main app with
// SMAppService.mainApp (the same list as System Settings > General > Login Items & Extensions).
// Everything that touches the system goes through `MainAppService`, so tests drive it with a fake; a
// NAVIGATOR_TESTS build cannot construct the real one (as with `AgentService`).

protocol MainAppService {
    var status: AgentServiceStatus { get }
    func register() throws
    func unregister() throws
    func openLoginItemsSettings()
}

/// The real `SMAppService.mainApp`. Not constructible in a NAVIGATOR_TESTS build.
struct SMMainAppService: MainAppService {
    init() {
        #if NAVIGATOR_TESTS
        preconditionFailure("test reached SMAppService.mainApp")
        #endif
    }
    var status: AgentServiceStatus {
        #if NAVIGATOR_TESTS
        return .notFound
        #else
        switch SMAppService.mainApp.status {
        case .notRegistered: return .notRegistered
        case .enabled: return .enabled
        case .requiresApproval: return .requiresApproval
        case .notFound: return .notFound
        @unknown default: return .notFound
        }
        #endif
    }
    func register() throws {
        #if !NAVIGATOR_TESTS
        try SMAppService.mainApp.register()
        #endif
    }
    func unregister() throws {
        #if !NAVIGATOR_TESTS
        try SMAppService.mainApp.unregister()
        #endif
    }
    func openLoginItemsSettings() {
        #if !NAVIGATOR_TESTS
        SMAppService.openSystemSettingsLoginItems()
        #endif
    }
}

/// Stands in where the real service must not be reached (test builds, unbundled dev runs): reports no app.
struct UnavailableMainAppService: MainAppService {
    var status: AgentServiceStatus { .notFound }
    func register() throws {}
    func unregister() throws {}
    func openLoginItemsSettings() {}
}

// MARK: First launch of the version that has this switch

/// Decision (2026-12-07): Microfish opens at login by default, and existing installs are migrated once.
/// A window manager that does not come back after a restart is broken, so on is the right default; macOS shows its
/// own "Login Item Added" notification when we register, which is expected. The one-time flag makes it a
/// default and not a policy: once the flag is set we never register again, so a user who turns it off (here or
/// in System Settings) stays off. Registering only from the real installed location keeps a disk image,
/// translocated or `build/` copy from putting a temporary path in the user's login items.
enum LoginItemMigration {
    static let doneKey = "MicrofishLoginItemMigrated"

    enum Outcome: Equatable {
        /// The flag was already set: nothing done, ever again.
        case alreadyDone
        /// Not running from the installed location (or not a real app): nothing done, flag left unset so the
        /// installed copy still gets its turn.
        case notInstalled
        /// Registered now.
        case registered
        /// Already on, or the user has it off in System Settings: left alone, and not asked again.
        case leftAlone
        /// register() threw and the status says nothing was registered. The flag stays unset so the next launch
        /// tries once more (a transient failure should not leave a window manager that never returns); the
        /// attempt count is one per launch and a failing register() has no side effects to repeat.
        case failed(String)
    }

    @discardableResult
    static func runIfNeeded(service: MainAppService, defaults: UserDefaults, installed: Bool) -> Outcome {
        if defaults.bool(forKey: doneKey) { return .alreadyDone }
        guard installed else { return .notInstalled }
        switch service.status {
        case .enabled, .requiresApproval:
            defaults.set(true, forKey: doneKey); return .leftAlone
        case .notRegistered, .notFound:
            // `SMAppService.mainApp` can report notFound for an app that was never registered (seen on macOS 13
            // and later), so it is treated like notRegistered: registering is the way to find out.
            do { try service.register() }
            catch {
                // Some errors still leave the item pending approval: that is a decision made, not a failure.
                if service.status == .requiresApproval || service.status == .enabled { defaults.set(true, forKey: doneKey); return .leftAlone }
                return .failed(error.localizedDescription)
            }
            defaults.set(true, forKey: doneKey)
            return .registered
        }
    }
}

// MARK: What Settings shows

/// The live state of the switch, derived from `SMAppService.mainApp.status`.
enum LoginItemState: Equatable {
    case on
    case off
    /// The user turned Microfish off in System Settings; only they can turn it back on there.
    case needsApproval
    /// Not an installed app (dev run, wrong place): the switch cannot do anything.
    case unavailable

    init(status: AgentServiceStatus, installed: Bool) {
        guard installed else { self = .unavailable; return }
        switch status {
        case .enabled: self = .on
        // notFound: see LoginItemMigration; for the installed main app it means not registered yet.
        case .notRegistered, .notFound: self = .off
        case .requiresApproval: self = .needsApproval
        }
    }

    var isOn: Bool { self == .on }
    var switchEnabled: Bool { self == .on || self == .off }
    /// The line under the switch, or nil when there is nothing to add.
    var hint: String? {
        switch self {
        case .on, .off: return nil
        case .needsApproval: return "Microfish is turned off in System Settings > General > Login Items & Extensions."
        case .unavailable: return "Available when Microfish is in the Applications folder."
        }
    }
    var showsOpenSettings: Bool { self == .needsApproval }
}

/// What the Settings switch binds to. The switch applies immediately (not through Apply/Revert).
@MainActor @Observable final class LoginItemModel {
    /// The production model. A NAVIGATOR_TESTS build gets an inert service.
    static let shared: LoginItemModel = {
        #if NAVIGATOR_TESTS
        return LoginItemModel(service: UnavailableMainAppService(), installed: false)
        #else
        return LoginItemModel(service: SMMainAppService(), installed: InstallLocation.currentBundleIsInstalled())
        #endif
    }()

    @ObservationIgnored let service: MainAppService
    let installed: Bool
    private(set) var state: LoginItemState
    /// The last turn-on/off that threw, shown plainly under the switch until the next change.
    private(set) var failure: String?

    init(service: MainAppService, installed: Bool) {
        self.service = service; self.installed = installed
        state = LoginItemState(status: service.status, installed: installed)
    }

    /// Re-reads the live status (the user may have changed it in System Settings).
    func refresh() { state = LoginItemState(status: service.status, installed: installed) }

    func setEnabled(_ on: Bool) {
        guard state.switchEnabled else { return }
        failure = nil
        do { if on { try service.register() } else { try service.unregister() } }
        catch { failure = on ? "Couldn’t turn on Open Microfish at login: \(error.localizedDescription)" : "Couldn’t turn off Open Microfish at login: \(error.localizedDescription)" }
        refresh()
    }

    func openLoginItemsSettings() { service.openLoginItemsSettings() }
}
