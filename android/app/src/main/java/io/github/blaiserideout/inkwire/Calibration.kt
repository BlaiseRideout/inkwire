package io.github.blaiserideout.inkwire

import java.util.Locale
import kotlin.math.abs
import kotlin.math.atan2
import kotlin.math.cos
import kotlin.math.hypot
import kotlin.math.ln
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sin
import kotlin.math.sqrt

/**
 * Touch and pen calibration maths: precision statistics, the tilt offset, a smooth
 * displacement map (thin-plate spline) that corrects what's left, and the transform between
 * the raw kernel stream and what Android delivers. Pure Kotlin, so it's unit tested on the JVM.
 *
 * Units: positions come in view pixels (the full-screen view the app draws in) and all
 * analysis runs in millimetres. A tilt "feature" is the horizontal part of the pen's unit
 * axis vector, sin(tilt) * (direction the top of the pen leans), in view axes.
 */
object Calibration {
    const val FINGER = 0
    const val PEN = 1

    /** Wacom's published coordinate accuracy for its pen displays: ±0.5 mm in the centre. */
    const val WACOM_CENTER_SPEC_MM = 0.5
    /** Width of the band along the edges where EMR accuracy falls off. */
    const val EDGE_BAND_MM = 10.0
    /** Rule of thumb (not a Wacom figure) for that band: ±1 to 2 mm. */
    const val EDGE_BAND_MM_LIMIT = 2.0

    /** One measured position: view pixels, plus the pen's tilt feature (0 for fingers). */
    class Meas(val x: Double, val y: Double, val sx: Double = 0.0, val sy: Double = 0.0)

    /** One accepted touch on a target: the median of the still part of the contact. */
    class Hold(
        val target: Int, val pass: Int, val tx: Double, val ty: Double,
        val android: Meas?, val raw: Meas?, val spreadMm: Double,
        /** Display rotation when touched (Surface.ROTATION_*); -1 = the session's. */
        val rotation: Int = -1,
        /** Touched with the tablet turned round on the table (screen not rotated). */
        val turned: Boolean = false,
    )

    /** One sample of a tilt sweep: nib held still on (tx, ty) while the pen leans around. */
    class SweepPoint(
        val group: Int, val tx: Double, val ty: Double, val android: Meas?, val raw: Meas?,
        val rotation: Int = -1,
    )

    /**
     * Touches made with the screen turned round (the tablet flipped to cancel out your aim
     * bias) are turned back into the session's frame, so every target refers to one place
     * on the glass.
     */
    private fun flipped(g: Geometry, rotation: Int) = rotation >= 0 && (rotation - g.rotation).mod(4) == 2

    private fun flip(g: Geometry, m: Meas?) = m?.let { Meas(g.width - it.x, g.height - it.y, -it.sx, -it.sy) }

    /** View size and density. */
    class Geometry(val width: Int, val height: Int, val pxPerMmX: Double, val pxPerMmY: Double, val rotation: Int) {
        val widthMm get() = width / pxPerMmX
        val heightMm get() = height / pxPerMmY
    }

    /** Android's AXIS_TILT (radians from vertical) and AXIS_ORIENTATION to a tilt feature. */
    fun penTiltFeature(tilt: Float, orientation: Float): Pair<Double, Double> {
        // Orientation 0 = the pen's top points up the screen, clockwise positive.
        val s = sin(tilt.toDouble())
        return s * sin(orientation.toDouble()) to -s * cos(orientation.toDouble())
    }

    /** Linux ABS_TILT_X/Y (radians each) to a tilt feature in the device's own axes. */
    fun rawTiltFeature(tiltXRad: Double, tiltYRad: Double): Pair<Double, Double> {
        val a = kotlin.math.tan(tiltXRad)
        val b = kotlin.math.tan(tiltYRad)
        val n = sqrt(1 + a * a + b * b)
        return a / n to b / n
    }

    /** Target layout. Full: dense near the edges to see the falloff. Quick: a 7 x 5 grid. */
    fun targets(g: Geometry, full: Boolean): List<Pair<Double, Double>> {
        fun axis(lenMm: Double): List<Double> {
            if (!full) return (0 until if (lenMm > 200) 7 else 5).let { r ->
                val n = r.last
                r.map { 3.0 + (lenMm - 6.0) * it / n }
            }
            val inner = ArrayList<Double>()
            // Two rows inside the 10 mm edge band, then an even grid from 15 mm in.
            val a = 15.0; val b = lenMm - 15.0
            val steps = max(1, Math.round((b - a) / 35.0).toInt())
            for (i in 0..steps) inner += a + (b - a) * i / steps
            return listOf(3.0, 7.0) + inner + listOf(lenMm - 7.0, lenMm - 3.0)
        }
        val xs = axis(g.widthMm)
        val ys = axis(g.heightMm)
        return ys.flatMap { y -> xs.map { x -> x * g.pxPerMmX to y * g.pxPerMmY } }
    }

    /** Where the tilt sweeps happen: the centre and 25 mm in from each corner. */
    fun sweepTargets(g: Geometry): List<Pair<Double, Double>> {
        val w = g.widthMm; val h = g.heightMm
        return listOf(w / 2 to h / 2, 25.0 to 25.0, w - 25 to 25.0, w - 25 to h - 25, 25.0 to h - 25)
            .map { (x, y) -> x * g.pxPerMmX to y * g.pxPerMmY }
    }

    // ------------------------------------------------------------------ small linear algebra

