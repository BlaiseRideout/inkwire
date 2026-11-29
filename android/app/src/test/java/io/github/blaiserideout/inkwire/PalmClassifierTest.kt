package io.github.blaiserideout.inkwire

import io.github.blaiserideout.inkwire.PalmClassifier.Kind
import org.junit.Assert.assertEquals
import org.junit.Test

class PalmClassifierTest {
    @Test fun fingerBecomesFingerAfterWindow() {
        val c = PalmClassifier()
        assertEquals(Kind.PENDING, c.update(1, 0, 8f, 7f, false, false))
        assertEquals(Kind.FINGER, c.update(1, 30, 9f, 8f, false, false))
    }

    @Test fun systemPalmAlwaysWins() {
        val c = PalmClassifier()
        c.update(1, 0, 8f, 7f, false, false)
        c.update(1, 30, 8f, 7f, false, false)
        assertEquals(Kind.PALM, c.update(1, 40, 8f, 7f, true, false))
    }

    @Test fun growingPalmIsCaughtAndSticky() {
        val c = PalmClassifier()
        assertEquals(Kind.PENDING, c.update(1, 0, 10f, 8f, false, false))
        assertEquals(Kind.PALM, c.update(1, 15, 25f, 18f, false, false))
        // Pen lifts, palm stays and shrinks a little: still a palm.
        assertEquals(Kind.PALM, c.update(1, 500, 12f, 10f, false, false))
    }

    @Test fun edgeOfHandIsPalm() {
        val c = PalmClassifier()
        assertEquals(Kind.PALM, c.update(1, 0, 16f, 5f, false, false))
    }

    @Test fun penNearbyDoesNotBlockFingers() {
        val c = PalmClassifier()
        c.update(2, 0, 9f, 8f, false, true)
        assertEquals(Kind.FINGER, c.update(2, 60, 9f, 8f, false, true))
    }

    @Test fun disabledSizeCheckStillHonoursSystem() {
        val c = PalmClassifier(enabled = false)
        assertEquals(Kind.FINGER, c.update(1, 0, 30f, 25f, false, false))
        assertEquals(Kind.PALM, c.update(2, 0, 8f, 7f, true, false))
    }

    @Test fun stillFingerPromotedByTick() {
        val c = PalmClassifier()
        c.update(1, 0, 8f, 7f, false, false)
        assertEquals(Kind.PENDING, c.tick(1, 10))
        assertEquals(Kind.FINGER, c.tick(1, 25))
    }

    @Test fun unknownSizeIsFinger() {
        val c = PalmClassifier()
        c.update(1, 0, 0f, 0f, false, false)
        assertEquals(Kind.FINGER, c.update(1, 30, 0f, 0f, false, false))
    }
}
