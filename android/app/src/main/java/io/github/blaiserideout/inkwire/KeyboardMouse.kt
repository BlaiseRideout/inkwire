package io.github.blaiserideout.inkwire

import android.os.Build
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * A Bluetooth or USB keyboard and mouse connected to the tablet, passed through to the
 * computer as its own keyboard and mouse (`KEY` and `MOUSE`, PROTOCOL.md §7.3 and §7.5).
 *
 * Two sources, never both at once:
 * - Android's own events: [onKeyEvent] for keys, and [onMouseEvent] for the mouse, which
 *   arrives relative while the app holds pointer capture (see MainActivity). Android keeps
 *   some keys for itself this way (Home, Recents, often Super and Alt+Tab).
 * - The device nodes, grabbed through Shizuku ([onEvdev]): every key, Super included,
 *   reaches the computer and none reach Android.
 *
 * The computer's keyboard repeats held keys itself, so repeats are not sent. Everything
 * held is released by [releaseAll] (menu opened, focus lost, session over), so no key,
 * a modifier above all, stays stuck down on the computer. All calls on the main thread.
 */
class KeyboardMouse(private val send: (type: Int, buf: ByteBuffer, len: Int) -> Unit) {
    private val buf: ByteBuffer = ByteBuffer.allocateDirect(32).order(ByteOrder.LITTLE_ENDIAN)

    /** Linux key codes the computer has down. */
    private val keysDown = LinkedHashSet<Int>()
    /** Mouse buttons the computer has down (Proto.MOUSE_* bits). */
    private var buttons = 0
    /** Last position of an uncaptured mouse, to turn it into motion. NaN = none yet. */
    private var lastX = Float.NaN
    private var lastY = Float.NaN
    /** Last position of the one finger on a captured touchpad, by pointer id. */
    private var padId = -1
    private var padX = 0f
    private var padY = 0f

    /** Grabbed device nodes, each with its own state: see [EvdevTranslator]. */
    val evdev = EvdevTranslator(::key, ::mouse)

    // ---------------- Android key events ----------------

    /**
     * A key from an external keyboard: sent with its Linux code (Android passes the
     * kernel's code through as the scan code). The tablet's own buttons (volume, power)
     * and the on-screen keyboard are left to Android. Returns whether it was taken.
     */
    fun onKeyEvent(ev: KeyEvent): Boolean {
        if (!isExternalKeyboard(ev)) return false
        val code = ev.scanCode
        if (code <= 0) return false
        when (ev.action) {
            KeyEvent.ACTION_DOWN -> if (ev.repeatCount == 0) key(eventUs(ev), code, true)
            KeyEvent.ACTION_UP -> key(eventUs(ev), code, false)  // a cancelled up too
            else -> return false
        }
        return true
    }

    private fun isExternalKeyboard(ev: KeyEvent): Boolean {
        if (ev.source and InputDevice.SOURCE_KEYBOARD != InputDevice.SOURCE_KEYBOARD) return false
        if (ev.deviceId == KeyCharacterMap.VIRTUAL_KEYBOARD) return false
        val dev = ev.device ?: return false
        return !dev.isVirtual && dev.isExternal
    }

    // ---------------- Android mouse events ----------------

    /**
     * A mouse (or touchpad) event: relative when captured, else an absolute position that
     * is turned into motion. Returns whether it was a mouse event.
     */
    fun onMouseEvent(ev: MotionEvent, captured: Boolean): Boolean {
        val src = ev.source
        val relative = src and SOURCE_MOUSE_RELATIVE == SOURCE_MOUSE_RELATIVE
        val touchpad = src and InputDevice.SOURCE_TOUCHPAD == InputDevice.SOURCE_TOUCHPAD
        if (!relative && !touchpad && !(ev.pointerCount > 0 && ev.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE)) {
            return false
        }
        val t = eventUs(ev)
        val b = androidButtons(ev.buttonState)
        when {
            ev.actionMasked == MotionEvent.ACTION_SCROLL -> mouse(
                t, b, 0f, 0f,
                ev.getAxisValue(MotionEvent.AXIS_VSCROLL), ev.getAxisValue(MotionEvent.AXIS_HSCROLL),
            )
            relative -> {
                // Every batched sample, so fast flicks keep their shape.
                for (h in 0 until ev.historySize) {
                    mouse(historicalUs(ev, h), b, ev.getHistoricalX(h), ev.getHistoricalY(h), 0f, 0f)
                }
                mouse(t, b, ev.getX(), ev.getY(), 0f, 0f)
            }
            touchpad && captured -> onTouchpad(ev, t, b)
            else -> {
                // Not captured: Android's own cursor position, as motion.
                val x = ev.getX(); val y = ev.getY()
                val dx = if (lastX.isNaN()) 0f else x - lastX
                val dy = if (lastY.isNaN()) 0f else y - lastY
                lastX = x; lastY = y
                mouse(t, b, dx, dy, 0f, 0f)
                if (ev.actionMasked == MotionEvent.ACTION_HOVER_EXIT) { lastX = Float.NaN; lastY = Float.NaN }
            }
        }
        return true
    }

