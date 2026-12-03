import SwiftUI

struct TranscriptDetailView: View {
    let ref: TranscriptRef
    @Environment(DaemonConnection.self) private var connection
    @State private var state: LoadState = .loading

    enum LoadState {
        case loading
        case loaded(AudioSegmentDetail)
        case removed
        case error(String)
    }

    private struct LoadKey: Hashable {
        let ref: TranscriptRef
        let connected: Bool
    }

    var body: some View {
        Group {
            switch state {
            case .loading:
                Group {
                    if connection.state == .connected {
                        ProgressView("Loading…")
                    } else {
                        ProgressView("Waiting for Chronicle…")
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            case .loaded(let segment):
                VStack(spacing: 0) {
                    header(segment)
                    Divider()
                    transcriptBody(segment)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            case .removed:
                ContentUnavailableView(
                    "Transcript removed",
                    systemImage: "trash",
                    description: Text("This transcript has been removed (retention cleanup).")
                )
            case .error(let msg):
                ContentUnavailableView(
                    "Failed to load",
                    systemImage: "exclamationmark.triangle",
                    description: Text(msg)
                )
            }
        }
        .task(id: LoadKey(ref: ref, connected: connection.state == .connected)) {
            await load(connected: connection.state == .connected)
        }
    }

    private func header(_ segment: AudioSegmentDetail) -> some View {
        let label = SourceLabel.of(segment.source)
        let start = Self.date(segment.startTimestampMs).formatted(date: .abbreviated, time: .standard)
        let end = Self.date(segment.endTimestampMs).formatted(date: .omitted, time: .standard)
        let seconds = max(0, segment.endTimestampMs - segment.startTimestampMs) / 1000
        return HStack(alignment: .firstTextBaseline, spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(label)
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 6).padding(.vertical, 2)
                    .background(RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.12)))
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(start) – \(end)")
                    Text("\(seconds) s").font(.caption).foregroundStyle(.secondary)
                }
            }
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("\(label) audio from \(start) to \(end)")
            Spacer()
        }
        .padding(8)
        .background(.thinMaterial)
    }

    @ViewBuilder
    private func transcriptBody(_ segment: AudioSegmentDetail) -> some View {
        switch TranscriptBody.of(segment) {
        case .text(let text):
            ScrollView {
                Text(text)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }
        case .notTranscribed:
            ContentUnavailableView("Not transcribed yet", systemImage: "hourglass")
        case .noSpeech:
            ContentUnavailableView("No speech was found in this audio", systemImage: "waveform.slash")
        }
    }

    private func load(connected: Bool) async {
        state = .loading
        guard connected else { return }
        let result: Result<AudioSegmentDetail?, any Error>
        do {
            result = .success(try await connection.getAudioSegment(id: ref.id))
        } catch {
            result = .failure(error)
        }
        // Cancelled means the window closed or a newer load owns `state`.
        if Task.isCancelled { return }
        switch result {
        case .success(let segment?) where ref.matches(segment):
            state = .loaded(segment)
        case .success:
            state = .removed
        case .failure(let error as IPCError) where error.isConnectionLoss:
            // Stay loading. The reconnect flips the task key and loads again.
            return
        case .failure(let error):
            state = .error(error.localizedDescription)
        }
    }

    private static func date(_ ms: Int64) -> Date {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
    }
}
