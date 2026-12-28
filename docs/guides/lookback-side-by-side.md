# Developer Guide — Look-Back Player: Side by Side

**Last updated:** 2026-12-28
**Component path:** `chronicle-ui/Sources/ChronicleUI/` (`LookbackModel.swift`,
`TimelineStore.swift`, `DisplayChoice.swift`, `ConnectedDisplays.swift`,
`LookbackView.swift`)

## Overview

The look-back player replays screenshots in step with the recorded sound. A Mac
can record more than one display. Side by side shows each display recorded near
the current time in its own pane, up to four, left to right.

This guide covers how the player decides which panes to show and in what order.
It covers four rules:

- **The shared-pane rule.** A display never recorded at the same time as a
  nearer kept one is left out. A kept display it was never recorded with takes its
  pane.
- **Each monitor keeps its side.** A display left out by that rule hands its
  place to the one that stands in for it.
- **One pane follows a new id.** With side by side off, the view moves from a
  display's old id to its new one.
- **Stand-ins.** The shared-pane rule produces one map. It drives the other
  two.

These rules exist because macOS can give a monitor a new display id after a
restart or when it is plugged in again. Chronicle stores pictures by display id.
So one monitor's history can be split across two ids. Without these rules, the
player showed a third pane for the old id, on the wrong side. Storing one
identity per monitor at capture time is CHR-269. Until then, the player pairs
the ids itself.

## Architecture

| File | Role |
|------|------|
| `TimelineStore.swift` | Holds what was recorded, in 24 h blocks. `displaysRecorded(near:)` returns a `Nearby`: the displays to show, and a stand-in for each one left out. |
| `DisplayChoice.swift` | Pure functions. `ordered(_:connected:standIns:)` puts displays in pane order. `names(_:connected:)` names them. |
| `ConnectedDisplays.swift` | The displays connected now, sorted left to right by screen position (`order`), and their macOS names. |
| `LookbackModel.swift` | Owns `panes`, `displayId` (the display in view), `nearbyDisplays`, `standIns`, `chosen` and `opened`. `updateDisplays()` and `showPanes(connected:)` apply the rules. |
| `LookbackView.swift` | Draws `model.panes` in an `HStack`, in order. Shows the side-by-side button only when `model.nearbyDisplays.count > 1`. |

Data flow on each change of time:

```mermaid
flowchart LR
    open --> updateDisplays
    open --> lookNearby
    move["move(to:scrubbing:)"] --> updateDisplays
    toggle["setSideBySide(_:)"] --> updateDisplays
    move -->|"after the day loads"| lookNearby
    tick["tick, while playing"] --> loadAhead
    loadAhead -->|"after loading ahead and nearby"| showNearby
    lookNearby --> showNearby
    showNearby --> updateDisplays
    updateDisplays -->|"displaysRecorded(near:)"| nearby["Nearby: ids + standIns"]
    nearby -->|"DisplayChoice.ordered"| nearbyDisplays
    updateDisplays -->|side by side off| follow["follow the stand-in, setPanes([displayId])"]
    updateDisplays -->|side by side on| showPanes
    showPanes -->|"DisplayChoice.ordered"| setPanes
```

`open` and `move(to:scrubbing:)` update the panes at once. `lookNearby()` comes
later. `open` calls it once the day and the first pictures are loaded.
`move(to:scrubbing:)` calls it once the day around the new time is loaded. It first
shows what it can. When more than one display is stored
and the blocks around the time aren't loaded, it loads them with
`timeline.loadNearby(around:)` and calls `showNearby()` again. While playing,
`loadAhead()` loads the blocks ahead and nearby, then calls `showNearby()`.

## Key Concepts

### Nearby

"Nearby" means within `TimelineStore.nearbyMs` (12 h) of the current time, on
either side. That's a 24 h window. `displaysRecorded(near:)` looks only at
recorded ranges that overlap the window.

