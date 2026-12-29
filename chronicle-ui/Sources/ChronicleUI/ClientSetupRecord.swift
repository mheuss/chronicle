#if CHRONICLE_ASSISTANTS
import Foundation

/// Which assistant owns Chronicle's entry in each client. It holds ids, never a token.
@MainActor
final class DefaultsClientOwnerStore: ClientOwnerStore {
    static let key = "assistantClientOwners"
    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) { self.defaults = defaults }

    private var owners: [String: Int64] {
        get { (defaults.dictionary(forKey: Self.key) as? [String: Int64]) ?? [:] }
        set { defaults.set(newValue, forKey: Self.key) }
    }

    func owner(of client: AssistantClient) -> Int64? { owners[client.rawValue] }
    func setOwner(_ id: Int64, for client: AssistantClient) { owners[client.rawValue] = id }
    func clearOwner(of client: AssistantClient) { owners[client.rawValue] = nil }
}
#endif
