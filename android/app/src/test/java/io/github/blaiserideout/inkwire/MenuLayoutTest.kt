package io.github.blaiserideout.inkwire

import org.junit.Assert.assertTrue
import org.junit.Test

/** The menu closes only by a tap outside it, so there must always be room to tap. */
class MenuLayoutTest {
    /** Landscape screens, in pixels, at the densities Android may use for them. */
    private val screens = listOf(
        2200 to listOf(1.5f, 1.75f, 2f, 2.25f),  // Wacom MovinkPad 11 (2200x1440)
        2560 to listOf(1.5f, 2f, 2.5f),          // MovinkPad Pro 14 class (2560x1600)
        2960 to listOf(2f, 2.25f, 2.75f),        // Galaxy Tab S11 Ultra (2960x1848)
        2560 to listOf(2.5f, 3f),                // Galaxy Tab S11 at large display size
        1920 to listOf(1.5f, 2f),
        1280 to listOf(1f, 1.33f),
        800 to listOf(1f),                       // a small split-screen window
    )

    @Test fun roomToTapOutsideTheMenuOnEverySide() {
        for ((width, densities) in screens) for (d in densities) {
            val free = MenuLayout.freeEachSideDp(width, d)
            assertTrue("${width}px at ${d}x leaves only $free dp beside the menu", free >= MenuLayout.MIN_FREE_DP)
        }
    }

    @Test fun boxStaysWideEnoughToRead() {
        // ~1100 dp wide MovinkPad at 2x: the box should still hold a sentence per line.
        assertTrue(MenuLayout.boxWidthPx(2200, 2f) / 2f >= 600f)
    }
}