`updateDisplays()` uses the nearby answer only when it is known. It's known
when only one display is stored around the time, or when
`timeline.isNearbyLoaded(around:)` says the blocks are loaded. Until then,
side by side keeps its panes. It shows only the display in view if that display
has no pane, or if a new opening has just dropped the pictures.

### The shared-pane rule

In `TimelineStore.displaysRecorded(near:)`:

1. Each display gets a distance: 0 if a range holds the time, else how far its
   nearest range is from the time.
2. Displays are taken in order of distance, then id. A display is kept only if
   it was recorded at the same time as every display already kept
   (`together`, using `ClockRange.overlaps`).
3. The rest are left out.

Two displays that were never recorded at the same time can't both be real
monitors at once. They're most likely one monitor under two ids. The one
recorded nearer the time takes the pane.

A display is kept only when it was recorded together with every display kept
before it. A gap where both displays stop, such as a sleep, doesn't merge them,
since they still overlap before and after it.
`bothDisplaysKeepTheirPanesThroughASleep` covers this.

### Stand-ins

For each display left out, `displaysRecorded(near:)` picks one kept display
that it was never recorded with. It prefers one that isn't already standing in
for another id, so two monitors that both changed ids pair one to one when they
can. If every such display already stands in for another id, it takes the first
one anyway, so one kept display can stand in for several ids. That pairing is
the `standIns` map: left-out id → kept id.

`updateDisplays()` stores it in `LookbackModel.standIns` when the nearby answer
is known. Three
places read it:

- `DisplayChoice.ordered` uses it for pane order.
- The single-pane follow uses it to move the view.
- `showPanes` uses it to find the display in view.

`close()` clears it.

### Each monitor keeps its side

Panes are ordered by `DisplayChoice.ordered(_:connected:standIns:)`:

1. Connected displays come first, in `ConnectedDisplays.order`, left to right.
2. When a connected id isn't shown, the display that stands in for it takes
   its place. So when a monitor's old id is the one kept, it still sits where
   the monitor sits now.
3. The rest follow, sorted by a key: the smallest of the id itself and the ids
   it stands in for. Ids are numbers stored as text, so shorter ids come first.

Example, from `eachMonitorKeepsItsSideAcrossARestart`: Q and P are recorded
together for hours. After a restart, Q's monitor comes back as R. Connected
order is `[R, P]`. Looking back before the restart, R is left out and Q stands
in for it, so the panes are `[Q, P]`. Q stays on the left, where its monitor is.

### One pane follows a new id

With side by side off, `updateDisplays()` shows one pane: `displayId`. If that
display was left out and has a stand-in, the view moves to the stand-in. Three
guards stop it:

- `isKnown`: the nearby answer must be loaded.
- `!isScrubbing`: a new pane would end the drag that's under way.
  `oneDisplayFollowsItsNewIdOnlyWhenTheScrubEnds` covers this.
- `display != opened`: a just-opened result stays on its own display.

### `chosen`, `opened` and the display in view

- `displayId` is the display in view. It's the one that steps, and the one
  kept when side by side is turned off.
- `chosen` is the display last opened, clicked, focused or stepped through, or
  kept on leaving side by side.
  Side by side, a display chosen earlier comes back into view where it was
  recorded.
- `opened` is the display of the last opening. It keeps its pane even with
  nothing nearby, so the result just opened stays visible. `move(to:scrubbing:)`
  and `play()` set it to `nil`.

In `showPanes(connected:)`, the display in view is the first of `chosen` and
`displayId` that has a pane. `chosen` goes first only while it is recorded at
the current time. If neither has a pane, the display a stand-in maps it to is
used. Else it's the first pane.

At most `LookbackModel.maxPanes` (4) panes show. With more than fit, the chosen
one and the one in view go first, then those already shown.

While scrubbing, every pane already shown stays wanted. Taking a pane away
would end a drag that began on it. The cap of four still applies, and the
chosen display and the one in view still go first.

### Focus

Panes can take the keyboard focus only when two or more show. When the panes
change, `LookbackView.focusLeavesPanes(focused:shown:)` says whether the
focused pane is gone or alone. If so, the view gives the focus to the strip.
Otherwise the keys would do nothing.

