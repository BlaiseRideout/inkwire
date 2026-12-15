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

    private fun raw() = PalmClassifier().apply { knuckleActive = true }

    /** Feeds a contact sampled every 8 ms along [pts] (x, y in mm) and returns its final kind. */
    private fun PalmClassifier.contact(id: Int, t0: Long, pts: List<Pair<Float, Float>>, liftAfter: Boolean = true): Kind {
        var k = Kind.PENDING
        pts.forEachIndexed { i, (x, y) -> k = update(id, t0 + 8L * i, 9f, 8f, false, false, x, y) }
        return if (liftAfter) lift(id, t0 + 8L * pts.size) else k
    }

    private fun still(x: Float, y: Float, n: Int) = List(n) { x to y }

    @Test fun knucklesOffOutsideRawMode() {
        val c = PalmClassifier()
        c.update(1, 0, 9f, 8f, false, false, 10f, 10f)
        assertEquals(Kind.FINGER, c.lift(1, 10))  // a 10 ms touch is still a tap
    }

    @Test fun shortFlickerIsDropped() {
        val c = raw()
        assertEquals(Kind.PALM, c.contact(1, 0, still(50f, 50f, 2)))
    }

    @Test fun quickTapStillTaps() {
        val c = raw()
        assertEquals(Kind.FINGER, c.contact(1, 0, still(50f, 50f, 6)))
    }

    @Test fun stillFingerIsFinger() {
        val c = raw()
        assertEquals(Kind.FINGER, c.contact(1, 0, still(50f, 50f, 12), liftAfter = false))
    }

    @Test fun dragIsFinger() {
        val c = raw()
        assertEquals(Kind.FINGER, c.contact(1, 0, List(12) { 50f + it * 1.5f to 50f }, liftAfter = false))
    }

    @Test fun jitteryContactIsKnuckle() {
        val c = raw()
        val jitter = List(10) { (if (it % 2 == 0) 50f else 50.8f) to (if (it % 3 == 0) 40f else 40.6f) }
        assertEquals(Kind.PALM, c.contact(1, 0, jitter, liftAfter = false))
    }

    @Test fun flickeringSpotBecomesRestZone() {
        val c = raw()
        c.contact(1, 0, still(50f, 50f, 2))
        c.contact(2, 40, still(51f, 50f, 2))
        // A steady contact landing on the same spot is rejected too…
        assertEquals(Kind.PALM, c.contact(3, 80, still(52f, 51f, 12), liftAfter = false))
        // …but a finger elsewhere isn't.
        assertEquals(Kind.FINGER, c.contact(4, 100, still(120f, 60f, 12), liftAfter = false))
    }

    @Test fun restZoneExpires() {
        val c = raw()
        c.contact(1, 0, still(50f, 50f, 2))
        c.contact(2, 40, still(51f, 50f, 2))
        assertEquals(Kind.FINGER, c.contact(3, 2000, still(50f, 50f, 12), liftAfter = false))
    }

    @Test fun twoFingerTapIsNotKnuckles() {
        val c = raw()
        c.update(1, 0, 9f, 8f, false, false, 50f, 50f)
        c.update(2, 4, 9f, 8f, false, false, 70f, 52f)
        for (t in 8L..80L step 8) {
            c.update(1, t, 9f, 8f, false, false, 50f + (t % 16) / 80f, 50f)
            c.update(2, t + 4, 9f, 8f, false, false, 70f, 52f)
        }
        assertEquals(Kind.FINGER, c.lift(1, 100))
        assertEquals(Kind.FINGER, c.lift(2, 100))
    }

    @Test fun weakPressureCheck() {
        val c = raw().apply { knuckle = KnuckleParams(weakPressure = 0.2f) }
        for (t in 0L..70L step 8) c.update(1, t, 9f, 8f, false, false, 50f, 50f, 0.1f)
        assertEquals(Kind.PALM, c.kind(1))
        for (t in 0L..70L step 8) c.update(2, t, 9f, 8f, false, false, 90f, 50f, 0.5f)
        assertEquals(Kind.FINGER, c.kind(2))
    }

    @Test fun knuckleWindowHoldsContactsBack() {
        val c = raw()
        assertEquals(60L, c.windowFor(false))
        c.update(1, 0, 9f, 8f, false, false, 50f, 50f)
        assertEquals(Kind.PENDING, c.tick(1, 30))
        assertEquals(Kind.FINGER, c.tick(1, 60))
    }

    @Test fun paramsRoundTrip() {
        val p = KnuckleParams(windowMs = 80, jitterPathMm = 3f, enabled = false, zoneHits = 3)
        val (q, err) = KnuckleParams.parse(p.format())
        assertEquals("", err)
        assertEquals(p, q)
        val (r, err2) = KnuckleParams.parse("window=40, bogus=1 minTap=x")
        assertEquals(40L, r.windowMs)
        assertEquals("not understood: bogus=1 minTap=x", err2)
    }
}
