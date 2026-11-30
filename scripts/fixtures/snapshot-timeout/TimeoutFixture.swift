import UIKit

@main
final class TimeoutApp: UIResponder, UIApplicationDelegate {
    func application(_ application: UIApplication, configurationForConnecting session: UISceneSession,
                     options: UIScene.ConnectionOptions) -> UISceneConfiguration {
        let configuration = UISceneConfiguration(name: "Default", sessionRole: session.role)
        configuration.delegateClass = TimeoutScene.self
        return configuration
    }
}

final class TimeoutScene: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?
    var timer: Timer?
    var handled = Set<Int>()
    let runID = ProcessInfo.processInfo.arguments.dropFirst().first ?? ""
    let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]

    func write(_ name: String, phase: Int) {
        let body: [String: Any] = ["run_id": runID, "phase": phase,
            "pid": Int(ProcessInfo.processInfo.processIdentifier),
            "main_thread": Thread.isMainThread, "uptime": ProcessInfo.processInfo.systemUptime]
        if let data = try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys]) {
            try? data.write(to: docs.appendingPathComponent(name), options: .atomic)
        }
    }

    func scene(_ scene: UIScene, willConnectTo session: UISceneSession, options: UIScene.ConnectionOptions) {
        guard UUID(uuidString: runID) != nil, let scene = scene as? UIWindowScene else { return }
        let controller = UIViewController()
        controller.view.backgroundColor = .white
        let label = UILabel(frame: CGRect(x: 20, y: 150, width: 350, height: 80))
        label.text = "Synthetic snapshot timeout fixture"
        label.accessibilityIdentifier = "snapshot-probe-ready"
        controller.view.addSubview(label)
        let window = UIWindow(windowScene: scene)
        window.rootViewController = controller
        window.makeKeyAndVisible()
        self.window = window
        timer = Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { [weak self] _ in
            guard let self else { return }
            for phase in 0...1 where !self.handled.contains(phase) {
                let trigger = self.docs.appendingPathComponent("freeze-trigger-\(phase).json")
                guard let data = try? Data(contentsOf: trigger),
                      let value = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      value["run_id"] as? String == self.runID else { continue }
                self.handled.insert(phase)
                self.write("freeze-begin-\(phase).json", phase: phase)
                Thread.sleep(forTimeInterval: 15)
                self.write("freeze-end-\(phase).json", phase: phase)
            }
        }
    }
}
