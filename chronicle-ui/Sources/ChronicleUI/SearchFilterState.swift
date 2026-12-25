import Observation

/// The search's source filter, shared by the popover and the player. Owned by
/// `ChronicleApp`, so the selection survives either one closing.
@Observable
final class SearchFilterState {
    var filter: SearchFilter = .all
}
