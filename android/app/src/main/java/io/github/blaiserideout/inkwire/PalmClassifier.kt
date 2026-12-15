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
 * Knuckles ([knuckle], raw touch only, where nothing else rejects them): resting knuckles
 * reach the panel as weak, jittery, flickering contacts. While [knuckleActive], a pending
 * contact is also rejected when it is noisy (wanders back and forth instead of moving or
 * staying put), weak (peak pressure under [KnuckleParams.weakPressure], when the panel
 * reports pressure), or lands in a "rest zone": a spot where other contacts were rejected or
 * flickered (lifted within [KnuckleParams.minTapMs]) a moment ago. Such a short flicker is
 * dropped rather than sent as a tap. See [KnuckleParams] for every threshold.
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
        var neighbours = 0  // other contacts that landed close by at about the same time
        var inZone = false
        val net get() = hypot(x - x0, y - y0)
    }

    private class Zone(var x: Float, var y: Float, var hits: Int, var firstMs: Long, var lastMs: Long)

    private val contacts = HashMap<Int, Contact>()
    private val zones = ArrayList<Zone>()

    /**
     * Feeds one sample of contact [id] and returns its classification. [majorMm]/[minorMm] are
     * the touch ellipse axes in millimetres (0 when the panel doesn't report them). [xMm]/[yMm]
     * (NaN = unknown) and [pressure] (0..1, negative = not reported) feed the knuckle checks.
     */
    fun update(
        id: Int, tMs: Long, majorMm: Float, minorMm: Float,
        reportedPalm: Boolean, penDown: Boolean,
        xMm: Float = Float.NaN, yMm: Float = Float.NaN, pressure: Float = -1f,
    ): Kind {
        val c = contacts.getOrPut(id) { newContact(id, tMs, penDown, xMm, yMm) }
        track(c, tMs, majorMm, minorMm, xMm, yMm, pressure)
        if (c.kind == Kind.PALM) {
            if (knuckleActive && c.hasPos && c.why.startsWith("knuckle")) hitZone(c.x, c.y, tMs)
            return Kind.PALM
        }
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
                else -> knuckleReason(c, life)?.let { palm(c, it) } ?: run { c.kind = Kind.FINGER }
            }
        }
        c.lastMs = tMs
        onSummary?.invoke(summary(id, c, tMs, lifted = true))
        return c.kind
    }

    fun kind(id: Int): Kind? = contacts[id]?.kind

    /** The contact lifted (or was cancelled); forget it. */
    fun remove(id: Int) { contacts.remove(id) }

    fun clear() {
        contacts.clear()
        zones.clear()
    }

    fun windowFor(penDown: Boolean): Long {
        val base = if (penDown) windowNearPenMs else windowMs
        return if (knuckleOn()) max(base, knuckle.windowMs) else base
    }

    /** Receives one line per lifted contact (features and verdict), for tuning. Null = off. */
    var onSummary: ((String) -> Unit)? = null

    // ---------------- internals ----------------

    private fun knuckleOn() = knuckleActive && knuckle.enabled && enabled

    private fun newContact(id: Int, tMs: Long, penDown: Boolean, xMm: Float, yMm: Float): Contact {
        val c = Contact(tMs, penDown)
        if (!xMm.isNaN() && knuckleOn()) {
            val k = knuckle
            pruneZones(tMs)
            c.inZone = zones.any { it.hits >= k.zoneHits && hypot(it.x - xMm, it.y - yMm) <= k.zoneRadiusMm }
            for ((oid, o) in contacts) {
                if (oid == id || !o.hasPos) continue
                if (tMs - o.startMs <= k.clusterMs && hypot(o.x - xMm, o.y - yMm) <= k.clusterMm) {
                    c.neighbours++
                    o.neighbours++
                }
            }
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
        if (why.startsWith("knuckle") && c.hasPos) hitZone(c.x, c.y, c.lastMs)
        return Kind.PALM
    }

    /** End of the pending window: FINGER unless a knuckle check rejects it. */
    private fun decide(c: Contact, tMs: Long) {
        if (knuckleOn()) {
            val why = knuckleReason(c, tMs - c.startMs)
            if (why != null) { palm(c, why); return }
        }
        c.kind = Kind.FINGER
    }

    /** Why [c] looks like a knuckle after [lifeMs] of samples, or null if it looks like a finger. */
    private fun knuckleReason(c: Contact, lifeMs: Long): String? {
        val k = knuckle
        if (c.inZone) return "knuckle:zone"
        if (k.weakPressure > 0f && c.peakPressure >= 0f && c.peakPressure < k.weakPressure) return "knuckle:weak"
        if (k.smallMajorMm > 0f && c.maxMajorMm > 0f && c.maxMajorMm < k.smallMajorMm) return "knuckle:small"
        val jitterPath = if (c.neighbours > 0) k.jitterPathMm * k.clusterFactor else k.jitterPathMm
        if (c.hasPos && c.path >= jitterPath && c.net < c.path * k.jitterStraightness) return "knuckle:jitter"
        if (k.sizeSwing > 0f && c.minMajorMm < Float.MAX_VALUE && c.samples >= 3 &&
            c.maxMajorMm >= c.minMajorMm * k.sizeSwing && lifeMs >= k.windowMs) return "knuckle:swing"
        return null
    }

    private fun hitZone(x: Float, y: Float, tMs: Long) {
        val k = knuckle
        pruneZones(tMs)
        val z = zones.firstOrNull { hypot(it.x - x, it.y - y) <= k.zoneRadiusMm }
        if (z == null) {
            zones += Zone(x, y, 1, tMs, tMs)
        } else {
            if (tMs - z.lastMs > 0 || z.hits == 0) z.hits++
            z.x = (z.x + x) / 2f; z.y = (z.y + y) / 2f
            z.lastMs = tMs
        }
    }

    private fun pruneZones(tMs: Long) {
        val k = knuckle
        zones.removeAll { tMs - it.lastMs > (if (it.hits >= k.zoneHits) k.zoneHoldMs else k.zoneMemoryMs) }
    }

    private fun window(c: Contact): Long {
        val base = if (c.nearPen) windowNearPenMs else windowMs
        if (!knuckleOn()) return base
        val k = knuckle
        return max(base, if (c.neighbours > 0) k.clusterWindowMs else k.windowMs)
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
        append(" neighbours=").append(c.neighbours)
        if (c.inZone) append(" inZone")
        if (c.nearPen) append(" nearPen")
    }

    private fun f(v: Float) = "%.1f".format(v)
    private fun f2(v: Float) = "%.2f".format(v)
}

