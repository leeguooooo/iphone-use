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
        // Signed out it reads "Sign In"; signed in (a run that stopped halfway) it shows the account.
        let entry = app.buttons.matching(NSPredicate(format: "label CONTAINS[c] '登录账号' OR label CONTAINS[c] 'Sign in' OR label CONTAINS '@'")).firstMatch
        let settingsTab = app.buttons.matching(NSPredicate(format: "label IN {'设置', 'Settings'}")).firstMatch
        if !entry.waitForExistence(timeout: 5), settingsTab.waitForExistence(timeout: 10) {
            settingsTab.tap()
        }
        XCTAssertTrue(entry.waitForExistence(timeout: 15))
        entry.tap()
        let signIn = app.buttons.matching(NSPredicate(format: "label == '登录' OR label == 'Sign In'")).firstMatch
        let signedOut = app.buttons.matching(NSPredicate(format: "label == '退出登录' OR label == 'Sign Out'")).firstMatch
        if signedOut.waitForExistence(timeout: 5) {
            signedOut.tap()
        }
        XCTAssertTrue(signIn.waitForExistence(timeout: 15))
        signIn.tap()

        // "Phone Use Remote wants to use account.leeguoo.com to sign in".
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let proceed = springboard.buttons.matching(NSPredicate(format: "label IN {'Continue', '继续'}")).firstMatch
        if proceed.waitForExistence(timeout: 10) { proceed.tap() }

        let web = app.webViews.firstMatch
        let signOut = app.buttons.matching(NSPredicate(format: "label == '退出登录' OR label == 'Sign Out'")).firstMatch
        // Already signed in on this device's browser: no form, straight back.
        if web.waitForExistence(timeout: 20) {
        let emailField = web.textFields.firstMatch
        if !emailField.waitForExistence(timeout: 15) {
            // "Choose an account": the browser still knows this account.
            print("ACCOUNT-UITEST web tree:\n" + web.debugDescription)
            let known = web.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS %@", email)).firstMatch
            if known.exists { known.tap() }
        }
        if emailField.waitForExistence(timeout: 15) {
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
        }
        }

        XCTAssertTrue(signOut.waitForExistence(timeout: 45), "never came back signed in")
        let thisPhone = app.staticTexts.matching(NSPredicate(format: "label CONTAINS '（这台）' OR label CONTAINS '(this device)'")).firstMatch
        XCTAssertTrue(thisPhone.waitForExistence(timeout: 20), "this phone is not in the device list")
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.lifetime = .keepAlways
        add(shot)
        if env["ACCOUNT_DELETE"] == "1" {
            // Deletes the (throwaway) test account through the app.
            let row = app.buttons.matching(NSPredicate(format: "label IN {'删除账号', 'Delete Account'}")).firstMatch
            let rowFrame = row.frame
            row.tap()
            let matches = app.buttons.matching(NSPredicate(format: "label IN {'删除账号', 'Delete Account'}"))
            let shown = expectation(for: NSPredicate(format: "count >= 2"), evaluatedWith: matches)
            wait(for: [shown], timeout: 10)
            // The dialog's button is the one that is not the row (where it sits in the tree varies).
            matches.allElementsBoundByIndex.first { $0.frame != rowFrame }?.tap()
            let deleted = app.staticTexts.matching(NSPredicate(format: "label IN {'账号已删除。', 'Account deleted.'}")).firstMatch
            XCTAssertTrue(deleted.waitForExistence(timeout: 30), "the account was not deleted")
            return
        }
        signOut.tap()
        XCTAssertTrue(signIn.waitForExistence(timeout: 20))
    }
}
