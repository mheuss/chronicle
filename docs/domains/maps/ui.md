# Domain: UI

**Status:** Decided 2026-09-18, revised 2026-09-21, revised 2026-10-05, revised 2026-11-06, revised 2026-11-21, revised 2026-12-24
**Owns:** Everything the person sees and interacts with — the menu bar app's scenes, its views, the state that decides when an alert fires, the copy that describes a wire value, and the bundle keys that make the process a menu bar agent.
**Code:** `chronicle-ui/Sources/ChronicleUI/`, less `DaemonConnection.swift`, `ConnectionSession.swift`, `DataRoot.swift` and `AssistantWire.swift`

## Boundary

- inside: declaring the app's scenes and constructing the objects they share — `chronicle-ui/Sources/ChronicleUI/ChronicleApp.swift` — `ChronicleApp`
- inside: what the menu bar item shows about capture health — `chronicle-ui/Sources/ChronicleUI/MenuBarIcon.swift` — `MenuBarIcon`
- inside: the classifier the menu bar, the Settings badge and the popover read — `chronicle-ui/Sources/ChronicleUI/CaptureAvailability.swift` — `CaptureAvailability`
- inside: when the onboarding window opens, its saved progress, its Welcome and Closing pages, and its two steps — `chronicle-ui/Sources/ChronicleUI/OnboardingWindowController.swift` — `OnboardingWindowController`
- inside: the How Chronicle Works window that Settings opens, showing the onboarding pages' content with no steps — `chronicle-ui/Sources/ChronicleUI/HowItWorksWindowController.swift` — `HowItWorksWindowController`
- inside: where a window goes when its content changes height — `chronicle-ui/Sources/ChronicleUI/WindowSizing.swift` — `WindowSizing`
- inside: the search field, its filter, its result list and its keys — `chronicle-ui/Sources/ChronicleUI/SearchPanel.swift` — `SearchPanel`
- inside: the menu bar popover that holds the search panel, and the banners above it — `chronicle-ui/Sources/ChronicleUI/SearchPopoverView.swift` — `SearchPopoverView`
- inside: which page of search results to ask for next, and which replies to show — `chronicle-ui/Sources/ChronicleUI/SearchPaging.swift` — `SearchPaging`
- inside: which typed letter or digit waits for a second one, and the hint that says so — `chronicle-ui/Sources/ChronicleUI/SearchHold.swift` — `SearchHold`
- inside: rendering one search hit, including bold runs parsed out of an FTS5 snippet — `chronicle-ui/Sources/ChronicleUI/SnippetAttributedString.swift` — `snippetAttributedString`
- inside: deciding whether a one-shot alert has already fired, and on which snapshot — `chronicle-ui/Sources/ChronicleUI/TranscriptionAlertState.swift` — `TranscriptionAlertState`
- inside: what a banner or a settings row *says* about a daemon state, held apart from the view so the branches are testable — `chronicle-ui/Sources/ChronicleUI/TranscriptionBannerCopy.swift` — `TranscriptionBannerCopy`
- inside: carrying out the person's background-capture switch by registering the daemon's login agent and the app's login item, and showing what went wrong when that fails — `chronicle-ui/Sources/ChronicleUI/BackgroundService.swift` — `BackgroundService`
- inside: running every microphone operation one at a time: toggles, the consent request and re-checks — `chronicle-ui/Sources/ChronicleUI/MicController.swift` — `MicController`
- inside: changing the retention period one request at a time, asking before a shorter one, and saying why a change failed — `chronicle-ui/Sources/ChronicleUI/RetentionModel.swift` — `RetentionModel`
- inside: changing the excluded app list one whole-list request at a time, with no edits until the stored list is read — `chronicle-ui/Sources/ChronicleUI/ExcludedAppsModel.swift` — `ExcludedAppsModel`
- inside: the one Carbon hot key and its press handler — `chronicle-ui/Sources/ChronicleUI/HotKeyRegistration.swift` — `HotKeyRegistration`
- inside: the pause shortcut's saved combo, its hot key registration, and what a press sends — `chronicle-ui/Sources/ChronicleUI/PauseShortcut.swift` — `PauseShortcut`
- inside: what the Microphone row shows, chosen from the permission read, Status and the connection — `chronicle-ui/Sources/ChronicleUI/MicRowState.swift` — `MicRowState`
- inside: playing stored audio as back-to-back clock-time ranges, holding stops, and recovering when a file goes away — `chronicle-ui/Sources/ChronicleUI/PlaybackController.swift` — `PlaybackController`
- inside: which stored segments a Transcript window lists, their text, which sources it shows, the one text fetch slot all windows share, and what its keys do to the text — `chronicle-ui/Sources/ChronicleUI/TranscriptFollow.swift` — `TranscriptFollow`
- inside: asking macOS for microphone access — `chronicle-ui/Sources/ChronicleUI/MicrophonePermission.swift` — `MicrophonePermission`
- inside: whether macOS has a default input device, read before the microphone prompt — `chronicle-ui/Sources/ChronicleUI/InputDeviceCheck.swift` — `InputDeviceCheck`
- inside: the bundle keys that make this process a menu bar agent with no Dock icon — `chronicle-ui/Sources/ChronicleUI/Info.plist` — `LSUIElement`
- outside: the socket, the reconnect loop, and the request methods these views call — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `DaemonConnection`
- outside: declaring the wire types these views read — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `StatusData`
- outside: producing the data a view renders, and deciding what a status can report — `chronicle-daemon/crates/storage/src/models.rs` — `StorageStatus`

