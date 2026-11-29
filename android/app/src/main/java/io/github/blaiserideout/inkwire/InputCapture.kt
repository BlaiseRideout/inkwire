package io.github.blaiserideout.inkwire

import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.atan
import kotlin.math.cos
import kotlin.math.min
import kotlin.math.sin
import kotlin.math.tan

/**
 * Turns Android MotionEvents into PEN / TOUCH / KEY messages (PROTOCOL.md §7).
 *
 * - Every historical (batched) sample is sent as its own message with its own timestamp.
 * - Pen and fingers are separate message types. Fingers go out as raw multitouch and the
 *   host replays them as a touchscreen, so the app (e.g. Clip Studio Paint) maps gestures
 *   itself. The tablet never turns gestures into shortcuts.
 * - Pen side switches are sent as live state bits on every PEN sample, so the host sees
 *   press and release edges (hold-to-erase).
 * - Palm rejection is per contact (see [PalmClassifier]): the tablet's own rejection
 *   (TOOL_TYPE_PALM, FLAG_CANCELED, ACTION_CANCEL) first, then a loose size/shape fallback.
 *   Palms are never sent; a contact already sent as a finger that turns out to be a palm is
 *   sent once as state 2 (cancelled). Pen proximity never blocks fingers.
 */
class InputCapture(private val bridge: NativeBridge) {
    // Mapping from view pixels to stream pixels (letterboxed, same rule as the compositor).
    @Volatile var streamWidth = 0
    @Volatile var streamHeight = 0
    @Volatile var viewWidth = 0
    @Volatile var viewHeight = 0
    /** Pixels per millimetre on the panel, for the palm size check. */
    @Volatile var pxPerMm = 0f
    val palm = PalmClassifier()
    /** Four fingers held still for 1.2 s: opens the session menu (hard to hit while drawing). */
    var onFourFingerHold: (() -> Unit)? = null

    private val buf: ByteBuffer = ByteBuffer.allocateDirect(12 + 16 * 20).order(ByteOrder.LITTLE_ENDIAN)
    private val handler = Handler(Looper.getMainLooper())

    private var penInRange = false
    private var penTouching = false
    private var penTool = Proto.PEN_TOOL_PEN
    private var penKeyButtons = 0  // side switches reported as key events (KEYCODE_STYLUS_BUTTON_*)
    private var lastPenButtonState = -1
    private var lastPen = FloatArray(5)  // x, y, tiltX, tiltY, distance
    private val activeFingers = HashSet<Int>()  // contacts the host currently has down
    private val lastSample = HashMap<Int, FloatArray>()  // id -> view x, y, pressure, major
    private val promotePending = Runnable { promotePendingContacts() }

    // Four-finger hold detection.
    private val holdStart = HashMap<Int, Pair<Float, Float>>()
    private var suppressFingers = false  // after a hold fired, until all fingers lift
    private val holdFired = Runnable {
        holdStart.clear()
        cancelFingers(nowUs())  // host sees the touches cancelled, so no gesture fires
        suppressFingers = true
        onFourFingerHold?.invoke()
    }

    // Android sends HOVER_EXIT right before ACTION_DOWN when the pen touches. Delay the
    // "out of range" message briefly and cancel it if the pen comes back.
    private val penOutOfRange = Runnable {
        if (!penTouching) {
            penInRange = false
            sendPen(nowUs(), Proto.PEN_TOOL_NONE, 0, lastPen[0], lastPen[1], 0f, 0f, 0f, -1f)
        }
    }

    private fun scale(): Float {
        if (streamWidth == 0 || viewWidth == 0) return 1f
        return min(viewWidth.toFloat() / streamWidth, viewHeight.toFloat() / streamHeight)
    }
    private fun mapX(x: Float): Float {
        val s = scale()
        return (x - (viewWidth - streamWidth * s) / 2f) / s
    }
    private fun mapY(y: Float): Float {
        val s = scale()
        return (y - (viewHeight - streamHeight * s) / 2f) / s
    }

