package io.github.blaiserideout.inkwire

import io.github.blaiserideout.inkwire.Calibration.Geometry
import io.github.blaiserideout.inkwire.Calibration.Hold
import io.github.blaiserideout.inkwire.Calibration.Meas
import io.github.blaiserideout.inkwire.Calibration.SweepPoint
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Random
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.hypot
import kotlin.math.sin

class CalibrationTest {
    private val g = Geometry(2200, 1440, 9.04, 9.04, 0)
    private val k = doubleArrayOf(1.2, 0.1, -0.05, 1.1)  // mm per unit tilt feature

    /** A made-up digitizer error (mm): grows towards the left and top edges. */
    private fun warp(xMm: Double, yMm: Double): Pair<Double, Double> =
        0.2 + 1.5 * exp(-xMm / 8.0) to -0.1 + 1.0 * exp(-yMm / 10.0)

    private fun simulate(rnd: Random, rawToo: Boolean): Pair<List<Hold>, List<SweepPoint>> {
        val holds = ArrayList<Hold>()
        for (pass in 0..1) for ((i, t) in Calibration.targets(g, full = true).withIndex()) {
            val tx = t.first / g.pxPerMmX; val ty = t.second / g.pxPerMmY
            val (wx, wy) = warp(tx, ty)
            val lean = rnd.nextDouble() * 0.6
            val dir = rnd.nextDouble() * 2 * Math.PI
            val sx = lean * cos(dir); val sy = lean * sin(dir)
            val mx = tx + wx + k[0] * sx + k[1] * sy + rnd.nextGaussian() * 0.05
            val my = ty + wy + k[2] * sx + k[3] * sy + rnd.nextGaussian() * 0.05
            val m = Meas(mx * g.pxPerMmX, my * g.pxPerMmY, sx, sy)
            holds += Hold(i, pass, t.first, t.second, m, if (rawToo) m else null, 0.05)
        }
        val sweeps = ArrayList<SweepPoint>()
        for ((gi, t) in Calibration.sweepTargets(g).withIndex()) {
            for (s in 0 until 200) {
                val a = s * 0.1
                val lean = 0.2 + 0.6 * (s % 50) / 50.0
                val sx = lean * cos(a); val sy = lean * sin(a)
                val tx = t.first / g.pxPerMmX; val ty = t.second / g.pxPerMmY
                val (wx, wy) = warp(tx, ty)
                val m = Meas(
                    (tx + wx + k[0] * sx + k[1] * sy + rnd.nextGaussian() * 0.02) * g.pxPerMmX,
                    (ty + wy + k[2] * sx + k[3] * sy + rnd.nextGaussian() * 0.02) * g.pxPerMmY, sx, sy,
                )
                sweeps += SweepPoint(gi, t.first, t.second, m, if (rawToo) m else null)
            }
        }
        return holds to sweeps
    }

    @Test fun tiltMatrixIsRecovered() {
        val (_, sweeps) = simulate(Random(1), false)
        val f = Calibration.fitTilt(
            IntArray(sweeps.size) { sweeps[it].group },
            DoubleArray(sweeps.size) { sweeps[it].android!!.x / g.pxPerMmX },
            DoubleArray(sweeps.size) { sweeps[it].android!!.y / g.pxPerMmY },
            DoubleArray(sweeps.size) { sweeps[it].android!!.sx },
            DoubleArray(sweeps.size) { sweeps[it].android!!.sy },
        )
        assertNotNull(f)
        for (i in 0 until 4) assertEquals(k[i], f!!.k[i], 0.02)
        assertTrue(f!!.rmsAfter < 0.05)
    }

    @Test fun mapCorrectsTheWarpAndTilt() {
        val (holds, sweeps) = simulate(Random(2), false)
        val r = Calibration.analyze(g, Calibration.PEN, holds, sweeps, emptyList())
        val map = r.maps.single { it.kind == "pen-android" }
        // Fresh touches: corrected positions land within a fraction of a millimetre.
        val rnd = Random(3)
        val out = FloatArray(2)
        var worst = 0.0
        repeat(300) {
            val tx = 5 + rnd.nextDouble() * (g.widthMm - 10); val ty = 5 + rnd.nextDouble() * (g.heightMm - 10)
            val (wx, wy) = warp(tx, ty)
            val sx = 0.4 * cos(it * 0.3); val sy = 0.4 * sin(it * 0.3)
            val mx = (tx + wx + k[0] * sx + k[1] * sy) * g.pxPerMmX
            val my = (ty + wy + k[2] * sx + k[3] * sy) * g.pxPerMmY
            map.apply(mx.toFloat(), my.toFloat(), sx.toFloat(), sy.toFloat(), 0, out)
            worst = maxOf(worst, hypot(out[0] / g.pxPerMmX - tx, out[1] / g.pxPerMmY - ty))
        }
        assertTrue("worst corrected error $worst mm", worst < 0.35)
        assertTrue(r.text.contains("Interior vs"))
    }