**Placement test:** Does the file decide what the person sees, what it says, or when it appears? Getting the value it displays belongs to whoever produces that value. Carrying it across the socket belongs to IPC.
**Document comparison:** differs — no document in the corpus describes this domain. `docs/guides/` holds four files. `docs/use-cases/` holds eight, six of them domain entries, none about the UI. `docs/use-cases/INDEX.md` names no UI row. Thirteen of the twenty corpus files naming `chronicle-ui` or `ChronicleUI` are under `.claude/audit/`.

## Owned Files

- chronicle-ui/Sources/ChronicleUI/ApprovalGate.swift
- chronicle-ui/Sources/ChronicleUI/AssistantServices.swift
- chronicle-ui/Sources/ChronicleUI/AssistantSetup.swift
- chronicle-ui/Sources/ChronicleUI/AssistantSign.swift
- chronicle-ui/Sources/ChronicleUI/AssistantsCopy.swift
- chronicle-ui/Sources/ChronicleUI/AssistantsModel.swift
- chronicle-ui/Sources/ChronicleUI/AssistantsTab.swift
- chronicle-ui/Sources/ChronicleUI/BackgroundService.swift
- chronicle-ui/Sources/ChronicleUI/CaptureAvailability.swift
- chronicle-ui/Sources/ChronicleUI/CaptureAvailabilityCopy.swift
- chronicle-ui/Sources/ChronicleUI/CaptureListingWindow.swift
- chronicle-ui/Sources/ChronicleUI/ChronicleApp.swift
- chronicle-ui/Sources/ChronicleUI/ClaudeCodeRegistrar.swift
- chronicle-ui/Sources/ChronicleUI/ClientConfigFiles.swift
- chronicle-ui/Sources/ChronicleUI/ClientSetup.swift
- chronicle-ui/Sources/ChronicleUI/ClientSetupRecord.swift
- chronicle-ui/Sources/ChronicleUI/ClientSetupStatus.swift
- chronicle-ui/Sources/ChronicleUI/ClipboardClearer.swift
- chronicle-ui/Sources/ChronicleUI/ConnectedDisplays.swift
- chronicle-ui/Sources/ChronicleUI/DesktopConfigMerge.swift
- chronicle-ui/Sources/ChronicleUI/DesktopConfigWriter.swift
- chronicle-ui/Sources/ChronicleUI/DisplayChoice.swift
- chronicle-ui/Sources/ChronicleUI/ExcludedAppsModel.swift
- chronicle-ui/Sources/ChronicleUI/FocusScroller.swift
- chronicle-ui/Sources/ChronicleUI/FrameList.swift
- chronicle-ui/Sources/ChronicleUI/FrameLoader.swift
- chronicle-ui/Sources/ChronicleUI/HotKeyRegistration.swift
- chronicle-ui/Sources/ChronicleUI/HowItWorksWindowController.swift
- chronicle-ui/Sources/ChronicleUI/HowItWorksWindowPresenter.swift
- chronicle-ui/Sources/ChronicleUI/Info.plist
- chronicle-ui/Sources/ChronicleUI/InputDeviceCheck.swift
- chronicle-ui/Sources/ChronicleUI/KeyLabel.swift
- chronicle-ui/Sources/ChronicleUI/LookbackClock.swift
- chronicle-ui/Sources/ChronicleUI/LookbackCopy.swift
- chronicle-ui/Sources/ChronicleUI/LookbackModel.swift
- chronicle-ui/Sources/ChronicleUI/LookbackPicture.swift
- chronicle-ui/Sources/ChronicleUI/LookbackStrip.swift
- chronicle-ui/Sources/ChronicleUI/LookbackStripView.swift
- chronicle-ui/Sources/ChronicleUI/LookbackView.swift
- chronicle-ui/Sources/ChronicleUI/LookbackWindow.swift
- chronicle-ui/Sources/ChronicleUI/MenuBarIcon.swift
- chronicle-ui/Sources/ChronicleUI/MicController.swift
- chronicle-ui/Sources/ChronicleUI/MicRowState.swift
- chronicle-ui/Sources/ChronicleUI/MicrophonePermission.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingCopy.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingLaunch.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingModel.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingPages.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingSteps.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingView.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingWindowController.swift
- chronicle-ui/Sources/ChronicleUI/OnboardingWindowPresenter.swift
- chronicle-ui/Sources/ChronicleUI/PauseShortcut.swift
- chronicle-ui/Sources/ChronicleUI/PauseShortcutCombo.swift
- chronicle-ui/Sources/ChronicleUI/PauseShortcutDecision.swift
- chronicle-ui/Sources/ChronicleUI/PauseShortcutRow.swift
- chronicle-ui/Sources/ChronicleUI/PipelineLoss.swift
- chronicle-ui/Sources/ChronicleUI/PlaybackController.swift
- chronicle-ui/Sources/ChronicleUI/PlayerBar.swift
- chronicle-ui/Sources/ChronicleUI/PrivacyTab.swift
- chronicle-ui/Sources/ChronicleUI/ProcessRunner.swift
- chronicle-ui/Sources/ChronicleUI/ResultRow.swift
- chronicle-ui/Sources/ChronicleUI/RetentionCopy.swift
- chronicle-ui/Sources/ChronicleUI/RetentionModel.swift
- chronicle-ui/Sources/ChronicleUI/ScreenRecordingPermission.swift
- chronicle-ui/Sources/ChronicleUI/ScreenRecordingPrompt.swift
- chronicle-ui/Sources/ChronicleUI/ScreenTimeline.swift
- chronicle-ui/Sources/ChronicleUI/SearchFilterState.swift
- chronicle-ui/Sources/ChronicleUI/SearchHold.swift
- chronicle-ui/Sources/ChronicleUI/SearchPaging.swift
- chronicle-ui/Sources/ChronicleUI/SearchPanel.swift
- chronicle-ui/Sources/ChronicleUI/SearchPopoverView.swift
- chronicle-ui/Sources/ChronicleUI/SettingsView.swift
- chronicle-ui/Sources/ChronicleUI/ShortcutRules.swift
- chronicle-ui/Sources/ChronicleUI/SnippetAttributedString.swift
- chronicle-ui/Sources/ChronicleUI/StartupAlertState.swift
- chronicle-ui/Sources/ChronicleUI/StripScale.swift
- chronicle-ui/Sources/ChronicleUI/TimeEntry.swift
- chronicle-ui/Sources/ChronicleUI/TimeEntryBox.swift
- chronicle-ui/Sources/ChronicleUI/TimelineStore.swift
- chronicle-ui/Sources/ChronicleUI/TokenHandover.swift
- chronicle-ui/Sources/ChronicleUI/TranscriptDetailModel.swift
- chronicle-ui/Sources/ChronicleUI/TranscriptDetailView.swift
- chronicle-ui/Sources/ChronicleUI/TranscriptFollow.swift
- chronicle-ui/Sources/ChronicleUI/TranscriptionAlertState.swift
- chronicle-ui/Sources/ChronicleUI/TranscriptionBannerCopy.swift
- chronicle-ui/Sources/ChronicleUI/WindowSizing.swift