    /** Solves A x = B (A n x n, B n x m) in place by Gaussian elimination; null if singular. */
    fun solve(a: Array<DoubleArray>, b: Array<DoubleArray>): Array<DoubleArray>? {
        val n = a.size
        val m = b[0].size
        for (c in 0 until n) {
            var p = c
            for (r in c + 1 until n) if (abs(a[r][c]) > abs(a[p][c])) p = r
            if (abs(a[p][c]) < 1e-12) return null
            if (p != c) {
                val t = a[p]; a[p] = a[c]; a[c] = t
                val u = b[p]; b[p] = b[c]; b[c] = u
            }
            val inv = 1.0 / a[c][c]
            for (r in c + 1 until n) {
                val f = a[r][c] * inv
                if (f == 0.0) continue
                val ar = a[r]; val ac = a[c]
                for (k in c until n) ar[k] -= f * ac[k]
                for (k in 0 until m) b[r][k] -= f * b[c][k]
            }
        }
        val x = Array(n) { DoubleArray(m) }
        for (r in n - 1 downTo 0) {
            for (k in 0 until m) {
                var s = b[r][k]
                for (c in r + 1 until n) s -= a[r][c] * x[c][k]
                x[r][k] = s / a[r][r]
            }
        }
        return x
    }

    /** out = M [x, y, 1] for a 2 x 3 affine map. */
    class Affine(val m: DoubleArray) {
        fun x(x: Double, y: Double) = m[0] * x + m[1] * y + m[2]
        fun y(x: Double, y: Double) = m[3] * x + m[4] * y + m[5]
        val scaleX get() = hypot(m[0], m[3])
        val scaleY get() = hypot(m[1], m[4])
        val rotationDeg get() = Math.toDegrees(atan2(m[3], m[0]))
        /** Angle between the mapped axes minus 90 degrees. */
        val shearDeg get() = Math.toDegrees(atan2(m[4], m[1]) - atan2(m[3], m[0])) - 90.0

        companion object {
            val IDENTITY = Affine(doubleArrayOf(1.0, 0.0, 0.0, 0.0, 1.0, 0.0))

            /** Least-squares fit of (ux, uy) = A (px, py). */
            fun fit(px: DoubleArray, py: DoubleArray, ux: DoubleArray, uy: DoubleArray): Affine? {
                if (px.size < 3) return null
                val ata = Array(3) { DoubleArray(3) }
                val atb = Array(3) { DoubleArray(2) }
                for (i in px.indices) {
                    val r = doubleArrayOf(px[i], py[i], 1.0)
                    for (a in 0 until 3) {
                        for (b in 0 until 3) ata[a][b] += r[a] * r[b]
                        atb[a][0] += r[a] * ux[i]; atb[a][1] += r[a] * uy[i]
                    }
                }
                val s = solve(ata, atb) ?: return null
                return Affine(doubleArrayOf(s[0][0], s[1][0], s[2][0], s[0][1], s[1][1], s[2][1]))
            }
        }
    }

    /**
     * Smoothing thin-plate spline from 2D points (mm) to 2D values (mm). lambda = 0 interpolates;
     * as lambda grows it tends to the best affine fit. [lambda] = +inf gives the affine fit.
     */
    class Tps private constructor(
        private val px: DoubleArray, private val py: DoubleArray,
        private val w: Array<DoubleArray>, private val a: Array<DoubleArray>,
    ) {
        fun eval(x: Double, y: Double): Pair<Double, Double> {
            var vx = a[0][0] + a[1][0] * x + a[2][0] * y
            var vy = a[0][1] + a[1][1] * x + a[2][1] * y
            for (i in px.indices) {
                val u = kernel(hypot(x - px[i], y - py[i]))
                vx += w[i][0] * u; vy += w[i][1] * u
            }
            return vx to vy
        }

        companion object {
            fun kernel(r: Double) = if (r < 1e-9) 0.0 else r * r * ln(r)

            fun fit(px: DoubleArray, py: DoubleArray, vx: DoubleArray, vy: DoubleArray, lambda: Double): Tps? {
                val n = px.size
                if (n < 3) return null
                if (lambda.isInfinite()) {
                    val f = Affine.fit(px, py, vx, vy) ?: return null
                    val m = f.m
                    return Tps(DoubleArray(0), DoubleArray(0), emptyArray(),
                        arrayOf(doubleArrayOf(m[2], m[5]), doubleArrayOf(m[0], m[3]), doubleArrayOf(m[1], m[4])))
                }
                val size = n + 3
                val mat = Array(size) { DoubleArray(size) }
                val rhs = Array(size) { DoubleArray(2) }
                for (i in 0 until n) {
                    for (j in 0 until n) mat[i][j] = kernel(hypot(px[i] - px[j], py[i] - py[j]))
                    mat[i][i] += lambda
                    mat[i][n] = 1.0; mat[i][n + 1] = px[i]; mat[i][n + 2] = py[i]
                    mat[n][i] = 1.0; mat[n + 1][i] = px[i]; mat[n + 2][i] = py[i]
                    rhs[i][0] = vx[i]; rhs[i][1] = vy[i]
                }
                val s = solve(mat, rhs) ?: return null
                return Tps(px.copyOf(), py.copyOf(), Array(n) { s[it] }, arrayOf(s[n], s[n + 1], s[n + 2]))
            }

            val LAMBDAS = doubleArrayOf(0.1, 1.0, 10.0, 100.0, 1e3, 1e4, 1e5, Double.POSITIVE_INFINITY)

            /**
             * Picks lambda by cross-validation over [folds] (points sharing a group stay in the
             * same fold, so repeated taps on one target can't vouch for each other). Returns the
             * fitted spline, its lambda and the cross-validated RMS of what it leaves (mm).
             */
            fun fitCv(
                px: DoubleArray, py: DoubleArray, vx: DoubleArray, vy: DoubleArray, groups: IntArray,
                folds: Int = 5,
            ): Triple<Tps, Double, Double>? {
                val n = px.size
                if (n < 8) {
                    val t = fit(px, py, vx, vy, Double.POSITIVE_INFINITY) ?: return null
                    return Triple(t, Double.POSITIVE_INFINITY, Double.NaN)
                }
                var best: Pair<Double, Double>? = null
                for (lam in LAMBDAS) {
                    var sse = 0.0
                    var cnt = 0
                    var ok = true
                    for (f in 0 until folds) {
                        val train = (0 until n).filter { Math.floorMod(groups[it], folds) != f }
                        val test = (0 until n).filter { Math.floorMod(groups[it], folds) == f }
                        if (test.isEmpty()) continue
                        val t = fit(
                            DoubleArray(train.size) { px[train[it]] }, DoubleArray(train.size) { py[train[it]] },
                            DoubleArray(train.size) { vx[train[it]] }, DoubleArray(train.size) { vy[train[it]] }, lam,
                        )
                        if (t == null) { ok = false; break }
                        for (i in test) {
                            val (ex, ey) = t.eval(px[i], py[i])
                            sse += (ex - vx[i]).let { it * it } + (ey - vy[i]).let { it * it }
                            cnt++
                        }
                    }
                    if (!ok || cnt == 0) continue
                    val rms = sqrt(sse / cnt)
                    if (best == null || rms < best.second) best = lam to rms
                }
                val (lam, rms) = best ?: return null
                val t = fit(px, py, vx, vy, lam) ?: return null
                return Triple(t, lam, rms)
            }
        }
    }

