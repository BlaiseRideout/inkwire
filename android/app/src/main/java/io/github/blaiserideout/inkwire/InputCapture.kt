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
 * Turns Android MotionEvents into PEN / TOUCH / KEY / MOUSE messages (PROTOCOL.md §7).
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
    /** An external keyboard and mouse (Bluetooth or USB), passed through as their own devices. */
    val keyboardMouse = KeyboardMouse { type, b, len -> bridge.send(type, b, len) }
    /** Four fingers held still for 1.2 s: opens the session menu (hard to hit while drawing). */
    var onFourFingerHold: (() -> Unit)? = null
    /**
     * Forward input to the computer. Off while the menu or an idle screen is up: what lands
     * on the picture around the menu must not reach the desktop. Turning it off lifts
     * everything the computer has down.
     */
    var forwarding = true
        set(on) {
            if (field == on) return
            field = on
            onForwarding?.invoke(on)
            if (!on) releaseAll() else awaitDown = true
        }
    var onForwarding: ((Boolean) -> Unit)? = null
    /** Fingers still down from before forwarding resumed are skipped until all lift. */
    private var awaitDown = false
    /**
     * Raw touch mode: fingers come from the touchscreen node ([onRawContacts]) instead of
     * Android's MotionEvents, and the size/shape check is the only palm rejection.
     */
    var rawMode = false
        set(on) {
            if (field == on) return
            cancelFingers(nowUs())
            resetTouchState()
            field = on
            palm.knuckleActive = on
        }

    /**
     * Calibration corrections (see [CalibrationView]), in view pixels: the pen's includes its
     * tilt offset. Null = none. Raw touch mode uses [rawTouchCorrection], else [touchCorrection].
     */
    @Volatile var penCorrection: Calibration.DisplacementMap? = null
    @Volatile var touchCorrection: Calibration.DisplacementMap? = null
    @Volatile var rawTouchCorrection: Calibration.DisplacementMap? = null
    /** Display rotation (Surface.ROTATION_*), so a map made in the other landscape still fits. */
    @Volatile var displayRotation = 0
    private val corrected = FloatArray(2)

    /** One contact from the touchscreen node, already in view pixels. */
    class RawContact(
        val id: Int, val down: Boolean, val x: Float, val y: Float,
        val pressure: Float, val majorPx: Float, val minorPx: Float, val palm: Boolean,
        /** False when the panel reports no pressure ([pressure] is then always 1). */
        val hasPressure: Boolean = true,
        /** The panel's own ABS_MT_TOUCH_MAJOR value (-1 = not reported), for the knuckle size band. */
        val majorRaw: Int = -1,
    )

    private val buf: ByteBuffer = ByteBuffer.allocateDirect(12 + 16 * 20).order(ByteOrder.LITTLE_ENDIAN)
    private val handler = Handler(Looper.getMainLooper())

    private var penInRange = false
    private var penTouching = false
    private var loggedPenPalmFlag = false
    private var penTool = Proto.PEN_TOOL_PEN
    private var penKeyButtons = 0  // side switches reported as key events (KEYCODE_STYLUS_BUTTON_*)
    private var lastPenButtonState = -1
    private var lastPen = FloatArray(5)  // x, y, tiltX, tiltY, distance
    private val activeFingers = HashSet<Int>()  // contacts the host currently has down
    /** Contacts cancelled on the host that Android still reports: ignored until they lift. */
    private val ignored = HashSet<Int>()
    private val lastFingerEventMs = HashMap<Int, Long>()  // id -> uptime of its latest event
    private var penInRangeSinceMs = 0L
    private val dropFrozenFingers = Runnable { cancelFrozenFingers() }
    private val rawLogged = HashMap<Int, PalmClassifier.Kind>()  // last logged kind per raw contact
    private val lastSample = HashMap<Int, FloatArray>()  // id -> view x, y, pressure, major
    private val promotePending = Runnable { promotePendingContacts() }

    // Four-finger hold detection.
    private val holdStart = HashMap<Int, Pair<Float, Float>>()
    private var suppressFingers = false  // after a hold fired, until all fingers lift
    private val holdFired = Runnable {
        holdStart.clear()
        handler.removeCallbacks(promotePending)  // nothing may come down while suppressed
        // The host can only lift a cancelled touch (Hyprland ignores touch cancels), and apps
        // like Krita fire a four-finger tap on any lift of still fingers, however long they
        // were held. Moving them past the tap slop first makes it a (tiny) drag, not a tap.
        val t = nowUs()
        driftFingers(t)
        cancelFingers(t + 1)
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

    /** Sees every pointer event first, as Android delivered it (touch session recording). */
    var onAndroidEvent: ((MotionEvent) -> Unit)? = null

    fun onMotionEvent(ev: MotionEvent): Boolean {
        onAndroidEvent?.invoke(ev)
        if (!forwarding) return true  // swallowed: the menu or an idle screen is up
        if (ev.pointerCount > 0 && ev.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE) {
            return keyboardMouse.onMouseEvent(ev, captured = false)
        }
        var penIndex = -1
        var hasFinger = false
        for (i in 0 until ev.pointerCount) {
            when (ev.getToolType(i)) {
                MotionEvent.TOOL_TYPE_STYLUS, MotionEvent.TOOL_TYPE_ERASER -> penIndex = i
                MotionEvent.TOOL_TYPE_FINGER, MotionEvent.TOOL_TYPE_UNKNOWN, TOOL_TYPE_PALM -> hasFinger = true
            }
        }
        if (penIndex >= 0) handlePen(ev, penIndex)
        if (hasFinger && !rawMode) handleTouch(ev)
        return penIndex >= 0 || hasFinger
    }

    // ---------------- pen ----------------

    private fun handlePen(ev: MotionEvent, i: Int) {
        handler.removeCallbacks(penOutOfRange)
        penTool = if (ev.getToolType(i) == MotionEvent.TOOL_TYPE_ERASER) Proto.PEN_TOOL_ERASER else Proto.PEN_TOOL_PEN
        val action = ev.actionMasked
        val isPenAction = ev.actionIndex == i
        val wasTouching = penTouching
        when (action) {
            MotionEvent.ACTION_DOWN -> penTouching = true
            MotionEvent.ACTION_POINTER_DOWN -> if (isPenAction) penTouching = true
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> penTouching = false
            MotionEvent.ACTION_POINTER_UP -> if (isPenAction) penTouching = false
        }
        if (penTouching && !wasTouching && rawMode) rejectRestingHand(ev.eventTime, eventTimeUs(ev))
        if (action == MotionEvent.ACTION_HOVER_EXIT) {
            handler.postDelayed(penOutOfRange, 40)
            return
        }
        if (!penInRange) {
            penInRange = true
            penInRangeSinceMs = ev.eventTime
            if (activeFingers.isNotEmpty() && !rawMode) {
                handler.removeCallbacks(dropFrozenFingers)
                handler.postDelayed(dropFrozenFingers, FROZEN_FINGER_MS)
            }
        }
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
        var cx = vx; var cy = vy
        penCorrection?.let {
            val (sx, sy) = Calibration.penTiltFeature(tilt, orientation)
            it.apply(vx, vy, sx.toFloat(), sy.toFloat(), displayRotation, corrected)
            cx = corrected[0]; cy = corrected[1]
        }
        val x = mapX(cx)
        val y = mapY(cy)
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
        // A Bluetooth or USB keyboard: to the computer while forwarding, else to the menu.
        if (!forwarding) return false
        return keyboardMouse.onKeyEvent(ev)
    }

    /** Pointer capture is on: a relative mouse or a touchpad (see [KeyboardMouse]). */
    fun onCapturedPointerEvent(ev: MotionEvent): Boolean {
        // Pen and fingers are never captured, but if a device reports them here, keep them.
        if (ev.pointerCount > 0 && ev.getToolType(0) != MotionEvent.TOOL_TYPE_MOUSE &&
            ev.source and InputDevice.SOURCE_TOUCHPAD != InputDevice.SOURCE_TOUCHPAD &&
            ev.source and InputDevice.SOURCE_MOUSE_RELATIVE != InputDevice.SOURCE_MOUSE_RELATIVE
        ) return onMotionEvent(ev)
        if (!forwarding) return true
        return keyboardMouse.onMouseEvent(ev, captured = true)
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
        if (action == MotionEvent.ACTION_DOWN) {
            // A new gesture: no other finger is down, whatever we thought. Anything the
            // computer still has down (a contact whose lift never came) goes now, so it
            // can't turn the next one-finger touch into a two-finger gesture.
            cancelFingers(eventTimeUs(ev))
            resetTouchState()
            awaitDown = false
        }
        if (awaitDown) return
        for (i in 0 until ev.pointerCount) if (isFinger(ev, i)) lastFingerEventMs[ev.getPointerId(i)] = ev.eventTime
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
                if (id in ignored) continue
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
            if (id in ignored) {
                // Already cancelled on the computer: nothing to send, not even the lift.
                if (lifting) {
                    ignored.remove(id)
                    palm.remove(id)
                    lastFingerEventMs.remove(id)
                }
                continue
            }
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
                lastFingerEventMs.remove(id)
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

    /**
     * The pen came into range while fingers were down. Some tablets (Wacom's MovinkPad) turn
     * the touchscreen off while the pen hovers, and the fingers then neither move nor lift:
     * the computer would keep them down for good. Fingers that sent nothing since the pen
     * arrived are cancelled (like a palm) and ignored until Android lifts them; fingers
     * that keep moving are left alone.
     */
    private fun cancelFrozenFingers() {
        if (!penInRange) return
        val frozen = activeFingers.filter { (lastFingerEventMs[it] ?: 0L) < penInRangeSinceMs }
        if (frozen.isEmpty()) return
        beginTouch(nowUs())
        var n = 0
        for (id in frozen) {
            if (n == 16) break
            buf.putShort(id.toShort()); buf.put(Proto.TOUCH_CANCELLED.toByte()); buf.put(0)
            buf.putFloat(0f); buf.putFloat(0f); buf.putFloat(0f); buf.putFloat(0f)
            n++
            activeFingers.remove(id)
            ignored.add(id)
            lastSample.remove(id)
        }
        endTouch(n)
        Log.i(TAG, "cancelled ${frozen.size} finger(s) that froze when the pen came near")
    }

    private fun resetTouchState() {
        handler.removeCallbacks(promotePending)
        handler.removeCallbacks(holdFired)
        handler.removeCallbacks(dropFrozenFingers)
        holdStart.clear()
        suppressFingers = false
        palm.clear()
        lastSample.clear()
        ignored.clear()
        lastFingerEventMs.clear()
    }

    /**
     * The pen just touched: contacts that landed shortly before are the hand resting on the
     * screen (knuckles), not fingers. They are cancelled and stay rejected until they lift.
     */
    private fun rejectRestingHand(tMs: Long, tUs: Long) {
        val ids = palm.penTouched(tMs)
        val rows = ids.filter { activeFingers.remove(it) }.mapNotNull { id ->
            lastSample[id]?.let { Row(id, Proto.TOUCH_CANCELLED, it) }
        }
        sendRows(tUs, rows)
    }

    /** Lifts everything the computer has down (fingers cancelled, pen out of range). */
    fun releaseAll() {
        keyboardMouse.releaseAll()
        cancelFingers(nowUs())
        resetTouchState()
        handler.removeCallbacks(penOutOfRange)
        if (penInRange || penTouching) {
            penInRange = false
            penTouching = false
            sendPen(nowUs(), Proto.PEN_TOOL_NONE, 0, lastPen[0], lastPen[1], 0f, 0f, 0f, -1f)
        }
    }

    private fun checkHold(ev: MotionEvent) {
        val points = ArrayList<Triple<Int, Float, Float>>(ev.pointerCount)
        for (i in 0 until ev.pointerCount) if (isFinger(ev, i)) points += Triple(ev.getPointerId(i), ev.getX(i), ev.getY(i))
        checkHold(points)
    }

    /** [points]: (id, x, y) of the fingers down now. */
    private fun checkHold(points: List<Triple<Int, Float, Float>>) {
        if (activeFingers.size < 4) {
            disarmHold()
            return
        }
        if (holdStart.isEmpty()) {
            for ((id, x, y) in points) holdStart[id] = x to y
            handler.postDelayed(holdFired, HOLD_MS)
            return
        }
        for ((id, x, y) in points) {
            val start = holdStart[id] ?: continue
            if (kotlin.math.hypot(x - start.first, y - start.second) > HOLD_SLOP_PX) {
                disarmHold()  // moving: it's a gesture, not a hold
                return
            }
        }
    }

    /**
     * One report from the touchscreen node (raw touch mode): every contact down, plus those
     * that lifted. Same per-contact palm rejection as for MotionEvents, but nothing from the
     * tablet's own rejection: the pen near the screen makes the size check stricter instead.
     */
    fun onRawContacts(tUs: Long, contacts: List<RawContact>) {
        if (!forwarding || !rawMode) {
            if (BuildConfig.DEBUG && contacts.any { it.down && it.id !in rawLogged }) {
                Log.i(TAG, "raw contacts ignored: forwarding=$forwarding rawMode=$rawMode")
            }
            contacts.forEach { if (it.down) rawLogged[it.id] = PalmClassifier.Kind.PENDING else rawLogged.remove(it.id) }
            return
        }
        val tMs = tUs / 1000
        val nearPen = penTouching || penInRange
        val rows = ArrayList<Row>()
        val taps = ArrayList<Row>()
        val points = ArrayList<Triple<Int, Float, Float>>()
        if (suppressFingers) {
            if (BuildConfig.DEBUG && contacts.any { it.down && it.id !in rawLogged }) Log.i(TAG, "raw contacts held back after a menu hold")
            contacts.forEach { if (it.down) rawLogged[it.id] = PalmClassifier.Kind.PENDING else rawLogged.remove(it.id) }
            if (contacts.none { it.down }) {
                suppressFingers = false
                palm.clear()
                lastSample.clear()
            }
            return
        }
        for (c in contacts) {
            val id = c.id
            val lifting = !c.down
            val sample = floatArrayOf(c.x, c.y, c.pressure, c.majorPx)
            // The MovinkPad's touch firmware marks every contact as a palm (MT_TOOL_PALM)
            // while the pen is in range: that's how Android turns touch off then. In raw mode
            // Inkwire does the palm rejection, so that blanket flag is ignored near the pen
            // and the size and shape check (stricter near the pen) decides.
            val firmwarePalm = c.palm && !nearPen
            if (c.palm && nearPen && !loggedPenPalmFlag) {
                loggedPenPalmFlag = true
                Log.i(TAG, "touchscreen flags contacts as palms while the pen is near; using our own check")
            }
            val kind = if (lifting) palm.lift(id, tMs) else palm.update(
                id, tMs, mm(c.majorPx), mm(c.minorPx), firmwarePalm, nearPen,
                mm(c.x), mm(c.y), if (c.hasPressure) c.pressure else -1f, c.majorRaw,
            )
            if (BuildConfig.DEBUG && (rawLogged[id] != kind || lifting)) {
                // Debug builds: one line per contact state change, to see where touches go.
                Log.i(TAG, "raw contact $id ${if (lifting) "up" else "down"} $kind penNear=$nearPen " +
                    "penTouching=$penTouching palmFlag=${c.palm} major=${"%.1f".format(mm(c.majorPx))}mm")
                if (lifting) rawLogged.remove(id) else rawLogged[id] = kind
            }
            when {
                kind == PalmClassifier.Kind.PALM -> {
                    if (activeFingers.remove(id)) rows += Row(id, Proto.TOUCH_CANCELLED, sample)
                }
                kind == PalmClassifier.Kind.FINGER || lifting -> {
                    // A pending contact that lifted before its window ended: still a tap.
                    if (lifting && id !in activeFingers) taps += Row(id, Proto.TOUCH_DOWN, sample)
                    rows += Row(id, if (lifting) Proto.TOUCH_LIFTED else Proto.TOUCH_DOWN, sample)
                    if (lifting) activeFingers.remove(id) else activeFingers.add(id)
                }
                else -> {}
            }
            if (lifting) {
                palm.remove(id)
                lastSample.remove(id)
            } else {
                lastSample[id] = sample
                points += Triple(id, c.x, c.y)
            }
        }
        if (taps.isNotEmpty()) sendRows(tUs, rows.filter { it.state == Proto.TOUCH_DOWN } + taps)
        sendRows(tUs, rows)
        if (lastSample.keys.any { palm.kind(it) == PalmClassifier.Kind.PENDING }) {
            handler.removeCallbacks(promotePending)
            handler.postDelayed(promotePending, palm.windowFor(nearPen))
        }
        checkHold(points)
    }

    private fun disarmHold() {
        if (holdStart.isEmpty()) return
        handler.removeCallbacks(holdFired)
        holdStart.clear()
    }

    /** Moves every finger the host has down by [HOLD_DRIFT_PX], so lifting them isn't a tap. */
    private fun driftFingers(tUs: Long) {
        if (activeFingers.isEmpty()) return
        beginTouch(tUs)
        var n = 0
        for (id in activeFingers) {
            if (n == 16) break
            val s = lastSample[id] ?: continue
            putContact(id, Proto.TOUCH_DOWN, s[0] + HOLD_DRIFT_PX, s[1], s[2], s[3])
            n++
        }
        endTouch(n)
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
        val map = if (rawMode) rawTouchCorrection else touchCorrection
        if (map != null) {
            map.apply(vx, vy, 0f, 0f, displayRotation, corrected)
            buf.putFloat(mapX(corrected[0])); buf.putFloat(mapY(corrected[1]))
        } else {
            buf.putFloat(mapX(vx)); buf.putFloat(mapY(vy))
        }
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
        /** Past Krita's 16 px tap slop on the host, in view pixels (about the same as the host's). */
        private const val HOLD_DRIFT_PX = 40f
        /** A finger silent this long after the pen arrived counts as frozen (see [cancelFrozenFingers]). */
        private const val FROZEN_FINGER_MS = 120L
    }
}
