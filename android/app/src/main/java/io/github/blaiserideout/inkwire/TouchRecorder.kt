package io.github.blaiserideout.inkwire

import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.MotionEvent
import java.io.File
import java.io.Writer

/**
 * Records a drawing session for tuning raw-touch palm rejection: the touchscreen node's raw
 * contacts (through Shizuku) next to the touches and pen events Android delivered, which
 * carry the tablet's own (Wacom) palm rejection. Replaying the two side by side labels every
 * raw contact with what the tablet decided about it (delivered as a finger, flagged as a
 * palm, cancelled, or never delivered).
 *
 * One text file per recording; every line starts with a kind letter and a CLOCK_MONOTONIC
 * time in microseconds (both streams are on that clock):
 * - `# ...` header: panel axes, display size and rotation, pixels per mm.
 * - `R t dev id down x y major minor pressure tool vx vy`: one raw contact, in the panel's
 *   own units (natural orientation), then its position in view pixels (same as `A` lines);
 *   down 0 = lifted in this report.
 * - `A t action actionId n [id tool x y major minor pressure]×n flags`: an Android touch or
 *   pen event (view pixels, sizes in pixels). Historical samples come as their own `A` lines
 *   with action `move`. flags is MotionEvent.getFlags() (0x20 = FLAG_CANCELED).
 * - `M t text`: a marker (recording started/stopped, forwarding on/off).
 *
 * Main thread only.
 */
class TouchRecorder(private val file: File) {
    private var out: Writer? = null
    private val handler = Handler(Looper.getMainLooper())
    private val flush = object : Runnable {
        override fun run() {
            try { out?.flush() } catch (_: Exception) {}
            if (out != null) handler.postDelayed(this, FLUSH_MS)
        }
    }
    private val sb = StringBuilder(256)

    val path: String get() = file.path

    fun open(header: String): Boolean {
        if (out != null) return true
        out = try {
            file.parentFile?.mkdirs()
            file.bufferedWriter(bufferSize = 1 shl 16)
        } catch (e: Exception) {
            Log.w(TAG, "can't open the touch recording", e)
            return false
        }
        header.lines().forEach { line("# $it") }
        marker("recording started")
        handler.postDelayed(flush, FLUSH_MS)
        return true
    }

    fun close() {
        val w = out ?: return
        marker("recording stopped")
        out = null
        handler.removeCallbacks(flush)
        try { w.close() } catch (_: Exception) {}
    }

    fun marker(text: String) = line("M ${nowUs()} $text")

    val recording: Boolean get() = out != null

    /** One contact of a report from touchscreen [dev]: [c] packed as [RawTouchFrame] from [i]; [vx]/[vy] in view pixels. */
    fun raw(dev: Int, tUs: Long, c: IntArray, i: Int, vx: Float, vy: Float) {
        if (out == null) return
        sb.setLength(0)
        sb.append("R ").append(tUs).append(' ').append(dev)
        for (f in 0 until RawTouchFrame.INTS_PER_CONTACT) sb.append(' ').append(c[i + f])
        sb.append(' ').append(f(vx)).append(' ').append(f(vy))
        line(sb.toString())
    }

    /** A touch, hover or pen event as Android delivered it. */
    fun android(ev: MotionEvent) {
        if (out == null) return
        val n = ev.pointerCount
        for (h in 0 until ev.historySize) {
            sb.setLength(0)
            sb.append("A ").append(ev.getHistoricalEventTime(h) * 1000).append(" move -1 ").append(n)
            for (p in 0 until n) {
                sb.append(' ').append(ev.getPointerId(p)).append(' ').append(ev.getToolType(p))
                sb.append(' ').append(f(ev.getHistoricalX(p, h))).append(' ').append(f(ev.getHistoricalY(p, h)))
                sb.append(' ').append(f(ev.getHistoricalTouchMajor(p, h))).append(' ').append(f(ev.getHistoricalTouchMinor(p, h)))
                sb.append(' ').append(f2(ev.getHistoricalPressure(p, h)))
            }
            sb.append(' ').append(ev.flags)
            line(sb.toString())
        }
        sb.setLength(0)
        sb.append("A ").append(timeUs(ev)).append(' ').append(actionName(ev.actionMasked))
        sb.append(' ').append(ev.getPointerId(ev.actionIndex)).append(' ').append(n)
        for (p in 0 until n) {
            sb.append(' ').append(ev.getPointerId(p)).append(' ').append(ev.getToolType(p))
            sb.append(' ').append(f(ev.getX(p))).append(' ').append(f(ev.getY(p)))
            sb.append(' ').append(f(ev.getTouchMajor(p))).append(' ').append(f(ev.getTouchMinor(p)))
            sb.append(' ').append(f2(ev.getPressure(p)))
        }
        sb.append(' ').append(ev.flags)
        line(sb.toString())
    }

    private fun line(s: String) {
        val w = out ?: return
        try {
            w.write(s)
            w.write('\n'.code)
        } catch (e: Exception) {
            Log.w(TAG, "touch recording stopped", e)
            out = null
        }
    }

    private fun timeUs(ev: MotionEvent): Long =
        if (android.os.Build.VERSION.SDK_INT >= 34) ev.eventTimeNanos / 1000 else ev.eventTime * 1000

    private fun nowUs() = System.nanoTime() / 1000
    private fun f(v: Float) = "%.1f".format(v)
    private fun f2(v: Float) = "%.3f".format(v)

    companion object {
        private const val TAG = "inkwire"
        private const val FLUSH_MS = 1000L

        fun actionName(a: Int): String = when (a) {
            MotionEvent.ACTION_DOWN -> "down"
            MotionEvent.ACTION_UP -> "up"
            MotionEvent.ACTION_MOVE -> "move"
            MotionEvent.ACTION_CANCEL -> "cancel"
            MotionEvent.ACTION_POINTER_DOWN -> "pdown"
            MotionEvent.ACTION_POINTER_UP -> "pup"
            MotionEvent.ACTION_HOVER_ENTER -> "henter"
            MotionEvent.ACTION_HOVER_MOVE -> "hmove"
            MotionEvent.ACTION_HOVER_EXIT -> "hexit"
            MotionEvent.ACTION_BUTTON_PRESS -> "bpress"
            MotionEvent.ACTION_BUTTON_RELEASE -> "brelease"
            else -> "a$a"
        }
    }
}