    // ------------------------------------------------------------------ correction maps

    /**
     * A displacement field over the view, sampled on a grid and interpolated bilinearly, so
     * it's continuous and cheap per sample. corrected = p + field(p) - tilt * feature.
     * [tilt] is a 2 x 2 matrix in pixels per unit tilt feature (zero for fingers).
     */
    class DisplacementMap(
        val kind: String, val width: Int, val height: Int, val rotation: Int,
        val cols: Int, val rows: Int, val dx: FloatArray, val dy: FloatArray, val tilt: FloatArray,
    ) {
        /** Corrects (x, y) in place in [out]. A map made in the opposite landscape is turned round. */
        fun apply(x: Float, y: Float, sx: Float, sy: Float, curRotation: Int, out: FloatArray) {
            val flip = (curRotation - rotation).mod(4) == 2
            var px = if (flip) width - x else x
            var py = if (flip) height - y else y
            val fx = if (flip) -sx else sx
            val fy = if (flip) -sy else sy
            val gx = (px / width * (cols - 1)).coerceIn(0f, cols - 1f)
            val gy = (py / height * (rows - 1)).coerceIn(0f, rows - 1f)
            val x0 = min(gx.toInt(), cols - 2).coerceAtLeast(0)
            val y0 = min(gy.toInt(), rows - 2).coerceAtLeast(0)
            val tx = gx - x0; val ty = gy - y0
            fun lerp(a: FloatArray): Float {
                val i = y0 * cols + x0
                val top = a[i] * (1 - tx) + a[i + 1] * tx
                val bot = a[i + cols] * (1 - tx) + a[i + cols + 1] * tx
                return top * (1 - ty) + bot * ty
            }
            px += lerp(dx) - (tilt[0] * fx + tilt[1] * fy)
            py += lerp(dy) - (tilt[2] * fx + tilt[3] * fy)
            out[0] = if (flip) width - px else px
            out[1] = if (flip) height - py else py
        }

        fun serialize(): String = buildString {
            append("inkwire-map 1\n")
            append("kind $kind\nsize $width $height\nrotation $rotation\ngrid $cols $rows\n")
            append("tilt ${tilt.joinToString(" ")}\n")
            append("dx ${dx.joinToString(" ")}\n")
            append("dy ${dy.joinToString(" ")}\n")
        }

        companion object {
            fun parse(text: String): DisplacementMap? = try {
                val f = text.lines().filter { it.isNotBlank() }.associate {
                    val sp = it.indexOf(' ')
                    it.substring(0, sp) to it.substring(sp + 1).trim()
                }
                fun ints(k: String) = f.getValue(k).split(' ').map { it.toInt() }
                fun floats(k: String) = f.getValue(k).split(' ').map { it.toFloat() }.toFloatArray()
                if (f["inkwire-map"] != "1") null else {
                    val (w, h) = ints("size")
                    val (c, r) = ints("grid")
                    val dx = floats("dx"); val dy = floats("dy"); val t = floats("tilt")
                    if (c < 2 || r < 2 || dx.size != c * r || dy.size != c * r || t.size != 4) null
                    else DisplacementMap(f.getValue("kind"), w, h, ints("rotation")[0], c, r, dx, dy, t)
                }
            } catch (_: Exception) { null }
        }
    }

    // ------------------------------------------------------------------ analysis

    class Stats(val n: Int, val mean: Double, val rms: Double, val p95: Double, val max: Double, val maxAxis: Double) {
        fun row(label: String) = String.format(
            Locale.US, "  %-22s %4d   %5.2f  %5.2f  %5.2f  %5.2f  %5.2f", label, n, mean, rms, p95, max, maxAxis,
        )
        companion object {
            const val HEADER = "  region                    n   mean    rms    p95    max  max|x|or|y|  (mm)"
            fun of(ex: List<Double>, ey: List<Double>): Stats? {
                if (ex.isEmpty()) return null
                val d = ex.indices.map { hypot(ex[it], ey[it]) }.sorted()
                val p95 = d[min(d.size - 1, Math.ceil(0.95 * d.size).toInt() - 1).coerceAtLeast(0)]
                val maxAxis = ex.indices.maxOf { max(abs(ex[it]), abs(ey[it])) }
                return Stats(d.size, d.average(), sqrt(d.sumOf { it * it } / d.size), p95, d.last(), maxAxis)
            }
        }
    }

