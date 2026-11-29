package io.github.blaiserideout.inkwire

import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import android.view.InputDevice
import android.view.MotionEvent
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/** Collects what HELLO_DEVICE reports: panel, refresh rates and input capabilities. Nothing is hardcoded per model. */
object DeviceProbe {
    data class Info(
        val panelWidth: Int,
        val panelHeight: Int,
        val physicalWidthUm: Int,
        val physicalHeightUm: Int,
        val refreshMhz: IntArray,
        val inputCaps: Int,
        val maxTouchPoints: Int,
        val penMaxTiltDeg: Int,
        val name: String,
        val appVersion: String,
    )

    fun probe(activity: Activity): Info {
        @Suppress("DEPRECATION")
        val display = (if (Build.VERSION.SDK_INT >= 30) activity.display else null)
            ?: activity.windowManager.defaultDisplay
        val mode = display.mode
        // The app runs in landscape; report the long side as width.
        val w = max(mode.physicalWidth, mode.physicalHeight)
        val h = min(mode.physicalWidth, mode.physicalHeight)
        val dm = activity.resources.displayMetrics
        val xdpi = if (mode.physicalWidth >= mode.physicalHeight) dm.xdpi else dm.ydpi
        val ydpi = if (mode.physicalWidth >= mode.physicalHeight) dm.ydpi else dm.xdpi
        val widthUm = if (xdpi > 0) (w / xdpi * 25400f).roundToInt() else 0
        val heightUm = if (ydpi > 0) (h / ydpi * 25400f).roundToInt() else 0
        val rates = display.supportedModes
            .filter { it.physicalWidth == mode.physicalWidth && it.physicalHeight == mode.physicalHeight }
            .map { (it.refreshRate * 1000f).roundToInt() }
            .distinct()
            .sortedDescending()
            .take(16)
            .toIntArray()

        var caps = 0
        var tiltDeg = 0
        for (id in InputDevice.getDeviceIds()) {
            val dev = InputDevice.getDevice(id) ?: continue
            if (dev.supportsSource(InputDevice.SOURCE_TOUCHSCREEN)) caps = caps or Proto.INPUT_TOUCH
            if (dev.supportsSource(InputDevice.SOURCE_STYLUS)) {
                caps = caps or Proto.INPUT_PEN or Proto.INPUT_PEN_BUTTONS or Proto.INPUT_PEN_ERASER
                dev.getMotionRange(MotionEvent.AXIS_PRESSURE)?.let { if (it.max > 0f) caps = caps or Proto.INPUT_PEN_PRESSURE }
                dev.getMotionRange(MotionEvent.AXIS_TILT)?.let {
                    caps = caps or Proto.INPUT_PEN_TILT
                    tiltDeg = max(tiltDeg, Math.toDegrees(it.max.toDouble()).roundToInt())
                }
                // EMR pens report hover; the distance axis is optional.
                caps = caps or Proto.INPUT_PEN_HOVER
            }
            if (dev.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC) caps = caps or Proto.INPUT_KEYBOARD
        }
        val pm = activity.packageManager
        val maxTouch = when {
            pm.hasSystemFeature(PackageManager.FEATURE_TOUCHSCREEN_MULTITOUCH_JAZZHAND) -> 10
            pm.hasSystemFeature(PackageManager.FEATURE_TOUCHSCREEN_MULTITOUCH_DISTINCT) -> 2
            else -> 1
        }
        val version = try {
            pm.getPackageInfo(activity.packageName, 0).versionName ?: "0"
        } catch (_: Exception) { "0" }
        return Info(
            w, h, widthUm, heightUm, rates, caps, maxTouch, tiltDeg,
            "${Build.MANUFACTURER} ${Build.MODEL}".trim(), version,
        )
    }
}