    fun onMotionEvent(ev: MotionEvent): Boolean {
        var penIndex = -1
        var hasFinger = false
        for (i in 0 until ev.pointerCount) {
            when (ev.getToolType(i)) {
                MotionEvent.TOOL_TYPE_STYLUS, MotionEvent.TOOL_TYPE_ERASER -> penIndex = i
                MotionEvent.TOOL_TYPE_FINGER, MotionEvent.TOOL_TYPE_UNKNOWN, TOOL_TYPE_PALM -> hasFinger = true
            }
        }
        if (penIndex >= 0) handlePen(ev, penIndex)
        if (hasFinger) handleTouch(ev)
        return penIndex >= 0 || hasFinger
    }

    // ---------------- pen ----------------

    private fun handlePen(ev: MotionEvent, i: Int) {
        handler.removeCallbacks(penOutOfRange)
        penTool = if (ev.getToolType(i) == MotionEvent.TOOL_TYPE_ERASER) Proto.PEN_TOOL_ERASER else Proto.PEN_TOOL_PEN
        val action = ev.actionMasked
        val isPenAction = ev.actionIndex == i
        when (action) {
            MotionEvent.ACTION_DOWN -> penTouching = true
            MotionEvent.ACTION_POINTER_DOWN -> if (isPenAction) penTouching = true
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> penTouching = false
            MotionEvent.ACTION_POINTER_UP -> if (isPenAction) penTouching = false
        }
        if (action == MotionEvent.ACTION_HOVER_EXIT) {
            handler.postDelayed(penOutOfRange, 40)
            return
        }
        penInRange = true
        if (ev.buttonState != lastPenButtonState) {
            Log.d(TAG, "pen buttonState=0x${Integer.toHexString(ev.buttonState)}")
            lastPenButtonState = ev.buttonState
        }
        val buttons = Proto.PEN_IN_RANGE or (if (penTouching) Proto.PEN_TOUCHING else 0) or penButtons(ev.buttonState)
        val distRange = ev.device?.getMotionRange(MotionEvent.AXIS_DISTANCE, ev.source)
        for (h in 0 until ev.historySize) {
            emitPen(
                historicalTimeUs(ev, h), buttons,
                ev.getHistoricalX(i, h), ev.getHistoricalY(i, h), ev.getHistoricalPressure(i, h),
                ev.getHistoricalAxisValue(MotionEvent.AXIS_TILT, i, h),
                ev.getHistoricalAxisValue(MotionEvent.AXIS_ORIENTATION, i, h),
                ev.getHistoricalAxisValue(MotionEvent.AXIS_DISTANCE, i, h), distRange?.max ?: 0f,
            )
        }
        // An UP still leaves the pen hovering, so it stays in range without TOUCHING.
        emitPen(
            eventTimeUs(ev), buttons, ev.getX(i), ev.getY(i), ev.getPressure(i),
            ev.getAxisValue(MotionEvent.AXIS_TILT, i), ev.getAxisValue(MotionEvent.AXIS_ORIENTATION, i),
            ev.getAxisValue(MotionEvent.AXIS_DISTANCE, i), distRange?.max ?: 0f,
        )
    }

    private fun penButtons(state: Int): Int {
        var b = 0
        if (state and MotionEvent.BUTTON_STYLUS_PRIMARY != 0) b = b or Proto.PEN_BUTTON1
        if (state and MotionEvent.BUTTON_STYLUS_SECONDARY != 0) b = b or Proto.PEN_BUTTON2
        if (state and MotionEvent.BUTTON_TERTIARY != 0) b = b or Proto.PEN_BUTTON3
        return b or penKeyButtons
    }