    /** Arrows for the results plot: target and measured position (view px), per stream. */
    class Arrow(val tx: Double, val ty: Double, val mx: Double, val my: Double, val raw: Boolean)

    class Result(val text: String, val maps: List<DisplacementMap>, val arrows: List<Arrow>)

    private class Pt(val tx: Double, val ty: Double, val mx: Double, val my: Double, val sx: Double, val sy: Double,
                     val target: Int, val pass: Int)

    /** 2 x 2 tilt matrix (mm per unit feature) and what's left after it, from the sweeps. */
    class TiltFit(val k: DoubleArray, val rmsBefore: Double, val rmsAfter: Double, val n: Int, val maxFeature: Double) {
        /** The tilt term explains a real share of the wander (not just fitting noise). */
        val significant: Boolean get() = rmsAfter < 0.8 * rmsBefore && rmsBefore - rmsAfter > 0.05

        /** Average and largest offset (mm) the matrix gives at tilt angle [deg]. */
        fun offsetAt(deg: Double): Pair<Double, Double> {
            val s = sin(Math.toRadians(deg))
            val d = (0 until 72).map {
                val a = it * Math.PI / 36
                hypot(k[0] * s * cos(a) + k[1] * s * sin(a), k[2] * s * cos(a) + k[3] * s * sin(a))
            }
            return d.average() to d.max()
        }
    }

    /**
     * Fits position = p0(group) + K * feature over the sweep samples, by centring each group
     * (each time the nib was put down) and regressing what moves on how the pen leans.
     */
    fun fitTilt(groups: IntArray, x: DoubleArray, y: DoubleArray, sx: DoubleArray, sy: DoubleArray): TiltFit? {
        val n = x.size
        if (n < 20) return null
        val byG = groups.indices.groupBy { groups[it] }.filterValues { it.size >= 5 }
        var sxx = 0.0; var sxy = 0.0; var syy = 0.0
        var pxsx = 0.0; var pxsy = 0.0; var pysx = 0.0; var pysy = 0.0
        var before = 0.0
        var cnt = 0
        var maxF = 0.0
        val cx = DoubleArray(n); val cy = DoubleArray(n); val cfx = DoubleArray(n); val cfy = DoubleArray(n)
        for ((_, idx) in byG) {
            val mx = idx.sumOf { x[it] } / idx.size; val my = idx.sumOf { y[it] } / idx.size
            val mfx = idx.sumOf { sx[it] } / idx.size; val mfy = idx.sumOf { sy[it] } / idx.size
            for (i in idx) {
                cx[i] = x[i] - mx; cy[i] = y[i] - my; cfx[i] = sx[i] - mfx; cfy[i] = sy[i] - mfy
                sxx += cfx[i] * cfx[i]; sxy += cfx[i] * cfy[i]; syy += cfy[i] * cfy[i]
                pxsx += cx[i] * cfx[i]; pxsy += cx[i] * cfy[i]; pysx += cy[i] * cfx[i]; pysy += cy[i] * cfy[i]
                before += cx[i] * cx[i] + cy[i] * cy[i]
                maxF = max(maxF, hypot(sx[i], sy[i]))
                cnt++
            }
        }
        if (cnt < 20) return null
        val det = sxx * syy - sxy * sxy
        // Too little lean in some direction to separate the two axes.
        if (det < 1e-6 * cnt * cnt) return TiltFit(DoubleArray(4), sqrt(before / cnt), sqrt(before / cnt), cnt, maxF)
        val i00 = syy / det; val i01 = -sxy / det; val i11 = sxx / det
        val k = doubleArrayOf(
            pxsx * i00 + pxsy * i01, pxsx * i01 + pxsy * i11,
            pysx * i00 + pysy * i01, pysx * i01 + pysy * i11,
        )
        var after = 0.0
        for ((_, idx) in byG) for (i in idx) {
            val rx = cx[i] - (k[0] * cfx[i] + k[1] * cfy[i])
            val ry = cy[i] - (k[2] * cfx[i] + k[3] * cfy[i])
            after += rx * rx + ry * ry
        }
        return TiltFit(k, sqrt(before / cnt), sqrt(after / cnt), cnt, maxF)
    }

    /** The 8 ways a digitizer's axes can sit against the panel, in normalised view coordinates. */
    private val ORIENTS: List<Pair<String, (Double, Double) -> Pair<Double, Double>>> = listOf(
        "as reported" to { u, v -> u to v },
        "X mirrored" to { u, v -> 1 - u to v },
        "Y mirrored" to { u, v -> u to 1 - v },
        "turned 180°" to { u, v -> 1 - u to 1 - v },
        "X/Y swapped" to { u, v -> v to u },
        "swapped, X mirrored" to { u, v -> 1 - v to u },
        "swapped, Y mirrored" to { u, v -> v to 1 - u },
        "swapped, both mirrored" to { u, v -> 1 - v to 1 - u },
    )