## How to Modify

**Change which displays share a pane.** Edit
`TimelineStore.displaysRecorded(near:)`. Keep it pure over the loaded ranges.
Add a case to `LookbackPanesTests` in `LookbackModelTests.swift` that sets up
the ranges and checks `model.panes`.

**Change pane order.** Edit `DisplayChoice.ordered(_:connected:standIns:)`.
It's a pure function, so test it in `DisplayChoiceTests.swift` first, then
check the model tests that pin an order, such as
`eachMonitorKeepsItsSideAcrossARestart` and `aDisplayWithANewIdShowsOnce`.

**Change which display is in view.** Edit `showPanes(connected:)` for side by
side, and the `guard isSideBySide` block in `updateDisplays()` for one pane.
Check the tests on `chosen` and `opened`, such as
`aChosenDisplayThatSharesAPaneComesBackWhereItWasRecorded` and
`anOpenedResultKeepsItsPaneOnADisplayThatSharesOne`.

**Add new state that depends on the displays.** Compute it in
`updateDisplays()`, next to `standIns`, so it changes with the time. Reset it in
`close()`.

**Once CHR-269 lands.** If it stores one identity per monitor, a monitor that
restarts keeps its id, so new recordings need no stand-in. History already split
across two ids still does, unless CHR-269 merges it. The shared-pane rule
still applies to any two ids never recorded together, such as two monitors used
one after the other. Check that case before removing any of this code.

## Dependencies

- **Uses:** `ScreenTimeline` (from the daemon's screen timeline reply) and its
  `ClockRange` lists of recorded time, through `TimelineStore`.
  `ConnectedDisplays.now()` reads `NSScreen.screens`. `LookbackMemory`
  holds the last viewed display.
- **Used by:** `LookbackView` reads `panes`, `displayId`, `nearbyDisplays`,
  `displayNames` and `isSideBySide`. It calls `setSideBySide(_:)` and
  `choose(_:)`.
- **Contract:** the daemon sends every display with recordings in each
  timeline reply. Display ids are numbers stored as text.

## Testing

Run the UI tests from `chronicle-ui`:

```bash
swift test --filter LookbackPanesTests
swift test --filter DisplayChoiceTests
swift test --filter LookbackKeyTests
swift test --filter TimelineStoreTests
```

- `LookbackPanesTests` (in `LookbackModelTests.swift`) drives the model with
  made-up timelines and connected displays, and checks `model.panes` and
  `model.displayId`. The main cases for this guide are `aDisplayWithANewIdShowsOnce`,
  `eachMonitorKeepsItsSideAcrossARestart`,
  `oneDisplayFollowsItsNewIdAcrossARestart`,
  `oneDisplayFollowsItsNewIdOnlyWhenTheScrubEnds`,
  `oneDisplayFollowsItsNewIdDuringPlay`,
  `theDisplayRecordedAtTheTimeWinsOverOneThatJustEnded`,
  `twoDisplaysWithNewIdsShowTwice`,
  `bothDisplaysKeepTheirPanesThroughASleep`,
  `anOpenedResultKeepsItsPaneOnADisplayThatSharesOne` and
  `aChosenDisplayThatSharesAPaneComesBackWhereItWasRecorded`.
- `DisplayChoiceTests` covers `ordered` with a stand-in in
  `aDisplayStandingInForAnotherTakesItsPlace`.
- `LookbackKeyTests` (in `LookbackPictureTests.swift`) covers
  `focusLeavesPanes` in `theFocusLeavesThePanesWhenItsPaneGoesOrOnlyOneIsLeft`.
- `LookbackFocusTests.swift` checks that the keys still work in a test window
  when the panes change.

The off-screen test window can't show whether SwiftUI clears the focus when a
pane goes away. Test that rule as a pure function, like `focusLeavesPanes`.

Don't run the Chronicle app or daemon on the host to check this by hand. Use
the test VM.
