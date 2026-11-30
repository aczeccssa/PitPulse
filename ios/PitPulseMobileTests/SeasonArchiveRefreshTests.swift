import XCTest
@testable import PitPulseMobile

final class SeasonArchiveRefreshTests: XCTestCase {
    func testMissingArchiveAlwaysNeedsRefresh() {
        XCTAssertTrue(MobileModel.seasonArchiveNeedsRefresh(loadedAt: nil))
    }

    func testArchiveLoadedWithinMaximumAgeIsReused() {
        let now = Date()
        XCTAssertFalse(MobileModel.seasonArchiveNeedsRefresh(
            loadedAt: now.addingTimeInterval(-MobileModel.seasonArchiveMaximumAge + 1),
            now: now
        ))
    }

    func testArchiveOlderThanMaximumAgeIsRefreshed() {
        let now = Date()
        XCTAssertTrue(MobileModel.seasonArchiveNeedsRefresh(
            loadedAt: now.addingTimeInterval(-MobileModel.seasonArchiveMaximumAge),
            now: now
        ))
    }
}
