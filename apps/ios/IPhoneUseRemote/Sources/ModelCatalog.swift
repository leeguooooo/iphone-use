import Foundation

struct CatalogModel: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let readsImages: Bool
}

/// Lists the service's current IDs; a successful listing is not a successful inference.
@MainActor
enum ModelCatalog {
    static func parse(_ data: Data, kind: ModelProvider.Kind) throws -> [CatalogModel] {
        let json = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        let rows = json?["data"] as? [[String: Any]] ?? []
        var seen = Set<String>()
        return rows.compactMap { row -> CatalogModel? in
            guard let id = row["id"] as? String, !id.isEmpty,
                  row["deprecated"] as? Bool != true,
                  !["deprecated", "retired", "disabled"].contains(row["status"] as? String ?? ""),
                  seen.insert(id).inserted else { return nil }
            let lower = id.lowercased()
            guard !["guard", "moderation", "embedding", "safety"].contains(where: lower.contains) else { return nil }
            if kind == .free && !id.hasSuffix(":free") { return nil }
            if let parameters = row["supported_parameters"] as? [String], !parameters.contains("tools") { return nil }
            let architecture = row["architecture"] as? [String: Any]
            let modalities = architecture?["input_modalities"] as? [String] ?? []
            return CatalogModel(id: id, name: row["name"] as? String ?? id, readsImages: modalities.contains("image"))
        }.sorted {
            if $0.readsImages != $1.readsImages { return $0.readsImages }
            return $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
    }

    static func fetch(_ provider: ModelProvider, session suppliedSession: URLSession? = nil) async throws -> [CatalogModel] {
        let base = provider.baseURL.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: base + "/models"), let host = url.host,
              url.scheme == "https" || (url.scheme == "http" && ["localhost", "127.0.0.1", "::1"].contains(host)) else {
            throw BrowserToolError.actionFailed(String(localized: "模型服务地址需要使用 HTTPS"))
        }
        var request = URLRequest(url: url)
        request.timeoutInterval = 15
        let key = provider.requestKey(provider.needsKey ? ModelSettingsStore.secret(provider.keyAccount) : nil)
        if provider.format == .anthropic {
            request.setValue(key, forHTTPHeaderField: "x-api-key")
            request.setValue("2023-06-01", forHTTPHeaderField: "anthropic-version")
        } else if !key.isEmpty {
            request.setValue("Bearer " + key, forHTTPHeaderField: "Authorization")
        }
        let session = suppliedSession ?? URLSession(configuration: .ephemeral, delegate: BrowserModelRedirectGuard(), delegateQueue: nil)
        defer { session.invalidateAndCancel() }
        let (data, response) = try await session.data(for: request)
        try validateModelResponse(data, response: response)
        let models = try parse(data, kind: provider.kind)
        guard !models.isEmpty else {
            throw BrowserToolError.actionFailed(String(localized: "服务没有返回可用的模型，可以手动填写模型 ID"))
        }
        return models
    }

    static func check(_ provider: ModelProvider) async throws {
        let key = provider.requestKey(provider.needsKey ? ModelSettingsStore.secret(provider.keyAccount) : nil)
        if provider.needsKey && key.isEmpty {
            throw BrowserToolError.actionFailed(String(localized: "请先填写密钥"))
        }
        _ = try await BrowserModelClient().decide(
            goal: "Connection test with synthetic data only. Call browser_action with action done and explanation 连接正常.",
            page: nil, steps: [], models: [.init(format: provider.format.rawValue, baseURL: provider.baseURL, key: key, model: provider.model)])
    }
}

/// Sends a model request that forces one tool. Some models (Claude Fable 5.x)
/// refuse a forced `tool_choice` with a 400; retry those once with `auto`, the
/// instructions still ask for exactly one tool call.
func sendForcedToolRequest(_ session: URLSession, _ request: URLRequest, body: [String: Any], anthropic: Bool) async throws -> (Data, URLResponse) {
    var request = request
    request.httpBody = try JSONSerialization.data(withJSONObject: body)
    let (data, response) = try await session.data(for: request)
    guard (response as? HTTPURLResponse)?.statusCode == 400,
          String(decoding: data, as: UTF8.self).contains("tool_choice") else { return (data, response) }
    var relaxed = body
    relaxed["tool_choice"] = anthropic ? ["type": "auto"] as [String: Any] : "auto"
    request.httpBody = try JSONSerialization.data(withJSONObject: relaxed)
    return try await session.data(for: request)
}

/// Reads tool arguments the way a free model actually writes them: fenced in
/// ```json, wrapped in words, or as a call written into the reply text
/// (`<tool_call>{"name":…,"arguments":…}</tool_call>`), after magpie's
/// gateway/textcalls.go.
enum ToolArguments {
    /// The JSON object inside `data`; `data` itself when there is none.
    static func json(_ data: Data) -> Data {
        guard (try? JSONSerialization.jsonObject(with: data)) == nil,
              let object = firstObject(String(decoding: data, as: UTF8.self)) else { return data }
        return Data(object.utf8)
    }

    /// Non-empty trimmed text, or nil.
    static func text(_ value: String?) -> String? {
        let text = (value ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return text.isEmpty ? nil : text
    }

    /// The arguments of a call to `tool` written into `text`, if any: a
    /// `<tool_call>` block naming it, a `{"name","arguments"}` object, or the
    /// bare arguments object itself.
    static func writtenCall(_ text: String, tool: String) -> Data? {
        var body = text
        if let open = body.range(of: "<tool_call>") {
            body = String(body[open.upperBound...])
            if let close = body.range(of: "</tool_call>") { body = String(body[..<close.lowerBound]) }
        }
        guard let object = firstObject(body), let data = object.data(using: .utf8),
              let value = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return nil }
        if let name = value["name"] as? String {
            guard name == tool else { return nil }
            if let args = value["arguments"] as? String { return Data(args.utf8) }
            if let args = value["arguments"] ?? value["parameters"] { return try? JSONSerialization.data(withJSONObject: args) }
            return nil
        }
        return data
    }

    /// The first balanced `{…}` in `text`, braces inside strings ignored.
    static func firstObject(_ text: String) -> String? {
        guard let start = text.firstIndex(of: "{") else { return nil }
        var depth = 0, inString = false, escaped = false
        for index in text[start...].indices {
            let c = text[index]
            if inString {
                if escaped { escaped = false } else if c == "\\" { escaped = true } else if c == "\"" { inString = false }
                continue
            }
            switch c {
            case "\"": inString = true
            case "{": depth += 1
            case "}":
                depth -= 1
                if depth == 0 { return String(text[start...index]) }
            default: break
            }
        }
        return nil
    }
}

func validateModelResponse(_ data: Data, response: URLResponse) throws {
    guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
        let code = (response as? HTTPURLResponse)?.statusCode ?? 0
        throw BrowserToolError.actionFailed(String(localized: "模型服务请求失败（\(code)），请检查模型设置后重试"))
    }
}
