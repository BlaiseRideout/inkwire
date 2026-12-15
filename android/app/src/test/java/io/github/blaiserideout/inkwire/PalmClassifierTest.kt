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

    // ---------------- knuckles (raw touch) ----------------
    // Shapes from MovinkPad captures (2026-12-15): reports every ~11 ms, panel sizes 4..7 for
    // a fingertip, knuckle chains re-landing 3..9 mm on within 40 ms.

    private fun raw(p: KnuckleParams = KnuckleParams.forPanel("NVTCapacitiveTouchScreen")) =
        PalmClassifier().apply { knuckleActive = true; knuckle = p }

    /** Feeds a contact sampled every 11 ms along [pts] (x, y mm, panel size) and returns its final kind. */
    private fun PalmClassifier.contact(id: Int, t0: Long, pts: List<Triple<Float, Float, Int>>, liftAfter: Boolean = true): Kind {
        var k = Kind.PENDING
        pts.forEachIndexed { i, (x, y, m) -> k = update(id, t0 + 11L * i, 0.5f, 0f, false, false, x, y, 1f, m) }
        return if (liftAfter) lift(id, t0 + 11L * pts.size) else k
    }

    private fun still(x: Float, y: Float, n: Int, major: Int = 5) = List(n) { Triple(x, y, major) }

    @Test fun knucklesOffOutsideRawMode() {
        val c = PalmClassifier()
        c.update(1, 0, 9f, 8f, false, false, 10f, 10f, 1f, 1)
        assertEquals(Kind.FINGER, c.lift(1, 22))  // a 22 ms touch is still a tap
    }

    @Test fun shortFlickerIsDropped() {
        assertEquals(Kind.PALM, raw().contact(1, 0, still(50f, 50f, 3)))  // 33 ms
    }

    @Test fun quickTapStillTaps() {
        assertEquals(Kind.FINGER, raw().contact(1, 0, still(50f, 50f, 4)))  // 44 ms
    }

    @Test fun stillFingerIsFinger() {
        assertEquals(Kind.FINGER, raw().contact(1, 0, still(50f, 50f, 6), liftAfter = false))
    }

    @Test fun dragThatGrowsIsFinger() {
        // Fingertips flatten as they drag: only the size in the window counts.
        val pts = List(20) { Triple(50f + it * 2f, 50f, if (it < 4) 4 else 15) }
        assertEquals(Kind.FINGER, raw().contact(1, 0, pts, liftAfter = false))
    }

    @Test fun knuckleChainIsRejected() {
        val c = raw()
        c.contact(1, 0, still(50f, 50f, 4))  // first link looks like a tap
        // The panel picks the knuckle up again 5 mm on, 11 ms later, and holds it a while.
        assertEquals(Kind.PALM, c.contact(2, 55, still(45f, 50f, 10), liftAfter = false))
    }

    @Test fun doubleTapIsNotAChain() {
        val c = raw()
        assertEquals(Kind.FINGER, c.contact(1, 0, still(50f, 50f, 5)))
        assertEquals(Kind.FINGER, c.contact(2, 55 + 110, still(50.5f, 50f, 5)))
    }

    @Test fun oddSizesAreKnuckles() {
        val c = raw()
        assertEquals(Kind.PALM, c.contact(1, 0, still(50f, 50f, 6, major = 2), liftAfter = false))
        assertEquals(Kind.PALM, c.contact(2, 0, still(120f, 50f, 6, major = 12), liftAfter = false))
    }

    @Test fun sizeBandOffByDefaultForOtherPanels() {
        val c = raw(KnuckleParams.forPanel("some other touchscreen"))
        assertEquals(Kind.FINGER, c.contact(1, 0, still(50f, 50f, 6, major = 40), liftAfter = false))
    }

    @Test fun penLandingRejectsRestingHand() {
        val c = raw()
        c.contact(1, 0, still(50f, 50f, 6), liftAfter = false)  // a finger by now
        c.contact(2, -2000, still(120f, 50f, 6), liftAfter = false)  // held long before the pen
        assertEquals(listOf(1), c.penTouched(300))
        assertEquals(Kind.PALM, c.kind(1))
        assertEquals(Kind.FINGER, c.kind(2))
        // Stays rejected after the pen lifts.
        assertEquals(Kind.PALM, c.update(1, 900, 0.5f, 0f, false, false, 50f, 50f, 1f, 5))
    }

    @Test fun knuckleWindowHoldsContactsBack() {
        val c = raw()
        assertEquals(40L, c.windowFor(false))
        c.update(1, 0, 0.5f, 0f, false, false, 50f, 50f, 1f, 5)
        assertEquals(Kind.PENDING, c.tick(1, 30))
        assertEquals(Kind.FINGER, c.tick(1, 40))
    }

    @Test fun paramsRoundTrip() {
        val p = KnuckleParams(windowMs = 80, chainMm = 9f, enabled = false, majorMax = 8)
        val (q, err) = KnuckleParams.parse(p.format())
        assertEquals("", err)
        assertEquals(p, q)
        val (r, err2) = KnuckleParams.parse("window=50, bogus=1 minTap=x", KnuckleParams.forPanel("NVTCapacitiveTouchScreen"))
        assertEquals(50L, r.windowMs)
        assertEquals(7, r.majorMax)
        assertEquals("not understood: bogus=1 minTap=x", err2)
    }
}