## Depends On

- IPC — `chronicle-ui/Sources/ChronicleUI/ChronicleApp.swift` — `DaemonConnection`
- permissions — runs the daemon binary's `--permission-status` helper for a fresh read — `chronicle-ui/Sources/ChronicleUI/MicrophonePermission.swift` — `MicrophonePermission`
- permissions — runs the same helper for a fresh Screen Recording read — `chronicle-ui/Sources/ChronicleUI/ScreenRecordingPermission.swift` — `ScreenRecordingPermission`

## Depended On By

- None

## Seams

- SEAM-daemon-connection-api — IPC — this domain holds one `DaemonConnection`, calls its request methods and reads its published state, and never touches the socket; IPC decides the method surface and the error vocabulary, this domain decides what it renders — owner: IPC — `chronicle-ui/Sources/ChronicleUI/ChronicleApp.swift` — `DaemonConnection`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/project-description.md:25-26, 166-178, 207` | A "thin menu bar app" whose icon click opens a search popover, built in SwiftUI | accurate in shape — `MenuBarExtra` with `SearchPopoverView` as content is `ChronicleApp.swift:11-19`. "Thin" understates it: this domain also holds onboarding, settings and the permission checks |
| `docs/guides/chronicle-daemon.md`, "What depends on the daemon" | The UI "does not depend on the daemon as a library". It talks over the IPC protocol and runs the bundled daemon binary for a fresh permission read | accurate — the UI links no daemon code. `MicrophonePermission.swift` runs `chronicle-daemon --permission-status microphone`, and `ScreenRecordingPermission.swift` runs it with `screen-recording`. `BackgroundService.swift` registers the daemon's login agent and fingerprints its binary. Requests go through `DaemonConnection`. Revised 2026-11-21 |
| `.claude/audit/architecture-design.md:60` | "the Swift app only connects, polls status, and renders a connection indicator" | stale — true when written 2026-04-06, falsified by CHR-121 (Done 2026-05-21). `SearchPopoverView.swift` is 457 lines and `SettingsView.swift` 488 |
| `.claude/audit/documentation-drift.md:57-59` | "the UI only connects to the daemon, polls `status`, and offers a Quit action" | stale — same date and same cause as the row above |
| `.claude/audit/frontend-ui.md:13` | "The menu bar scene only renders a title, a health badge, and Quit", against `docs/project-description.md:167-178` | stale as a measurement, and the disagreement it names has since inverted — the code grew a search popover and the description is the older artifact. Recorded on CHR-79, which already proposes refreshing that file |
| `.claude/audit/frontend-ui.md:17, 27, 33` | Three findings, all located at `DaemonConnection.swift` | accurate as findings, and all three are IPC's file rather than this domain's. Open as CHR-87 |
| `docs/use-cases/ipc-compat.md:76-92` | The one-shot-latch pattern, located at `TranscriptionAlertState.swift:evaluate(status:)` | accurate — and that file is this domain's, which is why the pattern reads as a UI rule about when an alert fires rather than a wire rule |
| `docs/use-cases/ipc-compat.md:94-112` | The wire-copy pattern, located at `TranscriptionBannerCopy.swift` | accurate — `RetentionCopy.swift:6-8` names it as the model it follows, and both files are this domain's |
| `docs/use-cases/INDEX.md` | Names six use-case domains, none of them the UI | accurate as an absence. Control: a case-insensitive search for `ui\|menu\|popover\|view` matches exactly one line, `:12` — row `ipc-compat`, on "Daemon/UI version skew" and the `chronicle-ui/Sources/ChronicleUI/` path. So the search could have matched a UI row and did not |

Two facts about the walk rather than about the code, recorded because nothing
else holds them. Row 10's Roots named `SearchPopoverView.swift`,
`ResultRow.swift` and `SnippetAttributedString.swift`. That sitting merged into
`storage` and claimed none of the three. So all three arrived here. And this
row's clause subtracts three candidates by name but only two files. That is
because `search` and `ipc-compat` both merged without claiming anything in this
directory.

`Info.plist` is owned rather than excluded. `chronicle-ui/Package.swift` both
excludes it from compilation and links it into `__TEXT` with `-sectcreate`. So
it ships inside the built binary. It meets §3.2's inventory rule. Five of its
nine keys are `CFBundle*` identity. `LSMinimumSystemVersion` is a deployment
floor. `NSHighResolutionCapable` is a rendering capability.
`NSMicrophoneUsageDescription` is the purpose string macOS shows when the
microphone is first used. `LSUIElement` is the one that decides what kind of
app this is — a menu bar agent with no Dock icon. `scripts/make-app.sh` copies
this file into `Chronicle.app` and stamps the version keys into that copy.

## Offshoots Filed

- none found
