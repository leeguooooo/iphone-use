import XCTest
@testable import IPhoneUseRemote

@MainActor
final class ModelCatalogTests: XCTestCase {
    func testLiveFreeToolCheck() async throws {
        guard ProcessInfo.processInfo.environment["FREE_LIVE"] == "1" else { throw XCTSkip("Set TEST_RUNNER_FREE_LIVE=1 for a synthetic Kilo tool-call check") }
        try await ModelCatalog.check(ModelProvider(kind: .free))
    }

    func testFreeListRequiresToolsAndPrioritizesImages() throws {
        let data = Data(#"{"data":[{"id":"text:free","supported_parameters":["tools"]},{"id":"image:free","supported_parameters":["tools"],"architecture":{"input_modalities":["text","image"]}},{"id":"paid","supported_parameters":["tools"]},{"id":"safety:free"},{"id":"no-tools:free","supported_parameters":["temperature"]}]}"#.utf8)
        let models = try ModelCatalog.parse(data, kind: .free)
        XCTAssertEqual(models.map(\.id), ["image:free", "text:free"])
        XCTAssertTrue(models[0].readsImages)
    }
}
