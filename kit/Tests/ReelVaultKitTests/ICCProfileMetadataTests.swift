// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

import XCTest
@testable import ReelVaultKit

final class ICCProfileMetadataTests: XCTestCase {
    func testShowsOnlyNonBlankICCProfileNamesFromTheMetadataResponse() {
        var proto = Reelvault_VideoMetadata()
        XCTAssertNil(VideoRepository.makeMetadata(proto).iccProfileLabel)

        proto.iccProfileName = " \t"
        XCTAssertNil(VideoRepository.makeMetadata(proto).iccProfileLabel)

        proto.iccProfileName = "Display P3"
        XCTAssertEqual(VideoRepository.makeMetadata(proto).iccProfileLabel, "Display P3")
    }
}
