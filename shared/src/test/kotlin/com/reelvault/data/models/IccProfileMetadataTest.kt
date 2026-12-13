// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

package com.reelvault.data.models

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class IccProfileMetadataTest {
    @Test fun showsOnlyNonBlankIccProfileNames() {
        val metadata = VideoMetadata(
            id = "1", filename = "clip.mov", path = "/clip.mov", sizeBytes = 0, durationMs = 0,
            width = 0, height = 0, fps = 0.0, bitrate = 0, codecVideo = "", colorSpace = "",
            hdr = false, codecAudio = "", audioChannels = 0, audioSampleRate = 0, creationDate = 0,
            modificationDate = 0, indexedAt = 0,
        )
        assertNull(metadata.iccProfileLabel)
        assertNull(metadata.copy(iccProfileName = " \t").iccProfileLabel)
        assertEquals("Display P3", metadata.copy(iccProfileName = "Display P3").iccProfileLabel)
    }
}