    /** A captured touchpad reports finger positions: one finger moves the pointer. */
    private fun onTouchpad(ev: MotionEvent, t: Long, b: Int) {
        val ending = ev.actionMasked == MotionEvent.ACTION_UP || ev.actionMasked == MotionEvent.ACTION_CANCEL
        if (ev.pointerCount != 1 || ending) {
            padId = -1
            mouse(t, b, 0f, 0f, 0f, 0f)
            return
        }
        val id = ev.getPointerId(0)
        val x = ev.getX(0); val y = ev.getY(0)
        val moved = id == padId
        val dx = if (moved) x - padX else 0f
        val dy = if (moved) y - padY else 0f
        padId = id; padX = x; padY = y
        mouse(t, b, dx, dy, 0f, 0f)
    }

    private fun androidButtons(state: Int): Int {
        var b = 0
        if (state and MotionEvent.BUTTON_PRIMARY != 0) b = b or Proto.MOUSE_LEFT
        if (state and MotionEvent.BUTTON_SECONDARY != 0) b = b or Proto.MOUSE_RIGHT
        if (state and MotionEvent.BUTTON_TERTIARY != 0) b = b or Proto.MOUSE_MIDDLE
        if (state and MotionEvent.BUTTON_BACK != 0) b = b or Proto.MOUSE_BACK
        if (state and MotionEvent.BUTTON_FORWARD != 0) b = b or Proto.MOUSE_FORWARD
        return b
    }

    // ---------------- grabbed device nodes ----------------

    /** One SYN_REPORT from grabbed node [id]: (type, code, value) triples. */
    fun onEvdev(id: Int, timeUs: Long, events: IntArray) = evdev.report(id, timeUs, events)

    /** Grabbed node [id] went away (or the grab ended): release what it held. */
    fun onEvdevGone(id: Int) = evdev.remove(id, nowUs())

    // ---------------- sending ----------------

    private fun key(tUs: Long, code: Int, pressed: Boolean) {
        if (pressed) {
            if (!keysDown.add(code)) return
        } else if (!keysDown.remove(code)) {
            return  // never sent as down (pressed before we started forwarding)
        }
        buf.clear()
        buf.putLong(tUs)
        buf.putInt(code)
        buf.put(if (pressed) 1 else 0)
        send(Proto.MSG_KEY, buf, buf.position())
    }

    private fun mouse(tUs: Long, b: Int, dx: Float, dy: Float, wheelV: Float, wheelH: Float) {
        if (b == buttons && dx == 0f && dy == 0f && wheelV == 0f && wheelH == 0f) return
        buttons = b
        buf.clear()
        buf.putLong(tUs)
        buf.put(b.toByte()); buf.put(0); buf.putShort(0)
        buf.putFloat(dx); buf.putFloat(dy)
        buf.putFloat(wheelV); buf.putFloat(wheelH)
        send(Proto.MSG_MOUSE, buf, buf.position())
    }

    /** Releases every key and mouse button the computer has down from us. */
    fun releaseAll() {
        val t = nowUs()
        for (code in keysDown.toList().asReversed()) key(t, code, false)
        evdev.clear()
        mouse(t, 0, 0f, 0f, 0f, 0f)
        lastX = Float.NaN; lastY = Float.NaN
        padId = -1
    }

    private fun eventUs(ev: KeyEvent): Long =
        if (Build.VERSION.SDK_INT >= 34) ev.eventTimeNanos / 1000 else ev.eventTime * 1000
    private fun eventUs(ev: MotionEvent): Long =
        if (Build.VERSION.SDK_INT >= 34) ev.eventTimeNanos / 1000 else ev.eventTime * 1000
    private fun historicalUs(ev: MotionEvent, h: Int): Long =
        if (Build.VERSION.SDK_INT >= 34) ev.getHistoricalEventTimeNanos(h) / 1000 else ev.getHistoricalEventTime(h) * 1000
    private fun nowUs(): Long = System.nanoTime() / 1000

