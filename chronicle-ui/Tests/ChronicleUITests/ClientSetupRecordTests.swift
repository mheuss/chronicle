#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
@Suite("Client setup record", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class ClientSetupRecordTests {
    let suite = "dev.heuss.chronicle.tests.client-setup-record"
    let defaults: UserDefaults

    init() {
        UserDefaults().removePersistentDomain(forName: suite)
        defaults = UserDefaults(suiteName: suite)!
    }

    deinit { UserDefaults().removePersistentDomain(forName: suite) }

    @Test("setting an owner replaces the old one")
    func setOwnerReplacesTheOldOwner() {
        let store = DefaultsClientOwnerStore(defaults: defaults)
        store.setOwner(1, for: .claudeDesktop)
        store.setOwner(2, for: .claudeDesktop)
        #expect(store.owner(of: .claudeDesktop) == 2)
    }

    @Test("owners are kept per client")
    func ownersAreKeptPerClient() {
        let store = DefaultsClientOwnerStore(defaults: defaults)
        store.setOwner(1, for: .claudeDesktop)
        store.setOwner(2, for: .claudeCode)
        #expect(store.owner(of: .claudeDesktop) == 1)
        #expect(store.owner(of: .claudeCode) == 2)
    }

    @Test("clearing an owner drops only that client")
    func clearOwnerDropsOnlyThatClient() {
        let store = DefaultsClientOwnerStore(defaults: defaults)
        store.setOwner(1, for: .claudeDesktop)
        store.setOwner(2, for: .claudeCode)
        store.clearOwner(of: .claudeDesktop)
        #expect(store.owner(of: .claudeDesktop) == nil)
        #expect(store.owner(of: .claudeCode) == 2)
    }

    @Test("owners survive a new store")
    func survivesANewStore() {
        DefaultsClientOwnerStore(defaults: defaults).setOwner(7, for: .claudeCode)
        #expect(DefaultsClientOwnerStore(defaults: UserDefaults(suiteName: suite)!).owner(of: .claudeCode) == 7)
    }

    @Test("the record holds no token")
    func holdsNoToken() {
        let store = DefaultsClientOwnerStore(defaults: defaults)
        store.setOwner(1, for: .claudeDesktop)
        store.setOwner(2, for: .claudeCode)
        #expect(!String(describing: defaults.dictionaryRepresentation()).contains("chra_"))
        // The stored shape is a contract with earlier builds: renaming the key or a client loses their owners.
        #expect(defaults.dictionary(forKey: "assistantClientOwners") as? [String: Int64]
                == ["claude-desktop": 1, "claude-code": 2])
    }
}
#endif