    @Test fun mapSurvivesSerialisationAndFlip() {
        val (holds, sweeps) = simulate(Random(4), false)
        val map = Calibration.analyze(g, Calibration.PEN, holds, sweeps, emptyList()).maps.first()
        val back = Calibration.DisplacementMap.parse(map.serialize())!!
        val a = FloatArray(2); val b = FloatArray(2)
        map.apply(300f, 200f, 0.1f, -0.2f, 0, a)
        back.apply(300f, 200f, 0.1f, -0.2f, 0, b)
        assertEquals(a[0], b[0], 1e-3f); assertEquals(a[1], b[1], 1e-3f)
        // The same physical point seen with the screen turned round.
        back.apply(2200f - 300f, 1440f - 200f, -0.1f, 0.2f, 2, b)
        assertEquals(2200f - a[0], b[0], 1e-3f); assertEquals(1440f - a[1], b[1], 1e-3f)
    }

    @Test fun identicalStreamsMeanNoAndroidCorrection() {
        val (holds, sweeps) = simulate(Random(5), true)
        val r = Calibration.analyze(g, Calibration.PEN, holds, sweeps, emptyList())
        assertTrue(r.text, r.text.contains("Android maps the kernel's coordinates linearly"))
    }

    @Test fun nonLinearAndroidCorrectionIsDetected() {
        val (holds0, sweeps) = simulate(Random(6), true)
        // Android's side removes the edge warp: its positions = raw minus warp.
        val holds = holds0.map { h ->
            val r = h.raw!!
            val (wx, wy) = warp(r.x / g.pxPerMmX, r.y / g.pxPerMmY)
            Hold(h.target, h.pass, h.tx, h.ty, Meas(r.x - wx * g.pxPerMmX, r.y - wy * g.pxPerMmY, r.sx, r.sy), r, h.spreadMm)
        }
        val r = Calibration.analyze(g, Calibration.PEN, holds, sweeps.map { SweepPoint(it.group, it.tx, it.ty, null, it.raw) }, emptyList())
        assertTrue(r.text, r.text.contains("non-linear map"))
    }

    @Test fun swappedRawAxesAreFound() {
        val (holds0, _) = simulate(Random(7), true)
        val holds = holds0.map { h ->
            val r = h.raw!!
            Hold(h.target, h.pass, h.tx, h.ty, h.android, Meas(g.width - r.x, r.y, -r.sx, r.sy), h.spreadMm)
        }
        val r = Calibration.analyze(g, Calibration.FINGER, holds, emptyList(), emptyList())
        assertTrue(r.text, r.text.contains("mapped as X mirrored"))
    }

    @Test fun tiltTestAloneIsReported() {
        val (_, sweeps) = simulate(Random(8), false)
        val r = Calibration.analyze(g, Calibration.PEN, emptyList(), sweeps, emptyList())
        assertTrue(r.text, r.text.contains("Position shift with lean: 0.5"))
        assertTrue(r.maps.isEmpty())
    }

    @Test fun touchesWithTheScreenTurnedRoundAreTurnedBack() {
        val (holds0, sweeps) = simulate(Random(10), false)
        val upright = Calibration.analyze(g, Calibration.PEN, holds0, sweeps, emptyList())
        // The second pass made with the tablet turned round: the screen rotates with it, so
        // the same physical touch shows up mirrored in view coordinates.
        fun turn(m: Meas) = Meas(g.width - m.x, g.height - m.y, -m.sx, -m.sy)
        val holds = holds0.map { h ->
            if (h.pass == 0) Hold(h.target, h.pass, h.tx, h.ty, h.android, h.raw, h.spreadMm, 0)
            else Hold(h.target, h.pass, g.width - h.tx, g.height - h.ty, turn(h.android!!), null, h.spreadMm, 2)
        }
        val r = Calibration.analyze(g, Calibration.PEN, holds, sweeps, emptyList())
        assertTrue(r.text, r.text.contains("${holds.size / 2} of ${holds.size} touches were made with the screen turned round"))
        fun interior(t: String) = t.lines().first { it.contains("Interior vs") }
        assertEquals(interior(upright.text), interior(r.text))
    }

    @Test fun aimBiasCancelsWithTheTabletTurnedRound() {
        val (holds0, sweeps) = simulate(Random(11), false)
        val clean = Calibration.analyze(g, Calibration.PEN, holds0, sweeps, emptyList())
        // You aim 0.3 mm left and 0.2 mm high; turned round, that's the other way on the glass.
        val bx = -0.3 * g.pxPerMmX; val by = -0.2 * g.pxPerMmY
        val holds = holds0.map { h ->
            val s = if (h.pass == 1) -1 else 1
            val m = h.android!!
            Hold(h.target, h.pass, h.tx, h.ty, Meas(m.x + s * bx, m.y + s * by, m.sx, m.sy), null, h.spreadMm, 0, turned = h.pass == 1)
        }
        val r = Calibration.analyze(g, Calibration.PEN, holds, sweeps, emptyList())
        assertTrue(r.text, Regex("""-0\.(29|30|31) mm right, -0\.(19|20|21) mm down""").containsMatchIn(r.text))
        fun interior(t: String) = t.lines().first { it.contains("Interior vs") }
        // Same within the noise of estimating the bias.
        fun median(t: String) = Regex("median ([0-9.]+), worst ([0-9.]+)").find(interior(t))!!.groupValues.drop(1).map { it.toDouble() }
        val (m0, w0) = median(clean.text); val (m1, w1) = median(r.text)
        assertEquals(m0, m1, 0.02); assertEquals(w0, w1, 0.02)
    }
}
