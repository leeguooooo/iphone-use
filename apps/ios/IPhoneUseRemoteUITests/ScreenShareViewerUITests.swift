import XCTest

/// Device QA for phone-to-phone screen sharing (#452), viewer side. Needs a
/// phone that is sharing right now: pass its invite link in
/// `TEST_RUNNER_SHARE_INVITE` (xcodebuild hands TEST_RUNNER_* to the test).
/// Skipped otherwise. Sends a text hint and a point, then ends the session.
final class ScreenShareViewerUITests: XCTestCase {
    func testWatchSendGuidanceAndLeave() throws {
        let invite = try XCTUnwrap(ProcessInfo.processInfo.environment["SHARE_INVITE"].flatMap { $0.isEmpty ? nil : $0 },
                                   "set TEST_RUNNER_SHARE_INVITE to a live invite link")
        continueAfterFailure = false
        // A leftover "Open in …?" prompt from an earlier openurl.
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        if springboard.buttons["取消"].waitForExistence(timeout: 1) { springboard.buttons["取消"].tap() }

        let app = XCUIApplication()
        app.launchArguments += ["-shareView", invite]
        app.launch()

        let live = app.staticTexts["只读 · 点画面可以给对方指位置"]
        XCTAssertTrue(live.waitForExistence(timeout: 120), "the picture never went live")

        let field = app.textFields["share-hint"]
        field.tap()
        field.typeText("点右上角的搜索")
        app.buttons["share-send"].tap()
        let answer = app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH '已发给对方'")).firstMatch
        XCTAssertTrue(answer.waitForExistence(timeout: 20))
        print("SHARE-HINT-ANSWER: \(answer.label)")

        let picture = app.otherElements["对方的屏幕。点一下给对方指位置。"]
        XCTAssertTrue(picture.waitForExistence(timeout: 5))
        sleep(1) // the keyboard closes after sending
        picture.coordinate(withNormalizedOffset: CGVector(dx: 0.55, dy: 0.3)).tap()
        let pointed = app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH '已发给对方'")).firstMatch
        XCTAssertTrue(pointed.waitForExistence(timeout: 20))
        sleep(3)

        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = "live"
        shot.lifetime = .keepAlways
        add(shot)

        if ProcessInfo.processInfo.environment["SHARE_STAY"] == "1" {
            // The sharer ends it: the viewer must say so and drop the picture.
            let ended = app.staticTexts["已结束"]
            XCTAssertTrue(ended.waitForExistence(timeout: 120), "the viewer never saw the end")
            let after = XCTAttachment(screenshot: app.screenshot())
            after.name = "ended"
            after.lifetime = .keepAlways
            add(after)
            return
        }
        app.buttons["结束"].tap()
    }
}
