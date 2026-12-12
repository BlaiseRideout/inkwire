package io.github.blaiserideout.inkwire

import org.junit.Assert.assertEquals
import org.junit.Test

class EvdevTranslatorTest {
    private val keys = ArrayList<Pair<Int, Boolean>>()
    private val mice = ArrayList<List<Number>>()
    private val t = EvdevTranslator(
        { _, code, pressed -> keys += code to pressed },
        { _, b, dx, dy, v, h -> mice += listOf(b, dx, dy, v, h) },
    )
    private val KEY = EvdevTranslator.EV_KEY
    private val REL = EvdevTranslator.EV_REL

    @Test fun keysWithoutRepeats() {
        t.report(1, 0, intArrayOf(KEY, 125, 1))  // KEY_LEFTMETA
        t.report(1, 0, intArrayOf(KEY, 125, 2))  // autorepeat
        t.report(1, 0, intArrayOf(KEY, 30, 1, KEY, 30, 0))
        t.report(1, 0, intArrayOf(KEY, 125, 0))
        assertEquals(listOf(125 to true, 30 to true, 30 to false, 125 to false), keys)
        assertEquals(0, mice.size)
    }

    @Test fun releasesWhatAGoneDeviceHeld() {
        t.report(1, 0, intArrayOf(KEY, 29, 1, KEY, 56, 1))  // Ctrl, Alt
        t.report(2, 0, intArrayOf(KEY, EvdevTranslator.BTN_LEFT, 1))
        keys.clear(); mice.clear()
        t.remove(1, 0)
        assertEquals(listOf(56 to false, 29 to false), keys)
        assertEquals(0, mice.size)
        t.remove(2, 0)
        assertEquals(listOf(listOf(0, 0f, 0f, 0f, 0f)), mice)
    }

    @Test fun mouseMotionButtonsAndHiResWheel() {
        t.report(3, 0, intArrayOf(REL, 0, 5, REL, 1, -2, KEY, EvdevTranslator.BTN_RIGHT, 1))
        // A hi-res wheel: the plain notch in the same report is not added on top.
        t.report(3, 0, intArrayOf(REL, EvdevTranslator.REL_WHEEL_HI_RES, 60))
        t.report(3, 0, intArrayOf(REL, EvdevTranslator.REL_WHEEL, 1, REL, EvdevTranslator.REL_WHEEL_HI_RES, 60))
        // A wheel without hi-res: notches.
        t.report(4, 0, intArrayOf(REL, EvdevTranslator.REL_HWHEEL, -1))
        assertEquals(
            listOf(
                listOf(Proto.MOUSE_RIGHT, 5f, -2f, 0f, 0f),
                listOf(Proto.MOUSE_RIGHT, 0f, 0f, 0.5f, 0f),
                listOf(Proto.MOUSE_RIGHT, 0f, 0f, 0.5f, 0f),
                listOf(Proto.MOUSE_RIGHT, 0f, 0f, 0f, -1f),
            ),
            mice,
        )
        assertEquals(0, keys.size)
    }
}
