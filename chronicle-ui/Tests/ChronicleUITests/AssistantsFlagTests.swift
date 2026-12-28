import Testing

@Suite("Assistants compile flag", .timeLimit(.minutes(1)), .watchdog)
struct AssistantsFlagTests {
    @Test("the flag is on in test builds")
    func flagIsOnInTestBuilds() {
        #if !CHRONICLE_ASSISTANTS
        Issue.record("CHRONICLE_ASSISTANTS is not defined for the debug test build")
        #endif
    }
}
