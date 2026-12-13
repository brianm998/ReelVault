// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

import XCTest
@testable import ReelVaultKit

final class ProductionMetadataTests: XCTestCase {
    func testFormatsIris() {
        XCTAssertEqual(ProductionMetadata(irisFNumber: 2.8).irisLabel, "f/2.8")
        XCTAssertEqual(ProductionMetadata(irisFNumber: 4).irisLabel, "f/4.0")
    }

    func testHidesEmptyProductionGroup() {
        XCTAssertFalse(ProductionMetadata().hasValues)
        XCTAssertFalse(ProductionMetadata(scene: " ", take: "\t", ndFilter: "\n", lutName: "  ").hasValues)
        for iris in [0, -2.8, Double.nan, Double.infinity] {
            let metadata = ProductionMetadata(irisFNumber: iris)
            XCTAssertNil(metadata.irisLabel)
            XCTAssertFalse(metadata.hasValues)
        }
    }

    func testReelAndShotEachShowTheProductionGroup() {
        let reel = ProductionMetadata(reel: "A001")
        let shot = ProductionMetadata(shot: "007B")
        XCTAssertTrue(reel.hasValues)
        XCTAssertTrue(shot.hasValues)
        XCTAssertEqual(reel.reel, "A001")
        XCTAssertEqual(shot.shot, "007B")

        let blank = ProductionMetadata(reel: " ", shot: "\t")
        XCTAssertNil(blank.reel)
        XCTAssertNil(blank.shot)
        XCTAssertFalse(blank.hasValues)
    }

    func testShowsProductionGroupForEachField() {
        for metadata in [
            ProductionMetadata(scene: "012A"),
            ProductionMetadata(take: "003"),
            ProductionMetadata(ndFilter: "1/8"),
            ProductionMetadata(irisFNumber: 2.8),
            ProductionMetadata(lutName: "Look.cube"),
        ] {
            XCTAssertTrue(metadata.hasValues)
        }
    }

    func testMapsProductionFieldsFromMetadataResponse() {
        var proto = Reelvault_VideoMetadata()
        XCTAssertFalse(VideoRepository.makeMetadata(proto).production.hasValues)

        proto.productionReel = "A001"
        proto.productionScene = "012A"
        proto.productionShot = "007B"
        proto.productionTake = "003"
        proto.ndFilter = "1/8"
        proto.irisFNumber = 2.8
        proto.lutName = "Look.cube"
        let production = VideoRepository.makeMetadata(proto).production

        XCTAssertTrue(production.hasValues)
        XCTAssertEqual(production.reel, "A001")
        XCTAssertEqual(production.scene, "012A")
        XCTAssertEqual(production.shot, "007B")
        XCTAssertEqual(production.take, "003")
        XCTAssertEqual(production.ndFilter, "1/8")
        XCTAssertEqual(production.irisLabel, "f/2.8")
        XCTAssertEqual(production.lutName, "Look.cube")
    }
}
