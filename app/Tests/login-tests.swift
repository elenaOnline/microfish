// Headless tests for "Open Microfish at login": the one-time migration, the switch model, and the quiet engine retry.
// Standalone (NAVIGATOR_TESTS): SMAppService is never reached; only a fake service and a throwaway defaults suite.
import Foundation

var loginChecks = 0
func lcheck(_ c: @autoclosure () -> Bool, _ m: String) { precondition(c(), "login: " + m); loginChecks += 1 }

final class FakeMainApp: MainAppService {
    var status: AgentServiceStatus
    var registers = 0, unregisters = 0, openedSettings = 0
    var registerError: Error?, unregisterError: Error?
    /// The status after a successful register(); a thrown error may leave a different status behind.
    var afterRegister: AgentServiceStatus = .enabled
    var statusAfterFailedRegister: AgentServiceStatus?
    init(_ status: AgentServiceStatus) { self.status = status }
    func register() throws {
        registers += 1
        if let registerError { if let s = statusAfterFailedRegister { status = s }; throw registerError }
        status = afterRegister
    }
    func unregister() throws { unregisters += 1; if let unregisterError { throw unregisterError }; status = .notRegistered }
    func openLoginItemsSettings() { openedSettings += 1 }
}
struct Nope: Error, LocalizedError { var errorDescription: String? { "nope" } }

let suite = "net.webreceptor.microfish.logintests.\(getpid())"
func fresh() -> UserDefaults { let d = UserDefaults(suiteName: suite)!; d.removePersistentDomain(forName: suite); return d }
defer { UserDefaults().removePersistentDomain(forName: suite) }

// Migration: first launch registers exactly once and records it.
do {
    let d = fresh(), s = FakeMainApp(.notRegistered)
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .registered, "first launch registers")
    lcheck(s.registers == 1 && d.bool(forKey: LoginItemMigration.doneKey), "registered once, flag set")
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .alreadyDone && s.registers == 1, "second launch does nothing")
}
// The user turns it off in our switch afterwards: stays off across launches.
do {
    let d = fresh(), s = FakeMainApp(.notRegistered)
    LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true)
    MainActor.assumeIsolated { LoginItemModel(service: s, installed: true).setEnabled(false) }
    lcheck(s.unregisters == 1 && s.status == .notRegistered, "switch off unregisters")
    for _ in 0..<3 { LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) }
    lcheck(s.registers == 1 && s.status == .notRegistered, "never re-registered after the user turned it off")
}
// Turned off in System Settings before the first launch of this version (requiresApproval): respected, flag set, no register.
do {
    let d = fresh(), s = FakeMainApp(.requiresApproval)
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .leftAlone && s.registers == 0 && d.bool(forKey: LoginItemMigration.doneKey), "requiresApproval is left alone and recorded")
}
// Already enabled (e.g. by hand): nothing to do, flag set.
do {
    let d = fresh(), s = FakeMainApp(.enabled)
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .leftAlone && s.registers == 0 && d.bool(forKey: LoginItemMigration.doneKey), "already enabled is left alone")
}
// Not the installed copy: nothing registered, flag unset so the installed copy still migrates later.
do {
    let d = fresh(), s = FakeMainApp(.notRegistered)
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: false) == .notInstalled && s.registers == 0 && !d.bool(forKey: LoginItemMigration.doneKey), "translocated/dmg/dev copy never registers")
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .registered, "the installed copy still migrates")
    let n = FakeMainApp(.notFound)
    lcheck(LoginItemMigration.runIfNeeded(service: n, defaults: fresh(), installed: true) == .registered && n.registers == 1, "notFound before the first registration still registers")
}
// register() throws: nothing registered -> flag stays unset (retry next launch); but a throw that leaves it pending approval is a decision.
do {
    let d = fresh(), s = FakeMainApp(.notRegistered); s.registerError = Nope()
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .failed("nope"), "a thrown error is reported")
    lcheck(!d.bool(forKey: LoginItemMigration.doneKey), "a failed attempt does not set the flag")
    s.registerError = nil
    lcheck(LoginItemMigration.runIfNeeded(service: s, defaults: d, installed: true) == .registered && s.registers == 2 && d.bool(forKey: LoginItemMigration.doneKey), "next launch tries again and succeeds once")
    let p = FakeMainApp(.notRegistered); p.registerError = Nope(); p.statusAfterFailedRegister = .requiresApproval
    let d2 = fresh()
    lcheck(LoginItemMigration.runIfNeeded(service: p, defaults: d2, installed: true) == .leftAlone && d2.bool(forKey: LoginItemMigration.doneKey), "throw that leaves requiresApproval counts as decided")
}

