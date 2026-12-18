package io.github.blaiserideout.inkwire

import android.annotation.SuppressLint
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.database.ContentObserver
import android.graphics.Color
import android.hardware.display.DisplayManager
import android.hardware.input.InputManager
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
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
import rikka.shizuku.Shizuku

/**
 * The whole app: a full-screen Vulkan surface showing the desktop, plus an overlay for
 * status, settings and the session menu.
 *
 * Session life cycle (PROTOCOL.md §1.1):
 *  - Link lost (unplug, Wi-Fi drop, host vanished): keep the last frame dimmed with
 *    "Reconnecting…" and keep accepting connections for the 30 s grace period.
 *  - Replug / better link: the host opens a new stream; it takes over without a waiting screen.
 *  - Tablet sleeps: DEVICE_EVENT 1 (2 on wake); the stream stays open if Android allows.
 *  - Ending on purpose: Back or a four-finger hold opens the menu (a tap outside it closes
 *    it); "Hold to end session" must be held through a 3 s countdown, then BYE reason 1 is sent.
 */
class MainActivity : Activity(), SurfaceHolder.Callback {
    private enum class Ui { WAITING, CONNECTED, MENU, RECONNECTING, ENDED, HOST_ASLEEP }

    private lateinit var surfaceView: InkSurfaceView
    private lateinit var overlay: LinearLayout
    /** Under the menu box, over the picture: a tap outside the box closes the menu. */
    private lateinit var menuScrim: View
    private lateinit var statusText: TextView
    private lateinit var settings: LinearLayout
    private lateinit var holdButton: TextView
    private lateinit var qualityToggle: CheckBox
    private lateinit var wifiToggle: CheckBox
    private lateinit var hostList: LinearLayout
    private lateinit var discovery: HostDiscovery
    private lateinit var statsText: TextView
    private lateinit var rawTouch: RawTouch
    private lateinit var rawStatus: TextView
    private lateinit var grabStatus: TextView
    private lateinit var grabToggle: CheckBox
    private lateinit var palmToggle: CheckBox
    private lateinit var rawToggle: CheckBox
    private lateinit var recordToggle: CheckBox
    /** Knuckle rejection and contact logging: only apply in raw touch mode. */
    private val rawOnlyViews = ArrayList<View>()
    private val rawAxes = HashMap<Int, EvdevInfo.TouchAxes>()
    private var rawPenAxes: EvdevInfo.PenAxes? = null
    private var rawPenStatus = "starting…"
    private var calibration: CalibrationView? = null
    private lateinit var correctToggle: CheckBox
    private lateinit var root: FrameLayout
    private var applyingHostPreset = false
    private lateinit var bridge: NativeBridge
    private lateinit var input: InputCapture
    private lateinit var connections: Connections
    private lateinit var info: DeviceProbe.Info
    private var ui = Ui.WAITING
    private var startedOnce = false
    private var reportedPanelMhz = 0
    /** Host's step-down mode "panel": the panel may follow SET_REFRESH down, if seamless. */
    private var panelFollowsHost = false
    /** Rate the host streams at (SET_REFRESH), 0 = native. */
    private var hostStreamMhz = 0
    private val handler = Handler(Looper.getMainLooper())
    private val prefs by lazy { getSharedPreferences("inkwire", Context.MODE_PRIVATE) }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        try { window.setSustainedPerformanceMode(true) } catch (_: Exception) {}
        // Pen and touch are read and sent on this thread. Give it the same priority
        // as the frame decode thread (URGENT_DISPLAY), so heavy decoding on the
        // tablet's CPU never delays input.
        try {
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY)
        } catch (_: Exception) {}

        info = DeviceProbe.probe(this)
        bridge = NativeBridge(
            info, prefs.getBoolean(KEY_WIFI_ASSIST, true), if (prefs.getBoolean(KEY_QUALITY, false)) 1 else 0,
            ::onConfigure, ::onStatus, ::onEnded, ::onRefresh, ::onPreset,
        )
        input = InputCapture(bridge)
        input.palm.enabled = prefs.getBoolean(KEY_PALM, true)
        applyKnuckleSettings()
        rawTouch = RawTouch(this, { i, name, a ->
            rawAxes[i] = a
            if (rawPanel != name) { rawPanel = name; applyKnuckleSettings() }
            recorder?.marker("axes $i \"$name\" $a")
        }, ::onRawFrame, ::onRawState)
        input.pxPerMm = resources.displayMetrics.xdpi / 25.4f
        input.onFourFingerHold = { runOnUiThread { if (ui == Ui.CONNECTED) setUi(Ui.MENU) } }

        surfaceView = InkSurfaceView(this).also { it.input = input }
        surfaceView.onPointerCaptureLost = { input.keyboardMouse.releaseAll() }
        surfaceView.holder.addCallback(this)
        root = FrameLayout(this)
        root.setBackgroundColor(Color.BLACK)
        root.addView(surfaceView, FrameLayout.LayoutParams(-1, -1))
        // Only a touch that starts on it counts: the fingers of the hold that opened the
        // menu started on the picture, so lifting them doesn't close it.
        menuScrim = View(this).apply {
            visibility = View.GONE
            setOnClickListener { if (ui == Ui.MENU) setUi(Ui.CONNECTED) }
        }
        root.addView(menuScrim, FrameLayout.LayoutParams(-1, -1))
        // The settings fit a landscape screen; scrolling is only a fallback for small ones.
        // The box never spans the screen: a tap beside it closes the menu (see MenuLayout).
        val menuBox = android.widget.ScrollView(this).apply {
            isFillViewport = false
            addView(buildOverlay(), FrameLayout.LayoutParams(-1, -2))
        }
        root.addView(menuBox, FrameLayout.LayoutParams(
            MenuLayout.boxWidthPx(resources.displayMetrics.widthPixels, resources.displayMetrics.density), -2, Gravity.CENTER))
        root.addOnLayoutChangeListener { _, l, _, r, _, _, _, _, _ ->
            val w = MenuLayout.boxWidthPx(r - l, resources.displayMetrics.density)
            val lp = menuBox.layoutParams
            if (lp.width != w) { lp.width = w; menuBox.post { menuBox.layoutParams = lp } }
        }
        statsText = TextView(this).apply {
            typeface = android.graphics.Typeface.MONOSPACE
            textSize = 12f
            setTextColor(0xFFE0FFE0.toInt())
            setBackgroundColor(0xB0000000.toInt())
            setPadding(16, 12, 16, 12)
            isClickable = false
            isFocusable = false
            visibility = View.GONE
        }
        root.addView(statsText, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.START))
        setContentView(root)
        hideSystemBars()

        connections = Connections(this, bridge, ::onStatus)
        connections.markUserOpened()
        discovery = HostDiscovery(this, ::onHosts)
        (getSystemService(Context.DISPLAY_SERVICE) as DisplayManager).registerDisplayListener(displayListener, handler)
        for (uri in DeviceProbe.REFRESH_SETTINGS) contentResolver.registerContentObserver(uri, false, refreshSettingObserver)
        setUi(Ui.WAITING, if (bridge.ok) null else "Vulkan is not available on this device")
        listen()
        showHosts(discovery.current, pickedHost())
        rawTouch.setEnabled(rawWanted())
        if (prefs.getBoolean(KEY_RECORD, false)) setRecording(true)
        (getSystemService(Context.INPUT_SERVICE) as InputManager).registerInputDeviceListener(inputDeviceListener, handler)
        loadCorrections()
        Shizuku.addBinderReceivedListenerSticky(shizukuUp)
        Shizuku.addBinderDeadListener(shizukuDown)
        updateSettingsVisibility()
    }

    // ---------------- settings visibility ----------------

    private val shizukuUp = Shizuku.OnBinderReceivedListener { handler.post(::updateSettingsVisibility) }
    private val shizukuDown = Shizuku.OnBinderDeadListener { handler.post(::updateSettingsVisibility) }

    /**
     * Shows only the settings that can do something now. The ones that need Shizuku appear
     * while it runs (or while turned on, so they can say why they don't work and be turned
     * off); knuckle and contact-log settings only in raw touch mode; the size check only
     * outside it (raw touch always does its own).
     */
    private fun updateSettingsVisibility() {
        if (!::rawToggle.isInitialized) return
        fun show(v: View, on: Boolean) { v.visibility = if (on) View.VISIBLE else View.GONE }
        val shizuku = try { Shizuku.pingBinder() } catch (_: Exception) { false }
        val raw = prefs.getBoolean(KEY_RAW_TOUCH, false)
        val grab = prefs.getBoolean(KEY_GRAB_KEYS, false)
        show(rawToggle, shizuku || raw)
        show(palmToggle, !raw)
        for (v in rawOnlyViews) show(v, raw)
        show(recordToggle, shizuku || prefs.getBoolean(KEY_RECORD, false))
        show(grabToggle, (shizuku && !rawTouch.helperBroken) || grab)
        showGrabStatus(grabStatus.text.toString().takeIf { it != GRAB_BROKEN }.orEmpty())
        show(rawStatus, raw && rawStatus.text.isNotEmpty())
    }

    // ---------------- keyboard and mouse ----------------

    private val inputDeviceListener = object : InputManager.InputDeviceListener {
        override fun onInputDeviceAdded(deviceId: Int) = updateKeyboardMouse()
        override fun onInputDeviceRemoved(deviceId: Int) = updateKeyboardMouse()
        override fun onInputDeviceChanged(deviceId: Int) = updateKeyboardMouse()
    }

    private fun showGrabStatus(msg: String) {
        if (rawTouch.helperBroken) {
            // Shizuku 13.6 bug: the grab can't work, so the setting is off and, if it was
            // turned on, says why (otherwise it's hidden).
            grabStatus.text = GRAB_BROKEN
            grabStatus.visibility = if (prefs.getBoolean(KEY_GRAB_KEYS, false)) View.VISIBLE else View.GONE
            return
        }
        grabStatus.text = msg
        grabStatus.visibility = if (msg.isEmpty() || !prefs.getBoolean(KEY_GRAB_KEYS, false)) View.GONE else View.VISIBLE
    }

    private fun onHelperBroken(broken: Boolean) {
        grabToggle.isEnabled = !broken
        showGrabStatus("")
        updateSettingsVisibility()
        updateKeyboardMouse()
    }

    /** A Bluetooth or USB mouse or touchpad is connected. */
    private fun mouseConnected(): Boolean = InputDevice.getDeviceIds().any { id ->
        val d = InputDevice.getDevice(id) ?: return@any false
        !d.isVirtual && d.isExternal &&
            (d.supportsSource(InputDevice.SOURCE_MOUSE) || d.supportsSource(InputDevice.SOURCE_TOUCHPAD))
    }

    /**
     * An external keyboard and mouse go to the computer while a session is showing and
     * forwarding: the mouse through pointer capture (relative motion, Android's cursor
     * hidden), and with the grab setting on, every key and mouse event straight from the
     * device nodes. The menu, calibration and other apps get them back.
     */
    private fun updateKeyboardMouse() {
        val active = input.forwarding && hasWindowFocus()
        if (!active) input.keyboardMouse.releaseAll()
        rawTouch.setGrab(active && !rawTouch.helperBroken && prefs.getBoolean(KEY_GRAB_KEYS, false), { id, name, attached ->
            if (!attached) input.keyboardMouse.onEvdevGone(id)
            showGrabStatus(if (attached) "Passing through $name" else "Let go of $name")
        }, { id, t, events ->
            if (input.forwarding) input.keyboardMouse.onEvdev(id, t, events)
        }, ::showGrabStatus)
        val capture = active && mouseConnected()
        if (capture) {
            if (!surfaceView.hasPointerCapture()) {
                surfaceView.requestFocus()
                surfaceView.requestPointerCapture()
            }
        } else if (surfaceView.hasPointerCapture()) {
            surfaceView.releasePointerCapture()
        }
    }

    // ---------------- raw touch (Shizuku) ----------------

    private fun onRawState(running: Boolean, message: String) {
        // Calibration may run the raw stream without raw touch mode being on.
        val mode = running && prefs.getBoolean(KEY_RAW_TOUCH, false)
        input.rawMode = mode
        android.util.Log.i("inkwire", "raw touch: running=$running mode=$mode ${message.ifEmpty { "ok" }}")
        input.palm.enabled = prefs.getBoolean(KEY_PALM, true) || mode
        rawStatus.text = message
        rawStatus.visibility = if (message.isEmpty() || !prefs.getBoolean(KEY_RAW_TOUCH, false)) View.GONE else View.VISIBLE
        calibration?.refreshRawLine()
    }

    /**
     * A position in the input device's own axes (0..1 across its range, panel's natural
     * orientation) to view pixels. Also turns a direction vector (vx, vy) the same way.
     */
    private fun naturalToView(u: Float, v: Float): FloatArray {
        val d = currentDisplay()
        val size = android.graphics.Point()
        @Suppress("DEPRECATION") d.getRealSize(size)
        val rot = d.rotation
        val natW = if (rot == Surface.ROTATION_90 || rot == Surface.ROTATION_270) size.y else size.x
        val natH = if (rot == Surface.ROTATION_90 || rot == Surface.ROTATION_270) size.x else size.y
        val nx = u * natW; val ny = v * natH
        val (x, y) = when (rot) {
            Surface.ROTATION_90 -> ny to natW - nx
            Surface.ROTATION_180 -> natW - nx to natH - ny
            Surface.ROTATION_270 -> natH - ny to nx
            else -> nx to ny
        }
        val loc = IntArray(2)
        surfaceView.getLocationOnScreen(loc)
        return floatArrayOf(x - loc[0], y - loc[1])
    }

    private fun rotateVector(vx: Double, vy: Double): Pair<Double, Double> = when (currentDisplay().rotation) {
        Surface.ROTATION_90 -> vy to -vx
        Surface.ROTATION_180 -> -vx to -vy
        Surface.ROTATION_270 -> -vy to vx
        else -> vx to vy
    }

    /** A raw pen digitizer sample (calibration only). */
    private fun onRawPen(timeUs: Long, v: IntArray) {
        val a = rawPenAxes ?: return
        val cal = calibration ?: return
        val u = (v[RawPenFrame.X] - a.x.min).toFloat() / (a.x.max - a.x.min).coerceAtLeast(1)
        val w = (v[RawPenFrame.Y] - a.y.min).toFloat() / (a.y.max - a.y.min).coerceAtLeast(1)
        val p = naturalToView(u, w)
        val (fx, fy) = if (a.hasTilt) Calibration.rawTiltFeature(
            a.tiltRad(a.tiltX, v[RawPenFrame.TILT_X]), a.tiltRad(a.tiltY, v[RawPenFrame.TILT_Y]),
        ) else 0.0 to 0.0
        val (sx, sy) = rotateVector(fx, fy)
        cal.onRawPen(timeUs, p[0].toDouble(), p[1].toDouble(), sx, sy, v[RawPenFrame.TOUCHING] != 0)
    }

    /** Touchscreen contacts in device units -> view pixels, then to [InputCapture]. */
    private fun onRawFrame(index: Int, timeUs: Long, c: IntArray) {
        val a = rawAxes[index] ?: return
        val d = currentDisplay()
        val size = android.graphics.Point()
        @Suppress("DEPRECATION") d.getRealSize(size)
        val rot = d.rotation
        // The touchscreen reports in the panel's natural orientation.
        val natW = if (rot == Surface.ROTATION_90 || rot == Surface.ROTATION_270) size.y else size.x
        val sx = natW.toFloat() / (a.x.max - a.x.min).coerceAtLeast(1)
        val k = RawTouchFrame.INTS_PER_CONTACT
        val out = ArrayList<InputCapture.RawContact>(c.size / k)
        var i = 0
        while (i + k <= c.size) {
            val p = naturalToView(
                (c[i + RawTouchFrame.X] - a.x.min).toFloat() / (a.x.max - a.x.min).coerceAtLeast(1),
                (c[i + RawTouchFrame.Y] - a.y.min).toFloat() / (a.y.max - a.y.min).coerceAtLeast(1),
            )
            recorder?.raw(index, timeUs, c, i, p[0], p[1])
            val pr = a.pressure.max - a.pressure.min
            out += InputCapture.RawContact(
                id = (index shl 12) or (c[i + RawTouchFrame.ID] and 0xfff),
                down = c[i + RawTouchFrame.DOWN] != 0,
                x = p[0], y = p[1],
                pressure = if (pr > 0) (c[i + RawTouchFrame.PRESSURE] - a.pressure.min).toFloat() / pr else 1f,
                hasPressure = pr > 0,
                majorRaw = if (a.major.max > a.major.min) c[i + RawTouchFrame.MAJOR] else -1,
                // Touch size is in the same units as position (Linux multitouch protocol).
                majorPx = c[i + RawTouchFrame.MAJOR] * sx,
                minorPx = c[i + RawTouchFrame.MINOR] * sx,
                palm = c[i + RawTouchFrame.TOOL] == EvdevInfo.MT_TOOL_PALM,
            )
            i += k
        }
        calibration?.onRawTouch(timeUs, out)
        input.onRawContacts(timeUs, out)
    }

    // ---------------- touch session recording ----------------

    private var recorder: TouchRecorder? = null

    /** The raw stream runs for raw touch mode, and also while a session is being recorded. */
    private fun rawWanted() = prefs.getBoolean(KEY_RAW_TOUCH, false) || prefs.getBoolean(KEY_RECORD, false)

    private fun setRecording(on: Boolean) {
        if (!on) {
            recorder?.close()
            recorder?.let { android.util.Log.i("inkwire", "touch recording saved: ${it.path}") }
            recorder = null
            input.onAndroidEvent = null
            input.onForwarding = null
        } else if (recorder == null) {
            val dir = getExternalFilesDir("touchlog") ?: return
            val stamp = java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US).format(java.util.Date())
            val r = TouchRecorder(java.io.File(dir, "session-$stamp.txt"))
            val d = currentDisplay()
            val size = android.graphics.Point()
            @Suppress("DEPRECATION") d.getRealSize(size)
            val header = buildString {
                append("inkwire touch session v1\n")
                append("display ${size.x}x${size.y} rotation ${d.rotation} view ${surfaceView.width}x${surfaceView.height} ")
                append("pxPerMm ${"%.3f".format(input.pxPerMm)}\n")
                append("rawTouchMode ${prefs.getBoolean(KEY_RAW_TOUCH, false)} panel \"$rawPanel\"\n")
                for ((i, a) in rawAxes) append("axes $i $a\n")
                append("knuckle ${input.palm.knuckle.format()}")
            }
            if (!r.open(header)) return
            recorder = r
            input.onAndroidEvent = { r.android(it) }
            input.onForwarding = { r.marker(if (it) "forwarding on" else "forwarding off") }
        }
        rawTouch.setEnabled(rawWanted())
    }

    // ---------------- knuckle rejection (raw touch) ----------------

    private var contactLog: java.io.Writer? = null
    /** The raw touchscreen's evdev name: picks the knuckle defaults for its panel. */
    private var rawPanel = ""
    private var knuckleNote: TextView? = null

    /** Knuckle rejection on/off and thresholds from the settings; returns the parse error, if any. */
    private fun applyKnuckleSettings(): String {
        val (p, err) = KnuckleParams.parse(prefs.getString(KEY_KNUCKLE_TUNING, "") ?: "", KnuckleParams.forPanel(rawPanel))
        input.palm.knuckle = p.copy(enabled = prefs.getBoolean(KEY_KNUCKLE, true) && p.enabled)
        setContactLog(prefs.getBoolean(KEY_TOUCH_LOG, false))
        knuckleNote?.text = err.ifEmpty { "In use: " + input.palm.knuckle.format() }
        return err
    }

    private fun addKnuckleSettings() {
        rawOnlyViews += toggle("Raw touch: ignore resting knuckles (weak, jittery or flickering contacts; " +
            "new touches wait ${KnuckleParams().windowMs} ms to be checked)", KEY_KNUCKLE, true) {
            applyKnuckleSettings()
        }
        val note = TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            setPadding(48, 0, 0, 8)
        }
        val field = android.widget.EditText(this).apply {
            setTextColor(Color.WHITE)
            textSize = 13f
            hint = "Knuckle thresholds, e.g. chainMs=60 majorMax=7 (empty = defaults)"
            setHintTextColor(0xFF777777.toInt())
            setText(prefs.getString(KEY_KNUCKLE_TUNING, ""))
            isSingleLine = true
            imeOptions = android.view.inputmethod.EditorInfo.IME_ACTION_DONE
        }
        knuckleNote = note
        fun save() {
            prefs.edit().putString(KEY_KNUCKLE_TUNING, field.text.toString().trim()).apply()
            applyKnuckleSettings()
        }
        field.setOnEditorActionListener { _, _, _ -> save(); false }
        field.setOnFocusChangeListener { _, focused -> if (!focused) save() }
        note.text = "In use: " + input.palm.knuckle.format()
        field.setPadding(48, 8, 8, 8)
        rawOnlyViews += field
        rawOnlyViews += note
        recordToggle = toggle("Record touch sessions for tuning palm rejection: the touchscreen's raw contacts " +
            "next to what the tablet delivered (needs Shizuku; draw as usual, then turn off). Saved to " +
            "Android/data/$packageName/files/touchlog/", KEY_RECORD, false) {
            setRecording(it)
            updateSettingsVisibility()
        }
        rawOnlyViews += toggle("Raw touch: log every contact's size, pressure and movement to " +
            "Android/data/$packageName/files/touchlog/ (for tuning)", KEY_TOUCH_LOG, false) {
            setContactLog(it)
        }
        for (v in rawOnlyViews) settings.addView(v)
        settings.addView(recordToggle)
    }

    private fun setContactLog(on: Boolean) {
        if (!on) {
            closeContactLog()
            return
        }
        if (contactLog != null) return
        val w = try {
            val dir = getExternalFilesDir("touchlog") ?: return
            val stamp = java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US).format(java.util.Date())
            java.io.File(dir, "contacts-$stamp.txt").bufferedWriter()
        } catch (e: Exception) {
            android.util.Log.w("inkwire", "can't open the contact log", e)
            return
        }
        contactLog = w
        w.write("# ${input.palm.knuckle.format()}\n")
        input.palm.onSummary = { line ->
            android.util.Log.i("inkwire", line)
            try {
                w.write("${SystemClock.uptimeMillis()} $line\n")
                w.flush()
            } catch (_: Exception) {}
        }
    }

    private fun closeContactLog() {
        input.palm.onSummary = null
        try { contactLog?.close() } catch (_: Exception) {}
        contactLog = null
    }

    // ---------------- calibration ----------------

    private fun calibrationDir() = java.io.File(filesDir, "calibration").apply { mkdirs() }

    /** Loads the saved correction maps into [input] (or clears them when turned off). */
    private fun loadCorrections() {
        importMaps()
        val on = prefs.getBoolean(KEY_CORRECT, true)
        fun load(kind: String): Calibration.DisplacementMap? {
            if (!on) return null
            val f = java.io.File(calibrationDir(), "$kind.map")
            return if (f.exists()) Calibration.DisplacementMap.parse(f.readText()) else null
        }
        input.penCorrection = load("pen-android")
        input.touchCorrection = load("finger-android")
        input.rawTouchCorrection = load("finger-raw")
        input.displayRotation = currentDisplay().rotation
        val have = listOfNotNull(
            "pen".takeIf { java.io.File(calibrationDir(), "pen-android.map").exists() },
            "touch".takeIf { java.io.File(calibrationDir(), "finger-android.map").exists() },
            "raw touch".takeIf { java.io.File(calibrationDir(), "finger-raw.map").exists() },
        )
        if (::correctToggle.isInitialized) {
            correctToggle.visibility = if (have.isEmpty()) View.GONE else View.VISIBLE
            correctToggle.text = "Correct positions with the saved calibration (" +
                (if (have.isEmpty()) "none saved yet" else have.joinToString(", ")) + ")"
        }
    }

    /**
     * Correction maps made elsewhere (e.g. fitted on the computer from saved samples):
     * `adb push x.map /sdcard/Android/data/<package>/files/calibration/import/`, then reopen
     * the app. Each is checked, installed under its kind and renamed to .imported.
     */
    private fun importMaps() {
        val dir = java.io.File(getExternalFilesDir("calibration") ?: return, "import")
        for (f in dir.listFiles { x -> x.name.endsWith(".map") } ?: return) {
            val m = try { Calibration.DisplacementMap.parse(f.readText()) } catch (_: Exception) { null }
            if (m == null || m.kind.any { !it.isLetterOrDigit() && it != '-' }) {
                android.util.Log.w("inkwire", "not a correction map: ${f.name}")
                continue
            }
            java.io.File(calibrationDir(), "${m.kind}.map").writeText(m.serialize())
            f.renameTo(java.io.File(dir, f.name + ".imported"))
            android.util.Log.i("inkwire", "imported correction map ${m.kind} from ${f.name}")
        }
    }

    private fun openCalibration() {
        if (calibration != null) return
        val view = CalibrationView(this, calibrationHost)
        calibration = view
        input.forwarding = false
        updateKeyboardMouse()
        root.addView(view, FrameLayout.LayoutParams(-1, -1))
        view.showIntro()
    }

    private fun closeCalibration() {
        val view = calibration ?: return
        calibrationHost.setRawStreams(false)
        root.removeView(view)
        calibration = null
        setUi(ui)
    }

    private val calibrationHost = object : CalibrationView.Host {
        override fun geometry(): Calibration.Geometry {
            val v = calibration
            val dm = resources.displayMetrics
            return Calibration.Geometry(
                v?.width ?: surfaceView.width, v?.height ?: surfaceView.height,
                dm.xdpi / 25.4, dm.ydpi / 25.4, currentDisplay().rotation,
            )
        }

        override fun rotation(): Int = currentDisplay().rotation

        override fun setRawStreams(on: Boolean) {
            if (on) {
                rawPenStatus = "starting…"
                rawTouch.setEnabled(true)
                rawTouch.setPenListener({ rawPenAxes = it }, ::onRawPen, { msg ->
                    rawPenStatus = msg
                    calibration?.refreshRawLine()
                })
            } else {
                rawTouch.setPenListener(null, null, null)
                rawTouch.setEnabled(rawWanted())
            }
        }

        override fun rawStatus(): String {
            val msg = rawStatus.text.toString()
            val touch = when {
                rawTouch.running && (msg.isEmpty() || msg.startsWith("Reading")) -> ""
                msg.isEmpty() -> "starting…"
                else -> msg
            }
            return listOfNotNull(
                touch.ifEmpty { null }?.let { "touchscreen: $it" },
                rawPenStatus.ifEmpty { null }?.let { "pen: $it" },
            ).joinToString("; ")
        }

        override fun deviceReport(): List<String> {
            val lines = ArrayList<String>()
            lines += "Device: ${Build.MANUFACTURER} ${Build.MODEL}, Android ${Build.VERSION.RELEASE}"
            rawPenAxes?.let { lines += "Pen node ranges: $it" }
            for ((i, a) in rawAxes) lines += "Touch node $i ranges: $a"
            val dump = rawTouch.dumpInput()
            if (dump == null) {
                lines += "(Android's input mapping not read: needs Shizuku.)"
            } else {
                java.io.File(calibrationDir(), "dumpsys-input.txt").writeText(dump)
                lines += "Android's input mapping (from dumpsys input):"
                val keep = Regex("(?i)^\\s*(Device \\d+:|.*(Calibration|XScale|YScale|XPrecision|YPrecision|" +
                    "ConfigurationFile|touch\\.|RawPointerAxes|SurfaceOrientation|Orientation:|TiltX|TiltY))")
                dump.lineSequence().filter { keep.containsMatchIn(it) }.take(120).forEach { lines += "  " + it.trim() }
            }
            return lines
        }

        override fun saveFiles(tool: Int, report: String, samples: String): String {
            val dir = getExternalFilesDir("calibration") ?: calibrationDir()
            val stamp = java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US).format(java.util.Date())
            val name = if (tool == Calibration.PEN) "pen" else "finger"
            java.io.File(dir, "$stamp-$name-report.txt").writeText(report)
            java.io.File(dir, "$stamp-$name-samples.csv").writeText(samples)
            java.io.File(calibrationDir(), "dumpsys-input.txt").takeIf { it.exists() }
                ?.copyTo(java.io.File(dir, "$stamp-dumpsys-input.txt"), overwrite = true)
            return "${dir.absolutePath}/$stamp-$name-*"
        }

        override fun useMaps(maps: List<Calibration.DisplacementMap>) {
            for (m in maps) {
                // The raw pen stream isn't what Inkwire sends, so its map has no use.
                if (m.kind == "pen-raw") continue
                java.io.File(calibrationDir(), "${m.kind}.map").writeText(m.serialize())
            }
            if (!correctToggle.isChecked) correctToggle.isChecked = true else loadCorrections()
        }

        override fun shareReport(text: String) {
            val send = Intent(Intent.ACTION_SEND).apply {
                type = "text/plain"
                putExtra(Intent.EXTRA_SUBJECT, "Inkwire calibration report")
                putExtra(Intent.EXTRA_TEXT, text)
            }
            try { startActivity(Intent.createChooser(send, "Share report")) } catch (_: Exception) {}
        }

        override fun close() = closeCalibration()
    }

    // ---------------- overlay ----------------

    private fun buildOverlay(): View {
        overlay = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 48, 48, 48)
            isClickable = true  // a tap inside the box, between buttons, doesn't reach the scrim
        }
        overlay.addView(TextView(this).apply {
            text = "Inkwire"
            textSize = 28f
            setTextColor(Color.WHITE)
        })
        statusText = TextView(this).apply {
            textSize = 16f
            setTextColor(0xFFDDDDDD.toInt())
            setPadding(0, 16, 0, 24)
        }
        overlay.addView(statusText)

        holdButton = button("Hold to end session").apply { setOnTouchListener(HoldToEnd()) }
        overlay.addView(holdButton)

        settings = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        settings.addView(TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            setPadding(0, 24, 0, 8)
            text = "${info.name} · ${info.panelWidth}×${info.panelHeight} · " +
                info.refreshMhz.joinToString("/") { "${it / 1000}" } + " Hz" +
                (if (bridge.hasPyroWave) " · PyroWave" else " · lossless only")
        })
        qualityToggle = toggle("Prefer quality: lower the frame rate before compressing", KEY_QUALITY, false) {
            if (!applyingHostPreset) bridge.setPreset(if (it) 1 else 0)
        }
        settings.addView(qualityToggle)
        hostList = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        settings.addView(hostList)
        wifiToggle = toggle("Allow Wi-Fi connections", KEY_WIFI, false) { listen() }
        settings.addView(wifiToggle)
        settings.addView(toggle("Use Wi-Fi alongside USB (sharper sooner, keeps going if the cable drops)", KEY_WIFI_ASSIST, true) {
            statusText.text = "Restart the app to apply"
        })
        palmToggle = toggle("Extra palm rejection by contact size (on top of the tablet's own)", KEY_PALM, true) {
            input.palm.enabled = it || input.rawMode
        }
        settings.addView(palmToggle)
        rawToggle = toggle("Read touch straight from the touchscreen, also while the pen hovers " +
            "(needs Shizuku; Inkwire then does all palm rejection)", KEY_RAW_TOUCH, false) {
            rawTouch.setEnabled(rawWanted())
            updateSettingsVisibility()
        }
        settings.addView(rawToggle)
        rawStatus = TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            setPadding(48, 0, 0, 8)
            visibility = View.GONE
        }
        settings.addView(rawStatus)
        addKnuckleSettings()
        grabToggle = toggle("Pass every key of a Bluetooth or USB keyboard and mouse to the computer, " +
            "Super, Home and Alt+Tab included (needs Shizuku; the tablet gets them back in the menu)", KEY_GRAB_KEYS, false) {
            updateKeyboardMouse()
            updateSettingsVisibility()
        }
        grabToggle.isEnabled = !rawTouch.helperBroken
        settings.addView(grabToggle)
        grabStatus = TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            setPadding(48, 0, 0, 8)
            visibility = View.GONE
        }
        settings.addView(grabStatus)
        showGrabStatus("")
        rawTouch.onHelperBroken = ::onHelperBroken
        settings.addView(button("Calibrate touch and pen…").apply {
            textSize = 16f
            setOnClickListener { openCalibration() }
        })
        correctToggle = toggle("Correct pen and touch positions with the saved calibration", KEY_CORRECT, true) {
            loadCorrections()
        }
        settings.addView(correctToggle)
        settings.addView(toggle("Show debug stats", KEY_STATS, false) { showStats(it) })
        overlay.addView(settings)
        return overlay
    }

    private fun button(label: String) = TextView(this).apply {
        text = label
        textSize = 18f
        setTextColor(Color.WHITE)
        setBackgroundColor(0xFF3A3A3A.toInt())
        setPadding(40, 28, 40, 28)
        gravity = Gravity.CENTER
        layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = 16 }
    }

    /** Press and hold through a 3 s countdown to end the session, so a stray tap can't do it. */
    private inner class HoldToEnd : View.OnTouchListener {
        private var start = 0L
        private val tick = object : Runnable {
            override fun run() {
                val held = SystemClock.uptimeMillis() - start
                if (held >= HOLD_TO_END_MS) {
                    // The BYE goes out from the session thread; the screen changes now.
                    bridge.endSession()
                    setUi(Ui.ENDED, "Session ended on this tablet")
                    return
                }
                val left = (HOLD_TO_END_MS - held + 999) / 1000
                holdButton.text = "Keep holding to end… $left"
                handler.postDelayed(this, 1000 - held % 1000)
            }
        }

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouch(v: View, ev: MotionEvent): Boolean {
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    start = SystemClock.uptimeMillis()
                    handler.post(tick)
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    handler.removeCallbacks(tick)
                    if (ui == Ui.MENU) holdButton.text = "Hold to end session"
                }
            }
            return true
        }
    }

    private val graceExpired = Runnable {
        if (ui == Ui.RECONNECTING) setUi(Ui.WAITING, "Connection lost")
    }

    private fun setUi(state: Ui, message: String? = null) {
        ui = state
        handler.removeCallbacks(graceExpired)
        // Input reaches the computer only while drawing; opening the menu lifts what's down.
        input.forwarding = state == Ui.CONNECTED && calibration == null
        updateKeyboardMouse()
        // Idle screens show no picture: an ended or lost session's last frame would look
        // live. Reconnecting and the menu keep it, dimmed. (Hiding the surface releases
        // the swapchain; it comes back when the next session shows a picture.)
        surfaceView.visibility =
            if (state == Ui.CONNECTED || state == Ui.MENU || state == Ui.RECONNECTING) View.VISIBLE else View.INVISIBLE
        val menu = state == Ui.MENU
        menuScrim.visibility = if (menu) View.VISIBLE else View.GONE
        overlay.visibility = if (state == Ui.CONNECTED) View.GONE else View.VISIBLE
        // Reconnecting and the menu sit over the last frame, dimmed; idle states are opaque.
        overlay.setBackgroundColor(if (state == Ui.RECONNECTING || menu) 0xB0000000.toInt() else 0xEE202020.toInt())
        holdButton.visibility = if (menu) View.VISIBLE else View.GONE
        holdButton.text = "Hold to end session"
        settings.visibility = if (state == Ui.RECONNECTING) View.GONE else View.VISIBLE
        statusText.text = message ?: when (state) {
            Ui.WAITING -> {
                val name = discovery.current.firstOrNull { it.id == pickedHost() }?.name ?: "the computer"
                if (prefs.getBoolean(KEY_WIFI, false)) "Waiting for $name (USB or Wi-Fi)"
                else "Waiting for the computer (USB)"
            }
            Ui.MENU -> "Session menu"
            Ui.RECONNECTING -> "Reconnecting…"
            Ui.ENDED -> "Session ended"
            Ui.HOST_ASLEEP -> "The computer is asleep. Waiting for it to wake up."
            Ui.CONNECTED -> ""
        }
        if (state == Ui.RECONNECTING) handler.postDelayed(graceExpired, Proto.RECONNECT_GRACE_MS)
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

    // ---------------- debug stats ----------------

    private val statsTick = object : Runnable {
        override fun run() {
            statsText.text = bridge.debugStats()
            handler.postDelayed(this, STATS_INTERVAL_MS)
        }
    }

    private fun showStats(on: Boolean) {
        handler.removeCallbacks(statsTick)
        statsText.visibility = if (on) View.VISIBLE else View.GONE
        if (on) statsTick.run()
    }

    private fun listen() = connections.listen(prefs.getBoolean(KEY_WIFI, false), info.name, pickedHost())

    // ---------------- computers on the network ----------------

    private fun pickedHost() = pickHost(prefs.getString(KEY_HOST, "").orEmpty(), discovery.current)

    /** Hosts on the network changed: pick one, tell the hosts, refresh the list. */
    private fun onHosts(hosts: List<HostDiscovery.Host>) {
        // Wi-Fi connections were never turned on or off by hand: a computer running
        // Inkwire on this network is reason enough to accept it.
        if (hosts.isNotEmpty() && !prefs.contains(KEY_WIFI)) wifiToggle.isChecked = true
        val picked = pickedHost()
        if (picked.isNotEmpty() && prefs.getString(KEY_HOST, "").isNullOrEmpty()) {
            prefs.edit().putString(KEY_HOST, picked).apply()
        }
        connections.setHost(picked)
        showHosts(hosts, picked)
        if (ui == Ui.WAITING && bridge.ok) setUi(Ui.WAITING)
    }

    /** The user tapped a computer: connect to that one from now on. */
    private fun chooseHost(h: HostDiscovery.Host) {
        prefs.edit().putString(KEY_HOST, h.id).apply()
        if (!wifiToggle.isChecked) wifiToggle.isChecked = true  // listens with the new pick
        else connections.setHost(h.id)
        showHosts(discovery.current, h.id)
        if (ui == Ui.WAITING && bridge.ok) setUi(Ui.WAITING)
    }

    private fun showHosts(hosts: List<HostDiscovery.Host>, picked: String) {
        hostList.removeAllViews()
        hostList.addView(TextView(this).apply {
            setTextColor(0xFF999999.toInt())
            setPadding(0, 8, 0, 8)
            text = if (hosts.isEmpty()) "Looking for computers running Inkwire on this network…"
                   else "Computers on this network (tap to choose):"
        })
        for (h in hosts.distinctBy { it.id }.sortedBy { it.name.lowercase() }) {
            val mine = h.id == picked
            hostList.addView(button(
                (if (mine) "● " else "○ ") + h.name + (if (mine) " (connects automatically)" else "")
            ).apply {
                textSize = 16f
                gravity = Gravity.START or Gravity.CENTER_VERTICAL
                setPadding(32, 20, 32, 20)
                setBackgroundColor(if (mine) 0xFF2E4A62.toInt() else 0xFF3A3A3A.toInt())
                layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = 8 }
                setOnClickListener { chooseHost(h) }
            })
        }
    }

    // ---------------- life cycle ----------------

    override fun onStart() {
        super.onStart()
        // Back in front with no session: let an idle computer offer to start one.
        if (startedOnce && (ui == Ui.WAITING || ui == Ui.ENDED)) connections.userOpenedApp()
        startedOnce = true
        sendDeviceEvent(Proto.DEV_FOREGROUND)
        discovery.start()
        handleAccessoryIntent(intent)
        showStats(prefs.getBoolean(KEY_STATS, false))
    }

    override fun onStop() {
        // Screen off or app hidden: tell the host to pause frames, but keep the stream.
        sendDeviceEvent(Proto.DEV_BACKGROUND)
        handler.removeCallbacks(statsTick)
        // Only stops looking for computers: our own advertisement stays up, so the
        // picked host can still (re)connect while we're in the background.
        discovery.stop()
        super.onStop()
    }

    override fun onDestroy() {
        (getSystemService(Context.DISPLAY_SERVICE) as DisplayManager).unregisterDisplayListener(displayListener)
        contentResolver.unregisterContentObserver(refreshSettingObserver)
        (getSystemService(Context.INPUT_SERVICE) as InputManager).unregisterInputDeviceListener(inputDeviceListener)
        setRecording(false)
        Shizuku.removeBinderReceivedListener(shizukuUp)
        Shizuku.removeBinderDeadListener(shizukuDown)
        rawTouch.destroy()
        closeContactLog()
        connections.shutdown()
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
        setIntent(Intent())  // handle each attach once
        connections.checkAccessories(acc)
    }

    @Deprecated("Back opens the session menu instead of leaving while connected")
    override fun onBackPressed() {
        calibration?.let { if (it.back()) return }
        when (ui) {
            Ui.CONNECTED -> setUi(Ui.MENU)
            Ui.MENU -> setUi(Ui.CONNECTED)
            else -> @Suppress("DEPRECATION") super.onBackPressed()
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemBars()
        // Losing focus (a notification shade, another app) lets go of everything held.
        updateKeyboardMouse()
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
        window.attributes = window.attributes.apply {
            layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
    }

    // ---------------- surface ----------------

    override fun surfaceCreated(holder: SurfaceHolder) {}

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        input.viewWidth = width
        input.viewHeight = height
        input.displayRotation = currentDisplay().rotation
        applyFrameRate()
        bridge.setSurface(holder.surface)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) = bridge.setSurface(null)

    // ---------------- native callbacks (any thread) ----------------

    private fun onConfigure(width: Int, height: Int, refreshMhz: Int) = runOnUiThread {
        input.streamWidth = width
        input.streamHeight = height
        reportedPanelMhz = 0
        hostStreamMhz = 0
        applyFrameRate()
        reportPanelRate()
        if (ui != Ui.MENU) setUi(Ui.CONNECTED)
    }

    /**
     * SET_REFRESH tells us the rate the host now streams at. Normally the panel stays at its
     * rate and the host adapts to it; only under the host's step-down mode "panel" does the
     * panel follow, and only when Android can switch it seamlessly (see [applyFrameRate]).
     */
    private fun onRefresh(refreshMhz: Int) = runOnUiThread {
        hostStreamMhz = refreshMhz
        applyFrameRate()
        android.util.Log.i("inkwire", "host streams at ${refreshMhz / 1000f} Hz; panel at ${currentDisplay().refreshRate} Hz")
    }

    private fun onPreset(preset: Int, flags: Int) = runOnUiThread {
        applyingHostPreset = true
        qualityToggle.isChecked = preset == 1
        applyingHostPreset = false
        val follows = (flags and Proto.PREF_PANEL_FOLLOWS) != 0
        if (follows != panelFollowsHost) {
            panelFollowsHost = follows
            applyFrameRate()
        }
    }

    private fun currentDisplay() =
        (if (Build.VERSION.SDK_INT >= 30) display else null) ?: @Suppress("DEPRECATION") windowManager.defaultDisplay

    /** Tells the host the rate the panel actually runs at (STATS), whenever it changes. */
    private fun reportPanelRate() {
        val mhz = (currentDisplay().refreshRate * 1000f).toInt()
        if (mhz != reportedPanelMhz) {
            reportedPanelMhz = mhz
            bridge.reportRefresh(mhz)
        }
    }

    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayChanged(displayId: Int) {
            if (displayId == currentDisplay().displayId) reportPanelRate()
        }
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
    }

    /** The user changed the tablet's refresh setting (e.g. MovinkPad 90 Hz to 60 Hz): retarget the host. */
    private val refreshSettingObserver = object : ContentObserver(handler) {
        override fun onChange(selfChange: Boolean) {
            val modes = DeviceProbe.refreshModes(this@MainActivity, currentDisplay())
            if (modes.contentEquals(info.refreshMhz)) return
            info = info.copy(refreshMhz = modes)
            bridge.setDisplayModes(modes)
            applyFrameRate()
        }
    }

    private fun onStatus(status: String) = runOnUiThread {
        if (ui != Ui.CONNECTED && ui != Ui.MENU) statusText.text = status
    }

    private fun onEnded(kind: Int, message: String) = runOnUiThread {
        when (kind) {
            Proto.END_REPLACED -> {}  // a newer connection already took over
            Proto.END_LOST -> setUi(Ui.RECONNECTING)
            Proto.END_HOST_SUSPEND -> setUi(Ui.HOST_ASLEEP)
            else -> setUi(Ui.ENDED, message)
        }
        if (hostStreamMhz != 0) {
            hostStreamMhz = 0
            applyFrameRate()
        }
    }

    /**
     * Votes for the native rate (the highest the user's display setting allows) so adaptive
     * panels don't idle lower while we stream. It never asks for more than the user's setting.
     * The one exception: under the host's step-down mode "panel", while the host streams at a
     * lower rate the panel can switch to without blanking, vote for that rate (seamless only).
     */
    private fun applyFrameRate() {
        val native = info.refreshMhz.firstOrNull() ?: 0
        if (Build.VERSION.SDK_INT < 30 || native <= 0) return
        val s = surfaceView.holder.surface
        if (!s.isValid) return
        val follow = hostStreamMhz
        if (panelFollowsHost && follow in 1 until native - 500) {
            if (Build.VERSION.SDK_INT >= 31 && canSwitchSeamlessly(follow / 1000f)) {
                android.util.Log.i("inkwire", "panel follows the host to ${follow / 1000f} Hz (seamless)")
                s.setFrameRate(follow / 1000f, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE,
                    Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)
                return
            }
            android.util.Log.i("inkwire", "panel can't switch to ${follow / 1000f} Hz seamlessly; staying at native")
        }
        if (Build.VERSION.SDK_INT >= 31) {
            s.setFrameRate(native / 1000f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)
        } else {
            s.setFrameRate(native / 1000f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
        }
    }

    /** The current display mode can switch to [hz] without blanking (or already runs at it). */
    @android.annotation.TargetApi(31)
    private fun canSwitchSeamlessly(hz: Float): Boolean {
        val mode = currentDisplay().mode
        if (kotlin.math.abs(mode.refreshRate - hz) < 0.5f) return true
        return mode.alternativeRefreshRates.any { kotlin.math.abs(it - hz) < 0.5f }
    }

    companion object {
        private const val KEY_WIFI = "allow_wifi"
        private const val KEY_WIFI_ASSIST = "wifi_assist"
        private const val KEY_HOST = "host_id"
        private const val KEY_PALM = "palm_size_check"
        private const val KEY_RAW_TOUCH = "raw_touch"
        private const val KEY_KNUCKLE = "knuckle_rejection"
        private const val KEY_KNUCKLE_TUNING = "knuckle_tuning"
        private const val KEY_TOUCH_LOG = "touch_contact_log"
        private const val KEY_RECORD = "record_touch_session"
        private const val KEY_GRAB_KEYS = "grab_keyboard_mouse"
        private const val GRAB_BROKEN = "Doesn't work with Shizuku 13.6 on this tablet (13.5.4 works)"
        private const val KEY_CORRECT = "apply_calibration"
        private const val KEY_QUALITY = "prefer_quality"
        private const val KEY_STATS = "show_stats"
        private const val STATS_INTERVAL_MS = 500L
        private const val HOLD_TO_END_MS = 3000L
    }
}