    private fun emitPen(
        tUs: Long, buttons: Int, vx: Float, vy: Float, rawPressure: Float,
        tilt: Float, orientation: Float, distance: Float, distanceMax: Float,
    ) {
        val x = mapX(vx)
        val y = mapY(vy)
        // tilt (θ from perpendicular) + orientation (φ, 0 = pen top up, clockwise) -> X/Y tilt, §7.2.
        val t = tan(tilt.toDouble())
        val tiltX = Math.toDegrees(atan(t * sin(orientation.toDouble()))).toFloat()
        val tiltY = (-Math.toDegrees(atan(t * cos(orientation.toDouble())))).toFloat()
        val touching = buttons and Proto.PEN_TOUCHING != 0
        val pressure = if (touching) rawPressure.coerceIn(0f, 1f) else 0f
        val dist = if (distanceMax > 0f) (distance / distanceMax).coerceIn(0f, 1f) else -1f
        lastPen[0] = x; lastPen[1] = y; lastPen[2] = tiltX; lastPen[3] = tiltY; lastPen[4] = dist
        sendPen(tUs, penTool, buttons, x, y, pressure, tiltX, tiltY, dist)
    }

    private fun sendPen(
        tUs: Long, tool: Int, buttons: Int, x: Float, y: Float,
        pressure: Float, tiltX: Float, tiltY: Float, distance: Float,
    ) {
        buf.clear()
        buf.putLong(tUs)
        buf.put(tool.toByte())
        buf.put(buttons.toByte())
        buf.putShort(0)
        buf.putFloat(x); buf.putFloat(y)
        buf.putFloat(pressure)
        buf.putFloat(tiltX); buf.putFloat(tiltY)
        buf.putFloat(distance)
        buf.putFloat(-1f)  // barrel rotation unknown
        bridge.send(Proto.MSG_PEN, buf, buf.position())
    }

    /** Side switches that arrive as key events (Android 14+ KEYCODE_STYLUS_BUTTON_*). */
    fun onKeyEvent(ev: KeyEvent): Boolean {
        val bit = when (ev.keyCode) {
            KEYCODE_STYLUS_BUTTON_PRIMARY -> Proto.PEN_BUTTON1
            KEYCODE_STYLUS_BUTTON_SECONDARY -> Proto.PEN_BUTTON2
            KEYCODE_STYLUS_BUTTON_TERTIARY -> Proto.PEN_BUTTON3
            else -> 0
        }
        if (bit != 0) {
            if (ev.repeatCount > 0) return true
            penKeyButtons = if (ev.action == KeyEvent.ACTION_DOWN) penKeyButtons or bit else penKeyButtons and bit.inv()
            val b = (if (penInRange) Proto.PEN_IN_RANGE else 0) or (if (penTouching) Proto.PEN_TOUCHING else 0) or
                penButtons(if (lastPenButtonState < 0) 0 else lastPenButtonState)
            sendPen(ev.eventTime * 1000, if (penInRange) penTool else Proto.PEN_TOOL_NONE, b,
                lastPen[0], lastPen[1], 0f, lastPen[2], lastPen[3], lastPen[4])
            return true
        }
        // Hardware keyboard: Android passes the Linux evdev code through as the scan code.
        if (ev.source and InputDevice.SOURCE_KEYBOARD != 0 && ev.scanCode > 0 && ev.repeatCount == 0 &&
            (ev.action == KeyEvent.ACTION_DOWN || ev.action == KeyEvent.ACTION_UP)
        ) {
            buf.clear()
            buf.putLong(ev.eventTime * 1000)
            buf.putInt(ev.scanCode)
            buf.put(if (ev.action == KeyEvent.ACTION_DOWN) 1 else 0)
            bridge.send(Proto.MSG_KEY, buf, buf.position())
            return true
        }
        return false
    }

    // ---------------- touch ----------------

    private fun isFinger(ev: MotionEvent, i: Int): Boolean {
        val t = ev.getToolType(i)
        return t == MotionEvent.TOOL_TYPE_FINGER || t == MotionEvent.TOOL_TYPE_UNKNOWN || t == TOOL_TYPE_PALM
    }

    private fun mm(px: Float): Float = if (pxPerMm > 0f) px / pxPerMm else 0f

    private class Row(val id: Int, val state: Int, val s: FloatArray)

