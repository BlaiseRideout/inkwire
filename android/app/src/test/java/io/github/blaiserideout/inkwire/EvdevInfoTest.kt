package io.github.blaiserideout.inkwire

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class EvdevInfoTest {
    // Trimmed `getevent -p` output: a pen digitizer and a touchscreen.
    private val sample = """
add device 1: /dev/input/event4
  bus:      0018
  vendor    056a
  product   0000
  version   0000
  name:     "Wacom I2C Digitizer"
  location: ""
  id:       ""
  version:  1.0.1
  events:
    KEY (0001): 0140  0141  014a  014b  014c
    ABS (0003): 0000  : value 0, min 0, max 22000, fuzz 0, flat 0, resolution 100
                0001  : value 0, min 0, max 14400, fuzz 0, flat 0, resolution 100
                0018  : value 0, min 0, max 8191, fuzz 0, flat 0, resolution 0
  input props:
    INPUT_PROP_DIRECT
add device 2: /dev/input/event7
  bus:      0018
  name:     "wacom_touch"
  events:
    KEY (0001): 014a
    ABS (0003): 002f  : value 0, min 0, max 9, fuzz 0, flat 0, resolution 0
                0030  : value 0, min 0, max 255, fuzz 0, flat 0, resolution 0
                0035  : value 0, min 0, max 2199, fuzz 0, flat 0, resolution 10
                0036  : value 0, min 0, max 1439, fuzz 0, flat 0, resolution 10
                0039  : value 0, min 0, max 65535, fuzz 0, flat 0, resolution 0
  input props:
    INPUT_PROP_DIRECT
add device 3: /dev/input/event2
  name:     "gpio-keys"
  events:
    KEY (0001): 0072  0073  0074
  input props:
    <none>
""".trimIndent()

    @Test
    fun findsTheTouchscreenNotThePen() {
        val devs = EvdevInfo.parse(sample)
        assertEquals(3, devs.size)
        val touch = devs.filter { it.isTouchscreen }
        assertEquals(listOf("/dev/input/event7"), touch.map { it.path })
        assertEquals("wacom_touch", touch[0].name)
        assertTrue(touch[0].direct)
        assertFalse(devs[0].isTouchscreen)
    }

    @Test
    fun readsAxisRanges() {
        val a = EvdevInfo.parse(sample).first { it.isTouchscreen }.axes()
        assertEquals(EvdevInfo.Abs(0, 2199, 10), a.x)
        assertEquals(EvdevInfo.Abs(0, 1439, 10), a.y)
        assertEquals(255, a.major.max)
        assertEquals(10, a.slots)
        assertEquals(a, EvdevInfo.TouchAxes.unpack(a.pack())?.let { it.copy(pressure = a.pressure) })
    }

    @Test fun findsThePenDigitizer() {
        val devs = EvdevInfo.parse(sample)
        val pen = devs.single { it.isPen }
        assertEquals("/dev/input/event4", pen.path)
        val a = pen.penAxes()
        assertEquals(22000, a.x.max)
        assertEquals(8191, a.pressure.max)
        assertFalse(a.hasTilt)
        assertEquals(a, EvdevInfo.PenAxes.unpack(a.pack()))
        assertFalse(devs.single { it.name == "wacom_touch" }.isPen)
    }

    @Test fun findsBluetoothKeyboardAndMouse() {
        val text = """
add device 1: /dev/input/event9
  bus:      0005
  vendor    046d
  name:     "Keyboard K380"
  events:
    KEY (0001): 0001  0002  001e  001f  007d
    MSC (0004): 0004
    LED (0011): 0000  0001
  input props:
    <none>
add device 2: /dev/input/event10
  bus:      0005
  name:     "MX Master 3"
  events:
    KEY (0001): 0110  0111  0112  0113  0114
    REL (0002): 0000  0001  0006  0008  000b  000c
  input props:
    <none>
add device 3: /dev/input/event11
  bus:      0005
  name:     "Xbox Wireless Controller"
  events:
    KEY (0001): 001e  0130  0131
    ABS (0003): 0000  : value 0, min 0, max 65535, fuzz 0, flat 0, resolution 0
  input props:
    <none>
""".trimIndent()
        val devs = EvdevInfo.parse(text)
        assertEquals(listOf(5, 5, 5), devs.map { it.bus })
        assertEquals(listOf(true, true, false), devs.map { it.isKeyboardOrMouse })
        assertTrue(EvdevInfo.REL_X in devs[1].rels)
        // The tablet's own buttons and digitizers are never taken.
        assertFalse(EvdevInfo.parse(sample).any { it.isKeyboardOrMouse })
        assertEquals(0x18, EvdevInfo.parse(sample)[0].bus)
    }
}
