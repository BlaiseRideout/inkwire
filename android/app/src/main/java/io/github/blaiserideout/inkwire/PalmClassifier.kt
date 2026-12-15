package io.github.blaiserideout.inkwire

import kotlin.math.hypot
import kotlin.math.max

/**
 * Per-contact palm rejection. The tablet's own (Wacom/Android) palm rejection comes first:
 * TOOL_TYPE_PALM, FLAG_CANCELED and ACTION_CANCEL always reject a contact. The size and shape
 * check here is a light fallback for palms the system misses, with deliberately loose
 * thresholds so real fingers are not filtered.
 *
 * Each new contact starts PENDING for a short window, because a palm lands edge first and its
 * contact patch grows over the first few tens of milliseconds. A contact becomes PALM if, at
 * any point, it is:
 * - reported as a palm by Android (TOOL_TYPE_PALM, or FLAG_CANCELED from the platform's own
 *   palm detection),
 * - larger than a fingertip (touch major above [palmMajorMm]), or
 * - a long, thin patch (the edge of the hand: major at least [edgeMajorMm] and major/minor of
 *   at least [edgeElongation]).
 * PALM is sticky until the contact lifts, so a palm left on the screen after the pen lifts
 * stays rejected. Otherwise the contact becomes FINGER when the window ends.
 *
 * Knuckles ([knuckle], raw touch only, where nothing else rejects them): on the MovinkPad a
 * resting knuckle comes through as a chain of short contacts that the panel keeps dropping
 * and picking up again a few millimetres on, or as a contact whose size is unlike a
 * fingertip's, and the pen lands soon after it. While [knuckleActive], a pending contact is
 * rejected when it lands within [KnuckleParams.chainMs] and [KnuckleParams.chainMm] of a
 * contact that just lifted (a fingertip's next tap comes 100 ms or more later), when it lifts
 * within [KnuckleParams.minTapMs] (a flicker, dropped rather than sent as a tap), or when its
 * largest size in the window is outside [KnuckleParams.majorMin]..[KnuckleParams.majorMax]
 * (the panel's own size units, see [update]). And [penTouched]: a contact that landed less
 * than [KnuckleParams.penRestMs] before the pen touched is the drawing hand, rejected for
 * good. Thresholds come from finger and knuckle captures on the MovinkPad (2026-12-15).
 *
 * The pen is only a weak hint: a contact that lands while the pen is touching gets a slightly
 * lower size threshold and a longer window. Fingers are never blocked here (the host ignores
 * touch while the pen is in contact and resumes the moment it lifts).
 *
 * Pure Kotlin (no Android types) so it can be unit tested on the JVM.
 */
