package io.github.blaiserideout.inkwire

/**
 * Finds touchscreens in the output of `getevent -p` (run as the shell user, which may read
 * /dev/input) and reads their axis ranges. Pure Kotlin so it can be unit tested on the JVM.
 */
object EvdevInfo {
    const val EV_SYN = 0
    const val EV_KEY = 1
    const val EV_REL = 2
    const val EV_ABS = 3
    const val REL_X = 0x00
    const val REL_Y = 0x01
    const val KEY_A = 30
    const val BUS_USB = 0x03
    const val BUS_BLUETOOTH = 0x05
    const val ABS_X = 0x00
    const val ABS_Y = 0x01
    const val ABS_PRESSURE = 0x18
    const val ABS_TILT_X = 0x1a
    const val ABS_TILT_Y = 0x1b
    const val BTN_TOOL_RUBBER = 0x141
    const val BTN_TOUCH = 0x14a
    const val SYN_REPORT = 0
    const val SYN_DROPPED = 3
    const val ABS_MT_SLOT = 0x2f
    const val ABS_MT_TOUCH_MAJOR = 0x30
    const val ABS_MT_TOUCH_MINOR = 0x31
    const val ABS_MT_POSITION_X = 0x35
    const val ABS_MT_POSITION_Y = 0x36
    const val ABS_MT_TOOL_TYPE = 0x37
    const val ABS_MT_TRACKING_ID = 0x39
    const val ABS_MT_PRESSURE = 0x3a
    const val BTN_TOOL_PEN = 0x140
    const val BTN_STYLUS = 0x14b
    const val MT_TOOL_PALM = 2

    data class Abs(val min: Int, val max: Int, val resolution: Int)

    data class Device(
        val path: String,
        val name: String,
        val keys: Set<Int>,
        val abs: Map<Int, Abs>,
        val direct: Boolean,
        val rels: Set<Int> = emptySet(),
        /** BUS_* from the `bus:` line, -1 if absent. */
        val bus: Int = -1,
    ) {
        /**
         * A keyboard or mouse (keyboard keys, or relative X/Y), not the tablet's pen or
         * touchscreen and not a game controller. Which bus it is on is checked separately.
         */
        val isKeyboardOrMouse: Boolean
            get() = !isPen && !isTouchscreen && keys.none { it in 0x120..0x13f } &&
                (KEY_A in keys || (REL_X in rels && REL_Y in rels))

        /** A multitouch touchscreen (slots, positions) that isn't the pen digitizer. */
        val isTouchscreen: Boolean
            get() = ABS_MT_SLOT in abs && ABS_MT_POSITION_X in abs && ABS_MT_POSITION_Y in abs &&
                BTN_TOOL_PEN !in keys && BTN_STYLUS !in keys && (direct || ABS_MT_TRACKING_ID in abs)

        /** The pen digitizer: absolute X/Y with a pen tool. */
        val isPen: Boolean
            get() = ABS_X in abs && ABS_Y in abs && (BTN_TOOL_PEN in keys || BTN_STYLUS in keys) &&
                ABS_MT_SLOT !in abs

        /** Pen ranges sent to the app: see [PenAxes]. */
        fun penAxes(): PenAxes {
            fun a(code: Int) = abs[code] ?: Abs(0, 0, 0)
            return PenAxes(a(ABS_X), a(ABS_Y), a(ABS_PRESSURE), a(ABS_TILT_X), a(ABS_TILT_Y))
        }

        /** Ranges sent to the app: see [TouchAxes]. */
        fun axes(): TouchAxes {
            fun a(code: Int) = abs[code] ?: Abs(0, 0, 0)
            return TouchAxes(
                a(ABS_MT_POSITION_X), a(ABS_MT_POSITION_Y), a(ABS_MT_TOUCH_MAJOR),
                a(ABS_MT_PRESSURE), (abs[ABS_MT_SLOT]?.max ?: 9) + 1,
            )
        }
    }

    data class TouchAxes(val x: Abs, val y: Abs, val major: Abs, val pressure: Abs, val slots: Int) {
        fun pack(): IntArray = intArrayOf(
            x.min, x.max, x.resolution, y.min, y.max, y.resolution,
            major.min, major.max, major.resolution, pressure.min, pressure.max, slots,
        )

        companion object {
            fun unpack(a: IntArray): TouchAxes? {
                if (a.size < 12) return null
                return TouchAxes(
                    Abs(a[0], a[1], a[2]), Abs(a[3], a[4], a[5]), Abs(a[6], a[7], a[8]),
                    Abs(a[9], a[10], 0), a[11],
                )
            }
        }
    }

