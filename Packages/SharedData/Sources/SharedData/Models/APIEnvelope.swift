import Foundation

public struct APIEnvelope<Value: Codable & Sendable>: Codable, Sendable {
    public let data: Value
    public let meta: ResponseMeta

    public init(data: Value, meta: ResponseMeta) {
        self.data = data
        self.meta = meta
    }
}

public enum ManualRefreshTarget: String, Codable, Sendable {
    case calendar, results, standings
}

public struct RefreshRequest: Codable, Sendable {
    public let season: Int
    public let target: ManualRefreshTarget
    public let sessionId: String?
}

public enum DataRefreshStatus: String, Codable, Sendable {
    case queued, inProgress, completed, partial, failed, rateLimited

    public var isTerminal: Bool {
        switch self {
        case .queued, .inProgress: return false
        case .completed, .partial, .failed, .rateLimited: return true
        }
    }
}

/// Pollable view of a manual refresh job. `202 Accepted` answers and
/// `GET /api/v1/refresh/{jobId}` share this body.
public struct RefreshJobStatus: Codable, Equatable, Sendable {
    public let jobId: String
    public let target: ManualRefreshTarget
    public let season: Int
    public let sessionId: String?
    public let status: DataRefreshStatus
    public let updatedAt: String?
    public let retryAfter: String?
    public let statusUrl: String

    public var event: DataRefreshEvent {
        DataRefreshEvent(
            target: target,
            season: season,
            sessionId: sessionId,
            status: status,
            updatedAt: updatedAt ?? "",
            retryAfter: retryAfter
        )
    }
}

public struct DataRefreshEvent: Codable, Equatable, Sendable {
    public let target: ManualRefreshTarget
    public let season: Int
    public let sessionId: String?
    public let status: DataRefreshStatus
    public let updatedAt: String
    public let retryAfter: String?
}