    companion object {
        /** InputDevice.SOURCE_MOUSE_RELATIVE: captured mouse, X/Y are deltas. */
        private const val SOURCE_MOUSE_RELATIVE = 0x00020004
    }
}

/**
 * Turns raw evdev reports from grabbed keyboards and mice into key presses and mouse
 * reports. Pure Kotlin so it can be unit tested on the JVM.
 *
 * Mouse buttons from several mice are merged. A wheel that has hi-res events
 * (REL_WHEEL_HI_RES, 1/120 notch) is read from those, and its plain notches are skipped.
 */
class EvdevTranslator(
    private val onKey: (tUs: Long, code: Int, pressed: Boolean) -> Unit,
    private val onMouse: (tUs: Long, buttons: Int, dx: Float, dy: Float, wheelV: Float, wheelH: Float) -> Unit,
) {
    private class Dev {
        val keys = LinkedHashSet<Int>()
        var buttons = 0
        var hiResV = false
        var hiResH = false
    }

    private val devs = HashMap<Int, Dev>()

    private fun allButtons() = devs.values.fold(0) { a, d -> a or d.buttons }

    fun report(id: Int, tUs: Long, events: IntArray) {
        val d = devs.getOrPut(id) { Dev() }
        var dx = 0; var dy = 0
        var wheelV = 0f; var wheelH = 0f
        var notchV = 0; var notchH = 0
        var mouseChanged = false
        var i = 0
        while (i + 2 < events.size) {
            val type = events[i]; val code = events[i + 1]; val value = events[i + 2]
            i += 3
            when (type) {
                EV_KEY -> {
                    val bit = buttonBit(code)
                    when {
                        bit != 0 -> {
                            if (value == 2) continue
                            d.buttons = if (value != 0) d.buttons or bit else d.buttons and bit.inv()
                            mouseChanged = true
                        }
                        code in 0x100..0x15f -> {}  // joystick, gamepad, tablet buttons: not ours
                        value == 2 -> {}  // autorepeat: the computer repeats itself
                        value != 0 -> if (d.keys.add(code)) onKey(tUs, code, true)
                        else -> if (d.keys.remove(code)) onKey(tUs, code, false)
                    }
                }
                EV_REL -> {
                    mouseChanged = true
                    when (code) {
                        REL_X -> dx += value
                        REL_Y -> dy += value
                        REL_WHEEL_HI_RES -> { d.hiResV = true; wheelV += value / 120f }
                        REL_HWHEEL_HI_RES -> { d.hiResH = true; wheelH += value / 120f }
                        REL_WHEEL -> notchV += value
                        REL_HWHEEL -> notchH += value
                    }
                }
            }
        }
        if (!d.hiResV) wheelV += notchV
        if (!d.hiResH) wheelH += notchH
        if (mouseChanged) onMouse(tUs, allButtons(), dx.toFloat(), dy.toFloat(), wheelV, wheelH)
    }

    /** Node [id] is gone: release its keys and buttons. */
    fun remove(id: Int, tUs: Long) {
        val d = devs.remove(id) ?: return
        for (k in d.keys.toList().asReversed()) onKey(tUs, k, false)
        if (d.buttons != 0) onMouse(tUs, allButtons(), 0f, 0f, 0f, 0f)
    }

    /** Forgets every node (their keys are released by the caller). */
    fun clear() = devs.clear()

    companion object {
        const val EV_KEY = 1
        const val EV_REL = 2
        const val REL_X = 0x00
        const val REL_Y = 0x01
        const val REL_HWHEEL = 0x06
        const val REL_WHEEL = 0x08
        const val REL_WHEEL_HI_RES = 0x0b
        const val REL_HWHEEL_HI_RES = 0x0c
        const val BTN_LEFT = 0x110
        const val BTN_RIGHT = 0x111
        const val BTN_MIDDLE = 0x112
        const val BTN_SIDE = 0x113
        const val BTN_EXTRA = 0x114
        const val BTN_BACK = 0x116
        const val BTN_FORWARD = 0x115

        fun buttonBit(code: Int): Int = when (code) {
            BTN_LEFT -> Proto.MOUSE_LEFT
            BTN_RIGHT -> Proto.MOUSE_RIGHT
            BTN_MIDDLE -> Proto.MOUSE_MIDDLE
            BTN_SIDE, BTN_BACK -> Proto.MOUSE_BACK
            BTN_EXTRA, BTN_FORWARD -> Proto.MOUSE_FORWARD
            else -> 0
        }
    }
}
