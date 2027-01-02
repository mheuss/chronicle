import SwiftUI
import AppKit

@main
struct ChronicleApp: App {
    @State private var connection: DaemonConnection
    @State private var mic: MicController
    @State private var startupAlert = StartupAlertState()
    @State private var transcriptionAlert = TranscriptionAlertState()
    @State private var searchFilter = SearchFilterState()
    @State private var lookback = LookbackRequests()
    @State private var lookbackMemory = LookbackMemory()
    @State private var textFetches = TextFetchGate()
    @State private var background: BackgroundService
    @State private var onboarding: OnboardingWindowController
    @State private var pauseShortcut: PauseShortcut
    @State private var howItWorks: HowItWorksWindowController
    #if CHRONICLE_ASSISTANTS
    @NSApplicationDelegateAdaptor(ChronicleAppDelegate.self) private var appDelegate
    @State private var assistants: AssistantServices
    #endif

    init() {
        let connection = DaemonConnection()
        #if CHRONICLE_ASSISTANTS
        _assistants = State(initialValue: AssistantServices(
            daemon: connection, approver: DeviceOwnerApprover(), pasteboard: GeneralPasteboard(),
            owners: DefaultsClientOwnerStore(), runner: ProcessRunner()))
        #endif
        let mic = MicController(daemon: connection)
        let background = BackgroundService()
        let reader = ScreenRecordingPermission()
        let model = OnboardingModel(mic: mic, reader: reader, daemon: connection,
                                    backgroundEnabled: { background.isEnabled })
        _connection = State(initialValue: connection)
        _mic = State(initialValue: mic)
        _background = State(initialValue: background)
        _onboarding = State(initialValue: OnboardingWindowController(
            model: model, reader: reader, presenter: OnboardingWindowPresenter()))
        _pauseShortcut = State(initialValue: PauseShortcut(
            daemon: connection, registrar: HotKeyRegistration(), defaults: .standard,
            symbolic: { ShortcutRules.systemSymbolicHotKeys() }, beep: { NSSound.beep() }))
        _howItWorks = State(initialValue: HowItWorksWindowController(
            presenter: HowItWorksWindowPresenter(connection: connection)))
    }

    var body: some Scene {
        MenuBarExtra {
            SearchPopoverView()
                .environment(connection)
                .environment(lookback)
                .environment(startupAlert)
                .environment(transcriptionAlert)
                .environment(searchFilter)
                .environment(background)
                .environment(onboarding)
                #if CHRONICLE_ASSISTANTS
                .environment(assistants)
                #endif
        } label: {
            MenuBarIcon(connection: connection, background: background)
                .task {
                    CaptureListingWindow.create()
                    background.onAgentRegistered = { [connection] in connection.reconnectNow() }
                    Task { await onboarding.launchCheck() }
                    #if CHRONICLE_ASSISTANTS
                    appDelegate.assistants = assistants
                    appDelegate.disconnect = { [connection] in connection.disconnect() }
                    #endif
                    connection.connect()
                    pauseShortcut.launch()
                    await background.reconcileOnLaunch()
                }
                .onReceive(NotificationCenter.default.publisher(
                    for: NSApplication.didBecomeActiveNotification)) { _ in
                    Task { await background.reconcileOnLaunch() }
                    Task { await mic.recheck() }
                }
        }
        .menuBarExtraStyle(.window)

        Settings {
            SettingsView()
                .environment(connection)
                .environment(background)
                .environment(onboarding)
                .environment(howItWorks)
                .environment(mic)
                .environment(pauseShortcut)
                // Settings is a provision entry point too, so it needs to be
                // able to spend a stale dismissal — see
                // `TranscriptionAlertState.provisionRequested()`.
                .environment(transcriptionAlert)
                #if CHRONICLE_ASSISTANTS
                .environment(assistants)
                #endif
                .frame(minWidth: 480, minHeight: 320)
        }

        Window("Look Back", id: LookbackWindow.id) {
            LookbackWindow(connection: connection, memory: lookbackMemory)
                .environment(lookback)
                .environment(connection)
                .environment(searchFilter)
                .environment(background)
                .frame(minWidth: 640, minHeight: 640)
                .background(RememberedSize(name: LookbackWindow.id))
        }
        .windowResizability(.contentMinSize)
        .defaultWindowPlacement { _, context in
            WindowPlacement(size: LookbackWindow.defaultSize(within: context.defaultDisplay.visibleRect.size))
        }
        .defaultLaunchBehavior(.suppressed)
        .restorationBehavior(.disabled)

        WindowGroup("Transcript", id: "transcript", for: TranscriptRef.self) { $ref in
            if let ref {
                TranscriptDetailView(ref: ref)
                    .environment(connection)
                    .environment(textFetches)
                    .frame(minWidth: 480, minHeight: 320)
            }
        }
        .windowResizability(.contentMinSize)
    }
}
