package io.github.blaiserideout.inkwire

import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Size of the menu box. The session menu has no close button: a tap outside the box closes
 * it. So the box never spans the screen, whatever its settings say: it is at most
 * [MAX_FRACTION] of the screen's width and [MAX_WIDTH_DP] wide, which leaves at least
 * [MIN_FREE_DP] free on its left and right on any tablet the app runs on (MenuLayoutTest).
 */
object MenuLayout {
    const val MAX_FRACTION = 0.6f
    const val MAX_WIDTH_DP = 760f
    /** Free space on each side of the box: comfortably more than a finger. */
    const val MIN_FREE_DP = 96f

    /** Box width in pixels for a screen (or window) [screenWidthPx] wide at [density]. */
    fun boxWidthPx(screenWidthPx: Int, density: Float): Int =
        min(screenWidthPx * MAX_FRACTION, MAX_WIDTH_DP * density).roundToInt()

    /** Free space left and right of a centred box, in dp. */
    fun freeEachSideDp(screenWidthPx: Int, density: Float): Float =
        (screenWidthPx - boxWidthPx(screenWidthPx, density)) / 2f / density
}
