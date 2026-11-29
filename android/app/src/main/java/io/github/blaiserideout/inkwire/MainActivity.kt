package io.github.blaiserideout.inkwire

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.KeyEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.CheckBox
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.abs

/**
 * The whole app: a full-screen Vulkan surface showing the desktop, plus a small
 * overlay with status and settings while no host is connected.
 */
class MainActivity : Activity(), SurfaceHolder.Callback {
    private lateinit var surfaceView: InkSurfaceView
    private lateinit var overlay: LinearLayout
    private lateinit var statusText: TextView
    private lateinit var bridge: NativeBridge
    private lateinit var input: InputCapture
    private lateinit var connections: Connections
    private lateinit var info: DeviceProbe.Info
    private var refreshHz = 0f
    private val prefs by lazy { getSharedPreferences("inkwire", Context.MODE_PRIVATE) }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        if (Build.VERSION.SDK_INT >= 24) try { window.setSustainedPerformanceMode(true) } catch (_: Exception) {}

        info = DeviceProbe.probe(this)
        bridge = NativeBridge(info, prefs.getBoolean(KEY_WIFI_ASSIST, false), ::onConfigure, ::onStatus)
        input = InputCapture(bridge)
        input.ignoreTouchWhilePenInRange = prefs.getBoolean(KEY_PALM, true)
        bridge.setLowLatency(prefs.getBoolean(KEY_LOW_LATENCY, true))

        surfaceView = InkSurfaceView(this).also { it.input = input }
        surfaceView.holder.addCallback(this)
        val root = FrameLayout(this)
        root.setBackgroundColor(Color.BLACK)
        root.addView(surfaceView, FrameLayout.LayoutParams(-1, -1))
        root.addView(buildOverlay(), FrameLayout.LayoutParams(-2, -2, Gravity.CENTER))
        setContentView(root)
        hideSystemBars()

        if (!bridge.ok) onStatus("Vulkan is not available on this device")
        connections = Connections(this, bridge, ::onStatus)
    }

    private fun buildOverlay(): View {
        overlay = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 48, 48, 48)
            setBackgroundColor(0xCC202020.toInt())
        }
        val title = TextView(this).apply {
            text = "Inkwire"
            textSize = 28f
            setTextColor(Color.WHITE)
        }
        statusText = TextView(this).apply {
            textSize = 16f
            setTextColor(0xFFDDDDDD.toInt())
            setPadding(0, 16, 0, 24)
        }
        overlay.addView(title)
        overlay.addView(statusText)
        overlay.addView(TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            text = "${info.name} · ${info.panelWidth}×${info.panelHeight} · " +
                info.refreshMhz.joinToString("/") { "${it / 1000}" } + " Hz" +
                (if (bridge.hasPyroWave) " · PyroWave" else " · lossless only")
        })
        overlay.addView(toggle("Allow Wi-Fi connections", KEY_WIFI, false) { restartConnections() })
        overlay.addView(toggle("Use Wi-Fi to add bandwidth while on USB", KEY_WIFI_ASSIST, false) {
            onStatus("Restart the app to apply")
        })
        overlay.addView(toggle("Ignore touch while the pen is near", KEY_PALM, true) {
            input.ignoreTouchWhilePenInRange = it
        })
        overlay.addView(toggle("Lowest latency presentation", KEY_LOW_LATENCY, true) {
            bridge.setLowLatency(it)
        })
        return overlay
    }

    private fun toggle(label: String, key: String, def: Boolean, onChange: (Boolean) -> Unit) =
        CheckBox(this).apply {
            text = label
            setTextColor(Color.WHITE)
            isChecked = prefs.getBoolean(key, def)
            setOnCheckedChangeListener { _, checked ->
                prefs.edit().putBoolean(key, checked).apply()
                onChange(checked)
            }
        }

    private fun restartConnections() = connections.start(prefs.getBoolean(KEY_WIFI, false), info.name)

    override fun onStart() {
        super.onStart()
        restartConnections()
        handleAccessoryIntent(intent)
    }

    override fun onStop() {
        connections.stop()
        super.onStop()
    }

    override fun onDestroy() {
        bridge.destroy()
        super.onDestroy()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleAccessoryIntent(intent)
    }

    private fun handleAccessoryIntent(intent: Intent?) {
        if (intent?.action != UsbManager.ACTION_USB_ACCESSORY_ATTACHED) return
        val acc: UsbAccessory? = if (Build.VERSION.SDK_INT >= 33)
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
        else @Suppress("DEPRECATION") intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
        connections.checkAccessories(acc)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemBars()
        sendDeviceEvent(if (hasFocus) Proto.DEV_FOREGROUND else Proto.DEV_BACKGROUND)
    }

    private fun sendDeviceEvent(kind: Int) {
        val b = ByteBuffer.allocateDirect(4).order(ByteOrder.LITTLE_ENDIAN).putInt(kind)
        bridge.send(Proto.MSG_DEVICE_EVENT, b, 4)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean =
        input.onKeyEvent(event) || super.dispatchKeyEvent(event)

    private fun hideSystemBars() {
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.let {
                it.hide(WindowInsets.Type.systemBars())
                it.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = (View.SYSTEM_UI_FLAG_FULLSCREEN or
                View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION)
        }
        if (Build.VERSION.SDK_INT >= 28) {
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
        }
    }

    // ---- SurfaceHolder ----
    override fun surfaceCreated(holder: SurfaceHolder) {}

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        input.viewWidth = width
        input.viewHeight = height
        applyFrameRate()
        bridge.setSurface(holder.surface)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) = bridge.setSurface(null)

    // ---- native callbacks (any thread) ----
    private fun onConfigure(width: Int, height: Int, refreshMhz: Int) = runOnUiThread {
        input.streamWidth = width
        input.streamHeight = height
        refreshHz = refreshMhz / 1000f
        selectDisplayMode()
        applyFrameRate()
        overlay.visibility = View.GONE
    }

    private fun onStatus(status: String) = runOnUiThread {
        statusText.text = status
        if (status.startsWith("Disconnected") || status.startsWith("Waiting")) overlay.visibility = View.VISIBLE
    }

    /** Switch the panel to the refresh rate the host asked for (e.g. 90 Hz on the MovinkPad). */
    private fun selectDisplayMode() {
        if (refreshHz <= 0f) return
        @Suppress("DEPRECATION")
        val display = display ?: windowManager.defaultDisplay
        val cur = display.mode
        val best = display.supportedModes
            .filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
            .minByOrNull { abs(it.refreshRate - refreshHz) } ?: return
        window.attributes = window.attributes.apply { preferredDisplayModeId = best.modeId }
    }

    private fun applyFrameRate() {
        if (Build.VERSION.SDK_INT >= 30 && refreshHz > 0f) {
            val s = surfaceView.holder.surface
            if (s.isValid) s.setFrameRate(refreshHz, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
        }
    }

    companion object {
        private const val KEY_WIFI = "allow_wifi"
        private const val KEY_WIFI_ASSIST = "wifi_assist"
        private const val KEY_PALM = "ignore_touch_with_pen"
        private const val KEY_LOW_LATENCY = "low_latency"
    }
}