class PalmClassifier(
    var enabled: Boolean = true,
    val palmMajorMm: Float = 20f,
    val palmMajorNearPenMm: Float = 17f,
    val edgeMajorMm: Float = 14f,
    val edgeElongation: Float = 2.5f,
    val windowMs: Long = 25,
    val windowNearPenMs: Long = 50,
) {
    enum class Kind { PENDING, FINGER, PALM }

    /** Knuckle thresholds; changeable at any time. */
    @Volatile var knuckle = KnuckleParams()
    /** Knuckle checks on (raw touch mode with knuckle rejection enabled). */
    var knuckleActive = false

    private class Contact(val startMs: Long, val nearPen: Boolean) {
        var kind = Kind.PENDING
        var why = ""
        var maxMajorMm = 0f
        var minMajorMm = Float.MAX_VALUE
        var maxMinorMm = 0f
        var samples = 0
        var lastMs = startMs
        // Position track (mm), only fed in raw mode.
        var hasPos = false
        var x0 = 0f; var y0 = 0f
        var x = 0f; var y = 0f
        var path = 0f
        var maxStep = 0f
        var peakPressure = -1f
        var sumPressure = 0f
        var pressureSamples = 0
        var maxMajorRaw = -1  // largest panel size value seen in the window, -1 = not reported
        var chained = false  // landed right where another contact had just lifted
        val net get() = hypot(x - x0, y - y0)
    }

    private class Lift(val x: Float, val y: Float, val tMs: Long)

    private val contacts = HashMap<Int, Contact>()
    /** Recent lifts (raw mode), for the chain check. */
    private val lifts = ArrayDeque<Lift>()

    /**
     * Feeds one sample of contact [id] and returns its classification. [majorMm]/[minorMm] are
     * the touch ellipse axes in millimetres (0 when the panel doesn't report them). [xMm]/[yMm]
     * (NaN = unknown), [pressure] (0..1, negative = not reported) and [majorRaw] (the panel's
     * own ABS_MT_TOUCH_MAJOR value, negative = not reported) feed the knuckle checks.
     */
    fun update(
        id: Int, tMs: Long, majorMm: Float, minorMm: Float,
        reportedPalm: Boolean, penDown: Boolean,
        xMm: Float = Float.NaN, yMm: Float = Float.NaN, pressure: Float = -1f, majorRaw: Int = -1,
    ): Kind {
        val c = contacts.getOrPut(id) { newContact(tMs, penDown, xMm, yMm) }
        track(c, tMs, majorMm, minorMm, xMm, yMm, pressure)
        // Only the window counts: a fingertip flattens later, as it drags.
        if (majorRaw >= 0 && c.kind == Kind.PENDING && tMs - c.startMs < window(c) && majorRaw > c.maxMajorRaw) {
            c.maxMajorRaw = majorRaw
        }
        if (c.kind == Kind.PALM) return Kind.PALM
        if (reportedPalm) return palm(c, "reported")
        if (!enabled) {
            c.kind = Kind.FINGER
            return Kind.FINGER
        }
        val limit = if (c.nearPen) palmMajorNearPenMm else palmMajorMm
        if (c.maxMajorMm > limit) return palm(c, "size")
        if (majorMm >= edgeMajorMm && minorMm > 0f && majorMm / minorMm >= edgeElongation) return palm(c, "edge")
        if (c.kind == Kind.PENDING && tMs - c.startMs >= window(c)) decide(c, tMs)
        return c.kind
    }

    /** Re-evaluates a pending contact without a new sample (the finger may be perfectly still). */
    fun tick(id: Int, tMs: Long): Kind {
        val c = contacts[id] ?: return Kind.FINGER
        if (c.kind == Kind.PENDING && tMs - c.startMs >= window(c)) decide(c, tMs)
        return c.kind
    }

    /**
     * Contact [id] lifted at [tMs]; forgets it and returns its final kind: a contact still
     * pending becomes FINGER (a quick tap) unless the knuckle checks reject it.
     */
    fun lift(id: Int, tMs: Long): Kind {
        val c = contacts.remove(id) ?: return Kind.FINGER
        if (c.kind == Kind.PENDING) {
            val k = knuckle
            val life = tMs - c.startMs
            when {
                !knuckleActive || !k.enabled || !enabled -> c.kind = Kind.FINGER
                life < k.minTapMs -> palm(c, "knuckle:flicker")
                else -> knuckleReason(c)?.let { palm(c, it) } ?: run { c.kind = Kind.FINGER }
            }
        }
        c.lastMs = tMs
        if (knuckleActive && c.hasPos) {
            lifts.addLast(Lift(c.x, c.y, tMs))
            while (lifts.size > 16) lifts.removeFirst()
        }
        onSummary?.invoke(summary(id, c, tMs, lifted = true))
        return c.kind
    }

    /**
     * The pen touched down at [tMs]: contacts that landed less than [KnuckleParams.penRestMs]
     * before are the drawing hand and become PALM for good. Returns their ids.
     */
    fun penTouched(tMs: Long): List<Int> {
        if (!knuckleOn() || knuckle.penRestMs <= 0) return emptyList()
        val out = ArrayList<Int>()
        for ((id, c) in contacts) {
            if (c.kind != Kind.PALM && tMs - c.startMs in 0..knuckle.penRestMs) {
                palm(c, "knuckle:pen")
                out += id
            }
        }
        return out
    }

    fun kind(id: Int): Kind? = contacts[id]?.kind

    /** The contact lifted (or was cancelled); forget it. */
    fun remove(id: Int) { contacts.remove(id) }

    fun clear() {
        contacts.clear()
        lifts.clear()
    }

    fun windowFor(penDown: Boolean): Long {
        val base = if (penDown) windowNearPenMs else windowMs
        return if (knuckleOn()) max(base, knuckle.windowMs) else base
    }

    /** Receives one line per lifted contact (features and verdict), for tuning. Null = off. */
    var onSummary: ((String) -> Unit)? = null

    // ---------------- internals ----------------

    private fun knuckleOn() = knuckleActive && knuckle.enabled && enabled

    private fun newContact(tMs: Long, penDown: Boolean, xMm: Float, yMm: Float): Contact {
        val c = Contact(tMs, penDown)
        if (!xMm.isNaN() && knuckleOn()) {
            val k = knuckle
            while (lifts.isNotEmpty() && tMs - lifts.first().tMs > k.chainMs) lifts.removeFirst()
            c.chained = lifts.any { tMs - it.tMs in 0..k.chainMs && hypot(it.x - xMm, it.y - yMm) <= k.chainMm }
        }
        return c
    }

    private fun track(c: Contact, tMs: Long, majorMm: Float, minorMm: Float, xMm: Float, yMm: Float, pressure: Float) {
        c.samples++
        c.lastMs = tMs
        if (majorMm > c.maxMajorMm) c.maxMajorMm = majorMm
        if (majorMm > 0f && majorMm < c.minMajorMm) c.minMajorMm = majorMm
        if (minorMm > c.maxMinorMm) c.maxMinorMm = minorMm
        if (pressure >= 0f) {
            if (pressure > c.peakPressure) c.peakPressure = pressure
            c.sumPressure += pressure
            c.pressureSamples++
        }
        if (xMm.isNaN() || yMm.isNaN()) return
        if (!c.hasPos) {
            c.hasPos = true
            c.x0 = xMm; c.y0 = yMm; c.x = xMm; c.y = yMm
            return
        }
        val step = hypot(xMm - c.x, yMm - c.y)
        c.path += step
        if (step > c.maxStep) c.maxStep = step
        c.x = xMm; c.y = yMm
    }

    private fun palm(c: Contact, why: String): Kind {
        if (c.kind != Kind.PALM) c.why = why
        c.kind = Kind.PALM
        return Kind.PALM
    }

    /** End of the pending window: FINGER unless a knuckle check rejects it. */
    private fun decide(c: Contact, tMs: Long) {
        if (knuckleOn()) {
            val why = knuckleReason(c)
            if (why != null) { palm(c, why); return }
        }
        c.kind = Kind.FINGER
    }

    /** Why [c] looks like a knuckle, or null if it looks like a finger. */
    private fun knuckleReason(c: Contact): String? {
        val k = knuckle
        if (c.chained) return "knuckle:chain"
        if (c.maxMajorRaw >= 0) {
            if (k.majorMin > 0 && c.maxMajorRaw < k.majorMin) return "knuckle:small"
            if (k.majorMax > 0 && c.maxMajorRaw > k.majorMax) return "knuckle:big"
        }
        if (k.jitterPathMm > 0f && c.hasPos && c.path >= k.jitterPathMm && c.net < c.path * k.jitterStraightness) {
            return "knuckle:jitter"
        }
        return null
    }

    private fun window(c: Contact): Long {
        val base = if (c.nearPen) windowNearPenMs else windowMs
        return if (knuckleOn()) max(base, knuckle.windowMs) else base
    }

    private fun summary(id: Int, c: Contact, tMs: Long, lifted: Boolean): String = buildString {
        append("contact ").append(id)
        append(if (lifted) " up " else " ").append(c.kind)
        if (c.why.isNotEmpty()) append('(').append(c.why).append(')')
        append(" life=").append(tMs - c.startMs).append("ms n=").append(c.samples)
        append(" major=").append(f(if (c.minMajorMm == Float.MAX_VALUE) 0f else c.minMajorMm)).append("..").append(f(c.maxMajorMm))
        append(" minor<=").append(f(c.maxMinorMm))
        if (c.peakPressure >= 0f) {
            append(" pressure peak=").append(f2(c.peakPressure))
            append(" mean=").append(f2(c.sumPressure / c.pressureSamples.coerceAtLeast(1)))
        }
        if (c.hasPos) {
            append(" path=").append(f(c.path)).append(" net=").append(f(c.net)).append(" maxStep=").append(f(c.maxStep))
            append(" at=").append(f(c.x0)).append(',').append(f(c.y0))
        }
        if (c.maxMajorRaw >= 0) append(" panelMajor<=").append(c.maxMajorRaw)
        if (c.chained) append(" chained")
        if (c.nearPen) append(" nearPen")
    }

    private fun f(v: Float) = "%.1f".format(v)
    private fun f2(v: Float) = "%.2f".format(v)
}