// Status -> what the UI shows.
lcheck(LoginItemState(status: .enabled, installed: true) == .on, "enabled shows on")
lcheck(LoginItemState(status: .notRegistered, installed: true) == .off, "notRegistered shows off")
lcheck(LoginItemState(status: .requiresApproval, installed: true) == .needsApproval, "requiresApproval needs approval")
lcheck(LoginItemState(status: .notFound, installed: true) == .off, "notFound for the installed app reads as off (never registered)")
lcheck(LoginItemState(status: .enabled, installed: false) == .unavailable, "not installed is unavailable whatever the status")
lcheck(LoginItemState.on.isOn && !LoginItemState.off.isOn && !LoginItemState.needsApproval.isOn, "only on is on")
lcheck(LoginItemState.on.switchEnabled && LoginItemState.off.switchEnabled && !LoginItemState.needsApproval.switchEnabled && !LoginItemState.unavailable.switchEnabled, "the switch is usable only when on or off")
lcheck(LoginItemState.needsApproval.showsOpenSettings && !LoginItemState.off.showsOpenSettings && !LoginItemState.unavailable.showsOpenSettings, "the Settings button shows only for needsApproval")
lcheck(LoginItemState.needsApproval.hint?.contains("Login Items") == true && LoginItemState.on.hint == nil, "hints")

// The switch model.
MainActor.assumeIsolated {
    let s = FakeMainApp(.notRegistered)
    let m = LoginItemModel(service: s, installed: true)
    lcheck(m.state == .off, "model starts from the live status")
    m.setEnabled(true)
    lcheck(s.registers == 1 && m.state == .on && m.failure == nil, "on registers and shows on")
    m.setEnabled(false)
    lcheck(s.unregisters == 1 && m.state == .off, "off unregisters and shows off")
    s.registerError = Nope(); m.setEnabled(true)
    lcheck(m.state == .off && m.failure?.contains("nope") == true, "a failed turn-on stays off and says so")
    s.registerError = nil; m.setEnabled(true)
    lcheck(m.state == .on && m.failure == nil, "the message clears on the next change")
    s.status = .requiresApproval; m.refresh()
    lcheck(m.state == .needsApproval, "refresh follows System Settings")
    let before = s.registers + s.unregisters
    m.setEnabled(true); m.setEnabled(false)
    lcheck(s.registers + s.unregisters == before, "needs approval: the switch does not fight the user's choice")
    m.openLoginItemsSettings()
    lcheck(s.openedSettings == 1, "the button opens Login Items settings")
    let u = LoginItemModel(service: UnavailableMainAppService(), installed: false); u.setEnabled(true)
    lcheck(u.state == .unavailable, "unavailable ignores the switch")
}

// Double launch at login: the loser leaves silently; a later reopen still hands over.
do {
    let t = Date()
    let me = RunningInstance(pid: 20, launchDate: t), w = RunningInstance(pid: 10, launchDate: t.addingTimeInterval(-2))
    lcheck(SingleInstance.isSimultaneousStart(me: me, winner: w), "two starts within seconds are one login")
    lcheck(!SingleInstance.isSimultaneousStart(me: me, winner: RunningInstance(pid: 10, launchDate: t.addingTimeInterval(-3600))), "an older instance means a user reopen")
    lcheck(!SingleInstance.isSimultaneousStart(me: me, winner: RunningInstance(pid: 10, launchDate: nil)), "unknown date counts as a reopen")
}

// Engine start retry: one quiet retry for a slow engine; final outcomes are not retried.
final class FakeEngine: EngineControlling {
    var outcomes: [EngineStartOutcome]; var starts = 0
    init(_ o: [EngineStartOutcome]) { outcomes = o }
    func isActive() -> Bool? { nil }
    func queryState(timeout: TimeInterval) -> String? { nil }
    func ensureRegistered() -> EngineRegistration { .ready }
    func start() -> EngineStartOutcome { starts += 1; return outcomes.isEmpty ? .notResponding : outcomes.removeFirst() }
    func stop() -> EngineStopOutcome { .absent }
    func restart() -> EngineRestartOutcome { EngineRestartOutcome(stop: .absent, start: nil) }
    func openLoginItemsSettings() {}
}
do {
    var paused = [Double]()
    let slow = FakeEngine([.notResponding, .started])
    lcheck(slow.startRetryingOnce(pause: { paused.append($0) }) == .started && slow.starts == 2 && paused.count == 1, "a slow engine is retried once, quietly")
    let never = FakeEngine([.notResponding, .notResponding])
    lcheck(never.startRetryingOnce(pause: { _ in }) == .notResponding && never.starts == 2, "still not answering after the retry: alert, no third try")
    for o in [EngineStartOutcome.started, .alreadyRunning, .requiresApproval, .notFound, .failed("x")] {
        let e = FakeEngine([o, .started])
        lcheck(e.startRetryingOnce(pause: { _ in }) == o && e.starts == 1, "\(o) is final")
    }
}

print("login checks passed:", loginChecks)
