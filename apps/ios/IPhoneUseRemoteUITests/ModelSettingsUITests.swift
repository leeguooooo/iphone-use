import XCTest

@MainActor
final class ModelSettingsUITests: XCTestCase {
    func testPublicPresetAndSearchablePicker() {
        let app = XCUIApplication()
        app.launchArguments = ["-tab", "settings", "-observeOnly", "YES", "-modelSettingsFixture", "YES", "-AppleLanguages", "(zh-Hans)"]
        app.launch()
        XCTAssertTrue(app.buttons["模型与服务"].waitForExistence(timeout: 10))
        app.buttons["模型与服务"].tap()
        let free = app.buttons.containing(NSPredicate(format: "label CONTAINS %@", "免费试用")).firstMatch
        XCTAssertTrue(free.waitForExistence(timeout: 10))
        free.tap()
        XCTAssertTrue(app.staticTexts["无需密钥"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.secureTextFields.firstMatch.exists, "The free preset does not ask for a personal key")
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = "free-preset"
        attachment.lifetime = .keepAlways
        add(attachment)
        if ProcessInfo.processInfo.environment["FREE_LIVE"] == "1" {
            app.buttons["检测连接"].tap()
            XCTAssertTrue(app.staticTexts["连接正常，模型已返回有效工具调用"].waitForExistence(timeout: 45))
            let connected = XCTAttachment(screenshot: app.screenshot())
            connected.name = "free-live-connected"
            connected.lifetime = .keepAlways
            add(connected)
        }
        app.buttons["从服务选择模型"].tap()
        XCTAssertTrue(app.searchFields.firstMatch.waitForExistence(timeout: 5))
        let picker = XCTAttachment(screenshot: app.screenshot())
        picker.name = "model-search-picker"
        picker.lifetime = .keepAlways
        add(picker)
    }
}
