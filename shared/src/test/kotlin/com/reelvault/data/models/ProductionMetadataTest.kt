// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

package com.reelvault.data.models

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ProductionMetadataTest {
    private val empty = VideoMetadata(
        id = "1", filename = "clip.mov", path = "/clip.mov", sizeBytes = 0, durationMs = 0,
        width = 0, height = 0, fps = 0.0, bitrate = 0, codecVideo = "", colorSpace = "",
        hdr = false, codecAudio = "", audioChannels = 0, audioSampleRate = 0, creationDate = 0,
        modificationDate = 0, indexedAt = 0,
    )

    @Test fun formatsIris() {
        assertEquals("f/2.8", empty.copy(irisFNumber = 2.8).irisLabel)
        assertEquals("f/4.0", empty.copy(irisFNumber = 4.0).irisLabel)
    }

    @Test fun hidesEmptyProductionGroup() {
        assertFalse(empty.hasProductionMetadata)
        val blank = empty.copy(productionScene = " ", productionTake = "\t", ndFilter = "\n", lutName = "  ")
        assertFalse(blank.hasProductionMetadata)
        for (iris in listOf(0.0, -2.8, Double.NaN, Double.POSITIVE_INFINITY)) {
            val invalid = empty.copy(irisFNumber = iris)
            assertNull(invalid.irisLabel)
            assertFalse(invalid.hasProductionMetadata)
        }
    }

    @Test fun reelAndShotEachShowTheProductionGroup() {
        val reel = empty.copy(productionReel = "A001")
        val shot = empty.copy(productionShot = "007B")
        assertTrue(reel.hasProductionMetadata)
        assertTrue(shot.hasProductionMetadata)
        assertEquals("A001", reel.productionReelLabel)
        assertEquals("007B", shot.productionShotLabel)

        val blank = empty.copy(productionReel = " ", productionShot = "\t")
        assertNull(blank.productionReelLabel)
        assertNull(blank.productionShotLabel)
        assertFalse(blank.hasProductionMetadata)
    }

    @Test fun showsProductionGroupForEachField() {
        val scene = empty.copy(productionScene = "012A")
        val take = empty.copy(productionTake = "003")
        val nd = empty.copy(ndFilter = "1/8")
        val iris = empty.copy(irisFNumber = 2.8)
        val lut = empty.copy(lutName = "Look.cube")
        assertEquals("012A", scene.productionSceneLabel)
        assertEquals("003", take.productionTakeLabel)
        assertEquals("1/8", nd.ndFilterLabel)
        assertEquals("Look.cube", lut.lutLabel)
        for (metadata in listOf(scene, take, nd, iris, lut)) {
            assertTrue(metadata.hasProductionMetadata)
        }
    }
}
