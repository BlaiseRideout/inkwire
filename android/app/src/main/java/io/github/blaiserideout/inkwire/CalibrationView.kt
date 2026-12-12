package io.github.blaiserideout.inkwire

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.widget.CheckBox
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import io.github.blaiserideout.inkwire.Calibration.Hold
import io.github.blaiserideout.inkwire.Calibration.Meas
import io.github.blaiserideout.inkwire.Calibration.SweepPoint
import kotlin.math.atan2
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

/**
 * Full-screen touch / pen calibration: tap targets across the screen (dense near the edges
 * and corners), then for the pen hold the nib still at five spots and lean the pen all the
 * way round so the tilt offset can be measured. Records Android's positions and, with
 * Shizuku, the raw kernel stream for the same contacts; [Calibration.analyze] does the rest.
 *
 * No cursor is drawn while you aim: seeing where the tablet thinks you are would make you
 * correct for it and hide the error being measured.
 */
@SuppressLint("ViewConstructor")
class CalibrationView(
    context: Context,
    private val host: Host,
) : FrameLayout(context) {
    interface Host {
        /** View size and density. */
        fun geometry(): Calibration.Geometry
        /** Current display rotation (the tablet may be turned round mid-run). */
        fun rotation(): Int
        /** Start or stop the raw streams for a calibration session. */
        fun setRawStreams(on: Boolean)
        /** Raw stream state in words ("" = running). */
        fun rawStatus(): String
        /** Lines for the report about the devices and Android's mapping (may block). */
        fun deviceReport(): List<String>
        /** Write the report and samples; returns where they went. */
        fun saveFiles(tool: Int, report: String, samples: String): String
        fun useMaps(maps: List<Calibration.DisplacementMap>)
        fun shareReport(text: String)
        fun close()
    }

    private enum class Phase { INTRO, GRID, SWEEP, ANALYZING, RESULTS }

    private class Sample(val tUs: Long, val x: Double, val y: Double, val sx: Double, val sy: Double)

    private val main = Handler(Looper.getMainLooper())
    private var phase = Phase.INTRO
    private var tool = Calibration.PEN
    private lateinit var geo: Calibration.Geometry

    private var targets: List<Pair<Double, Double>> = emptyList()
    private var order: List<Pair<Int, Int>> = emptyList()  // (pass, target index)
    private var step = 0
    private val holds = ArrayList<Hold>()
    private val sweeps = ArrayList<SweepPoint>()
    private var sweepTargets: List<Pair<Double, Double>> = emptyList()
    private var sweepIndex = 0
    private var sweepGroup = 0
    private var sweepStartUs = 0L
    private var sweepTimeUs = 0L
    private val sweepSectors = BooleanArray(8)
    private var sweepMaxLean = 0.0
    private var result: Calibration.Result? = null

    // The contact being measured.
    private var pointerId = -1
    private var downUs = 0L
    private val contact = ArrayList<Sample>()
    private var flash = 0  // 1 = accepted, -1 = rejected
    private var hint = ""
    /** Targets given up on with Skip: (pass, target index). A dead spot is a finding too. */
    private val skipped = ArrayList<Pair<Int, Int>>()
    /** The Skip button, where it was last drawn. */
    private val skipRect = RectF()

    // Raw samples (view px; tilt feature in view axes), last few seconds.
    private val rawTouch = ArrayDeque<Sample>()
    private val rawPen = ArrayDeque<Sample>()
    private var rawPenDownUs = 0L

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val text = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE; textSize = 30f; typeface = Typeface.DEFAULT
    }

    private val intro: LinearLayout
    private val rawLine: TextView
    private val twoPasses: CheckBox
    private val turnBetween: CheckBox
    /** Between the passes: waiting for the tablet to be turned round on the table. */
    private var awaitingTurn = false
    private var turnPasses = false
    private val results: LinearLayout
    private val reportText: TextView
    private val reportScroll: ScrollView
    private val useButton: TextView

    init {
        setWillNotDraw(false)
        setBackgroundColor(Color.BLACK)
        isClickable = true

        intro = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(56, 48, 56, 48)
            setBackgroundColor(0xEE202020.toInt())
        }
        intro.addView(label("Touch & pen calibration", 26f, Color.WHITE))
        intro.addView(label(
            "Touch each target where it is drawn, then hold still until it turns green. Nothing shows where " +
                "the tablet thinks you touched: that would make you aim for it.\n\n" +
                "Pen: hold it as you draw and look straight down at each cross (parallax counts as error). " +
                "After the grid comes the tilt test: put the nib on the cross, keep it planted, and lean the pen " +
                "all the way round in one slow circle without lifting, until the ring fills.\n\n" +
                "Finger: aim the middle of your fingertip. Finger results include your aim.\n\n" +
                "Back cancels at any time.", 16f, 0xFFDDDDDD.toInt(),
        ))
        rawLine = label("", 15f, 0xFF99CCFF.toInt())
        intro.addView(rawLine)
        twoPasses = CheckBox(context).apply {
            text = "Two passes (measures repeatability; twice as many targets)"
            setTextColor(Color.WHITE)
            isChecked = true
        }
        intro.addView(twoPasses)
        turnBetween = CheckBox(context).apply {
            text = "Turn the tablet round (flat on the table) for the second pass: separates your aim and " +
                "parallax from the tablet's own error"
            setTextColor(Color.WHITE)
            isChecked = true
        }
        intro.addView(turnBetween)
        intro.addView(button("Pen: full (edges and corners in detail)") { begin(Calibration.PEN, true) })
        intro.addView(button("Pen: quick (35 targets)") { begin(Calibration.PEN, false) })
        intro.addView(button("Pen: tilt test only") { begin(Calibration.PEN, false, tiltOnly = true) })
        intro.addView(button("Finger: full") { begin(Calibration.FINGER, true) })
        intro.addView(button("Finger: quick") { begin(Calibration.FINGER, false) })
        intro.addView(button("Close") { host.close() })
        addView(ScrollView(context).apply { addView(intro) },
            LayoutParams(dp(640), LayoutParams.WRAP_CONTENT, Gravity.CENTER))

        results = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 24, 24, 24)
            setBackgroundColor(0xE0181818.toInt())
            visibility = View.GONE
        }
        val buttons = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
        useButton = button("Use these corrections") { result?.let { host.useMaps(it.maps); useButton.text = "Corrections on" } }
        buttons.addView(useButton, LinearLayout.LayoutParams(0, -2, 1f))
        buttons.addView(button("Share") { result?.let { host.shareReport(it.text) } }, LinearLayout.LayoutParams(0, -2, 0.6f))
        buttons.addView(button("Hide") { toggleReport() }, LinearLayout.LayoutParams(0, -2, 0.6f))
        buttons.addView(button("Again") { showIntro() }, LinearLayout.LayoutParams(0, -2, 0.6f))
        buttons.addView(button("Close") { host.close() }, LinearLayout.LayoutParams(0, -2, 0.6f))
        results.addView(buttons)
        reportText = TextView(context).apply {
            typeface = Typeface.MONOSPACE
            textSize = 11f
            setTextColor(0xFFE8E8E8.toInt())
            setTextIsSelectable(true)
        }
        reportScroll = ScrollView(context).apply { addView(reportText) }
        results.addView(reportScroll, LinearLayout.LayoutParams(-1, -1))
        addView(results, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT, Gravity.END or Gravity.TOP))
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        // The report takes the right part of the screen; the plot shows on the left (Hide shows it all).
        results.layoutParams = (results.layoutParams as LayoutParams).apply { width = (w * 0.48f).toInt() }
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()

    private fun label(s: String, size: Float, color: Int) = TextView(context).apply {
        text = s; textSize = size; setTextColor(color); setPadding(0, 8, 0, 16)
    }

    private fun button(s: String, onClick: () -> Unit) = TextView(context).apply {
        text = s
        textSize = 16f
        setTextColor(Color.WHITE)
        setBackgroundColor(0xFF3A3A3A.toInt())
        setPadding(28, 22, 28, 22)
        gravity = Gravity.CENTER
        layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = 12; marginEnd = 8 }
        setOnClickListener { onClick() }
    }

    // ------------------------------------------------------------------ flow

    fun showIntro() {
        phase = Phase.INTRO
        intro.parent.let { (it as View).visibility = View.VISIBLE }
        results.visibility = View.GONE
        host.setRawStreams(true)
        refreshRawLine()
        invalidate()
    }

    fun refreshRawLine() {
        val s = host.rawStatus()
        rawLine.text = if (s.isEmpty()) "Raw streams: reading the touchscreen and pen nodes directly too, to compare with Android's."
            else "Raw streams: $s\n(Only Android's stream will be measured.)"
    }

    private fun begin(t: Int, full: Boolean, tiltOnly: Boolean = false) {
        tool = t
        geo = host.geometry()
        targets = Calibration.targets(geo, full)
        val rnd = java.util.Random()
        val passes = if (twoPasses.isChecked) 2 else 1
        turnPasses = passes == 2 && turnBetween.isChecked && !tiltOnly
        awaitingTurn = false
        order = if (tiltOnly) emptyList() else (0 until passes).flatMap { p -> targets.indices.shuffled(rnd).map { p to it } }
        step = 0
        holds.clear(); sweeps.clear(); skipped.clear()
        sweepTargets = Calibration.sweepTargets(geo)
        sweepIndex = 0; sweepGroup = 0
        resetSweepTarget()
        result = null
        useButton.text = "Use these corrections"
        hint = ""
        (intro.parent as View).visibility = View.GONE
        phase = if (tiltOnly) Phase.SWEEP else Phase.GRID
        invalidate()
    }

    private fun resetSweepTarget() {
        sweepSectors.fill(false)
        sweepTimeUs = 0
        sweepMaxLean = 0.0
    }

    /** Back: leave the current step (cancels a run). Returns false when there's nothing to leave. */
    fun back(): Boolean {
        when (phase) {
            Phase.GRID, Phase.SWEEP -> showIntro()
            Phase.INTRO, Phase.RESULTS -> host.close()
            Phase.ANALYZING -> {}
        }
        return true
    }

    private fun finishGrid() {
        if (tool == Calibration.PEN) {
            phase = Phase.SWEEP
            hint = ""
            invalidate()
        } else analyze()
    }

    private fun analyze() {
        phase = Phase.ANALYZING
        invalidate()
        val g = geo; val t = tool
        val h = ArrayList(holds); val s = ArrayList(sweeps)
        val miss = skipped.map { targets[it.second] }
        Thread {
            val extra = try { host.deviceReport() } catch (e: Exception) { listOf("device report failed: ${e.message}") }
            val r = Calibration.analyze(g, t, h, s, extra, miss)
            val where = try { host.saveFiles(t, r.text, samplesCsv(h, s)) } catch (e: Exception) { "not saved: ${e.message}" }
            main.post {
                result = Calibration.Result(r.text + "\nSaved to $where\n", r.maps, r.arrows)
                phase = Phase.RESULTS
                reportText.text = result!!.text
                results.visibility = View.VISIBLE
                reportScroll.visibility = View.VISIBLE
                useButton.isEnabled = r.maps.isNotEmpty()
                invalidate()
            }
        }.start()
    }

    private fun toggleReport() {
        reportScroll.visibility = if (reportScroll.visibility == View.VISIBLE) View.GONE else View.VISIBLE
        results.layoutParams = (results.layoutParams as LayoutParams).apply {
            height = if (reportScroll.visibility == View.VISIBLE) LayoutParams.MATCH_PARENT else LayoutParams.WRAP_CONTENT
        }
        results.setBackgroundColor(if (reportScroll.visibility == View.VISIBLE) 0xE0181818.toInt() else 0x80181818.toInt())
    }

    private fun samplesCsv(h: List<Hold>, s: List<SweepPoint>): String = buildString {
        append("# view ${geo.width}x${geo.height} px, ${geo.pxPerMmX} x ${geo.pxPerMmY} px/mm, rotation ${geo.rotation}\n")
        append("kind,target,pass,group,target_x,target_y,android_x,android_y,android_sx,android_sy,raw_x,raw_y,raw_sx,raw_sy,spread_mm,rotation,turned\n")
        fun m(v: Meas?) = if (v == null) ",,," else "${v.x},${v.y},${v.sx},${v.sy}"
        for (x in h) append("hold,${x.target},${x.pass},,${x.tx},${x.ty},${m(x.android)},${m(x.raw)},${x.spreadMm},${x.rotation},${if (x.turned) 1 else 0}\n")
        for (x in s) append("sweep,,,${x.group},${x.tx},${x.ty},${m(x.android)},${m(x.raw)},,${x.rotation},\n")
    }

    // ------------------------------------------------------------------ raw input (main thread)

    /** Raw touchscreen contacts, in view pixels. Only single-finger frames are kept. */
    fun onRawTouch(tUs: Long, contacts: List<InputCapture.RawContact>) {
        if (phase != Phase.GRID || tool != Calibration.FINGER) return
        val down = contacts.filter { it.down }
        if (down.size == 1) push(rawTouch, Sample(tUs, down[0].x.toDouble(), down[0].y.toDouble(), 0.0, 0.0))
    }

    /** Raw pen sample, in view pixels with its tilt feature in view axes. */
    fun onRawPen(tUs: Long, x: Double, y: Double, sx: Double, sy: Double, touching: Boolean) {
        if (tool != Calibration.PEN || (phase != Phase.GRID && phase != Phase.SWEEP)) return
        if (!touching) return
        if (rawPen.isEmpty() || tUs - rawPen.last().tUs > 50_000) rawPenDownUs = tUs
        push(rawPen, Sample(tUs, x, y, sx, sy))
        // The kernel sees the pen down but Android hasn't delivered a touch: say so, since
        // that's a different fault from a digitizer that doesn't see the pen at all.
        if (pointerId < 0 && tUs - rawPenDownUs > 250_000) {
            val msg = "The pen's own node reports contact here (Shizuku), but Android doesn't pass it on"
            if (hint != msg) { hint = msg; invalidate() }
        }
    }

    private fun push(q: ArrayDeque<Sample>, s: Sample) {
        q.addLast(s)
        while (q.isNotEmpty() && q.first().tUs < s.tUs - 5_000_000) q.removeFirst()
    }

    // ------------------------------------------------------------------ Android input

    private fun matches(ev: MotionEvent, i: Int): Boolean {
        val t = ev.getToolType(i)
        return if (tool == Calibration.PEN) t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER
            else t == MotionEvent.TOOL_TYPE_FINGER
    }

    private fun timeUs(ev: MotionEvent, h: Int): Long = if (Build.VERSION.SDK_INT >= 34) {
        (if (h < 0) ev.eventTimeNanos else ev.getHistoricalEventTimeNanos(h)) / 1000
    } else (if (h < 0) ev.eventTime else ev.getHistoricalEventTime(h)) * 1000

    private fun sample(ev: MotionEvent, i: Int, h: Int): Sample {
        val (sx, sy) = if (tool == Calibration.PEN) Calibration.penTiltFeature(
            if (h < 0) ev.getAxisValue(MotionEvent.AXIS_TILT, i) else ev.getHistoricalAxisValue(MotionEvent.AXIS_TILT, i, h),
            if (h < 0) ev.getAxisValue(MotionEvent.AXIS_ORIENTATION, i) else ev.getHistoricalAxisValue(MotionEvent.AXIS_ORIENTATION, i, h),
        ) else 0.0 to 0.0
        val x = if (h < 0) ev.getX(i) else ev.getHistoricalX(i, h)
        val y = if (h < 0) ev.getY(i) else ev.getHistoricalY(i, h)
        return Sample(timeUs(ev, h), x.toDouble(), y.toDouble(), sx, sy)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(ev: MotionEvent): Boolean {
        if (phase != Phase.GRID && phase != Phase.SWEEP) return super.onTouchEvent(ev)
        val action = ev.actionMasked
        if (awaitingTurn) {
            if (action == MotionEvent.ACTION_UP) { awaitingTurn = false; invalidate() }
            return true
        }
        if (pointerId < 0) {
            if (action == MotionEvent.ACTION_DOWN || action == MotionEvent.ACTION_POINTER_DOWN) {
                val i = ev.actionIndex
                if (skipRect.contains(ev.getX(i), ev.getY(i))) {
                    skip()
                    return true
                }
                if (!matches(ev, i)) {
                    hint = "That touch came in as a " + toolName(ev.getToolType(i)) +
                        "; this run measures the " + (if (tool == Calibration.PEN) "pen" else "finger")
                    invalidate()
                    return true
                }
                // Fingers: one at a time, or the touch can't be told apart in the raw stream.
                if (tool == Calibration.FINGER && ev.pointerCount > 1) return true
                pointerId = ev.getPointerId(i)
                downUs = timeUs(ev, -1)
                contact.clear()
                contact += sample(ev, i, -1)
                flash = 0
                if (phase == Phase.SWEEP) sweepStartUs = downUs
                invalidate()
            }
            return true
        }
        val i = ev.findPointerIndex(pointerId)
        if (i < 0) { pointerId = -1; return true }
        if (tool == Calibration.FINGER && ev.pointerCount > 1) {
            // A second finger: this touch doesn't count.
            pointerId = -1
            hint = "One finger at a time"
            invalidate()
            return true
        }
        for (h in 0 until ev.historySize) contact += sample(ev, i, h)
        contact += sample(ev, i, -1)
        val lifted = action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL ||
            (action == MotionEvent.ACTION_POINTER_UP && ev.actionIndex == i)
        if (phase == Phase.SWEEP) trackSweep()
        if (lifted) {
            pointerId = -1
            val samples = ArrayList(contact)
            val cancelled = action == MotionEvent.ACTION_CANCEL
            // Give the raw stream a moment to deliver the same contact.
            main.postDelayed({ if (!cancelled) finishContact(samples) }, 80)
        }
        invalidate()
        return true
    }

    private fun toolName(t: Int) = when (t) {
        MotionEvent.TOOL_TYPE_FINGER -> "finger"
        MotionEvent.TOOL_TYPE_STYLUS -> "pen"
        MotionEvent.TOOL_TYPE_ERASER -> "eraser"
        MotionEvent.TOOL_TYPE_MOUSE -> "mouse"
        5 -> "palm"
        else -> "unknown tool"
    }

    /** Gives up on the current target (it never registers) and notes it for the report. */
    private fun skip() {
        when (phase) {
            Phase.GRID -> if (step < order.size) {
                skipped += order[step]
                hint = ""
                flash = 0
                advance()
            }
            Phase.SWEEP -> {
                sweepIndex++
                resetSweepTarget()
                hint = ""
                if (sweepIndex >= sweepTargets.size) analyze()
            }
            else -> {}
        }
        invalidate()
    }

    /**
     * Keeps Android's edge back gesture off the current target: a touch near the left or
     * right edge could otherwise go to the system instead of the app.
     */
    private fun excludeGestures(x: Float, y: Float) {
        val r = mm(12.0).toInt()
        val xi = x.toInt(); val yi = y.toInt()
        systemGestureExclusionRects = listOf(android.graphics.Rect(xi - r, yi - r, xi + r, yi + r))
    }

    private fun median(v: List<Double>): Double = v.sorted().let { if (it.isEmpty()) Double.NaN else it[it.size / 2] }

    private fun rawMedian(q: ArrayDeque<Sample>, t0: Long, t1: Long): Meas? {
        val s = q.filter { it.tUs in t0..t1 }
        if (s.size < 2) return null
        return Meas(median(s.map { it.x }), median(s.map { it.y }), median(s.map { it.sx }), median(s.map { it.sy }))
    }

    private fun finishContact(samples: List<Sample>) {
        if (phase == Phase.SWEEP) { finishSweepContact(samples); return }
        if (phase != Phase.GRID || step >= order.size) return
        val settle = if (tool == Calibration.PEN) 120_000L else 100_000L
        val t1 = samples.last().tUs - 40_000
        // Use where the contact came to rest before lifting, not where it landed: you may
        // slide the nib onto the cross first. Walk back from the lift while the position stays
        // within a small radius of the final one (at most 300 ms).
        val still = if (tool == Calibration.PEN) 0.25 else 0.8  // mm
        val end = samples.lastOrNull { it.tUs <= t1 }
        var t0 = samples.first().tUs + settle
        if (end != null) {
            val rest = samples.filter { it.tUs in (t1 - 300_000)..t1 }.reversed()
            val moved = rest.firstOrNull {
                hypot((it.x - end.x) / geo.pxPerMmX, (it.y - end.y) / geo.pxPerMmY) > still
            }
            t0 = maxOf(t0, moved?.tUs?.plus(1) ?: (t1 - 300_000))
        }
        val win = samples.filter { it.tUs in t0..t1 }
        if (t1 - t0 < 60_000 || win.size < 3) {
            hint = "Hold still a moment longer"
            flash = -1
            invalidate()
            return
        }
        val mx = median(win.map { it.x }); val my = median(win.map { it.y })
        val (pass, ti) = order[step]
        val (tx, ty) = targets[ti]
        val errMm = hypot((mx - tx) / geo.pxPerMmX, (my - ty) / geo.pxPerMmY)
        val reject = if (tool == Calibration.PEN) 5.0 else 9.0
        if (errMm > reject) {
            hint = "That was ${"%.0f".format(errMm)} mm away: missed? Try again"
            flash = -1
            invalidate()
            return
        }
        val spread = median(win.map { hypot((it.x - mx) / geo.pxPerMmX, (it.y - my) / geo.pxPerMmY) })
        val android = Meas(mx, my, median(win.map { it.sx }), median(win.map { it.sy }))
        val raw = rawMedian(if (tool == Calibration.PEN) rawPen else rawTouch, t0, t1)
        holds += Hold(ti, pass, tx, ty, android, raw, spread, host.rotation(), turned = turnPasses && pass == 1)
        hint = ""
        flash = 1
        advance()
        invalidate()
    }

    private fun advance() {
        step++
        if (step >= order.size) finishGrid()
        else if (turnPasses && order[step].first == 1 && order[step - 1].first == 0) awaitingTurn = true
    }

    private fun trackSweep() {
        val skipUs = 100_000L
        for (s in contact) {
            if (s.tUs < sweepStartUs + skipUs) continue
            val lean = hypot(s.sx, s.sy)
            sweepMaxLean = max(sweepMaxLean, lean)
            if (lean >= SWEEP_LEAN) {
                val a = (atan2(s.sy, s.sx) + Math.PI) / (2 * Math.PI) * 8
                sweepSectors[min(7, a.toInt())] = true
            }
        }
    }

    private fun sweepDone(): Boolean =
        sweepSectors.all { it } && sweepTimeUs >= 3_000_000 ||
            // This stream reports no tilt: a still hold is all there is to measure.
            sweepMaxLean < 0.05 && sweepTimeUs >= 3_000_000

    private fun finishSweepContact(samples: List<Sample>) {
        val (tx, ty) = sweepTargets[sweepIndex]
        val use = samples.filter { it.tUs >= samples.first().tUs + 100_000 && it.tUs <= samples.last().tUs - 40_000 }
        if (use.isNotEmpty()) {
            val far = hypot((median(use.map { it.x }) - tx) / geo.pxPerMmX, (median(use.map { it.y }) - ty) / geo.pxPerMmY)
            if (far > 6.0) {
                hint = "Put the nib on the cross"
                invalidate()
                return
            }
            val raw = rawPen.toList()
            var j = 0
            for (s in use) {
                // The raw sample nearest in time, if one is close.
                while (j + 1 < raw.size && raw[j + 1].tUs <= s.tUs) j++
                val c = listOfNotNull(raw.getOrNull(j), raw.getOrNull(j + 1)).minByOrNull { kotlin.math.abs(it.tUs - s.tUs) }
                val r = c?.takeIf { kotlin.math.abs(it.tUs - s.tUs) <= 6_000 }
                sweeps += SweepPoint(sweepGroup, tx, ty, Meas(s.x, s.y, s.sx, s.sy), r?.let { Meas(it.x, it.y, it.sx, it.sy) }, host.rotation())
            }
            sweepGroup++
            sweepTimeUs += use.last().tUs - use.first().tUs
        }
        if (sweepDone()) {
            sweepIndex++
            resetSweepTarget()
            hint = ""
            if (sweepIndex >= sweepTargets.size) analyze()
        } else if (sweepMaxLean < 0.05 && sweepTimeUs > 0) {
            hint = "No tilt reported yet: lean the pen further"
        }
        invalidate()
    }

    // ------------------------------------------------------------------ drawing

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        when (phase) {
            Phase.GRID -> drawGrid(canvas)
            Phase.SWEEP -> drawSweep(canvas)
            Phase.ANALYZING -> {
                skipRect.setEmpty()
                centered(canvas, "Working out the results…", height / 2f)
            }
            Phase.RESULTS -> drawResults(canvas)
            Phase.INTRO -> {}
        }
    }

    private fun mm(v: Double) = (v * geo.pxPerMmX).toFloat()

    private fun drawCross(c: Canvas, x: Float, y: Float, color: Int) {
        paint.style = Paint.Style.STROKE
        paint.color = color
        paint.strokeWidth = 1.5f
        val arm = mm(if (tool == Calibration.PEN) 4.0 else 6.0)
        c.drawLine(x - arm, y, x + arm, y, paint)
        c.drawLine(x, y - arm, x, y + arm, paint)
        c.drawCircle(x, y, mm(if (tool == Calibration.PEN) 1.5 else 4.0), paint)
    }

    private fun centered(c: Canvas, s: String, y: Float) {
        val w = text.measureText(s)
        c.drawText(s, (width - w) / 2f, y, text)
    }

    private fun statusLines(c: Canvas, ty: Float, lines: List<String>) {
        // Keep the words away from the target.
        var y = if (ty > height / 2f) height * 0.3f else height * 0.7f
        for (l in lines) { centered(c, l, y); y += 42f }
        // Skip, for a target that never registers (a dead spot is worth knowing about).
        val label = "Skip: doesn't register"
        val w = text.measureText(label) + 48f
        skipRect.set((width - w) / 2f, y, (width + w) / 2f, y + 64f)
        paint.style = Paint.Style.STROKE
        paint.strokeWidth = 2f
        paint.color = 0xFF888888.toInt()
        c.drawRect(skipRect, paint)
        c.drawText(label, skipRect.left + 24f, skipRect.top + 43f, text)
    }

    private fun drawGrid(c: Canvas) {
        if (step >= order.size) return
        if (awaitingTurn) {
            skipRect.setEmpty()
            centered(c, "First pass done. Turn the tablet round 180° on the table", height / 2f - 30f)
            centered(c, "(the screen stays as it is), sit as before, then tap anywhere to go on", height / 2f + 20f)
            return
        }
        val (pass, ti) = order[step]
        val (x, y) = targets[ti]
        val color = when {
            pointerId >= 0 -> 0xFFFFD54F.toInt()
            flash == -1 -> 0xFFFF6E6E.toInt()
            else -> Color.WHITE
        }
        drawCross(c, x.toFloat(), y.toFloat(), color)
        excludeGestures(x.toFloat(), y.toFloat())
        val passes = order.maxOf { it.first } + 1
        statusLines(c, y.toFloat(), listOfNotNull(
            "${step + 1} / ${order.size}" + (if (passes > 1) "  (pass ${pass + 1} of $passes)" else ""),
            hint.ifEmpty { null },
        ))
    }

    private fun drawSweep(c: Canvas) {
        if (sweepIndex >= sweepTargets.size) return
        val (xd, yd) = sweepTargets[sweepIndex]
        val x = xd.toFloat(); val y = yd.toFloat()
        excludeGestures(x, y)
        drawCross(c, x, y, if (pointerId >= 0) 0xFFFFD54F.toInt() else Color.WHITE)
        val r = mm(12.0)
        paint.style = Paint.Style.STROKE
        paint.strokeWidth = mm(2.0)
        for (s in 0 until 8) {
            paint.color = if (sweepSectors[s]) 0xFF66BB6A.toInt() else 0xFF444444.toInt()
            // Sector s covers feature angles (s/8 * 360° - 180°); same direction on screen.
            val start = Math.toDegrees(s / 8.0 * 2 * Math.PI - Math.PI).toFloat()
            c.drawArc(RectF(x - r, y - r, x + r, y + r), start + 2, 41f, false, paint)
        }
        val live = if (pointerId >= 0 && contact.size > 1) contact.last().tUs - contact.first().tUs else 0L
        statusLines(c, y, listOfNotNull(
            "Tilt test ${sweepIndex + 1} / ${sweepTargets.size}: nib on the cross, keep it planted,",
            "circle the top of the pen round without lifting until the ring is green " +
                "(${"%.0f".format(min(3.0, (sweepTimeUs + live) / 1e6))} / 3 s)",
            hint.ifEmpty { null },
        ))
    }

    private fun drawResults(c: Canvas) {
        val r = result ?: return
        // Arrows from each target to where it was reported, magnified 10x (tilt removed).
        val mag = 10.0
        paint.style = Paint.Style.FILL
        paint.color = 0xFF777777.toInt()
        for ((x, y) in targets) c.drawCircle(x.toFloat(), y.toFloat(), 3f, paint)
        paint.strokeWidth = 2f
        for (a in r.arrows) {
            paint.color = if (a.raw) 0xFFFFA726.toInt() else 0xFF4FC3F7.toInt()
            val ex = (a.tx + (a.mx - a.tx) * mag).toFloat(); val ey = (a.ty + (a.my - a.ty) * mag).toFloat()
            c.drawLine(a.tx.toFloat(), a.ty.toFloat(), ex, ey, paint)
            c.drawCircle(ex, ey, 3f, paint)
        }
        val y = height - 40f
        paint.color = Color.WHITE
        c.drawLine(40f, y, 40f + mm(1.0) * mag.toFloat(), y, paint)
        c.drawText("1 mm error (arrows ×10)   blue: Android   orange: raw", 60f + mm(1.0) * mag.toFloat(), y + 10f, text)
    }

    companion object {
        /** A lean of 25° or more counts towards covering a direction in the tilt test. */
        private val SWEEP_LEAN = kotlin.math.sin(Math.toRadians(25.0))
    }
}