/**
 * Knuckle rejection thresholds (raw touch). Distances in millimetres, times in milliseconds,
 * pressure 0..1 of the panel's range. A value of 0 turns its check off. Read and written as
 * "key=value" pairs ([format]/[parse]) so they can be tuned from the settings screen.
 */
data class KnuckleParams(
    val enabled: Boolean = true,
    /** How long a new contact is held back while the checks look at it. */
    val windowMs: Long = 60,
    /** A contact that lifts sooner than this without becoming a finger is a flicker, not a tap. */
    val minTapMs: Long = 30,
    /** Noisy: moved at least this far in total… */
    val jitterPathMm: Float = 2.5f,
    /** …while ending up less than this fraction of it from where it started. */
    val jitterStraightness: Float = 0.5f,
    /** Weak: peak pressure under this (only when the panel reports pressure). 0 = off. */
    val weakPressure: Float = 0f,
    /** Small: contact never wider than this. 0 = off. */
    val smallMajorMm: Float = 0f,
    /** Unstable: biggest touch size at least this many times the smallest. 0 = off. */
    val sizeSwing: Float = 0f,
    /** Rest zone: rejected contacts and flickers this close together count as one spot… */
    val zoneRadiusMm: Float = 12f,
    /** …and the spot rejects new contacts once it has this many… */
    val zoneHits: Int = 2,
    /** …within this time of each other… */
    val zoneMemoryMs: Long = 600,
    /** …until it has been quiet this long. */
    val zoneHoldMs: Long = 500,
    /** Contacts landing within [clusterMs] and [clusterMm] of each other (knuckles in a row)… */
    val clusterMs: Long = 150,
    val clusterMm: Float = 35f,
    /** …are watched for [clusterWindowMs] and need only [clusterFactor] of the jitter path. */
    val clusterWindowMs: Long = 90,
    val clusterFactor: Float = 0.6f,
) {
    fun format(): String = listOf(
        "on" to (if (enabled) "1" else "0"), "window" to windowMs, "minTap" to minTapMs,
        "jitterPath" to jitterPathMm, "straight" to jitterStraightness, "weak" to weakPressure,
        "small" to smallMajorMm, "swing" to sizeSwing, "zoneRadius" to zoneRadiusMm, "zoneHits" to zoneHits,
        "zoneMemory" to zoneMemoryMs, "zoneHold" to zoneHoldMs, "clusterMs" to clusterMs,
        "clusterMm" to clusterMm, "clusterWindow" to clusterWindowMs, "clusterFactor" to clusterFactor,
    ).joinToString(" ") { (k, v) -> "$k=$v" }

    companion object {
        /** Applies "key=value" pairs (spaces or commas between) over [base]; unknown keys are listed in the error. */
        fun parse(text: String, base: KnuckleParams = KnuckleParams()): Pair<KnuckleParams, String> {
            var p = base
            val bad = ArrayList<String>()
            for (tok in text.split(' ', ',', '\n', '\t').filter { it.isNotBlank() }) {
                val kv = tok.split('=', limit = 2)
                val v = kv.getOrNull(1)?.trim()
                val fv = v?.toFloatOrNull()
                if (fv == null) { bad += tok; continue }
                val lv = fv.toLong()
                p = when (kv[0].trim()) {
                    "on" -> p.copy(enabled = fv != 0f)
                    "window" -> p.copy(windowMs = lv)
                    "minTap" -> p.copy(minTapMs = lv)
                    "jitterPath" -> p.copy(jitterPathMm = fv)
                    "straight" -> p.copy(jitterStraightness = fv)
                    "weak" -> p.copy(weakPressure = fv)
                    "small" -> p.copy(smallMajorMm = fv)
                    "swing" -> p.copy(sizeSwing = fv)
                    "zoneRadius" -> p.copy(zoneRadiusMm = fv)
                    "zoneHits" -> p.copy(zoneHits = fv.toInt())
                    "zoneMemory" -> p.copy(zoneMemoryMs = lv)
                    "zoneHold" -> p.copy(zoneHoldMs = lv)
                    "clusterMs" -> p.copy(clusterMs = lv)
                    "clusterMm" -> p.copy(clusterMm = fv)
                    "clusterWindow" -> p.copy(clusterWindowMs = lv)
                    "clusterFactor" -> p.copy(clusterFactor = fv)
                    else -> { bad += tok; p }
                }
            }
            return p to (if (bad.isEmpty()) "" else "not understood: ${bad.joinToString(" ")}")
        }
    }
}