    /**
     * With passes made both ways round (tablet turned on the table, screen not rotated), your
     * aim and parallax point the opposite way on the glass in each, while the tablet's error
     * stays put. Half the mean difference at the same targets is your bias: take it out.
     */
    private fun removeAimBias(g: Geometry, holds: List<Hold>): Pair<List<Hold>, String?> {
        val byPlace = holds.filter { it.android != null }.groupBy { it.target }
        val diffs = byPlace.values.mapNotNull { hs ->
            val up = hs.filter { !it.turned }; val tu = hs.filter { it.turned }
            if (up.isEmpty() || tu.isEmpty()) return@mapNotNull null
            val ux = up.map { it.android!!.x - it.tx }.average(); val uy = up.map { it.android!!.y - it.ty }.average()
            val vx = tu.map { it.android!!.x - it.tx }.average(); val vy = tu.map { it.android!!.y - it.ty }.average()
            (ux - vx) / 2 to (uy - vy) / 2
        }
        if (diffs.size < 5) return holds to null
        val bx = diffs.map { it.first }.average(); val by = diffs.map { it.second }.average()
        fun fix(m: Meas?, sign: Double) = m?.let { Meas(it.x - sign * bx, it.y - sign * by, it.sx, it.sy) }
        val note = "Your aim and parallax (from ${diffs.size} targets touched both ways round): " +
            "${fmt(bx / g.pxPerMmX)} mm right, ${fmt(by / g.pxPerMmY)} mm down, tablet upright; removed below, so the figures are the tablet's."
        val out = holds.map { h ->
            val sign = if (h.turned) -1.0 else 1.0
            Hold(h.target, h.pass, h.tx, h.ty, fix(h.android, sign), fix(h.raw, sign), h.spreadMm, h.rotation, h.turned)
        }
        return out to note
    }

    private fun fmt(v: Double, d: Int = 2) = String.format(Locale.US, "%.${d}f", v)

