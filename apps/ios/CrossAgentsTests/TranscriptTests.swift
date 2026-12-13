import XCTest
@testable import CrossAgents

final class TranscriptTests: XCTestCase {
    @MainActor func testReusedToolID() throws {
        struct Fixture: Decodable {
            var snapshot: Transcript
            var events: [HubSSEEvent]
            var expected: [String]
        }
        let url = try XCTUnwrap(Bundle(for: Self.self).url(forResource: "tool-reuse", withExtension: "json"))
        let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: url))
        let store = AppStore()
        let id = fixture.snapshot.agent.id
        store.transcripts[id] = fixture.snapshot
        for event in fixture.events { store.applySSE(event) }
        let turns = try XCTUnwrap(store.transcripts[id]?.turns)
        XCTAssertEqual(turns.compactMap { turn -> String? in
            guard case .toolCall(let call)? = turn.items.first else { return nil }
            return call.title
        }, fixture.expected)
    }
}