    private fun handleTouch(ev: MotionEvent) {
        val action = ev.actionMasked
        if (suppressFingers) {
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                suppressFingers = false
                palm.clear()
                lastSample.clear()
            }
            return
        }
        // Historical samples: classify every contact, send the ones the host already has down.
        for (h in 0 until ev.historySize) {
            val tMs = historicalTimeUs(ev, h) / 1000
            beginTouch(historicalTimeUs(ev, h))
            var n = 0
            for (i in 0 until ev.pointerCount) {
                if (!isFinger(ev, i)) continue
                val id = ev.getPointerId(i)
                val kind = palm.update(id, tMs, mm(ev.getHistoricalTouchMajor(i, h)), mm(ev.getHistoricalTouchMinor(i, h)),
                    ev.getToolType(i) == TOOL_TYPE_PALM, penTouching)
                if (kind == PalmClassifier.Kind.PALM || id !in activeFingers) continue
                putContact(id, Proto.TOUCH_DOWN, ev.getHistoricalX(i, h), ev.getHistoricalY(i, h),
                    ev.getHistoricalPressure(i, h), ev.getHistoricalTouchMajor(i, h))
                n++
            }
            endTouch(n)
        }
        val tUs = eventTimeUs(ev)
        val tMs = tUs / 1000
        val rows = ArrayList<Row>()
        val taps = ArrayList<Row>()  // pending contacts lifted before their window ended
        for (i in 0 until ev.pointerCount) {
            if (!isFinger(ev, i)) continue
            val id = ev.getPointerId(i)
            val lifting = action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL ||
                (action == MotionEvent.ACTION_POINTER_UP && ev.actionIndex == i)
            // The tablet's own palm rejection: palm tool type, a cancelled lift, or ACTION_CANCEL.
            val systemPalm = ev.getToolType(i) == TOOL_TYPE_PALM || action == MotionEvent.ACTION_CANCEL ||
                (lifting && (ev.flags and FLAG_CANCELED) != 0)
            val sample = floatArrayOf(ev.getX(i), ev.getY(i), ev.getPressure(i), ev.getTouchMajor(i))
            val kind = palm.update(id, tMs, mm(ev.getTouchMajor(i)), mm(ev.getTouchMinor(i)), systemPalm, penTouching)
            when {
                kind == PalmClassifier.Kind.PALM -> {
                    if (activeFingers.remove(id)) rows += Row(id, Proto.TOUCH_CANCELLED, sample)
                }
                kind == PalmClassifier.Kind.FINGER || lifting -> {
                    if (lifting && id !in activeFingers) taps += Row(id, Proto.TOUCH_DOWN, sample)
                    rows += Row(id, if (lifting) Proto.TOUCH_LIFTED else Proto.TOUCH_DOWN, sample)
                    if (lifting) activeFingers.remove(id) else activeFingers.add(id)
                }
                else -> {}  // pending: not sent yet
            }
            if (lifting) {
                palm.remove(id)
                lastSample.remove(id)
            } else {
                lastSample[id] = sample
            }
        }
        if (taps.isNotEmpty()) {
            // A quick tap must still reach the host as down then up.
            val down = rows.filter { it.state == Proto.TOUCH_DOWN } + taps
            sendRows(tUs, down)
        }
        sendRows(tUs, rows)
        if (lastSample.keys.any { palm.kind(it) == PalmClassifier.Kind.PENDING }) {
            handler.removeCallbacks(promotePending)
            handler.postDelayed(promotePending, palm.windowFor(penTouching))
        }
        checkHold(ev)
    }

    /** A pending contact that stayed still past its window becomes a finger. */
    private fun promotePendingContacts() {
        val tMs = android.os.SystemClock.uptimeMillis()
        var promoted = false
        for (id in lastSample.keys) {
            if (palm.kind(id) == PalmClassifier.Kind.PENDING && palm.tick(id, tMs) == PalmClassifier.Kind.FINGER) {
                activeFingers.add(id)
                promoted = true
            }
        }
        if (promoted) {
            sendRows(tMs * 1000, activeFingers.mapNotNull { id -> lastSample[id]?.let { Row(id, Proto.TOUCH_DOWN, it) } })
        } else if (lastSample.keys.any { palm.kind(it) == PalmClassifier.Kind.PENDING }) {
            handler.postDelayed(promotePending, 10)
        }
    }

    private fun sendRows(tUs: Long, rows: List<Row>) {
        if (rows.isEmpty()) return
        beginTouch(tUs)
        var n = 0
        for (r in rows) {
            if (n == 16) break
            putContact(r.id, r.state, r.s[0], r.s[1], r.s[2], r.s[3])
            n++
        }
        endTouch(n)
    }

    private fun checkHold(ev: MotionEvent) {
        if (activeFingers.size < 4) {
            disarmHold()
            return
        }
        if (holdStart.isEmpty()) {
            for (i in 0 until ev.pointerCount) if (isFinger(ev, i)) holdStart[ev.getPointerId(i)] = ev.getX(i) to ev.getY(i)
            handler.postDelayed(holdFired, HOLD_MS)
            return
        }
        for (i in 0 until ev.pointerCount) {
            val start = holdStart[ev.getPointerId(i)] ?: continue
            if (kotlin.math.hypot(ev.getX(i) - start.first, ev.getY(i) - start.second) > HOLD_SLOP_PX) {
                disarmHold()  // moving: it's a gesture, not a hold
                return
            }
        }
    }

    private fun disarmHold() {
        if (holdStart.isEmpty()) return
        handler.removeCallbacks(holdFired)
        holdStart.clear()
    }

    private fun cancelFingers(tUs: Long) {
        if (activeFingers.isEmpty()) return
        beginTouch(tUs)
        var n = 0
        for (id in activeFingers) {
            if (n == 16) break
            buf.putShort(id.toShort()); buf.put(Proto.TOUCH_CANCELLED.toByte()); buf.put(0)
            buf.putFloat(0f); buf.putFloat(0f); buf.putFloat(0f); buf.putFloat(0f)
            n++
        }
        activeFingers.clear()
        endTouch(n)
    }

    private fun beginTouch(tUs: Long) {
        buf.clear()
        buf.putLong(tUs)
        buf.putInt(0)  // count + reserved, patched in endTouch
    }

    private fun putContact(id: Int, state: Int, vx: Float, vy: Float, pressure: Float, major: Float) {
        if (buf.position() >= 12 + 16 * 20) return
        buf.putShort(id.toShort())
        buf.put(state.toByte())
        buf.put(0)
        buf.putFloat(mapX(vx)); buf.putFloat(mapY(vy))
        buf.putFloat(if (pressure > 0f) pressure.coerceAtMost(1f) else 1f)
        buf.putFloat(major / scale())
    }

    private fun endTouch(count: Int) {
        if (count == 0) return
        buf.put(8, min(count, 16).toByte())
        bridge.send(Proto.MSG_TOUCH, buf, buf.position())
    }

    // ---------------- time ----------------

    private fun eventTimeUs(ev: MotionEvent): Long =
        if (Build.VERSION.SDK_INT >= 34) ev.eventTimeNanos / 1000 else ev.eventTime * 1000

    private fun historicalTimeUs(ev: MotionEvent, h: Int): Long =
        if (Build.VERSION.SDK_INT >= 34) ev.getHistoricalEventTimeNanos(h) / 1000 else ev.getHistoricalEventTime(h) * 1000

    private fun nowUs(): Long = System.nanoTime() / 1000

    companion object {
        private const val TAG = "inkwire"
        // Constants newer than our compileSdk guarantees; values from the platform.
        private const val KEYCODE_STYLUS_BUTTON_PRIMARY = 308
        private const val KEYCODE_STYLUS_BUTTON_SECONDARY = 309
        private const val KEYCODE_STYLUS_BUTTON_TERTIARY = 310
        private const val FLAG_CANCELED = 0x20
        private const val TOOL_TYPE_PALM = 5  // MotionEvent.TOOL_TYPE_PALM
        private const val HOLD_MS = 1200L
        private const val HOLD_SLOP_PX = 48f
    }
}