    /**
     * Runs the whole analysis for one session of [tool] and writes the report. [extra] lines
     * (device names, Android's mapping from `dumpsys input`) go at the end.
     */
    fun analyze(
        g: Geometry, tool: Int, holds: List<Hold>, sweeps: List<SweepPoint>, extra: List<String>,
        missed: List<Pair<Double, Double>> = emptyList(),
    ): Result {
        val turned = holds.count { flipped(g, it.rotation) }
        var aimNote: String? = null
        @Suppress("NAME_SHADOWING")
        val holds = holds.map { h ->
            val f = flipped(g, h.rotation)
            val tx = if (f) g.width - h.tx else h.tx
            val ty = if (f) g.height - h.ty else h.ty
            // Identify targets by where they are on the glass, so a target touched upright and
            // its mirror touched turned round are told apart (and the same spot is matched).
            val place = Math.round(tx / g.pxPerMmX * 2).toInt() * 10000 + Math.round(ty / g.pxPerMmY * 2).toInt()
            Hold(place, h.pass, tx, ty, if (f) flip(g, h.android) else h.android, if (f) flip(g, h.raw) else h.raw,
                h.spreadMm, g.rotation, h.turned)
        }.let { removeAimBias(g, it) }.let { aimNote = it.second; it.first }
        @Suppress("NAME_SHADOWING")
        val sweeps = sweeps.map { s ->
            if (!flipped(g, s.rotation)) s
            else SweepPoint(s.group, g.width - s.tx, g.height - s.ty, flip(g, s.android), flip(g, s.raw), g.rotation)
        }
        val out = StringBuilder()
        val maps = ArrayList<DisplacementMap>()
        val arrows = ArrayList<Arrow>()
        fun line(s: String = "") { out.append(s).append('\n') }
        val toolName = if (tool == PEN) "pen" else "finger"
        val mmX = g.pxPerMmX; val mmY = g.pxPerMmY

        line("Inkwire ${toolName} calibration")
        line("Screen ${g.width} x ${g.height} px, ${fmt(g.widthMm, 1)} x ${fmt(g.heightMm, 1)} mm, " +
            "${fmt(mmX * 25.4, 1)} x ${fmt(mmY * 25.4, 1)} dpi, rotation ${g.rotation * 90}°")
        val passes = holds.maxOfOrNull { it.pass + 1 } ?: 0
        line("${holds.map { it.target }.distinct().size} targets, $passes pass(es), ${holds.size} touches; " +
            "${sweeps.map { it.group }.distinct().size} tilt sweep contact(s), ${sweeps.size} sweep samples")
        aimNote?.let { line(it) }
        if (turned > 0) line("$turned of ${holds.size} touches were made with the screen turned round; all positions are " +
            "given as the screen sat at the start, so your aim bias averages out.")
        if (missed.isNotEmpty()) {
            line("Skipped as not registering (${missed.size}), at mm from the top left:")
            for ((x, y) in missed) line("  ${fmt(x / g.pxPerMmX, 1)}, ${fmt(y / g.pxPerMmY, 1)}")
            line("  A spot that never registers is a dead zone: worth raising with Wacom if it repeats.")
        }
        line()

        // Raw stream: positions as mapped linearly from the device ranges. If the digitizer's
        // axes don't match the panel's, find out how from the data.
        var rawOrient = ORIENTS[0]
        val rawHolds = holds.filter { it.raw != null }
        if (rawHolds.size >= 5) {
            fun err(o: (Double, Double) -> Pair<Double, Double>) = rawHolds.map { h ->
                val (x, y) = o(h.raw!!.x / g.width, h.raw.y / g.height)
                hypot((x * g.width - h.tx) / mmX, (y * g.height - h.ty) / mmY)
            }.sorted()[rawHolds.size / 2]
            if (err(ORIENTS[0].second) > 15.0) rawOrient = ORIENTS.minBy { err(it.second) }
        }
        fun rawMeas(m: Meas): Meas {
            if (rawOrient === ORIENTS[0]) return m
            val (x, y) = rawOrient.second(m.x / g.width, m.y / g.height)
            // Mirror and swap the tilt the same way.
            val (fx, fy) = rawOrient.second(0.5 + m.sx, 0.5 + m.sy)
            return Meas(x * g.width, y * g.height, fx - 0.5, fy - 0.5)
        }

        val streams = listOf(
            Triple("Android (what apps get)", "android", holds.mapNotNull { h -> h.android?.let { h to it } }),
            Triple("Raw kernel stream (Shizuku)", "raw", holds.mapNotNull { h -> h.raw?.let { h to rawMeas(it) } }),
        )
        val tiltFits = HashMap<String, TiltFit?>()

        for ((title, key, data) in streams) {
            line("=== $title ===")
            val hasSweeps = tool == PEN && sweeps.any { (if (key == "raw") it.raw else it.android) != null }
            if (data.isEmpty() && !hasSweeps) {
                line(if (key == "raw") "  Not measured: turn on Shizuku to read the touchscreen and pen nodes directly."
                     else "  No data.")
                line()
                continue
            }
            if (key == "raw" && rawOrient !== ORIENTS[0]) {
                line("  The digitizer's axes don't match the panel's: mapped as ${rawOrient.first}.")
            }

            // --- tilt (pen)
            var tilt: TiltFit? = null
            if (tool == PEN) {
                val sw = sweeps.mapNotNull { s ->
                    val m = (if (key == "raw") s.raw?.let(::rawMeas) else s.android) ?: return@mapNotNull null
                    s to m
                }
                // Does the lean change while the nib stays down? If each contact holds one lean
                // (lifted between directions, or a stream that only updates tilt on touch-down),
                // per-contact centring would remove the very signal: anchor on the cross instead.
                val byContact = sw.indices.groupBy { sw[it].first.group }.values.filter { it.size >= 5 }
                val withinVar = byContact.map { idx ->
                    val mx = idx.sumOf { sw[it].second.sx } / idx.size; val my = idx.sumOf { sw[it].second.sy } / idx.size
                    idx.sumOf { (sw[it].second.sx - mx).let { d -> d * d } + (sw[it].second.sy - my).let { d -> d * d } } / idx.size
                }.sorted()
                val leanMoves = withinVar.isNotEmpty() && withinVar[withinVar.size / 2] > 0.005
                val anchor = HashMap<Long, Int>()
                val groups = IntArray(sw.size) {
                    if (leanMoves) sw[it].first.group
                    else anchor.getOrPut(Math.round(sw[it].first.tx) * 100000 + Math.round(sw[it].first.ty)) { anchor.size }
                }
                tilt = fitTilt(
                    groups,
                    DoubleArray(sw.size) { sw[it].second.x / mmX }, DoubleArray(sw.size) { sw[it].second.y / mmY },
                    DoubleArray(sw.size) { sw[it].second.sx }, DoubleArray(sw.size) { sw[it].second.sy },
                )
                tiltFits[key] = tilt
                line("  Tilt (nib held still, pen leaned around):")
                if (!leanMoves && byContact.isNotEmpty()) {
                    line("    The reported tilt stayed fixed within each contact (median change " +
                        "${fmt(Math.toDegrees(Math.asin(min(1.0, sqrt(withinVar[withinVar.size / 2])))), 1)}°): either the pen " +
                        "was lifted between directions or this stream only updates tilt at touch-down. Fitted against the cross.")
                }
                if (tilt == null) {
                    line("    Not enough sweep samples.")
                } else if (tilt.maxFeature < 0.15) {
                    line("    This stream reports no usable tilt (max lean ${fmt(Math.toDegrees(Math.asin(min(1.0, tilt.maxFeature))), 0)}°).")
                    line("    Position wander while leaning: ${fmt(tilt.rmsBefore)} mm RMS.")
                } else {
                    val (a30, m30) = tilt.offsetAt(30.0)
                    val (a60, m60) = tilt.offsetAt(60.0)
                    line("    Position shift with lean: ${fmt(a30)} mm at 30° (up to ${fmt(m30)}), ${fmt(a60)} mm at 60° (up to ${fmt(m60)}).")
                    line("    Matrix (mm per sin(tilt)): [${fmt(tilt.k[0])} ${fmt(tilt.k[1])}; ${fmt(tilt.k[2])} ${fmt(tilt.k[3])}]")
                    line("    Wander while leaning: ${fmt(tilt.rmsBefore)} mm RMS, ${fmt(tilt.rmsAfter)} mm after removing the tilt term " +
                        "(${tilt.n} samples; what's left is nib slip, aim and noise).")
                    if (!tilt.significant) line("    That's too small a gain to be a real tilt offset: not removed (the firmware likely compensates tilt).")
                }
            }
            val k = tilt?.takeIf { it.maxFeature >= 0.15 && it.significant }?.k ?: DoubleArray(4)
            if (data.isEmpty()) { line(); continue }  // tilt test only

            val pts = data.map { (h, m) ->
                Pt(h.tx / mmX, h.ty / mmY, m.x / mmX, m.y / mmY, m.sx, m.sy, h.target, h.pass)
            }
            for ((h, m) in data) arrows += Arrow(h.tx, h.ty,
                m.x - (k[0] * m.sx + k[1] * m.sy) * mmX, m.y - (k[2] * m.sx + k[3] * m.sy) * mmY, key == "raw")

            fun errX(p: Pt, untilt: Boolean) = p.mx - p.tx - if (untilt) k[0] * p.sx + k[1] * p.sy else 0.0
            fun errY(p: Pt, untilt: Boolean) = p.my - p.ty - if (untilt) k[2] * p.sx + k[3] * p.sy else 0.0
            fun edge(p: Pt) = min(min(p.tx, g.widthMm - p.tx), min(p.ty, g.heightMm - p.ty))
            fun nearEdges(p: Pt) = (if (min(p.tx, g.widthMm - p.tx) < EDGE_BAND_MM) 1 else 0) +
                (if (min(p.ty, g.heightMm - p.ty) < EDGE_BAND_MM) 1 else 0)

            fun table(untilt: Boolean) {
                line(Stats.HEADER)
                fun row(label: String, sel: List<Pt>) {
                    Stats.of(sel.map { errX(it, untilt) }, sel.map { errY(it, untilt) })?.let { line(it.row(label)) }
                }
                row("all", pts)
                row("interior (>10 mm in)", pts.filter { nearEdges(it) == 0 })
                row("edge band (<10 mm)", pts.filter { nearEdges(it) == 1 })
                row("corners (<10 mm, 2)", pts.filter { nearEdges(it) == 2 })
                row("  0-5 mm from edge", pts.filter { edge(it) < 5 })
                row("  5-10 mm", pts.filter { edge(it) >= 5 && edge(it) < 10 })
                row("  10-25 mm", pts.filter { edge(it) >= 10 && edge(it) <= 25 })
                row("  >25 mm", pts.filter { edge(it) > 25 })
            }
            val hasTilt = k.any { it != 0.0 }
            line("  Error = reported - target, ${if (hasTilt) "with the tilt offset removed" else "as reported"}:")
            table(hasTilt)
            if (hasTilt) {
                line("  As reported (tilt included, as you held the pen):")
                table(false)
            }
            val bx = pts.map { errX(it, true) }.average(); val by = pts.map { errY(it, true) }.average()
            line("  Overall offset: ${fmt(bx)} mm right, ${fmt(by)} mm down.")

            // Repeatability: the same target touched in different passes.
            val rep = pts.groupBy { it.target }.values.filter { it.size >= 2 }.map {
                hypot(errX(it[0], true) - errX(it[1], true), errY(it[0], true) - errY(it[1], true))
            }
            if (rep.isNotEmpty()) {
                line("  Repeatability (same spot touched twice): ${fmt(rep.average())} mm mean difference, " +
                    "${fmt(rep.max())} max (includes your aim).")
            }

            // Affine part (scale, rotation, offset) vs what only a non-linear map can fix.
            val aff = Affine.fit(
                pts.map { it.mx - (k[0] * it.sx + k[1] * it.sy) }.toDoubleArray(),
                pts.map { it.my - (k[2] * it.sx + k[3] * it.sy) }.toDoubleArray(),
                pts.map { it.tx }.toDoubleArray(), pts.map { it.ty }.toDoubleArray(),
            )
            if (aff != null) {
                val res = pts.map {
                    val ux = it.mx - (k[0] * it.sx + k[1] * it.sy); val uy = it.my - (k[2] * it.sx + k[3] * it.sy)
                    hypot(aff.x(ux, uy) - it.tx, aff.y(ux, uy) - it.ty)
                }
                line("  Best straight-line fit: scale ${fmt((aff.scaleX - 1) * 100)}% / ${fmt((aff.scaleY - 1) * 100)}% (x/y), " +
                    "rotation ${fmt(aff.rotationDeg, 3)}°, shear ${fmt(aff.shearDeg, 3)}°; " +
                    "leaves ${fmt(sqrt(res.sumOf { it * it } / res.size))} mm RMS, ${fmt(res.max())} max.")
            }

            // Verdict against Wacom's figure (pen only; it's a pen spec), per axis as "±" reads.
            if (tool == PEN) {
                fun axisErr(p: Pt) = max(abs(errX(p, true)), abs(errY(p, true)))
                val interior = pts.filter { nearEdges(it) == 0 }.map(::axisErr).sorted()
                if (interior.isNotEmpty()) {
                    val med = interior[interior.size / 2]; val worst = interior.last()
                    val over = interior.count { it > WACOM_CENTER_SPEC_MM }
                    line("  Interior vs ±${WACOM_CENTER_SPEC_MM} mm: median ${fmt(med)}, worst ${fmt(worst)} mm (worse axis), " +
                        "$over of ${interior.size} beyond. " + when {
                            over == 0 -> "Within spec."
                            med <= WACOM_CENTER_SPEC_MM && over * 10 <= interior.size -> "Typically within; a few beyond (aim or parallax?)."
                            med <= WACOM_CENTER_SPEC_MM -> "Typically within, but many targets beyond."
                            else -> "Typically beyond spec: worth raising with Wacom."
                        })
                }
                val band = pts.filter { nearEdges(it) > 0 }.map(::axisErr).sorted()
                if (band.isNotEmpty()) {
                    val over = band.count { it > EDGE_BAND_MM_LIMIT }
                    line("  Edge band vs ±1-2 mm (rule of thumb): median ${fmt(band[band.size / 2])}, worst ${fmt(band.last())} mm, " +
                        "$over of ${band.size} beyond ${fmt(EDGE_BAND_MM_LIMIT, 0)} mm.")
                }
            }

            // Correction map: measured (tilt removed) -> target.
            val ux = pts.map { it.mx - (k[0] * it.sx + k[1] * it.sy) }.toDoubleArray()
            val uy = pts.map { it.my - (k[2] * it.sx + k[3] * it.sy) }.toDoubleArray()
            val cx = DoubleArray(pts.size) { pts[it].tx - ux[it] }
            val cy = DoubleArray(pts.size) { pts[it].ty - uy[it] }
            val fit = Tps.fitCv(ux, uy, cx, cy, IntArray(pts.size) { pts[it].target })
            if (fit != null) {
                val (tps, lam, cvRms) = fit
                val before = sqrt(cx.indices.sumOf { cx[it] * cx[it] + cy[it] * cy[it] } / cx.size)
                line("  Displacement map: ${fmt(before)} mm RMS before; ${fmt(cvRms)} mm RMS on targets left out of the fit " +
                    "(smoothing ${if (lam.isInfinite()) "affine only" else fmt(lam, 1)}).")
                val helps = cvRms.isNaN() || cvRms < 0.85 * before
                if (!helps) line("  The error is mostly not systematic (aim, parallax, noise): a map wouldn't fix it, so none is offered.")
                val cols = 56; val rows = max(2, Math.round(56.0 * g.height / g.width).toInt())
                val dx = FloatArray(cols * rows); val dy = FloatArray(cols * rows)
                for (r in 0 until rows) for (c in 0 until cols) {
                    val xm = c.toDouble() / (cols - 1) * g.widthMm
                    val ym = r.toDouble() / (rows - 1) * g.heightMm
                    val (ex, ey) = tps.eval(xm, ym)
                    dx[r * cols + c] = (ex * mmX).toFloat(); dy[r * cols + c] = (ey * mmY).toFloat()
                }
                val tiltPx = floatArrayOf((k[0] * mmX).toFloat(), (k[1] * mmX).toFloat(), (k[2] * mmY).toFloat(), (k[3] * mmY).toFloat())
                if (helps) maps += DisplacementMap("$toolName-$key", g.width, g.height, g.rotation, cols, rows, dx, dy, tiltPx)
            }
            line()
        }

        // --- Android vs raw: what Android (or Wacom's software) does to the kernel's positions.
        val both = holds.filter { it.android != null && it.raw != null }.map { it.android!! to rawMeas(it.raw!!) } +
            sweeps.filter { it.android != null && it.raw != null }.map { it.android!! to rawMeas(it.raw!!) }
        line("=== Android vs raw stream ===")
        if (both.size < 5) {
            line("  Needs both streams (Shizuku on).")
        } else {
            val rx = both.map { it.second.x / mmX }.toDoubleArray(); val ry = both.map { it.second.y / mmY }.toDoubleArray()
            val ax = both.map { it.first.x / mmX }.toDoubleArray(); val ay = both.map { it.first.y / mmY }.toDoubleArray()
            val d = both.indices.map { hypot(ax[it] - rx[it], ay[it] - ry[it]) }
            line("  Difference as is: ${fmt(d.average(), 3)} mm mean, ${fmt(d.max(), 3)} max over ${both.size} paired samples.")
            val aff = Affine.fit(rx, ry, ax, ay)
            if (aff != null) {
                val res = both.indices.map { hypot(aff.x(rx[it], ry[it]) - ax[it], aff.y(rx[it], ry[it]) - ay[it]) }
                line("  Android = affine(raw): scale ${fmt(aff.scaleX, 5)} / ${fmt(aff.scaleY, 5)}, rotation ${fmt(aff.rotationDeg, 4)}°, " +
                    "shear ${fmt(aff.shearDeg, 4)}°, offset ${fmt(aff.m[2], 3)} / ${fmt(aff.m[5], 3)} mm")
                line("    [${fmt(aff.m[0], 5)} ${fmt(aff.m[1], 5)} ${fmt(aff.m[2], 3)}; ${fmt(aff.m[3], 5)} ${fmt(aff.m[4], 5)} ${fmt(aff.m[5], 3)}]")
                val rms = sqrt(res.sumOf { it * it } / res.size)
                line("    leaves ${fmt(rms, 3)} mm RMS, ${fmt(res.max(), 3)} max.")
                if (tool == PEN) {
                    // Does Android's position depend on tilt differently from the kernel's?
                    val ra = tiltFits["android"]; val rr = tiltFits["raw"]
                    if (ra != null && rr != null && rr.maxFeature >= 0.15) {
                        val (a30, _) = ra.offsetAt(30.0); val (r30, _) = rr.offsetAt(30.0)
                        line("    Tilt shift at 30°: raw ${fmt(r30)} mm, Android ${fmt(a30)} mm" +
                            if (r30 > 0.1 && a30 < 0.5 * r30) " - Android's side removes most of it." else ".")
                    }
                }
                // A smooth map of what the affine part leaves (at most 300 samples, spread evenly).
                val pick = both.indices.filter { it % ((both.size + 299) / 300) == 0 }
                val tps = Tps.fitCv(
                    DoubleArray(pick.size) { rx[pick[it]] }, DoubleArray(pick.size) { ry[pick[it]] },
                    DoubleArray(pick.size) { ax[pick[it]] - aff.x(rx[pick[it]], ry[pick[it]]) },
                    DoubleArray(pick.size) { ay[pick[it]] - aff.y(rx[pick[it]], ry[pick[it]]) },
                    IntArray(pick.size) { it },
                )
                when {
                    rms < 0.02 -> line("  Verdict: Android maps the kernel's coordinates linearly; no correction on the Android side. " +
                        "Anything Wacom does would be in the digitizer firmware, before either stream.")
                    tps != null && tps.second.isFinite() && tps.third < 0.6 * rms ->
                        line("  Verdict: Android's positions differ from the kernel's by a non-linear map too " +
                            "(${fmt(rms, 3)} mm RMS beyond the affine part; a smooth map predicts it to ${fmt(tps.third, 3)} mm). " +
                            "Something between the kernel and apps corrects positions.")
                    else -> line("  Verdict: beyond the affine part the difference looks like noise or timing, not a correction map.")
                }
            }
        }
        line()
        line("Notes")
        line("  Wacom publishes no accuracy figure for the MovinkPad 11; ±${WACOM_CENTER_SPEC_MM} mm (centre) is what it states for")
        line("  its other pen displays. The ±1-2 mm for the outer ${fmt(EDGE_BAND_MM, 0)} mm is a rule of thumb, not a Wacom figure.")
        line("  Errors are per axis (the larger of x and y), the way a ± figure reads.")
        if (tool == FINGER) line("  Finger errors include where you aim: people tap slightly off centre. Finger touch has no Wacom spec.")
        if (tool == PEN) line("  Pen errors include parallax (look straight down at each target) and the tilt you held the pen at.")
        line("  The raw stream is what the kernel driver reports. Corrections inside the digitizer firmware are in both streams.")
        for (e in extra) line(e)
        return Result(out.toString(), maps, arrows)
    }
}