    /** The pen digitizer's ranges in device units. Tilt resolution is units per radian (0 = degrees). */
    data class PenAxes(val x: Abs, val y: Abs, val pressure: Abs, val tiltX: Abs, val tiltY: Abs) {
        fun pack(): IntArray = intArrayOf(
            x.min, x.max, x.resolution, y.min, y.max, y.resolution, pressure.min, pressure.max,
            tiltX.min, tiltX.max, tiltX.resolution, tiltY.min, tiltY.max, tiltY.resolution,
        )

        /** A tilt axis value in radians (Linux: resolution in units per radian; none = degrees). */
        fun tiltRad(axis: Abs, value: Int): Double =
            if (axis.resolution > 0) value.toDouble() / axis.resolution else Math.toRadians(value.toDouble())

        val hasTilt: Boolean get() = tiltX.max > tiltX.min && tiltY.max > tiltY.min

        companion object {
            fun unpack(a: IntArray): PenAxes? {
                if (a.size < 14) return null
                return PenAxes(
                    Abs(a[0], a[1], a[2]), Abs(a[3], a[4], a[5]), Abs(a[6], a[7], 0),
                    Abs(a[8], a[9], a[10]), Abs(a[11], a[12], a[13]),
                )
            }
        }
    }

    private val addDevice = Regex("""^add device \d+:\s*(\S+)""")
    private val busLine = Regex("""^\s*bus:\s*([0-9a-fA-F]{4})\s*$""")
    private val name = Regex("""^\s*name:\s*"(.*)"""")
    private val section = Regex("""^\s*([A-Z]+)\s*\(([0-9a-fA-F]{4})\):\s*(.*)$""")
    private val absLine = Regex(
        """([0-9a-fA-F]{4})\s*:\s*value -?\d+, min (-?\d+), max (-?\d+), fuzz -?\d+, flat -?\d+(?:, resolution (-?\d+))?"""
    )
    private val code = Regex("""\b([0-9a-fA-F]{4})\b""")

    /** Parses `getevent -p` (numeric codes, without -l). */
    fun parse(text: String): List<Device> {
        val out = ArrayList<Device>()
        var path: String? = null
        var devName = ""
        var keys = HashSet<Int>()
        var abs = HashMap<Int, Abs>()
        var direct = false
        var rels = HashSet<Int>()
        var bus = -1
        var sectionType = -1  // event type of the current "events:" section
        var inProps = false
        fun flush() {
            path?.let { out += Device(it, devName, keys, abs, direct, rels, bus) }
        }
        for (line in text.lineSequence()) {
            val add = addDevice.find(line)
            if (add != null) {
                flush()
                path = add.groupValues[1]
                devName = ""
                keys = HashSet(); abs = HashMap(); direct = false; rels = HashSet(); bus = -1
                sectionType = -1; inProps = false
                continue
            }
            if (path == null) continue
            val b = busLine.find(line)
            if (b != null) {
                if (sectionType == -1 && !inProps) bus = b.groupValues[1].toInt(16)
                continue
            }
            val n = name.find(line)
            if (n != null) {
                devName = n.groupValues[1]
                continue
            }
            if (line.trim() == "input props:") {
                inProps = true
                sectionType = -1
                continue
            }
            if (inProps) {
                if (line.contains("INPUT_PROP_DIRECT")) direct = true
                continue
            }
            val sec = section.find(line)
            val rest = if (sec != null) {
                sectionType = sec.groupValues[2].toInt(16)
                sec.groupValues[3]
            } else line
            when (sectionType) {
                EV_KEY -> code.findAll(rest).forEach { keys += it.groupValues[1].toInt(16) }
                EV_REL -> code.findAll(rest).forEach { rels += it.groupValues[1].toInt(16) }
                EV_ABS -> absLine.find(rest)?.let {
                    abs[it.groupValues[1].toInt(16)] = Abs(
                        it.groupValues[2].toInt(), it.groupValues[3].toInt(),
                        it.groupValues[4].ifEmpty { "0" }.toInt(),
                    )
                }
            }
        }
        flush()
        return out
    }
}

/** Layout of [IRawTouchListener.onPen]'s sample array. */
object RawPenFrame {
    const val INTS = 8
    const val X = 0
    const val Y = 1
    const val PRESSURE = 2
    const val TOUCHING = 3
    const val IN_RANGE = 4
    const val TILT_X = 5
    const val TILT_Y = 6
    const val ERASER = 7
}

/** Layout of [IRawTouchListener.onFrame]'s contact array. */
object RawTouchFrame {
    const val INTS_PER_CONTACT = 8
    const val ID = 0
    const val DOWN = 1
    const val X = 2
    const val Y = 3
    const val MAJOR = 4
    const val MINOR = 5
    const val PRESSURE = 6
    const val TOOL = 7
}