/**
 * Knuckle rejection thresholds (raw touch). Distances in millimetres, times in milliseconds.
 * A value of 0 turns its check off. Read and written as "key=value" pairs ([format]/[parse])
 * so they can be tuned from the settings screen. [majorMin]/[majorMax] are in the panel's
 * own size units, so they are off by default and set per panel ([forPanel]).
 */
data class KnuckleParams(
    val enabled: Boolean = true,
    /** How long a new contact is held back while the checks look at it. */
    val windowMs: Long = 40,
    /** A contact that lifts sooner than this without becoming a finger is a flicker, not a tap. */
    val minTapMs: Long = 40,
    /** Chain: a contact landing this soon after another lifted… */
    val chainMs: Long = 60,
    /** …this close to where it lifted is the same knuckle picked up again. */
    val chainMm: Float = 12f,
    /** Fingertip size band in the panel's ABS_MT_TOUCH_MAJOR units (largest value in the window). */
    val majorMin: Int = 0,
    val majorMax: Int = 0,
    /** Contacts that landed this long or less before the pen touched are the drawing hand. */
    val penRestMs: Long = 500,
    /** Noisy: moved at least this far in the window (0 = off)… */
    val jitterPathMm: Float = 0f,
    /** …while ending up less than this fraction of it from where it started. */
    val jitterStraightness: Float = 0.5f,
) {
    fun format(): String = listOf(
        "on" to (if (enabled) "1" else "0"), "window" to windowMs, "minTap" to minTapMs,
        "chainMs" to chainMs, "chainMm" to chainMm, "majorMin" to majorMin, "majorMax" to majorMax,
        "penRest" to penRestMs, "jitterPath" to jitterPathMm, "straight" to jitterStraightness,
    ).joinToString(" ") { (k, v) -> "$k=$v" }

    companion object {
        /**
         * Defaults for a touchscreen, by its evdev name: the size band where it is known.
         * MovinkPad 11 (Novatek): fingertips read 4..7 in their first 40 ms, knuckles 1..3 or 8+.
         */
        fun forPanel(name: String): KnuckleParams = when (name) {
            "NVTCapacitiveTouchScreen" -> KnuckleParams(majorMin = 4, majorMax = 7)
            else -> KnuckleParams()
        }

        /** Applies "key=value" pairs (spaces or commas between) over [base]; unknown keys are listed in the error. */
        fun parse(text: String, base: KnuckleParams = KnuckleParams()): Pair<KnuckleParams, String> {
            var p = base
            val bad = ArrayList<String>()
            for (tok in text.split(' ', ',', '\n', '\t').filter { it.isNotBlank() }) {
                val kv = tok.split('=', limit = 2)
                val fv = kv.getOrNull(1)?.trim()?.toFloatOrNull()
                if (fv == null) { bad += tok; continue }
                val lv = fv.toLong()
                p = when (kv[0].trim()) {
                    "on" -> p.copy(enabled = fv != 0f)
                    "window" -> p.copy(windowMs = lv)
                    "minTap" -> p.copy(minTapMs = lv)
                    "chainMs" -> p.copy(chainMs = lv)
                    "chainMm" -> p.copy(chainMm = fv)
                    "majorMin" -> p.copy(majorMin = fv.toInt())
                    "majorMax" -> p.copy(majorMax = fv.toInt())
                    "penRest" -> p.copy(penRestMs = lv)
                    "jitterPath" -> p.copy(jitterPathMm = fv)
                    "straight" -> p.copy(jitterStraightness = fv)
                    else -> { bad += tok; p }
                }
            }
            return p to (if (bad.isEmpty()) "" else "not understood: ${bad.joinToString(" ")}")
        }
    }
}
