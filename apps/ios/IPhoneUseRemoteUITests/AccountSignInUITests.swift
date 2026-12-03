import XCTest

/// Welcome screen or Settings → Account → Sign In → the system web
/// sheet → back in the app, signed in, this phone in the device list → sign out.
/// Skipped unless the run gets a test account:
///   TEST_RUNNER_ACCOUNT_EMAIL=… TEST_RUNNER_ACCOUNT_PASSWORD=… xcodebuild test …
@MainActor
final class AccountSignInUITests: XCTestCase {
    func testSignInThroughTheWebSheetAndSignOut() throws {
        let env = ProcessInfo.processInfo.environment
        guard let email = env["ACCOUNT_EMAIL"], let password = env["ACCOUNT_PASSWORD"] else {
            throw XCTSkip("no ACCOUNT_EMAIL / ACCOUNT_PASSWORD")
        }
        let app = XCUIApplication()
        app.launch()

        // Welcome screen (nothing paired yet) or Settings in the tabs.
        let entry = app.buttons.matching(NSPredicate(format: "label CONTAINS[c] '登录账号' OR label CONTAINS[c] 'Sign in'")).firstMatch
        let settingsTab = app.buttons.matching(NSPredicate(format: "label IN {'设置', 'Settings'}")).firstMatch
        if !entry.waitForExistence(timeout: 5), settingsTab.waitForExistence(timeout: 10) {
            settingsTab.tap()
        }
        XCTAssertTrue(entry.waitForExistence(timeout: 15))
        entry.tap()
        let signIn = app.buttons.matching(NSPredicate(format: "label == '登录' OR label == 'Sign In'")).firstMatch
        XCTAssertTrue(signIn.waitForExistence(timeout: 10))
        signIn.tap()

        // "Phone Use Remote wants to use account.leeguoo.com to sign in".
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let proceed = springboard.buttons.matching(NSPredicate(format: "label IN {'Continue', '继续'}")).firstMatch
        if proceed.waitForExistence(timeout: 10) { proceed.tap() }

        let web = app.webViews.firstMatch
        XCTAssertTrue(web.waitForExistence(timeout: 30))
        let emailField = web.textFields.firstMatch
        XCTAssertTrue(emailField.waitForExistence(timeout: 30))
        emailField.tap()
        sleep(1)
        app.typeText(email)
        let passwordField = web.secureTextFields.firstMatch
        if !passwordField.waitForExistence(timeout: 5) {
            print("ACCOUNT-UITEST web tree:\n" + web.debugDescription)
            // Two-step pages ask for the email first.
            web.buttons.matching(NSPredicate(format: "label CONTAINS[c] 'continue' OR label CONTAINS[c] 'next' OR label CONTAINS '继续' OR label CONTAINS '下一步'")).firstMatch.tap()
        }
        XCTAssertTrue(passwordField.waitForExistence(timeout: 15))
        // Web fields often report no focus to the element itself: Tab moves
        // from the email field to the password, then type into whatever has the keyboard.
        app.typeText("\t")
        sleep(1)
        app.typeText(password + "\n")

        let signOut = app.buttons.matching(NSPredicate(format: "label == '退出登录' OR label == 'Sign Out'")).firstMatch
        XCTAssertTrue(signOut.waitForExistence(timeout: 45), "never came back signed in")
        let thisPhone = app.staticTexts.matching(NSPredicate(format: "label CONTAINS '（这台）' OR label CONTAINS '(this device)'")).firstMatch
        XCTAssertTrue(thisPhone.waitForExistence(timeout: 20), "this phone is not in the device list")
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.lifetime = .keepAlways
        add(shot)
        if env["ACCOUNT_DELETE"] == "1" {
            // Deletes the (throwaway) test account through the app.
            app.buttons.matching(NSPredicate(format: "label IN {'删除账号', 'Delete Account'}")).firstMatch.tap()
            let confirm = app.buttons.matching(NSPredicate(format: "label IN {'删除账号', 'Delete Account'}")).element(boundBy: 1)
            XCTAssertTrue(confirm.waitForExistence(timeout: 10))
            confirm.tap()
            let deleted = app.staticTexts.matching(NSPredicate(format: "label IN {'账号已删除。', 'Account deleted.'}")).firstMatch
            XCTAssertTrue(deleted.waitForExistence(timeout: 30), "the account was not deleted")
            return
        }
        signOut.tap()
        XCTAssertTrue(signIn.waitForExistence(timeout: 20))
    }
}
